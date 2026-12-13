// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use serde_json::{json, Value};

/// Codex and Kimi share this Responses wire contract: only a complete terminal unit is releasable.
/// The returned JSON must go through before_release, never straight to the client.
pub fn buffered_subscription_response(bytes: &[u8]) -> Option<Vec<u8>> {
    std::str::from_utf8(bytes).ok()?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let mut framer = crate::SseFramer::default();
    framer.push(bytes);
    let mut events = framer.take_events();
    events.extend(framer.finish());
    let mut reply = ResponsesStreamFinal::default();
    for event in events {
        if event.data != "[DONE]" {
            reply.push(crate::json::unambiguous_value(&event.data)?)?;
        }
    }
    reply.finish()
}

/// Final Responses reply. Some providers leave terminal output empty, so keep
/// completed items and only the text still needed to reconstruct missing items.
#[derive(Default)]
pub struct ResponsesStreamFinal {
    terminal: Option<Value>,
    items: std::collections::BTreeMap<usize, Value>,
    text: std::collections::BTreeMap<usize, std::collections::BTreeMap<usize, String>>,
    tool_delta_indices: std::collections::BTreeSet<usize>,
}

impl ResponsesStreamFinal {
    /// Invalid ordering or an ambiguous reply must not produce a capture.
    pub fn push(&mut self, mut value: Value) -> Option<()> {
        if self.terminal.is_some() {
            return None;
        }
        let Self {
            items,
            text,
            tool_delta_indices,
            ..
        } = self;
        match value["type"].as_str() {
            Some("response.output_item.done") => {
                let item = value.get_mut("item").filter(|v| v.is_object())?.take();
                let index = match value.get("output_index") {
                    Some(index) => usize::try_from(index.as_u64()?).ok()?,
                    None => items.len(),
                };
                if index > 4096 || items.insert(index, item).is_some() {
                    return None;
                }
                text.remove(&index);
            }
            Some("response.output_text.delta") => {
                let index = value
                    .get("output_index")
                    .map(Value::as_u64)
                    .unwrap_or(Some(0))?;
                let part = value
                    .get("content_index")
                    .map(Value::as_u64)
                    .unwrap_or(Some(0))?;
                if index > 4096 || part > 4096 {
                    return None;
                }
                if items.contains_key(&(index as usize)) {
                    return None;
                }
                text.entry(index as usize)
                    .or_default()
                    .entry(part as usize)
                    .or_default()
                    .push_str(value.get("delta")?.as_str()?);
            }
            Some(
                "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta",
            ) => {
                let index = usize::try_from(value.get("output_index")?.as_u64()?).ok()?;
                tool_delta_indices.insert(index);
            }
            Some("response.completed" | "response.incomplete" | "response.failed") => {
                let failed = value["type"] == "response.failed";
                let mut response = value.get_mut("response")?.take();
                if !response["output"].is_array() {
                    return None;
                }
                if failed {
                    // Do not turn partial text into a completed message on a failed turn.
                    // Keep the failure visible even if only the event named it.
                    if response["status"].is_null() {
                        response["status"] = "failed".into();
                    } else if !matches!(response["status"].as_str(), Some("failed" | "cancelled")) {
                        return None;
                    }
                } else if response["output"].as_array()?.is_empty() {
                    for (index, parts) in std::mem::take(text) {
                        if let std::collections::btree_map::Entry::Vacant(slot) = items.entry(index)
                        {
                            let content: Vec<Value> = parts.into_iter().enumerate().map(|(expected, (part,text))| {
                                (expected == part).then(|| json!({"type":"output_text","text":text,"annotations":[]}))
                            }).collect::<Option<_>>()?;
                            slot.insert(json!({"id":format!("msg_{index}"),"type":"message","role":"assistant",
                                "status":"completed","content":content}));
                        }
                    }
                    // Argument deltas require their final item, not merely an empty terminal.
                    if tool_delta_indices.iter().any(|index| {
                        !items.get(index).is_some_and(|v| {
                            matches!(
                                v["type"].as_str(),
                                Some("function_call" | "custom_tool_call")
                            )
                        })
                    }) {
                        return None;
                    }
                    let output: Vec<Value> = std::mem::take(items)
                        .into_iter()
                        .enumerate()
                        .map(|(expected, (index, item))| (expected == index).then_some(item))
                        .collect::<Option<_>>()?;
                    response["output"] = Value::Array(output);
                }
                items.clear();
                text.clear();
                tool_delta_indices.clear();
                self.terminal = Some(response);
            }
            Some("error") => return None,
            _ => {}
        }
        Some(())
    }

    pub fn finish(self) -> Option<Vec<u8>> {
        serde_json::to_vec(&self.terminal?).ok()
    }
}
