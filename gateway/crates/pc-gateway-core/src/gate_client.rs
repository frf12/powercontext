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

use pc_gateway_types::{
    CaptureContentSourcesRequest, ContextCheckRequest, ContextCheckResult, PrepareContextRequest,
    PrepareContextResult,
};
use std::future::Future;

/// Core content scanning, preparation and capture client.
/// 实现：TCP（独立部署形态）或 UDS（同机组合部署形态）；
/// 嵌入式实现直接进程内调用等价算法。
///
/// Enforcing callers require complete scans. Observation modes never block on
/// scanner failure; disabled mode does not invoke the scanner.
pub trait GateClient: Send + Sync {
    fn check(
        &self,
        request: ContextCheckRequest,
    ) -> impl Future<Output = Result<ContextCheckResult, GateError>> + Send;

    /// GET_CAPABILITIES 能力发现：获知部署模式、扫描合同及输入和沉淀容量。
    fn capabilities(&self) -> impl Future<Output = Result<serde_json::Value, GateError>> + Send;

    /// PREPARE_CONTEXT：检索并装配注入内容（智力全在 Core；网关只放置）。
    fn prepare(
        &self,
        request: PrepareContextRequest,
    ) -> impl Future<Output = Result<PrepareContextResult, GateError>> + Send;

    /// CAPTURE_CONTENT_SOURCES：在一个事务内沉淀一轮可交付对话的全部分段（同步落库；提取在 PC 后台）。
    /// best-effort：失败只记证据，不影响响应交付。
    fn capture(
        &self,
        request: CaptureContentSourcesRequest,
    ) -> impl Future<Output = Result<serde_json::Value, GateError>> + Send;
}

#[derive(Debug, thiserror::Error)]
pub enum GateError {
    #[error("gate unavailable: {0}")]
    GateUnavailable(String),
    #[error("gate rejected: HTTP {0}")]
    GateRejected(u16),
    #[error("gate response malformed: {0}")]
    Malformed(String),
}
