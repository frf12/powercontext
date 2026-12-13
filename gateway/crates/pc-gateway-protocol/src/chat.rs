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
use std::collections::BTreeMap;

/// Assemble the Chat reply used for the release record and turn capture.
/// The client receives the original events independently of this projection.
#[derive(Default)]
pub struct ChatStreamFinal {
    response: Value,
    choices: BTreeMap<u64, Choice>,
    done: bool,
    invalid: bool,
}

impl ChatStreamFinal {
    /// Consume one decoded data event. A malformed sequence cannot become a
    /// complete reply just because a later event carries a finish reason.
    pub fn push(&mut self, chunk: &Value) {
        if !self.invalid {
            self.invalid = self.done || self.merge(chunk).is_none();
        }
    }

    fn merge(&mut self, chunk: &Value) -> Option<()> {
        if !chunk["error"].is_null() {
            return None;
        }
        for key in [
            "id",
            "model",
            "created",
            "system_fingerprint",
            "service_tier",
        ] {
            if self.response[key].is_null() && !chunk[key].is_null() {
                self.response[key] = chunk[key].clone();
            }
        }
        if chunk["usage"].is_object() {
            self.response["usage"] = chunk["usage"].clone();
            // Some OpenAI-compatible servers omit the empty choices array.
            if chunk.get("choices").is_none() {
                return Some(());
            }
        }
        for choice in chunk["choices"].as_array()? {
            let index = choice["index"].as_u64()?;
            self.choices.entry(index).or_default().push(choice)?;
        }
        Some(())
    }

    /// A `[DONE]` marker precludes further data but does not substitute for
    /// a choice's finish reason. Some providers close without the marker.
    pub fn done(&mut self) {
        self.invalid |= self.done;
        self.done = true;
    }

    /// Return the equivalent non-streamed Chat reply only for a complete stream.
    pub fn finish(mut self) -> Option<Vec<u8>> {
        if self.invalid || !self.choices.contains_key(&0) {
            return None;
        }
        self.response["object"] = "chat.completion".into();
        self.response["choices"] = Value::Array(
            self.choices
                .into_iter()
                .map(|(index, choice)| choice.finish(index))
                .collect::<Option<_>>()?,
        );
        serde_json::to_vec(&self.response).ok()
    }
}

#[derive(Default)]
struct Choice {
    message: Value,
    calls: BTreeMap<u64, Value>,
    reason: Option<String>,
}

impl Choice {
    fn push(&mut self, choice: &Value) -> Option<()> {
        let delta = &choice["delta"];
        if self.reason.is_some()
            || !(delta.is_object() || delta.is_null())
            || !(delta["role"].is_null() || delta["role"] == "assistant")
        {
            return None;
        }
        append(&mut self.message, delta, &["content", "refusal"])?;
        if !delta["function_call"].is_null() {
            let function = &delta["function_call"];
            function.as_object()?;
            append(
                &mut self.message["function_call"],
                function,
                &["name", "arguments"],
            )?;
        }
        if !delta["tool_calls"].is_null() {
            for part in delta["tool_calls"].as_array()? {
                let call = self.calls.entry(part["index"].as_u64()?).or_default();
                for key in ["id", "type"] {
                    if let Some(value) = part[key].as_str() {
                        call[key] = value.into();
                    }
                }
                for (key, field) in [("function", "arguments"), ("custom", "input")] {
                    if part[key].is_object() {
                        append(&mut call[key], &part[key], &["name", field])?;
                    }
                }
            }
        }
        if !choice["finish_reason"].is_null() {
            self.reason = Some(choice["finish_reason"].as_str()?.into());
        }
        Some(())
    }

    fn finish(mut self, index: u64) -> Option<Value> {
        let reason = self.reason?;
        // A tool finish with no tool data must never be recorded as a text turn.
        match reason.as_str() {
            "stop" | "length" | "content_filter" => {}
            "tool_calls" if !self.calls.is_empty() => {}
            "function_call" if self.message["function_call"].is_object() => {}
            _ => return None,
        }
        self.message["role"] = "assistant".into();
        if self.message["content"].is_null() {
            self.message["content"] = Value::Null;
        }
        if !self.calls.is_empty() {
            self.message["tool_calls"] = Value::Array(self.calls.into_values().collect());
        }
        let mut choice = json!({"index": index, "finish_reason": reason});
        choice["message"] = self.message;
        Some(choice)
    }
}

// Append fragments in place so long code blocks and tool arguments stay linear.
fn append(target: &mut Value, delta: &Value, keys: &[&str]) -> Option<()> {
    if target.is_null() {
        *target = json!({});
    }
    for &key in keys {
        if !delta[key].is_null() {
            let part = delta[key].as_str()?;
            match &mut target[key] {
                Value::String(text) => text.push_str(part),
                slot @ Value::Null => *slot = part.into(),
                _ => return None,
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assembled(stream: ChatStreamFinal) -> Value {
        serde_json::from_slice(&stream.finish().unwrap()).unwrap()
    }

    #[test]
    fn keeps_primary_choice_and_final_usage_without_retaining_chunk_metadata() {
        let mut stream = ChatStreamFinal::default();
        stream.push(
            &json!({"id":"reply","model":"m","created":12, "object":"chat.completion.chunk",
            "obfuscation":"padding","choices":[
                {"index":1,"delta":{"content":"second"},"finish_reason":"length"},
                {"index":0,"delta":{"role":"assistant","content":"你"}}]}),
        );
        stream.push(
            &json!({"choices":[{"index":0,"delta":{"content":"好"},"finish_reason":"stop"}]}),
        );
        let usage = json!({"prompt_tokens":7,"completion_tokens":0,"prompt_tokens_details":{"cached_tokens":5}});
        stream.push(&json!({"choices":[],"usage":{"prompt_tokens":0}}));
        stream.push(&json!({"usage":usage}));
        stream.done();
        let reply = assembled(stream);
        assert_eq!(reply["object"], "chat.completion");
        assert_eq!(reply["id"], "reply");
        assert_eq!(
            reply["choices"][0]["message"],
            json!({"role":"assistant","content":"你好"})
        );
        assert_eq!(reply["choices"][1]["message"]["content"], "second");
        assert_eq!(reply["usage"], usage);
        assert!(reply.get("obfuscation").is_none());
    }

    #[test]
    fn joins_parallel_tool_deltas_by_index_without_making_a_text_turn() {
        let mut stream = ChatStreamFinal::default();
        stream.push(&json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":1,"id":"b","type":"custom","custom":{"name":"second","input":"x"}},
            {"index":0,"id":"a","type":"function","function":{"name":"first","arguments":"{"}}
        ]}}]}));
        stream.push(&json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"}"}},{"index":1,"custom":{"input":"y"}}
        ]},"finish_reason":"tool_calls"}]}));
        let reply = assembled(stream);
        assert_eq!(
            reply["choices"][0]["message"],
            json!({"role":"assistant","content":null,"tool_calls":[
                {"id":"a","type":"function","function":{"name":"first","arguments":"{}"}},
                {"id":"b","type":"custom","custom":{"name":"second","input":"xy"}}
            ]})
        );
        assert!(reply.get("usage").is_none());
    }

    #[test]
    fn retains_legacy_function_call_even_with_stop_reason() {
        let mut stream = ChatStreamFinal::default();
        stream.push(&json!({"choices":[{"index":0,"delta":{"function_call":{"name":"f","arguments":"{"}}}]}));
        stream.push(&json!({"choices":[{"index":0,"delta":{"function_call":{"arguments":"}"}},"finish_reason":"stop"}]}));
        assert_eq!(
            assembled(stream)["choices"][0]["message"]["function_call"],
            json!({"name":"f","arguments":"{}"})
        );
    }

    #[test]
    fn done_cannot_complete_missing_or_invalid_final_choices() {
        for chunk in [
            json!({"choices":[{"index":0,"delta":{"content":"partial"}}]}),
            json!({"choices":[{"index":1,"delta":{"content":"other"},"finish_reason":"stop"}]}),
            json!({"choices":[{"index":0,"delta":{"content":{}},"finish_reason":"stop"}]}),
            json!({"choices":[{"index":0,"delta":{"role":"tool"},"finish_reason":"stop"}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"error"}]}),
            json!({"error":{"message":"failed"}}),
        ] {
            let mut stream = ChatStreamFinal::default();
            stream.push(&chunk);
            stream.done();
            assert!(stream.finish().is_none());
        }
        let mut stream = ChatStreamFinal::default();
        stream.push(&json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
        stream.done();
        stream.push(&json!({"choices":[],"usage":{"completion_tokens":1}}));
        assert!(stream.finish().is_none());
    }
}
