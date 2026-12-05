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

//! prepare 契约（PR #2264），字段形状对照真实响应校准。
//!
//! 召回结果是会话快照：没有凭据、没有有效期，也不需要回执。检查阶段按当下的字节独立扫描，
//! 不再复核召回块的来源或新鲜度。

use serde::{Deserialize, Serialize};

/// 注入块的标准包裹标记（与 PC 的 `_MARKERS` 对齐）。
/// 这只是渲染约定：标记帮助人和工具识别召回块，检查阶段不再按标记定位或校验区间。
pub const PREPARED_CONTEXT_MARKER_BEGIN: &str = "BEGIN_POWERCONTEXT_PREPARED_CONTEXT_V1";
pub const PREPARED_CONTEXT_MARKER_END: &str = "END_POWERCONTEXT_PREPARED_CONTEXT_V1";

pub const PREPARED_CONTEXT_SCHEMA: &str = "powercontext.prepared-context.v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrepareContextRequest {
    pub scope_id: String,
    pub query: String,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u32,
    /// 同时召回代码证据（Core `include_code`）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_code: bool,
    /// 限定召回家族与条目数。不指定 assembly 时 Core 召回默认家族。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly: Option<ContextAssembly>,
}

/// 召回组合：限定家族和条目数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextAssembly {
    pub sections: Vec<AssemblySection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssemblySection {
    pub family: String,
    pub limit: u32,
}

impl ContextAssembly {
    /// memory-only assembly（只召回 Atomic Memory）。
    /// limit 可通过 PC_GATEWAY_ASSEMBLY_LIMIT 环境变量配置（默认 8，
    /// 不超过 Server 的 context_assembly_max_entries）。
    pub fn memory_only() -> Self {
        let limit = std::env::var("PC_GATEWAY_ASSEMBLY_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0 && *v <= 8)
            .unwrap_or(8);
        Self {
            sections: vec![AssemblySection {
                family: "memory".into(),
                limit,
            }],
        }
    }
}

fn default_max_bytes() -> u32 {
    8192
}

/// prepare 响应：召回的上下文快照。只有状态与内容，没有凭据、有效期或约束。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedContext {
    pub schema: String,
    /// ready 时为内容文本；empty 时为 None。
    pub status: String,
    pub content: Option<String>,
    pub content_bytes: u64,
}

/// 标准注入块：与 PC 的 `_MARKERS`/摘要校验对齐。
/// 这只是渲染约定：包裹后的文本照样被检查阶段整体扫描，不按标记分段复核。
pub fn wrap_prepared_block(content: &str) -> String {
    format!("{PREPARED_CONTEXT_MARKER_BEGIN}\n{content}\n{PREPARED_CONTEXT_MARKER_END}")
}

/// `POST /v1/sources/content/batch`（capture_content_sources）：
/// 一个回合的各段 Source 在一个事务内同步持久入库（Source journal），要么全部入库，要么都不入库；
/// 提取由 PC 后台异步完成。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureContentSourcesRequest {
    pub scope_id: String,
    /// 按 journal 顺序排列的各段。
    pub sources: Vec<CaptureContentSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureContentSource {
    /// 调用方指定的稳定 ID（幂等键）：用回合摘要生成。
    pub source_id: String,
    /// 原始整合内容（≤200000 字符）。仅沉淀过检放行的内容。
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}
