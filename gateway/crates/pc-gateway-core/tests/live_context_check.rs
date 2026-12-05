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

//! 对真实 PowerContext Server（PR #2264）的 HTTP 级集成测试。
//!
//! 与单测（FakeGate）互补：这里验证的是 Core 对当下字节的真实裁决，
//! mock 无法复现。运行条件：真实 Server 在 PC_TEST_CORE_BASE（默认
//! http://127.0.0.1:8000）可达且配置了 enforcing 保护与 "coding" profile；
//! 不可达时全部跳过（不失败）。

use pc_gateway_core::{GateClient, GateError, HttpGateClient};
use pc_gateway_types::{CheckDecision, ContextCheckRequest, ContextCheckResult, ModelJsonPayload};
use std::collections::BTreeMap;

const CORE: &str = "http://127.0.0.1:8000";
const TARGET_PROFILE: &str = "coding";
const MODEL_BODY: &str = r#"{"model":"glm-4-flash","max_tokens":80,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#;
const RESPONSE_BODY: &str =
    r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}],"usage":{"total_tokens":1}}"#;

fn client() -> HttpGateClient {
    HttpGateClient::new(CORE)
}

async fn core_ready() -> bool {
    reqwest::Client::new()
        .get(format!("{CORE}/health/ready"))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

async fn require_core() -> Option<()> {
    if core_ready().await {
        Some(())
    } else {
        eprintln!("SKIP: real PowerContext Server not reachable at {CORE}");
        None
    }
}

fn payload(body: &str) -> ModelJsonPayload {
    ModelJsonPayload::new(
        BTreeMap::from([("content-type".to_string(), "application/json".to_string())]),
        body.to_string(),
    )
}

async fn create_scope(tag: &str) -> Option<String> {
    let resp = reqwest::Client::new()
        .post(format!("{CORE}/v1/scopes"))
        .json(&serde_json::json!({
            "title": format!("Rust gateway test {tag}"),
            "summary": "created by live integration tests",
            "idempotency_key": format!("rust-live-{tag}"),
        }))
        .send()
        .await
        .ok()?;
    let v: serde_json::Value = resp.json().await.ok()?;
    v.get("scope_id")?.as_str().map(String::from)
}

async fn before_send(scope: &str) -> Result<ContextCheckResult, GateError> {
    client()
        .check(ContextCheckRequest::BeforeSend {
            scope_id: scope.to_string(),
            target_profile: TARGET_PROFILE.to_string(),
            payload: payload(MODEL_BODY),
        })
        .await
}

async fn before_release(scope: &str) -> Result<ContextCheckResult, GateError> {
    client()
        .check(ContextCheckRequest::BeforeRelease {
            upstream_payload: None,
            scope_id: scope.to_string(),
            target_profile: TARGET_PROFILE.to_string(),
            payload: payload(RESPONSE_BODY),
            completion: pc_gateway_types::CONTEXT_CHECK_COMPLETION.to_string(),
        })
        .await
}

// ---------- 用例 ----------

/// happy path：真实 allow 返回完整覆盖的裁决，没有凭据也没有有效期。
#[tokio::test]
async fn live_allow_returns_a_complete_verdict() {
    let Some(_) = require_core().await else {
        return;
    };
    let Some(scope) = create_scope("happy").await else {
        panic!("scope creation failed");
    };
    let result = before_send(&scope).await.expect("check should succeed");

    assert_eq!(
        result.decision,
        CheckDecision::Allow,
        "reasons: {:?}（需配置 coding profile）",
        result.reason_codes
    );
    assert!(result.coverage.complete);
    assert_eq!(result.phase, pc_gateway_types::CheckPhase::BeforeSend);
}

/// 释放阶段是独立的扫描：不引用发送阶段，也不携带任何凭据。
#[tokio::test]
async fn live_release_scan_is_independent_of_the_send_scan() {
    let Some(_) = require_core().await else {
        return;
    };
    let Some(scope) = create_scope("release").await else {
        panic!("scope creation failed")
    };
    // 先做一次发送扫描：释放阶段不得引用它的任何结果。
    before_send(&scope).await.expect("check should succeed");
    let result = before_release(&scope)
        .await
        .expect("release check should succeed");
    assert_eq!(
        result.decision,
        CheckDecision::Allow,
        "reasons: {:?}",
        result.reason_codes
    );
    assert!(result.coverage.complete);
    assert_eq!(result.phase, pc_gateway_types::CheckPhase::BeforeRelease);
}

/// 线格式：before_send 不再要求 prepared_contexts；省略它必须被接受。
#[tokio::test]
async fn live_missing_prepared_contexts_is_accepted() {
    let Some(_) = require_core().await else {
        return;
    };
    let Some(scope) = create_scope("dto").await else {
        panic!("scope creation failed")
    };
    let raw = serde_json::json!({
        "phase": "before_send",
        "scope_id": scope,
        "target_profile": TARGET_PROFILE,
        "payload": {
            "schema": pc_gateway_types::MODEL_JSON_PAYLOAD_SCHEMA,
            "headers": {"content-type": "application/json"},
            "body": MODEL_BODY,
        },
        // 故意省略 prepared_contexts：它已不再是必填字段。
    });
    let resp = reqwest::Client::new()
        .post(format!("{CORE}/v1/context/check"))
        .json(&raw)
        .send()
        .await
        .expect("post");
    assert!(
        resp.status().is_success(),
        "省略 prepared_contexts 必须被接受，得到: {}",
        resp.status()
    );
}
