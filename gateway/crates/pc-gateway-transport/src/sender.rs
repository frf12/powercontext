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

use bytes::Bytes;
use pc_gateway_types::{TransportEvidence, TransportFailure, TransportStage};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Instant;
use tokio::sync::mpsc;

/// 一次发送里最多有这么多块响应正文在等调用方取走；取走之前传输器不再读上游。
const LIVE_CHUNKS: usize = 16;

/// 把响应正文在到达时交给调用方的出口。只有 Core 在 before_send 许可提前交付时，执行器才把它放进
/// [`AdmittedSend`]。传输器只转发原样交付的 200 SSE 响应；其他响应仍然只随 [`SendOutcome`] 整体返回。
#[derive(Debug, Clone)]
pub struct LiveOutput {
    chunks: mpsc::Sender<Bytes>,
    shared: Arc<LiveShared>,
}

/// [`LiveOutput`] 的接收端。所有出口都销毁后，取完剩余的块即结束；[`LiveResponse::complete`] 区分上游正文
/// 完整结束与中途停止。
#[derive(Debug)]
pub struct LiveResponse {
    chunks: mpsc::Receiver<Bytes>,
    shared: Arc<LiveShared>,
}

#[derive(Debug, Default)]
struct LiveShared {
    content_type: OnceLock<String>,
    responses_terminal_offset: OnceLock<usize>,
    complete: AtomicBool,
}

impl LiveOutput {
    pub fn channel() -> (Self, LiveResponse) {
        let (sender, receiver) = mpsc::channel(LIVE_CHUNKS);
        let shared = Arc::new(LiveShared::default());
        (
            Self {
                chunks: sender,
                shared: shared.clone(),
            },
            LiveResponse {
                chunks: receiver,
                shared,
            },
        )
    }

    /// 不占用出口的观察句柄：出口都销毁后仍能回答是否交出过内容。
    pub fn progress(&self) -> LiveProgress {
        LiveProgress(self.shared.clone())
    }

    /// Mark the chunk that completes a Responses terminal event, before enqueuing it.
    pub fn mark_responses_terminal(&self, offset: usize) {
        let _ = self.shared.responses_terminal_offset.set(offset);
    }

    /// 上游正文已经完整读完，交出的块就是全部响应。
    pub fn complete(self) {
        self.shared.complete.store(true, Ordering::Release);
    }

    /// 交出一块响应正文，等到调用方有位置接收。调用方已经不再接收时直接返回，不算传输失败。
    pub async fn forward(&self, content_type: &str, chunk: Bytes) {
        self.shared
            .content_type
            .get_or_init(|| content_type.to_owned());
        let _ = self.chunks.send(chunk).await;
    }
}

/// 一个 [`LiveOutput`] 的交付进度。
#[derive(Debug, Clone)]
pub struct LiveProgress(Arc<LiveShared>);

impl LiveProgress {
    /// 已经有响应正文从出口交给调用方。
    pub fn forwarded(&self) -> bool {
        self.0.content_type.get().is_some()
    }
}

impl LiveResponse {
    pub async fn next(&mut self) -> Option<Bytes> {
        self.chunks.recv().await
    }

    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Bytes>> {
        self.chunks.poll_recv(cx)
    }

    /// Only delivery through this offset counts as reaching the Responses protocol end.
    pub fn responses_terminal_offset(&self) -> Option<usize> {
        self.shared.responses_terminal_offset.get().copied()
    }

    /// 上游响应的 Content-Type；第一块到达之前为 `None`。
    pub fn content_type(&self) -> Option<&str> {
        self.shared.content_type.get().map(String::as_str)
    }

    /// 接收结束后调用：`false` 表示上游正文没有读完，已经取到的块不是完整响应。
    pub fn complete(&self) -> bool {
        self.shared.complete.load(Ordering::Acquire)
    }
}

/// 一次已获准的发送。
#[derive(Debug, Clone)]
pub struct AdmittedSend {
    /// before_send allow 返回的不透明绑定字符串。需要 before_release 时必须原样使用。
    pub binding: String,
    /// 最终获准字节（渲染产物，binding 绑定的就是这些字节）。
    pub payload: Bytes,
    /// 获准目标 URL；不得静默重映射。
    pub target_url: String,
    /// 目标协议要求的头部（凭据由受控配置解析，不经请求字段）。
    pub headers: Vec<(String, String)>,
    /// 上游流式（SSE）接收：逐块读入并计量，strict 语义不变。
    pub stream: bool,
    /// Core 许可提前交付时的响应出口；`None` 时响应只整体返回。
    pub live: Option<LiveOutput>,
}

/// 交给 Core 检查的响应与传输结果。获准实时转发的流可以只提交最终 JSON。
#[derive(Debug)]
pub struct RawResponse {
    pub status: u16,
    pub body: Bytes,
    /// Original bytes for a required check of both the provider and converted payloads.
    pub upstream_payload: Option<pc_gateway_types::UpstreamResponsePayload>,
    /// 当前 body 的 Content-Type。实时转发时，客户端另收原始流的 Content-Type。
    pub content_type: String,
    /// Send handoff to first nonempty HTTP body chunk, including response-header wait. Not model TTFT.
    pub response_first_byte_ms: Option<u64>,
    /// Send handoff to upstream HTTP body completion, in monotonic milliseconds.
    pub response_complete_ms: Option<u64>,
    /// usage 证据（不可用时为 None，标记 unknown，不记零）。
    pub usage: Option<serde_json::Value>,
}

/// 发送结果：确定性状态优先；不确定即不确定。
#[derive(Debug)]
pub enum SendOutcome {
    /// 完整响应已就绪。未获提前交付许可时，须通过最终检查才能释放。
    Delivered(RawResponse),
    /// 确定尚未送达：可在有界次数内由唯一所有者重试。
    NotSent(NotSentReason),
    /// 可能已到达上游：返回不确定，不自动付费重发，不假设退费。
    Indeterminate(SendIndeterminateReason),
    /// Headers/partial body observed, but no complete response. Still never retry.
    IncompleteResponse {
        reason: SendIndeterminateReason,
        status: u16,
        response_first_byte_ms: Option<u64>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum NotSentReason {
    #[error("connection refused before request sent")]
    ConnectRefused,
    #[error("request rejected before body accepted")]
    RejectedLocally,
}

#[derive(Debug, thiserror::Error)]
pub enum SendIndeterminateReason {
    #[error("connection lost after request handed to transport")]
    LostAfterHandoff,
    /// Timeout waiting for response headers or reading the response body.
    #[error("timeout awaiting response")]
    TimeoutAwaitingResponse,
    /// 流式接收超过缓冲上限：请求已送达且部分计费，不重发。
    #[error("streaming buffer limit exceeded")]
    BufferLimitExceeded,
}

/// Per-attempt handling determined by Core capability discovery and the current verdict.
/// Transports without native streaming support keep their existing checked path.
#[derive(Clone, Default)]
pub struct ResponseHandling {
    pub responses: bool,
    pub gateway_managed: bool,
    /// Local isolation for provider continuations. Absent for internal calls and
    /// attempts without delegation. Never sent to the provider.
    pub continuation_scope: Option<String>,
}

/// The WebSocket adapter outlives response headers inside a streaming HTTP body.
/// Preserve the first specific failure before the body wrapper erases its cause.
#[derive(Clone)]
pub struct TransportProgress {
    start: Instant,
    facts: Arc<Mutex<TransportEvidence>>,
}

impl TransportProgress {
    pub(crate) fn new(start: Instant) -> Self {
        Self {
            start,
            facts: Arc::new(Mutex::new(TransportEvidence {
                stage: TransportStage::Upgrade,
                protocol: None,
                failure: None,
                fallback: None,
                upgrade_attempts: 0,
                reused: None,
                incremental: None,
                socket_tag: None,
                write_completed_ms: None,
                first_event_ms: None,
                pings_sent: 0,
                pongs_received: 0,
                close_code: None,
            })),
        }
    }

    fn snapshot(&self) -> TransportEvidence {
        *self.facts.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn update(&self, f: impl FnOnce(&mut TransportEvidence)) {
        f(&mut self.facts.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    pub(crate) fn fail(&self, failure: TransportFailure) {
        self.update(|info| {
            info.failure.get_or_insert(failure);
        });
    }
}

/// Facts from the actual transport, retained even when its future is cancelled.
#[derive(Default)]
pub struct TransportObservation {
    /// Shared only with this attempt's response stream, never with the idle pool.
    pub progress: Option<TransportProgress>,
    /// Marks the part of a model attempt governed by upstream inactivity deadlines.
    pub upstream_wait: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    pub request_body_bytes: Option<u64>,
    pub http_status: Option<u16>,
    pub response_first_byte_ms: Option<u64>,
    pub response_complete_ms: Option<u64>,
    pub anthropic_usage: Option<serde_json::Value>,
    /// Provider-reported counters survive interruptions after the final event or failed capture.
    pub forwarded_usage: Option<serde_json::Value>,
    /// A complete upstream model stream is independent of capture and HTTP trailer handling.
    pub stream_complete: bool,
}

pub(crate) const HEADER_WAIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
pub(crate) const READ_IDLE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Restore the local lifecycle budget on EOF, error or cancellation.
pub(crate) struct UpstreamWait(Option<Arc<dyn Fn(bool) + Send + Sync>>);

impl TransportObservation {
    pub fn transport(&self) -> Option<pc_gateway_types::TransportEvidence> {
        self.progress.as_ref().map(TransportProgress::snapshot)
    }

    pub(crate) fn begin_upstream_wait(&self) -> UpstreamWait {
        if let Some(mark) = &self.upstream_wait {
            mark(true);
        }
        UpstreamWait(self.upstream_wait.clone())
    }
}

impl Drop for UpstreamWait {
    fn drop(&mut self) {
        if let Some(mark) = self.0.take() {
            mark(false);
        }
    }
}

/// 传输器抽象；实现保证只发送 `AdmittedSend`（类型上无法构造未准入的发送）。
pub trait Transport: Send + Sync {
    fn send<'a>(&'a self, send: AdmittedSend) -> impl Future<Output = SendOutcome> + Send + 'a;

    fn send_observed<'a>(
        &'a self,
        send: AdmittedSend,
        _observation: &'a mut TransportObservation,
    ) -> impl Future<Output = SendOutcome> + Send + 'a {
        self.send(send)
    }

    fn send_admitted<'a>(
        &'a self,
        send: AdmittedSend,
        observation: &'a mut TransportObservation,
        _handling: ResponseHandling,
    ) -> impl Future<Output = SendOutcome> + Send + 'a {
        self.send_observed(send, observation)
    }

    /// 尽力取消上游（strict 检查失败/缓冲超限时必需）。
    /// RPITIT 声明以固化 Send 约束（trait 是公开 API）。
    fn cancel<'a>(&'a self, send: &'a AdmittedSend) -> impl Future<Output = ()> + Send + 'a;
}
