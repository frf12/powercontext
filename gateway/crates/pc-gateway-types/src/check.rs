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

//! PR #2264 定义的 `POST /v1/context/check` 真实契约。
//!
//! 关键语义（openapi/powercontext.yaml 原文）：
//! - HTTP success alone is not approval——只有完整覆盖的 allow 才许可对应阶段；
//! - 每个阶段都是对**当下字节**的一次独立隐私扫描；
//! - before_release 不引用 before_send 的结果：两个阶段互不关联，也没有任何凭据需要携带。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MODEL_JSON_PAYLOAD_SCHEMA: &str = "powercontext.model-json-payload.v1";
pub const CONTEXT_CHECK_SCHEMA: &str = "powercontext.context-check.v1";
pub const CONTEXT_CHECK_COMPLETION: &str = "complete";
/// Current Core v1 complete-body parser ceiling, in UTF-8 bytes, in either direction.
/// Input capabilities can lower this; they do not declare an output allowance.
pub const CONTEXT_CHECK_BODY_LIMIT: usize = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckPhase {
    BeforeSend,
    BeforeRelease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckDecision {
    Allow,
    Block,
    Withhold,
}

/// 完整载荷信封：仅内容与协议头（凭据、传输覆盖头被禁止），body 为完整原始 JSON 文本。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelJsonPayload {
    pub schema: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

/// Provider response before conversion to the final client protocol.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamResponsePayload {
    pub content_type: String,
    pub body: String,
}

impl ModelJsonPayload {
    pub fn new(headers: BTreeMap<String, String>, body: String) -> Self {
        Self {
            schema: MODEL_JSON_PAYLOAD_SCHEMA.into(),
            headers,
            body,
        }
    }
}

/// `check_context` 请求：按 phase 二选一（内部标签即 phase 字段）。
/// 两个阶段都不携带任何上下文凭据：每个阶段只提交自己守护的字节。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum ContextCheckRequest {
    BeforeSend {
        scope_id: String,
        target_profile: String,
        payload: ModelJsonPayload,
    },
    BeforeRelease {
        scope_id: String,
        target_profile: String,
        payload: ModelJsonPayload,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upstream_payload: Option<UpstreamResponsePayload>,
        completion: String,
    },
}

/// `check_context` 响应。两阶段共用 allow/block/withhold：
/// before_release 的 allow 即放行决定，block 即拒绝释放。
/// 裁决不携带凭据、有效期或关联窗口：它是关于这批字节的一次性结论。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextCheckResult {
    pub schema: String,
    pub phase: CheckPhase,
    pub decision: CheckDecision,
    /// 无正文原因类别。
    pub reason_codes: Vec<String>,
    pub coverage: ContextCheckCoverage,
    pub policy_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextCheckCoverage {
    pub profile: String,
    pub complete: bool,
}

/// ContextProtectionCapabilities（能力发现；enforcing 是动态降级的依据）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextProtectionCapabilities {
    pub check_versions: Vec<String>,
    pub payload_versions: Vec<String>,
    pub enforcing: bool,
    pub limits: ContextProtectionLimits,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextProtectionLimits {
    pub payload_bytes: u64,
    /// Core 生效的 Atomic Memory 输入上限（估算 token）；Core 没有报告时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atomic_memory_input_tokens: Option<u64>,
    /// 一次批量沉淀最多接受的 Source 数；Core 不提供批量沉淀时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_batch_sources: Option<u64>,
}

impl ContextProtectionCapabilities {
    /// Confirm the v1 contracts and intersect the advertised input capacity with
    /// the current parser ceiling. An absent/invalid advertisement is not usable.
    pub fn input_payload_limit(&self) -> Option<usize> {
        if !self
            .check_versions
            .iter()
            .any(|v| v == CONTEXT_CHECK_SCHEMA)
            || !self
                .payload_versions
                .iter()
                .any(|v| v == MODEL_JSON_PAYLOAD_SCHEMA)
            || self.limits.payload_bytes == 0
        {
            return None;
        }
        Some(
            self.limits
                .payload_bytes
                .min(CONTEXT_CHECK_BODY_LIMIT as u64) as usize,
        )
    }
}
