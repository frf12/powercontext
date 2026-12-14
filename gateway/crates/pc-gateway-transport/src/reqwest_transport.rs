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
use crate::TransportProgress;
use bytes::Bytes;
use pc_gateway_types::{ModelProtocol, TransportFailure, TransportStage};
use std::future::Future;
use std::time::{Duration, Instant};

/// 基于 reqwest 的传输实现：裸 HTTP 直连上游，不经任何厂商 SDK。
///
/// 结果映射（对齐 RFC 失败语义）：
/// - 连接失败/请求构造失败 → 确定性 NotSent（可重试）；
/// - 发送后连接丢失、超时、解码中断 → Indeterminate（不自动重发）；
/// - 受检查的响应在缓冲和 before_release 后交付，受 `max_buffer_bytes` 上限约束。
/// - 获准提前交付的 200 SSE 通过 [`crate::LiveOutput`] 逐块转发。Core 委托响应处理时，只组装最终回复。
#[derive(Debug, Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
    header_wait: Duration,
    read_idle: Duration,
    /// 未获 Core 委托时的响应缓冲字节上限。
    max_buffer_bytes: usize,
    subscription_responses_sse: bool,
    codex: Option<crate::codex_socket::Codex>,
    codeassist_chat: bool,
    copilot_chat: bool,
}

impl ReqwestTransport {
    /// Use one duration for both the response header wait and each body inactivity interval.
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
        self.client = Self::from_builder(builder, self.header_wait).client;
        // A clone changed to another proxy must never borrow a socket on the old route.
        if let Some(codex) = self.codex.as_mut() {
            codex.reset();
        }
        self
    }

    fn from_builder(builder: reqwest::ClientBuilder, timeout: Duration) -> Self {
        let client = builder
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            // Prevent hyper from replaying a stale pooled connection outside admission.
            .http1_only()
            .pool_max_idle_per_host(0)
            .build()
            .expect("reqwest client build");
        Self {
            client,
            header_wait: timeout,
            read_idle: timeout,
            max_buffer_bytes: pc_gateway_types::CONTEXT_CHECK_BODY_LIMIT,
            subscription_responses_sse: false,
            codex: None,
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

    /// Configure the Codex subscription. HTTP-only operation still preserves
    /// the provider's per-task routing state.
    pub fn with_codex_websocket(mut self, enabled: bool) -> Self {
        self.codex = Some(crate::codex_socket::Codex::new(enabled));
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
        Self {
            read_idle: crate::sender::READ_IDLE,
            ..Self::new(crate::sender::HEADER_WAIT)
        }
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
            let Ok(mut req) = req.body(send.payload).build() else {
                return SendOutcome::NotSent(NotSentReason::RejectedLocally);
            };
            let start = Instant::now();
            let progress = TransportProgress::new(start);
            observation.progress = Some(progress.clone());
            let waiting = observation.begin_upstream_wait();
            let route = self
                .codex
                .as_ref()
                .filter(|_| handling.responses && handling.gateway_managed && send.stream)
                .and_then(|codex| codex.route(&mut req, handling.continuation_scope.as_deref()?));
            let start_request = async {
                if let Some(route) = &route {
                    match route
                        .start(&self.client, &req, observation, &progress)
                        .await
                    {
                        Ok(Some(response)) => return Ok(response),
                        Err(why) => return Err(SendOutcome::Indeterminate(why)),
                        Ok(None) => {}
                    }
                }
                observation.request_body_bytes = Some(body_bytes);
                progress.update(|info| {
                    info.protocol = Some(ModelProtocol::Http);
                    info.stage = TransportStage::AwaitingHeaders;
                });
                let response = self.client.execute(req).await.map_err(|error| {
                    progress.fail(if error.is_connect() {
                        TransportFailure::HttpConnect
                    } else if error.is_timeout() {
                        TransportFailure::HeaderTimeout
                    } else {
                        TransportFailure::HttpRequest
                    });
                    http_error(error)
                })?;
                progress.update(|info| info.stage = TransportStage::Streaming);
                observation.http_status = Some(response.status().as_u16());
                if response.status().is_success() {
                    if let Some(route) = route {
                        route.remember(response.headers().get("x-codex-turn-state"));
                    }
                }
                Ok(response)
            };
            let resp = match tokio::time::timeout(self.header_wait, start_request).await {
                Err(_) => {
                    progress.update(|facts| {
                        facts.failure = Some(match facts.stage {
                            TransportStage::WritingRequest => TransportFailure::WriteTimeout,
                            TransportStage::AwaitingFirstEvent => {
                                TransportFailure::FirstEventTimeout
                            }
                            _ => TransportFailure::HeaderTimeout,
                        });
                    });
                    return SendOutcome::Indeterminate(
                        SendIndeterminateReason::TimeoutAwaitingResponse,
                    );
                }
                Ok(Err(outcome)) => return outcome,
                Ok(Ok(resp)) => resp,
            };
            let status = resp.status().as_u16();
            let declared_content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let mut content_type = declared_content_type
                .clone()
                .unwrap_or_else(|| "application/json".into());

            let success = (200..300).contains(&status);
            // Copilot may omit the stream MIME type. Its Chat adapter already
            // knows the wire format from the request before normalization.
            let copilot_sse = self.copilot_chat
                && send.stream
                && success
                && send.target_url.ends_with("/chat/completions");
            if (subscription_sse || copilot_sse) && success && declared_content_type.is_none() {
                content_type = "text/event-stream".into();
            }
            let sse = content_type
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"));
            let responses_sse = success && (subscription_sse || (handling.responses && sse));
            let parse_sse = sse || responses_sse || copilot_sse;
            // A transformed response must never reach the caller via this byte-exact path.
            let live = live.filter(|_| {
                status == 200
                    && sse
                    && !self.codeassist_chat
                    && (!responses_sse || (handling.gateway_managed && send.stream))
            });
            // Responses clients that require JSON (including subscriptions that always
            // stream upstream) can also consume the terminal response directly. Chat
            // conversion is only appropriate when the caller has the original live SSE.
            let final_only = handling.gateway_managed && (responses_sse || live.is_some());
            let mut events = parse_sse.then(|| {
                if final_only {
                    StreamUsage::assembling(responses_sse)
                } else {
                    StreamUsage::default()
                }
            });
            let mut body = Vec::new();
            let mut first_byte = None;
            let mut stream = resp.bytes_stream();
            let mut overflowed = false;
            let mut received = 0_usize;
            loop {
                match next_chunk(&mut stream, self.read_idle).await {
                    None => break,
                    Some(Err(reason)) => {
                        progress.fail(match reason {
                            SendIndeterminateReason::TimeoutAwaitingResponse => {
                                TransportFailure::IdleTimeout
                            }
                            _ => TransportFailure::HttpBody,
                        });
                        return SendOutcome::IncompleteResponse {
                            reason,
                            status,
                            response_first_byte_ms: first_byte,
                        };
                    }
                    Some(Ok(chunk)) => {
                        if first_byte.is_none() {
                            first_byte = Some(start.elapsed().as_millis() as u64);
                            observation.response_first_byte_ms = first_byte;
                        }
                        if !handling.gateway_managed
                            && !overflowed
                            && chunk.len() > self.max_buffer_bytes.saturating_sub(body.len())
                        {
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
                        if !final_only && !overflowed {
                            body.extend_from_slice(&chunk);
                        }
                        if let Some(parser) = &mut events {
                            parser.push(&chunk).await;
                            // A client may close immediately after the terminal event, before
                            // the HTTP trailer. Preserve confirmed counters across cancellation.
                            let confirmed = if responses_sse {
                                parser.terminal_seen()
                            } else {
                                live.is_some() && parser.done_seen()
                            };
                            if confirmed && !observation.stream_complete {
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
                            // A stalled downstream must not occupy the model permit indefinitely.
                            if tokio::time::timeout(
                                Duration::from_secs(180),
                                live.forward(&content_type, chunk),
                            )
                            .await
                            .is_err()
                            {
                                progress.fail(TransportFailure::ForwardTimeout);
                                return SendOutcome::IncompleteResponse {
                                    reason: SendIndeterminateReason::LostAfterHandoff,
                                    status,
                                    response_first_byte_ms: first_byte,
                                };
                            }
                        }
                    }
                }
            }
            progress.update(|info| info.stage = TransportStage::Complete);
            drop(waiting);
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
            let summary = summary.unwrap_or_default();
            let stream_usage = summary.usage;
            if final_only {
                let Some(body) = summary.final_body else {
                    observation.forwarded_usage = stream_usage;
                    return SendOutcome::IncompleteResponse {
                        reason: SendIndeterminateReason::LostAfterHandoff,
                        status,
                        response_first_byte_ms: first_byte,
                    };
                };
                return SendOutcome::Delivered(RawResponse {
                    status,
                    body: body.into(),
                    content_type: "application/json".into(),
                    upstream_payload: None,
                    response_first_byte_ms: first_byte,
                    response_complete_ms: Some(complete_ms),
                    usage: stream_usage,
                });
            }
            // Older Core versions may allow live Chat but still require a bounded
            // raw copy for checking. Its overflow must not erase reported counters.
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

fn http_error(e: reqwest::Error) -> SendOutcome {
    // Only build/connect failures prove that no model request was submitted.
    // Even is_request() can mean the peer read the full body before disconnecting.
    if e.is_connect() {
        SendOutcome::NotSent(NotSentReason::ConnectRefused)
    } else if e.is_builder() {
        SendOutcome::NotSent(NotSentReason::RejectedLocally)
    } else if e.is_timeout() {
        SendOutcome::Indeterminate(SendIndeterminateReason::TimeoutAwaitingResponse)
    } else {
        SendOutcome::Indeterminate(SendIndeterminateReason::LostAfterHandoff)
    }
}

/// Empty HTTP frames do not constitute upstream progress.
async fn next_chunk<S>(
    stream: &mut S,
    idle: Duration,
) -> Option<Result<Bytes, SendIndeterminateReason>>
where
    S: futures_core::Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    use std::pin::Pin;
    let read = async {
        loop {
            match std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await? {
                Ok(bytes) if bytes.is_empty() => continue,
                Ok(bytes) => return Some(Ok(bytes)),
                Err(error) if error.is_timeout() => {
                    return Some(Err(SendIndeterminateReason::TimeoutAwaitingResponse))
                }
                Err(_) => return Some(Err(SendIndeterminateReason::LostAfterHandoff)),
            }
        }
    };
    tokio::time::timeout(idle, read)
        .await
        .unwrap_or(Some(Err(SendIndeterminateReason::TimeoutAwaitingResponse)))
}
