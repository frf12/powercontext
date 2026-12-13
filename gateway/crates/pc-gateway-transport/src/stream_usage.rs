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

//! Observe provider-reported usage independently of the bytes forwarded to a client.

use serde::Deserialize;
use serde_json::Value;
use std::io::{Cursor, Read};
use tokio::sync::mpsc;

// A terminal event can echo an entire tool catalogue. Beyond this in-memory
// threshold feed its JSON into serde incrementally, still skipping tool and output data.
const EVENT_BUFFER_BYTES: usize = 32 * 1024 * 1024;
const BOM: &[u8] = b"\xef\xbb\xbf";

// Ignore the output, tool schemas and other model content without materializing
// them in a JSON tree. Keep the provider's entire usage object for its mapping.
#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: Option<String>,
    usage: Option<Value>,
    response: Option<Response>,
}

#[derive(Deserialize)]
struct Response {
    usage: Option<Value>,
}

/// Read counters without allocating a JSON tree for the generated code or tools.
pub(crate) fn json_usage(body: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Response>(body)
        .ok()?
        .usage
        .filter(Value::is_object)
}

#[derive(Default)]
pub(crate) struct StreamSummary {
    pub usage: Option<Value>,
    pub terminal_seen: bool,
}

// Only oversized events use a blocking JSON reader. Its bounded channel applies
// backpressure. Dropping the HTTP future closes the writer and wakes the reader.
struct EventReader {
    current: Cursor<Vec<u8>>,
    chunks: mpsc::Receiver<Vec<u8>>,
}

impl Read for EventReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.current.position() as usize == self.current.get_ref().len() {
            let Some(bytes) = self.chunks.blocking_recv() else {
                return Ok(0);
            };
            self.current = Cursor::new(bytes);
        }
        self.current.read(out)
    }
}

struct LargeEvent {
    chunks: mpsc::Sender<Vec<u8>>,
    parsed: tokio::task::JoinHandle<Option<Event>>,
}

impl LargeEvent {
    fn start(first: Vec<u8>) -> Self {
        let (chunks, receiver) = mpsc::channel(2);
        let parsed = tokio::task::spawn_blocking(move || {
            let stream = EventReader {
                current: Cursor::new(first),
                chunks: receiver,
            };
            serde_json::from_reader(std::io::BufReader::new(stream)).ok()
        });
        Self { chunks, parsed }
    }
}

#[derive(Default)]
pub(crate) struct StreamUsage {
    summary: StreamSummary,
    line: Vec<u8>,
    data: Vec<u8>,
    large: Option<LargeEvent>,
    after_cr: bool,
    started: bool,
    // None until the first part of a line determines whether it is a data field.
    continuing_data: Option<bool>,
    named_terminal: bool,
}

impl StreamUsage {
    pub(crate) async fn push(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|byte| matches!(byte, b'\n' | b'\r')) {
            if self.after_cr && part == b"\n" {
                self.after_cr = false;
                continue;
            }
            self.after_cr = part.ends_with(b"\r");
            let end = self.after_cr || part.ends_with(b"\n");
            let bytes = &part[..part.len() - usize::from(end)];
            // A data line can itself be larger than the whole in-memory event budget.
            for piece in bytes.chunks(64 * 1024) {
                self.line.extend_from_slice(piece);
                if self.line.len() >= 64 * 1024 {
                    self.consume_line_part().await;
                }
            }
            if end {
                if self.line.is_empty() && self.continuing_data.is_none() {
                    self.end_event().await;
                } else {
                    self.consume_line_part().await;
                }
                self.continuing_data = None;
            }
        }
    }

    pub(crate) fn reported_usage(&self) -> Option<&Value> {
        self.summary.usage.as_ref()
    }

    pub(crate) fn terminal_seen(&self) -> bool {
        self.summary.terminal_seen
    }

    pub(crate) async fn finish(mut self) -> StreamSummary {
        if !self.line.is_empty() {
            self.consume_line_part().await;
        }
        self.end_event().await;
        self.summary
    }

    async fn consume_line_part(&mut self) {
        let mut line = self.line.as_slice();
        if !self.started {
            line = line.strip_prefix(BOM).unwrap_or(line);
            self.started = true;
        }
        let mut separator = false;
        if self.continuing_data.is_none() {
            if let Some(name) = line.strip_prefix(b"event:") {
                self.named_terminal = is_terminal(name.trim_ascii());
            }
            let data = line.strip_prefix(b"data:");
            self.continuing_data = Some(data.is_some());
            if let Some(value) = data {
                line = value.strip_prefix(b" ").unwrap_or(value);
                separator = self.large.is_some() || !self.data.is_empty();
            }
        }
        if self.continuing_data == Some(true) {
            if self.large.is_none()
                && self.data.len() + line.len() + usize::from(separator) > EVENT_BUFFER_BYTES
            {
                self.large = Some(LargeEvent::start(std::mem::take(&mut self.data)));
            }
            if let Some(large) = &self.large {
                let mut part = Vec::with_capacity(line.len() + 1);
                if separator {
                    part.push(b'\n');
                }
                part.extend_from_slice(line);
                // An invalid event can finish parsing before the end of the line.
                let _ = large.chunks.send(part).await;
            } else {
                if separator {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(line);
            }
        }
        self.line.clear();
    }

    async fn end_event(&mut self) {
        let named = std::mem::take(&mut self.named_terminal);
        let event = if let Some(large) = self.large.take() {
            drop(large.chunks);
            large.parsed.await.ok().flatten()
        } else {
            if self.data.is_empty() || self.data == b"[DONE]" {
                self.data.clear();
                return;
            }
            let event = serde_json::from_slice::<Event>(&self.data).ok();
            self.data.clear();
            event
        };
        let Some(event) = event else {
            if named {
                self.summary.usage = None;
            }
            return;
        };
        let kind = event.kind.as_deref();
        let terminal =
            kind.map_or(named, |kind| is_terminal(kind.as_bytes())) && event.response.is_some();
        self.summary.terminal_seen |= terminal;
        // Never count response.created or an in-progress usage snapshot as final.
        if terminal || kind.is_none_or(|kind| !kind.starts_with("response.")) {
            let usage = event.usage.or_else(|| event.response?.usage);
            if terminal || usage.is_some() {
                self.summary.usage = usage.filter(Value::is_object);
            }
        }
    }
}

fn is_terminal(name: &[u8]) -> bool {
    matches!(
        name,
        b"response.completed" | b"response.incomplete" | b"response.failed"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pc_gateway_evidence::{UsageEvidence, UsageMapping};
    use serde_json::json;

    #[tokio::test]
    async fn terminal_usage_survives_every_split_of_a_multiline_event() {
        let usage = json!({
            "input_tokens": 540,
            "input_tokens_details": {"cached_tokens": 512},
            "output_tokens": 21,
            "output_tokens_details": {"reasoning_tokens": 12},
            "cache_creation_input_tokens": 7
        });
        let stream = format!(
            "\u{feff}event: response.completed\r\n: heartbeat\r\ndata: {{\"type\":\"response.completed\",\r\ndata: \"response\":{{\"output\":[\"汉字\"],\"usage\":{usage}}}}}\r\n\r\ndata: [DONE]\n\n"
        );
        for split in 0..=stream.len() {
            let mut parser = StreamUsage::default();
            parser.push(&stream.as_bytes()[..split]).await;
            parser.push(&stream.as_bytes()[split..]).await;
            assert!(parser.terminal_seen());
            assert_eq!(parser.finish().await.usage.as_ref(), Some(&usage));
        }
    }

    #[tokio::test]
    async fn chat_usage_only_chunks_preserve_known_zeroes_and_unknown_fields() {
        let mut parser = StreamUsage::default();
        for byte in b"\xef\xbb\xbfdata: {\"choices\":[],\"usage\":{\"prompt_tokens\":22,\r\ndata: \"completion_tokens\":0,\"prompt_tokens_details\":{\"cached_tokens\":12}}}\r\n\r\ndata: [DONE]\r\n\r\n" {
            parser.push(std::slice::from_ref(byte)).await;
        }
        let summary = parser.finish().await;
        let usage = UsageEvidence::openai(summary.usage.as_ref(), UsageMapping::OpenAiChat);
        assert_eq!(usage.input.tokens, Some(22));
        assert_eq!(usage.cache_read.tokens, Some(12));
        assert_eq!(usage.output.tokens, Some(0));
        assert_eq!(usage.cache_write.tokens, None);
        assert!(!summary.terminal_seen);
    }

    #[tokio::test]
    async fn a_partial_or_unnamed_event_does_not_signal_completion() {
        for sample in [
            "data: {\"type\":\"response.created\",\"response\":{\"usage\":{\"input_tokens\":0}}}\n\ndata: [DONE]\n\n",
            "event: response.completed\ndata: {\"response\":",
            "data: {\"type\":\"response.completed\"}\n\n",
            "data: {\"usage\":{\"input_tokens\":3,\n\ndata: \"output_tokens\":2}}\n\n",
        ] {
            let mut parser = StreamUsage::default();
            parser.push(sample.as_bytes()).await;
            assert!(!parser.terminal_seen());
            let summary = parser.finish().await;
            assert!(!summary.terminal_seen);
            assert!(summary.usage.is_none());
        }
        for name in [
            "response.completed",
            "response.incomplete",
            "response.failed",
        ] {
            let mut parser = StreamUsage::default();
            parser
                .push(
                    format!("data: {{\"type\":\"{name}\",\"response\":{{\"output\":[]}}}}\n")
                        .as_bytes(),
                )
                .await;
            assert!(!parser.terminal_seen());
            parser.push(b"\n").await;
            assert!(parser.terminal_seen());
            assert!(parser.finish().await.usage.is_none());
        }
    }

    #[tokio::test]
    async fn long_turn_and_large_tool_catalogue_do_not_hide_final_usage() {
        let mut parser = StreamUsage::default();
        let text = "x".repeat(256 * 1024);
        let delta =
            format!("data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{text}\"}}\n\n");
        for _ in 0..=EVENT_BUFFER_BYTES / text.len() {
            parser.push(delta.as_bytes()).await;
        }
        let final_event = format!(
            "data: {{\"type\":\"response.completed\",\"response\":{{\"tools\":[{{\"description\":\"{}\"}}],\"usage\":{{\"input_tokens\":16500,\"input_tokens_details\":{{\"cached_tokens\":16384}},\"output_tokens\":17}}}}}}",
            text.repeat(5)
        );
        for chunk in final_event.as_bytes().chunks(1021) {
            parser.push(chunk).await;
        }
        let summary = parser.finish().await;
        let usage = UsageEvidence::openai(summary.usage.as_ref(), UsageMapping::OpenAiResponses);
        assert!(summary.terminal_seen);
        assert_eq!(usage.input.tokens, Some(16500));
        assert_eq!(usage.cache_read.tokens, Some(16384));
        assert_eq!(usage.output.tokens, Some(17));
    }

    #[tokio::test]
    async fn oversized_event_forgets_previous_usage_and_resumes_at_a_blank_line() {
        let mut parser = StreamUsage::default();
        parser
            .push(b"data: {\"usage\":{\"input_tokens\":1}}\n\nevent: response.completed\ndata: ")
            .await;
        let block = [b'x'; 8192];
        for _ in 0..=EVENT_BUFFER_BYTES / block.len() {
            parser.push(&block).await;
        }
        assert!(!parser.terminal_seen());
        parser
            .push(b"\r\ndata: {\"usage\":{\"output_tokens\":999}}\r\n\r\n")
            .await;
        // A named but malformed event is not a valid protocol terminus.
        assert!(!parser.terminal_seen());
        assert!(parser.summary.usage.is_none());
        parser
            .push(b"data: {\"response\":{\"usage\":{\"input_tokens\":15}}}\n\n")
            .await;
        assert_eq!(
            parser.finish().await.usage,
            Some(json!({"input_tokens":15}))
        );
    }

    #[tokio::test]
    async fn data_only_terminal_larger_than_the_event_buffer_still_reports_usage() {
        let mut parser = StreamUsage::default();
        parser
            .push(b"data: {\"response\":{\"tools\":[{\"description\":\"")
            .await;
        let block = [b'x'; 8192];
        for _ in 0..=EVENT_BUFFER_BYTES / block.len() {
            parser.push(&block).await;
        }
        parser.push(b"\"}],\ndata: \"usage\":{\"input_tokens\":470,\"output_tokens\":170,\"input_tokens_details\":{\"cached_tokens\":400}}},\"type\":\"response.completed\"}\n\n").await;
        assert!(parser.terminal_seen());
        let summary = parser.finish().await;
        let usage = UsageEvidence::openai(summary.usage.as_ref(), UsageMapping::OpenAiResponses);
        assert_eq!(usage.input.tokens, Some(470));
        assert_eq!(usage.cache_read.tokens, Some(400));
        assert_eq!(usage.output.tokens, Some(170));
    }
}
