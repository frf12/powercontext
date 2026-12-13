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

use crate::sender::{
    AdmittedSend, NotSentReason, RawResponse, ResponseHandling, SendIndeterminateReason,
    SendOutcome, Transport, TransportObservation,
};
use crate::stream_usage::StreamUsage;
use bytes::Bytes;
use std::future::Future;
use std::time::{Duration, Instant};

// Only the optional copy for a subsequent release record and memory capture is bounded.
// Wire delivery and processing a provider's usage event do not consume this budget.
const LIVE_CAPTURE_BYTES: usize = 8 * 1024 * 1024;

/// 基于 reqwest 的传输实现：裸 HTTP 直连上游，不经任何厂商 SDK。
///
/// 结果映射（对齐 RFC 失败语义）：
/// - 连接失败/请求构造失败 → 确定性 NotSent（可重试）；
/// - 发送后连接丢失、超时、解码中断 → Indeterminate（不自动重发）；
/// - 受检查的响应在缓冲和 before_release 后交付，受 `max_buffer_bytes` 上限约束。
/// - 已获提前放行的 200 SSE 可以通过 [`crate::LiveOutput`] 逐块交付，单独保留有限的沉淀副本。
#[derive(Debug, Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
    timeout: Duration,
    /// 未获 Core 委托时的响应缓冲字节上限。
    max_buffer_bytes: usize,
    subscription_responses_sse: bool,
    codeassist_chat: bool,
    copilot_chat: bool,
}

impl ReqwestTransport {
    pub fn new(timeout: Duration) -> Self {
        Self::from_builder(reqwest::Client::builder(), timeout)
    }

    /// An explicitly configured proxy, or `None` to disable all proxy inheritance.
    /// Parsing deployment configuration belongs to the host, not this transport.
    pub fn with_proxy(mut self, proxy: Option<reqwest::Proxy>) -> Self {
        let mut builder = reqwest::Client::builder().no_proxy();
        if let Some(proxy) = proxy {
            builder = builder.proxy(proxy);
        }
        self.client = Self::from_builder(builder, self.timeout).client;
        self
    }

    fn from_builder(builder: reqwest::ClientBuilder, timeout: Duration) -> Self {
        let client = builder
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            // Prevent hyper from replaying a stale pooled connection outside admission.
            .http1_only()
            .pool_max_idle_per_host(0)
            .timeout(timeout)
            .build()
            .expect("reqwest client build");
        Self {
            client,
            timeout,
            max_buffer_bytes: pc_gateway_types::CONTEXT_CHECK_BODY_LIMIT,
            subscription_responses_sse: false,
            codeassist_chat: false,
            copilot_chat: false,
        }
    }

    pub fn with_buffer_limit(mut self, max_buffer_bytes: usize) -> Self {
        self.max_buffer_bytes = max_buffer_bytes.min(pc_gateway_types::CONTEXT_CHECK_BODY_LIMIT);
        self
    }

    pub fn with_subscription_responses_sse(mut self, enabled: bool) -> Self {
        self.subscription_responses_sse = enabled;
        self
    }

    pub fn with_codeassist_chat(mut self, enabled: bool) -> Self {
        self.codeassist_chat = enabled;
        self
    }

    pub fn with_copilot_chat(mut self, enabled: bool) -> Self {
        self.copilot_chat = enabled;
        self
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new(Duration::from_secs(120))
    }
}

impl Transport for ReqwestTransport {
    async fn send(&self, send: AdmittedSend) -> SendOutcome {
        self.send_observed(send, &mut TransportObservation::default())
            .await
    }

    fn send_observed<'a>(
        &'a self,
        send: AdmittedSend,
        observation: &'a mut TransportObservation,
    ) -> impl Future<Output = SendOutcome> + Send + 'a {
        self.send_admitted(send, observation, ResponseHandling::default())
    }

    fn send_admitted<'a>(
        &'a self,
        send: AdmittedSend,
        observation: &'a mut TransportObservation,
        handling: ResponseHandling,
    ) -> impl Future<Output = SendOutcome> + Send + 'a {
        Box::pin(async move {
            let model = if self.codeassist_chat {
                serde_json::from_slice::<serde_json::Value>(&send.payload)
                    .ok()
                    .and_then(|v| v["model"].as_str().map(String::from))
            } else {
                None
            };
            let mut req = self.client.post(&send.target_url);
            let mut has_content_type = false;
            for (k, v) in &send.headers {
                if k.eq_ignore_ascii_case("content-type") {
                    has_content_type = true;
                }
                req = req.header(k, v);
            }
            if !has_content_type {
                req = req.header("content-type", "application/json");
            }
            let live = send.live;
            let subscription_sse = self.subscription_responses_sse
                && (handling.responses || send.target_url.ends_with("/responses"));
            let body_bytes = send.payload.len() as u64;
            let Ok(req) = req.body(send.payload).build() else {
                return SendOutcome::NotSent(NotSentReason::RejectedLocally);
            };
            let start = Instant::now();
            observation.request_body_bytes = Some(body_bytes);
            let resp = match self.client.execute(req).await {
                Err(e) => {
                    // NotSent 仅限于「可证明发生在传输之前」的失败：
                    // - is_connect()：TCP/TLS 握手未完成，body 必然未发出；
                    // - is_builder()：请求构造阶段，早于一切网络动作。
                    // 其余（is_request/is_timeout/is_body/is_decode）都无法排除
                    // body 已完整送达上游的可能——reqwest 的 is_request() 尤其
                    // 涵盖「对端读完全部 body 后关闭/超时」，按未送达重试会
                    // 重复计费。一律归 Indeterminate，不重试。
                    return if e.is_connect() {
                        SendOutcome::NotSent(NotSentReason::ConnectRefused)
                    } else if e.is_builder() {
                        SendOutcome::NotSent(NotSentReason::RejectedLocally)
                    } else if e.is_timeout() {
                        SendOutcome::Indeterminate(SendIndeterminateReason::TimeoutAwaitingResponse)
                    } else {
                        SendOutcome::Indeterminate(SendIndeterminateReason::LostAfterHandoff)
                    };
                }
                Ok(resp) => resp,
            };
            let status = resp.status().as_u16();
            observation.http_status = Some(status);
            let declared_content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let mut content_type = declared_content_type
                .clone()
                .unwrap_or_else(|| "application/json".into());

            let success = (200..300).contains(&status);
            if subscription_sse && success && declared_content_type.is_none() {
                content_type = "text/event-stream".into();
            }
            let sse = content_type
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"));
            let responses_sse = success && (subscription_sse || (handling.responses && sse));
            // Copilot may omit the stream MIME type. Its Chat adapter already
            // knows the wire format from the request before normalization.
            let copilot_sse = self.copilot_chat
                && send.stream
                && success
                && send.target_url.ends_with("/chat/completions");
            let parse_sse = sse || responses_sse || copilot_sse;
            // A transformed response must never reach the caller via this byte-exact path.
            let live = live.filter(|_| {
                status == 200
                    && sse
                    && !self.codeassist_chat
                    && (!responses_sse || (handling.gateway_managed && send.stream))
            });
            let retention = if !handling.gateway_managed {
                self.max_buffer_bytes
            } else if live.is_some() {
                LIVE_CAPTURE_BYTES
            } else {
                // Full JSON and protocol conversions require the complete response.
                usize::MAX
            };
            let mut events = parse_sse.then(StreamUsage::default);
            let mut body = Vec::with_capacity(16 * 1024);
            let mut first_byte = None;
            let mut stream = resp.bytes_stream();
            let mut overflowed = false;
            let mut received = 0_usize;
            loop {
                match next_chunk(&mut stream).await {
                    None => break,
                    Some(Err(reason)) => {
                        return SendOutcome::IncompleteResponse {
                            reason,
                            status,
                            response_first_byte_ms: first_byte,
                        }
                    }
                    Some(Ok(chunk)) => {
                        if !chunk.is_empty() && first_byte.is_none() {
                            first_byte = Some(start.elapsed().as_millis() as u64);
                            observation.response_first_byte_ms = first_byte;
                        }
                        if !overflowed && chunk.len() > retention.saturating_sub(body.len()) {
                            if live.is_none() {
                                return SendOutcome::IncompleteResponse {
                                    reason: SendIndeterminateReason::BufferLimitExceeded,
                                    status,
                                    response_first_byte_ms: first_byte,
                                };
                            }
                            overflowed = true;
                            body = Vec::new();
                        }
                        if !overflowed {
                            body.extend_from_slice(&chunk);
                        }
                        if let Some(parser) = &mut events {
                            parser.push(&chunk).await;
                            // A client may close immediately after the terminal event, before
                            // the HTTP trailer. Preserve confirmed counters across cancellation.
                            if responses_sse
                                && parser.terminal_seen()
                                && !observation.stream_complete
                            {
                                observation.stream_complete = true;
                                observation.forwarded_usage = parser.reported_usage().cloned();
                            }
                        }
                        if let Some(live) = &live {
                            received = received.saturating_add(chunk.len());
                            if responses_sse
                                && events.as_ref().is_some_and(StreamUsage::terminal_seen)
                            {
                                live.mark_responses_terminal(received);
                            }
                            live.forward(&content_type, chunk).await;
                        }
                    }
                }
            }
            let complete_ms = start.elapsed().as_millis() as u64;
            observation.response_complete_ms = Some(complete_ms);
            let summary = match events {
                Some(parser) => Some(parser.finish().await),
                None => None,
            };
            if responses_sse && summary.as_ref().is_some_and(|s| s.terminal_seen) {
                observation.stream_complete = true;
            }
            if let Some(live) = live {
                if responses_sse && !observation.stream_complete {
                    return SendOutcome::IncompleteResponse {
                        reason: SendIndeterminateReason::LostAfterHandoff,
                        status,
                        response_first_byte_ms: first_byte,
                    };
                }
                observation.stream_complete = true;
                live.complete();
            }
            let stream_usage = summary.and_then(|s| s.usage);
            // Preserve reported counters even when the optional capture copy was discarded,
            // or a terminal event cannot be reconstructed as a complete JSON document.
            if overflowed {
                observation.forwarded_usage = stream_usage;
                return SendOutcome::IncompleteResponse {
                    reason: SendIndeterminateReason::BufferLimitExceeded,
                    status,
                    response_first_byte_ms: first_byte,
                };
            }
            let upstream_body = Bytes::from(body);
            let upstream_type = content_type.clone();
            let mut body = upstream_body.clone();
            if self.copilot_chat
                && send.target_url.ends_with("/chat/completions")
                && (200..300).contains(&status)
            {
                if send.stream {
                    // Copilot's SDK also consumes streamed deltas directly. Completion
                    // metadata defaults apply to JSON responses, not SSE framing.
                    content_type = "text/event-stream".into();
                } else {
                    match pc_gateway_protocol::copilot_chat_response(&body) {
                        Some(normalized) => {
                            body = normalized.into();
                            content_type = "application/json".into();
                        }
                        None => {
                            return SendOutcome::IncompleteResponse {
                                reason: SendIndeterminateReason::LostAfterHandoff,
                                status,
                                response_first_byte_ms: first_byte,
                            }
                        }
                    }
                }
            }
            if self.codeassist_chat && (200..300).contains(&status) {
                match model
                    .as_deref()
                    .and_then(|model| pc_gateway_protocol::codeassist_chat_response(&body, model))
                {
                    Some(normalized) => {
                        body = normalized.into();
                        content_type = "application/json".into();
                    }
                    None => {
                        return SendOutcome::IncompleteResponse {
                            reason: SendIndeterminateReason::LostAfterHandoff,
                            status,
                            response_first_byte_ms: first_byte,
                        }
                    }
                }
            }
            if responses_sse {
                // Normalize the terminal response for capture and buffered clients only.
                // Live Responses clients have already received the original event bytes.
                let terminal = pc_gateway_protocol::buffered_subscription_response(&body);
                match terminal {
                    Some(terminal) => {
                        body = terminal.into();
                        content_type = "application/json".into();
                    }
                    None => {
                        observation.forwarded_usage = stream_usage;
                        return SendOutcome::IncompleteResponse {
                            reason: SendIndeterminateReason::LostAfterHandoff,
                            status,
                            response_first_byte_ms: first_byte,
                        };
                    }
                }
            }
            if !handling.gateway_managed && body.len() > self.max_buffer_bytes {
                return SendOutcome::IncompleteResponse {
                    reason: SendIndeterminateReason::BufferLimitExceeded,
                    status,
                    response_first_byte_ms: first_byte,
                };
            }
            let upstream_payload = if body != upstream_body {
                let Ok(original) = String::from_utf8(upstream_body.to_vec()) else {
                    return SendOutcome::Indeterminate(SendIndeterminateReason::LostAfterHandoff);
                };
                Some(pc_gateway_types::UpstreamResponsePayload {
                    content_type: upstream_type,
                    body: original,
                })
            } else {
                None
            };
            let usage = if parse_sse && !self.codeassist_chat {
                stream_usage
            } else {
                crate::stream_usage::json_usage(&body)
            };
            SendOutcome::Delivered(RawResponse {
                status,
                body,
                upstream_payload,
                content_type,
                response_first_byte_ms: first_byte,
                response_complete_ms: Some(complete_ms),
                usage,
            })
        })
    }

    fn cancel<'a>(&'a self, _send: &'a AdmittedSend) -> impl Future<Output = ()> + Send + 'a {
        // 非流式/全量缓冲调用在响应完整返回后已无进行中的上游工作；
        // 放弃响应体即断开连接（连接池按目标隔离）。
        std::future::ready(())
    }
}

/// 不引入 futures-util 依赖的 next()：用标准库 poll_fn 轮询 Stream。
async fn next_chunk<S>(stream: &mut S) -> Option<Result<Bytes, SendIndeterminateReason>>
where
    S: futures_core::Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    use std::pin::Pin;
    std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx))
        .await
        .map(|r| {
            r.map_err(|error| {
                // Preserve the failure category after headers too, without retaining
                // or exporting reqwest errors (which can contain URLs/credentials).
                if error.is_timeout() {
                    SendIndeterminateReason::TimeoutAwaitingResponse
                } else {
                    SendIndeterminateReason::LostAfterHandoff
                }
            })
        })
}
