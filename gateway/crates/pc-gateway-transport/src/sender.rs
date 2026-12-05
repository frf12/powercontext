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
use std::future::Future;

/// One model transport attempt owned by Gateway.
#[derive(Debug, Clone)]
pub struct ModelSend {
    /// Final rendered bytes, including any verbatim recalled block.
    pub payload: Bytes,
    /// Configured provider URL; transport must not silently reroute it.
    pub target_url: String,
    /// 目标协议要求的头部（凭据由受控配置解析，不经请求字段）。
    pub headers: Vec<(String, String)>,
    /// 上游流式（SSE）接收：逐块读入并计量，strict 语义不变。
    pub stream: bool,
}

/// Buffered response and transport evidence; enforcing mode scans it before delivery.
#[derive(Debug)]
pub struct RawResponse {
    pub status: u16,
    pub body: Bytes,
    /// Exact provider response retained when transport conversion changes bytes.
    pub upstream_payload: Option<pc_gateway_types::UpstreamResponsePayload>,
    /// 响应的 Content-Type（SSE 为 text/event-stream），释放时原样使用。
    pub content_type: String,
    /// Send handoff to first nonempty HTTP body chunk, including response-header wait. Not model TTFT.
    pub response_first_byte_ms: Option<u64>,
    /// Send handoff to complete buffered response, in monotonic milliseconds.
    pub response_complete_ms: Option<u64>,
    /// usage 证据（不可用时为 None，标记 unknown，不记零）。
    pub usage: Option<serde_json::Value>,
}

/// 发送结果：确定性状态优先；不确定即不确定。
#[derive(Debug)]
pub enum SendOutcome {
    /// Complete buffered response; the executor applies its configured output-check mode.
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

/// 传输器抽象；实现保证只发送 `ModelSend`（类型上无法构造未准入的发送）。
pub trait Transport: Send + Sync {
    fn send<'a>(&'a self, send: ModelSend) -> impl Future<Output = SendOutcome> + Send + 'a;

    /// 尽力取消上游（strict 检查失败/缓冲超限时必需）。
    /// RPITIT 声明以固化 Send 约束（trait 是公开 API）。
    fn cancel<'a>(&'a self, send: &'a ModelSend) -> impl Future<Output = ()> + Send + 'a;
}
