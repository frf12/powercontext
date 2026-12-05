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

//! Execute one model call with optional stateless privacy content scans.
//! Final non-recall input is inspected before preparation. Core checks its
//! rendered recall block; Gateway then injects it verbatim without another scan.
//! Only enforcing mode scans model output. No content-check result is a permit.

use crate::evidence::CallRecorder;
use crate::lifecycle::Execution;
use crate::prefix_store::{PrefixEntry, PrefixOutput, PrefixStore};
use crate::replay_cache::{message_anchor, PreparedBlock, ReplayCache};
use crate::transcript::turn_transcript;
use crate::turn::{TurnCounterSnapshot, TurnCounters};
use crate::turn_message::{is_text_part, last_user_index, text_part};

use crate::{GateClient, GateError};
use crate::{LifecycleStopReason, ModelSendState, RequestControl};
use pc_gateway_evidence::EvidenceSink;
use pc_gateway_evidence::UsageMapping;
use pc_gateway_protocol::{turn_kind, CanonicalRequest, RenderedPayload, Role, WireRenderer};
use pc_gateway_transport::{
    ModelSend, RawResponse, SendIndeterminateReason, SendOutcome, Transport,
};
use pc_gateway_types::{
    CaptureContentSource, CaptureContentSourcesRequest, CheckDecision, CheckPhase,
    ContextCheckRequest, ContextCheckResult, ModelJsonPayload, PrepareContextRequest,
    ProtectionMode, TurnKind,
};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{SystemTime, UNIX_EPOCH};

/// 宿主交给执行器的完整输入。
pub struct ManagedCall {
    pub scope_id: String,
    pub target_profile: String,
    pub request: CanonicalRequest,
    pub target_url: String,
    pub headers: Vec<(String, String)>,
    pub inject_context: bool,
    /// 注入时同时请求代码证据（默认关）。
    pub include_code: bool,
    /// 宿主提供的可信会话 ID，用于准备结果重放和沉淀。
    pub conversation_id: Option<String>,
    /// 沉淀时保留本回合的上游请求与响应输出，供 Core 复用前缀缓存抽取记忆（#2413，默认关）。
    pub capture_prefix: bool,
    pub sediment: bool,
    /// The host marked this request as a non-turn (`X-PowerContext-Turn: internal`).
    pub internal: bool,
}

/// 执行结果。
#[derive(Debug)]
pub enum ManagedOutcome {
    Released {
        status: u16,
        content_type: String,
        body: bytes::Bytes,
    },
    Blocked {
        reason_codes: Vec<String>,
    },
    Withheld {
        reason_codes: Vec<String>,
    },
    SendIndeterminate,
    NotSent {
        attempts: u32,
    },
    GatePaused(String),
    /// Local work stopped; sending facts do not imply remote rollback or permission to retry.
    Stopped {
        reason: LifecycleStopReason,
        model_send: ModelSendState,
    },
}

impl ManagedOutcome {
    fn withheld(reason_codes: Vec<String>) -> Self {
        Self::Withheld { reason_codes }
    }

    /// One terminal interpretation shared by lifecycle snapshots and evidence.
    pub(crate) fn terminal(&self) -> crate::ExecutionTerminal {
        use crate::ExecutionTerminal;
        match self {
            Self::Released { .. } => ExecutionTerminal::Released,
            Self::Blocked { .. } => ExecutionTerminal::Blocked,
            Self::Withheld { .. } => ExecutionTerminal::Withheld,
            Self::SendIndeterminate => ExecutionTerminal::SendIndeterminate,
            Self::NotSent { .. } => ExecutionTerminal::NotSent,
            Self::GatePaused(_) => ExecutionTerminal::GatePaused,
            Self::Stopped { reason, .. } => ExecutionTerminal::Stopped(*reason),
        }
    }
}

pub struct Executor<G, T> {
    gate: G,
    transport: T,
    max_attempts: NonZeroU32,
    model_admission: ModelAdmission,
    handoff: Mutex<()>,
    /// 会话内按消息锚点重放的准备结果（RFC 2199）。
    replays: ReplayCache,
    max_input_bytes: usize,
    source_tokens: usize,
    capture_batch: Option<usize>,
    protection_mode: ProtectionMode,
    prefixes: PrefixStore,
    turn_counters: TurnCounters,
}

/// One-way admission closure, also usable by a process signal handler. Closing
/// only stores an atomic flag; it does not cancel already committed attempts.
#[derive(Clone)]
pub struct ModelAdmission(Arc<AtomicBool>);

impl Default for ModelAdmission {
    fn default() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }
}

impl ModelAdmission {
    pub fn close(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    fn is_open(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl<G, T> Executor<G, T>
where
    G: GateClient,
    T: Transport,
{
    pub fn new(gate: G, transport: T, max_attempts: NonZeroU32) -> Self {
        Self {
            gate,
            transport,
            max_attempts,
            model_admission: ModelAdmission::default(),
            handoff: Mutex::new(()),
            replays: ReplayCache::default(),
            max_input_bytes: pc_gateway_types::CONTEXT_CHECK_BODY_LIMIT,
            source_tokens: crate::transcript::MAX_SOURCE_TOKENS,
            capture_batch: Some(128),
            protection_mode: ProtectionMode::Enforcing,
            prefixes: PrefixStore::default(),
            turn_counters: TurnCounters::default(),
        }
    }

    /// Permanently prevent new model attempts, including retries.
    /// Already handed-off work may finish under its original lifecycle. Service draining
    /// can close this boundary without introducing another retry algorithm.
    pub fn close_model_admission(&self) {
        self.model_admission.close();
        // Synchronize with any attempt already committing its handoff, before
        // the service inspects sending facts to stop unsent calls.
        drop(
            self.handoff
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
    }

    pub fn model_admission(&self) -> ModelAdmission {
        self.model_admission.clone()
    }

    fn attempt_checkpoint(&self, execution: &Execution) -> Result<(), ManagedOutcome> {
        execution.checkpoint()?;
        if !self.model_admission.is_open() {
            execution
                .lifecycle()
                .cancellation()
                .cancel_with(LifecycleStopReason::GatewayShutdown);
            execution.checkpoint()?;
        }
        Ok(())
    }

    /// Commit handoff under the same lock used to close admission. Constructing the
    /// transport future is the public transport boundary; no async wait holds the lock.
    async fn send_attempt(
        &self,
        send: ModelSend,
        execution: &mut Execution,
        recording: &mut CallRecorder<'_>,
    ) -> Result<SendOutcome, ManagedOutcome> {
        let work = {
            let _handoff = self
                .handoff
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            execution.checkpoint()?;
            // This atomic read commits an attempt relative to signal closure.
            if !self.model_admission.is_open() {
                execution
                    .lifecycle()
                    .cancellation()
                    .cancel_with(LifecycleStopReason::GatewayShutdown);
                execution.checkpoint()?;
            }
            recording.begin_attempt();
            execution.model_send(ModelSendState::PossiblySent);
            self.transport.send(send)
        };
        Ok(work.await)
    }

    /// Apply the deployment/Core input intersection. Increasing configuration
    /// cannot bypass the currently supported complete-body parser ceiling.
    pub fn with_input_limit(mut self, limit: usize) -> Self {
        self.max_input_bytes = limit.min(pc_gateway_types::CONTEXT_CHECK_BODY_LIMIT);
        self
    }

    /// 一段沉淀 Source 的估算 token 上限，取自 Core 生效的 Atomic Memory 输入上限（见
    /// [`crate::source_token_limit`]）。
    pub fn with_source_token_limit(mut self, limit: usize) -> Self {
        self.source_tokens = limit;
        self
    }

    /// 一次批量沉淀最多接受的 Source 数，取自 Core 的能力报告。`None` 表示 Core 不提供批量沉淀：回合不沉淀，
    /// 因为逐段写入可能只存下一个回合的一部分。
    pub fn with_capture_batch_limit(mut self, limit: Option<usize>) -> Self {
        self.capture_batch = limit;
        self
    }

    /// Apply the trusted deployment mode discovered at startup. The default is enforcing.
    pub fn with_protection_mode(mut self, mode: ProtectionMode) -> Self {
        self.protection_mode = mode;
        self
    }

    /// Embedding convenience for deployments using only disabled/enforcing.
    pub fn with_core_enforcement(self, enforcing: bool) -> Self {
        self.with_protection_mode(if enforcing {
            ProtectionMode::Enforcing
        } else {
            ProtectionMode::Disabled
        })
    }

    /// 进程内累计的回合类型判定与跳过准备次数。
    pub fn turn_counters(&self) -> TurnCounterSnapshot {
        self.turn_counters.snapshot()
    }

    pub async fn run<R: WireRenderer>(
        &self,
        control: RequestControl,
        call: ManagedCall,
        renderer: &R,
        evidence: &dyn EvidenceSink,
    ) -> ManagedOutcome {
        self.run_with_replay_identity(control, call, renderer, evidence, None)
            .await
    }

    /// Use a fallback identity for preparation replay when the host supplies no conversation ID.
    /// Capture and prefix extraction use the host identity in `call`.
    pub async fn run_with_replay_identity<R: WireRenderer>(
        &self,
        control: RequestControl,
        call: ManagedCall,
        renderer: &R,
        evidence: &dyn EvidenceSink,
        replay_identity: Option<&str>,
    ) -> ManagedOutcome {
        let mut recording = CallRecorder::new(
            evidence,
            control.observation(),
            control.cancellation(),
            &call.target_url,
            match renderer.message_list_key() {
                "input" => Some(UsageMapping::OpenAiResponses),
                "messages" => Some(UsageMapping::OpenAiChat),
                _ => None,
            },
            call.internal,
        );
        let mut execution = control.start();
        let lifecycle = execution.lifecycle();
        let outcome = match lifecycle
            .run(self.execute(
                call,
                renderer,
                evidence,
                &mut execution,
                &mut recording,
                replay_identity,
            ))
            .await
        {
            Ok(outcome) => outcome,
            Err(reason) => ManagedOutcome::Stopped {
                reason,
                model_send: lifecycle.observation().snapshot().model_send,
            },
        };
        recording.finish(&outcome);
        execution.finish(&outcome);
        outcome
    }

    async fn execute<R: WireRenderer>(
        &self,
        call: ManagedCall,
        renderer: &R,
        evidence: &dyn EvidenceSink,
        execution: &mut Execution,
        recording: &mut CallRecorder<'_>,
        replay_identity: Option<&str>,
    ) -> ManagedOutcome {
        if let Err(stop) = self.attempt_checkpoint(execution) {
            return stop;
        }
        let pristine_request = call.request.clone();
        let kind = turn_kind(&pristine_request, renderer.message_list_key());
        recording.turn_kind(kind);
        self.turn_counters.record(kind);
        tracing::debug!(turn_kind = kind.as_str(), "gateway request turn classified");

        // All guidance and provider transformations are rendered before any recall or
        // its external model work. After checking, only fixed recall insertion occurs.
        let mut payload = match renderer.render(&call.request, None) {
            Ok(payload) => payload,
            Err(error) => {
                return ManagedOutcome::Blocked {
                    reason_codes: vec![format!("render_failed:{error}")],
                }
            }
        };
        if let Err(stop) = execution.checkpoint() {
            return stop;
        }
        if payload.bytes.len() > self.max_input_bytes {
            return ManagedOutcome::Blocked {
                reason_codes: vec!["request_payload_too_large".into()],
            };
        }
        if self.protection_mode != ProtectionMode::Disabled {
            let body = match String::from_utf8(payload.bytes.to_vec()) {
                Ok(body) => body,
                Err(_) => {
                    return ManagedOutcome::Blocked {
                        reason_codes: vec!["invalid_payload_encoding".into()],
                    }
                }
            };
            let checked = self
                .gate
                .check(ContextCheckRequest::BeforeSend {
                    scope_id: call.scope_id.clone(),
                    protocol: renderer.check_protocol().into(),
                    payload: ModelJsonPayload::new(
                        content_headers(&call.headers, payload.content_type),
                        body,
                    ),
                })
                .await;
            if let Err(stop) = execution.checkpoint() {
                return stop;
            }
            if self.protection_mode == ProtectionMode::Enforcing {
                match checked {
                    Err(error) => return ManagedOutcome::GatePaused(classify_gate_error(error)),
                    Ok(result) => match result.decision {
                        CheckDecision::Allow => {
                            if let Err(outcome) = validate_allow(&result, CheckPhase::BeforeSend) {
                                return outcome;
                            }
                        }
                        CheckDecision::Block => {
                            return ManagedOutcome::Blocked {
                                reason_codes: result.reason_codes,
                            }
                        }
                        CheckDecision::Withhold => {
                            return ManagedOutcome::withheld(result.reason_codes)
                        }
                    },
                }
            } else if checked.is_err() {
                tracing::warn!("input privacy observation failed; continuing in observation mode");
            }
        }

        let conversation = call.conversation_id.as_deref().or(replay_identity);
        let replay = conversation
            .filter(|_| call.inject_context)
            .and_then(|id| Some((id, message_anchor(&pristine_request)?)));
        if call.inject_context {
            if let Some(PreparedBlock { block }) = self
                .prepare_context(&call, kind, replay, recording, execution)
                .await
            {
                if let Err(outcome) = inject_payload(
                    &mut payload,
                    &pristine_request,
                    renderer.message_list_key(),
                    &block,
                ) {
                    return outcome;
                }
            }
        }
        if let Err(stop) = execution.checkpoint() {
            return stop;
        }
        if payload.bytes.len() > self.max_input_bytes {
            return ManagedOutcome::Blocked {
                reason_codes: vec!["request_payload_too_large".into()],
            };
        }

        let raw = {
            let mut attempt = 0;
            loop {
                if let Err(stop) = self.attempt_checkpoint(execution) {
                    return stop;
                }
                attempt += 1;
                evidence.record_attempt(attempt);
                let send = ModelSend {
                    payload: payload.bytes.clone(),
                    target_url: call.target_url.clone(),
                    headers: call.headers.clone(),
                    stream: call.request.stream,
                };
                let outcome = match self.send_attempt(send, execution, recording).await {
                    Ok(outcome) => outcome,
                    Err(stop) => return stop,
                };
                match outcome {
                    SendOutcome::Delivered(raw) => {
                        recording.received(&raw);
                        execution.model_send(ModelSendState::ResponseReceived);
                        break raw;
                    }
                    SendOutcome::IncompleteResponse {
                        reason,
                        status,
                        response_first_byte_ms,
                    } => {
                        recording.incomplete_response(&reason, status, response_first_byte_ms);
                        return indeterminate_outcome(reason);
                    }
                    SendOutcome::Indeterminate(reason) => {
                        recording.indeterminate(&reason);
                        return indeterminate_outcome(reason);
                    }
                    SendOutcome::NotSent(reason) => {
                        recording.not_sent(&reason);
                        execution.model_send(ModelSendState::DefinitelyNotSent);
                        evidence.record_not_sent(attempt, &reason.to_string());
                        if attempt >= self.max_attempts.get() {
                            return ManagedOutcome::NotSent { attempts: attempt };
                        }
                    }
                }
            }
        };
        if let Err(stop) = execution.checkpoint() {
            return stop;
        }
        let original_body = raw.body.clone();
        let raw = match restore_protocol_response(&call.request, renderer, raw) {
            Ok(raw) => raw,
            Err(outcome) => return outcome,
        };
        let release_body = match std::str::from_utf8(&raw.body) {
            Ok(text) => text.to_owned(),
            Err(_) if self.protection_mode != ProtectionMode::Enforcing => {
                // Unparseable provider errors retain their original bytes and status;
                // they cannot supply a conversation transcript or extraction prefix.
                if let Err(stop) = execution.checkpoint() {
                    return stop;
                }
                recording.response_ready();
                return ManagedOutcome::Released {
                    status: raw.status,
                    content_type: raw.content_type,
                    body: raw.body,
                };
            }
            Err(_) => return ManagedOutcome::withheld(vec!["invalid_response_encoding".into()]),
        };
        if self.protection_mode == ProtectionMode::Enforcing {
            // Preserve original provider evidence when restoring client identities.
            let mut bodies = Vec::new();
            if original_body != raw.body {
                match std::str::from_utf8(&original_body) {
                    Ok(text) => bodies.push(text.to_owned()),
                    Err(_) => {
                        return ManagedOutcome::withheld(vec!["invalid_response_encoding".into()])
                    }
                }
            }
            bodies.push(release_body.clone());
            for body in bodies {
                let checked = self
                    .gate
                    .check(ContextCheckRequest::BeforeRelease {
                        scope_id: call.scope_id.clone(),
                        protocol: renderer.check_protocol().into(),
                        payload: ModelJsonPayload::new(
                            BTreeMap::from([("content-type".into(), raw.content_type.clone())]),
                            body,
                        ),
                        upstream_payload: raw.upstream_payload.clone(),
                        completion: pc_gateway_types::CONTEXT_CHECK_COMPLETION.into(),
                    })
                    .await;
                recording.release_decision();
                if let Err(stop) = execution.checkpoint() {
                    return stop;
                }
                match checked {
                    Err(_) => return ManagedOutcome::withheld(vec!["output_check_failed".into()]),
                    Ok(result) => match result.decision {
                        CheckDecision::Allow => {
                            if validate_allow(&result, CheckPhase::BeforeRelease).is_err() {
                                return ManagedOutcome::withheld(vec![
                                    "output_check_incomplete".into()
                                ]);
                            }
                        }
                        CheckDecision::Block => {
                            self.transport
                                .cancel(&ModelSend {
                                    payload: bytes::Bytes::new(),
                                    target_url: call.target_url.clone(),
                                    headers: call.headers.clone(),
                                    stream: call.request.stream,
                                })
                                .await;
                            return ManagedOutcome::Blocked {
                                reason_codes: result.reason_codes,
                            };
                        }
                        CheckDecision::Withhold => {
                            return ManagedOutcome::withheld(result.reason_codes)
                        }
                    },
                }
            }
        }
        // 同一回合的不同终止记录各自沉淀；工具循环的中间响应不沉淀。
        // 记录取自注入前的请求，不含准备结果（防止旧记忆被当成新用户证据）。
        let transcript = (call.sediment && (200..300).contains(&raw.status))
            .then(|| {
                turn_transcript(
                    &pristine_request,
                    &release_body,
                    &raw.content_type,
                    renderer.message_list_key(),
                    self.source_tokens,
                )
            })
            .flatten();
        // 一个回合的各段在一次批量请求里沉淀，Core 在一个事务内全部入库或都不入库。
        let batch = match (transcript, self.capture_batch) {
            (None, _) => None,
            (Some(_), None) => {
                evidence.record_not_sent(0, "sediment_failed:batch_unsupported");
                None
            }
            (Some(transcript), Some(limit)) if transcript.parts.len() > limit => {
                evidence.record_not_sent(0, "sediment_failed:too_many_parts");
                None
            }
            (Some(transcript), Some(_)) => Some(transcript),
        };
        if let Some(transcript) = batch {
            let digest = turn_digest(&call, &pristine_request)
                .unwrap_or_else(|| simple_digest(execution.lifecycle().observation().call_id()));
            // Use the entire ordered normalized batch, not only its first part, to
            // distinguish terminal captures without depending on provider metadata.
            let record_digest = simple_digest(
                &serde_json::to_string(&transcript.parts)
                    .expect("serializing normalized string parts cannot fail"),
            );
            let source_id = format!("gw-turn-{digest}-{record_digest}");
            // 保留前缀供 Core 复用缓存抽取：句柄写在这一回合最后一段 Source 的元数据里。注入的准备块在
            // 前缀里、不在 Source 里，Core 的抽取指令说明标记内的内容不是证据。
            let prefix = self.keep_prefix(
                &call,
                &pristine_request,
                &payload.bytes,
                &release_body,
                renderer.message_list_key(),
            );
            let count = transcript.parts.len();
            let coverage = transcript.coverage;
            let sources = transcript
                .parts
                .into_iter()
                .enumerate()
                .map(|(index, content)| {
                    let mut metadata = serde_json::json!({
                        "kind": "gateway_turn",
                        "turn_digest": digest,
                        "target_profile": call.target_profile,
                        "powercontext_capture_coverage": coverage,
                    });
                    if count > 1 {
                        metadata["turn"] = serde_json::json!({
                            "source_id": source_id,
                            "part": index + 1,
                            "parts": count,
                        });
                    }
                    // 第一段使用完整记录标识；相同内容重复写入保持幂等，
                    // 不同终止记录具有不同的批次 Source ID。
                    let part_id = if index == 0 {
                        source_id.clone()
                    } else {
                        format!("{source_id}-{}of{count}", index + 1)
                    };
                    if index + 1 == count {
                        for (key, value) in prefix.iter().flatten() {
                            metadata[*key] = value.clone();
                        }
                    }
                    CaptureContentSource {
                        source_id: part_id,
                        content,
                        metadata: Some(metadata),
                    }
                })
                .collect();
            let capture = CaptureContentSourcesRequest {
                scope_id: call.scope_id.clone(),
                sources,
            };
            if let Err(stop) = execution.checkpoint() {
                return stop;
            }
            let captured = self.gate.capture(capture).await;
            if let Err(stop) = execution.checkpoint() {
                return stop;
            }
            match captured {
                Ok(_) => {}
                // Core 拒绝不可变 Source 的真实冲突，并保持整批原子性。
                Err(GateError::GateRejected(409)) => {
                    evidence.record_not_sent(0, "sediment_duplicate")
                }
                Err(_) => evidence.record_not_sent(0, "sediment_failed:gate_error"),
            }
        }
        if let Err(stop) = execution.checkpoint() {
            return stop;
        }
        recording.response_ready();
        ManagedOutcome::Released {
            status: raw.status,
            content_type: raw.content_type,
            body: raw.body,
        }
    }

    /// Core 凭句柄取回的前缀（同一 Scope、未过期）。
    pub fn prefix(&self, handle: &str, scope_id: &str) -> Option<std::sync::Arc<PrefixEntry>> {
        self.prefixes.get(handle, scope_id, now_ms())
    }

    /// 保留一个回合的终止请求与响应输出，返回要写入 Source 元数据的句柄和前缀规模。只用于可信会话。
    /// 规模取自终止响应的用量：输入部分在抽取时命中缓存，输出部分作为新输入计费，Core 据此判断复用前缀是否比
    /// 普通抽取便宜。
    fn keep_prefix(
        &self,
        call: &ManagedCall,
        pristine: &CanonicalRequest,
        sent: &bytes::Bytes,
        release_body: &str,
        list_key: &str,
    ) -> Option<Vec<(&'static str, serde_json::Value)>> {
        if !call.capture_prefix {
            return None;
        }
        // Core's prefix extractors start at the last wire user message. If
        // that message is a reminder, use ordinary extraction from the
        // captured Source, whose boundary is the actual prompt.
        let prompt = last_user_index(pristine)?;
        let last_user = pristine
            .messages
            .iter()
            .rposition(|message| message.role == Role::User)?;
        if prompt != last_user {
            return None;
        }
        let conversation_id = call.conversation_id.clone()?;
        let response: serde_json::Value = serde_json::from_str(release_body).ok()?;
        let (response_output, input_field, output_field) = match list_key {
            "input" => (
                PrefixOutput::Responses(response.get("output")?.as_array()?.clone()),
                "input_tokens",
                "output_tokens",
            ),
            "messages" => {
                // Replay only a single completed text choice as a Chat assistant message.
                let [choice] = response.get("choices")?.as_array()?.as_slice() else {
                    return None;
                };
                let message = choice.get("message")?;
                let text = message.get("content")?.as_str()?;
                if choice.get("finish_reason")?.as_str()? != "stop"
                    || message.get("role")?.as_str()? != "assistant"
                    || text.trim().is_empty()
                {
                    return None;
                }
                (
                    PrefixOutput::Chat(text.to_owned()),
                    "prompt_tokens",
                    "completion_tokens",
                )
            }
            _ => return None,
        };
        let usage = response.get("usage");
        let tokens = |field: &str| usage.and_then(|u| u.get(field)).and_then(|v| v.as_u64());
        let handle = self.prefixes.add(
            PrefixEntry {
                scope_id: call.scope_id.clone(),
                target_profile: call.target_profile.clone(),
                conversation_id,
                request_body: sent.clone(),
                response_output,
                session_id: call
                    .headers
                    .iter()
                    .find(|(name, _)| {
                        name.eq_ignore_ascii_case(crate::prefix_store::UPSTREAM_SESSION_HEADER)
                    })
                    .map(|(_, value)| value.clone()),
            },
            now_ms(),
        )?;
        let mut fields = vec![("prefix_handle", handle.into())];
        if let (Some(input), Some(output)) = (tokens(input_field), tokens(output_field)) {
            fields.push(("prefix_input_tokens", input.into()));
            fields.push(("prefix_output_tokens", output.into()));
        }
        Some(fields)
    }

    /// Preserve the first plain preparation per user-turn anchor. Failed preparation
    /// is not cached; successful empty results are cached like nonempty blocks.
    async fn prepare_context(
        &self,
        call: &ManagedCall,
        kind: TurnKind,
        replay: Option<(&str, u64)>,
        recording: &mut CallRecorder<'_>,
        execution: &Execution,
    ) -> Option<PreparedBlock> {
        let cached = replay.and_then(|(conversation, anchor)| {
            self.replays.get(&call.scope_id, conversation, anchor)
        });
        if let Some(prepared) = cached {
            return prepared;
        }
        if kind != TurnKind::UserTurn {
            self.turn_counters.record_skipped_prepare();
            recording.prepare_skipped();
            tracing::debug!(
                turn_kind = kind.as_str(),
                "skipping prepare for a non-user turn without a replay entry"
            );
            return None;
        }
        let prepared = self.prepare_turn(call, recording, execution).await?;
        match replay {
            Some((conversation, anchor)) => {
                self.replays
                    .put_if_absent(&call.scope_id, conversation, anchor, prepared)
            }
            None => prepared,
        }
    }

    async fn prepare_turn(
        &self,
        call: &ManagedCall,
        recording: &mut CallRecorder<'_>,
        execution: &Execution,
    ) -> Option<Option<PreparedBlock>> {
        let query = last_user_text(&call.request)?;
        if execution.checkpoint().is_err() {
            return None;
        }
        let prepared = self
            .gate
            .prepare(PrepareContextRequest {
                scope_id: call.scope_id.clone(),
                query,
                max_bytes: 8192,
                include_code: call.include_code,
                assembly: Some(pc_gateway_types::ContextAssembly::memory_only()),
            })
            .await;
        if execution.checkpoint().is_err() {
            return None;
        }
        let prepared = match prepared {
            Ok(prepared)
                if prepared.schema == pc_gateway_types::PREPARED_CONTEXT_SCHEMA
                    && match prepared.status.as_str() {
                        "ready" => prepared.content.as_deref().is_some_and(|content| {
                            !content.trim().is_empty()
                                && content.len() as u64 == prepared.content_bytes
                        }),
                        "empty" => prepared.content.is_none() && prepared.content_bytes == 0,
                        _ => false,
                    } =>
            {
                prepared
            }
            _ => {
                recording.prepare_failed();
                tracing::warn!("prepare failed; injecting nothing");
                return None;
            }
        };
        Some(
            prepared
                .content()
                .filter(|content| !content.is_empty())
                .map(|content| PreparedBlock {
                    block: content.to_owned(),
                }),
        )
    }
}

fn restore_protocol_response<R: WireRenderer>(
    request: &CanonicalRequest,
    renderer: &R,
    mut raw: RawResponse,
) -> Result<RawResponse, ManagedOutcome> {
    if (200..300).contains(&raw.status) {
        raw.body = renderer
            .restore_response(request, raw.body)
            .ok_or_else(|| ManagedOutcome::Withheld {
                reason_codes: vec!["response_identity_unavailable".into()],
            })?;
    }
    if raw.body.len() > pc_gateway_types::CONTEXT_CHECK_BODY_LIMIT {
        return Err(indeterminate_outcome(
            SendIndeterminateReason::BufferLimitExceeded,
        ));
    }
    Ok(raw)
}

// Capacity failure withholds the incomplete body without clearing possible billing.
// Other uncertain sends keep their existing indeterminate terminal; none is retried.
fn indeterminate_outcome(reason: SendIndeterminateReason) -> ManagedOutcome {
    match reason {
        SendIndeterminateReason::BufferLimitExceeded => ManagedOutcome::Withheld {
            reason_codes: vec!["response_buffer_limit_exceeded".into()],
        },
        _ => ManagedOutcome::SendIndeterminate,
    }
}

fn content_headers(headers: &[(String, String)], content_type: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    out.insert("content-type".to_string(), content_type.to_string());
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        // Core receives only headers that describe the model carrier. New
        // subscription authentication metadata stays on the upstream request.
        if matches!(
            lower.as_str(),
            "content-type" | "anthropic-version" | "anthropic-beta"
        ) {
            out.insert(lower, v.clone());
        }
    }
    out
}

/// Complete enforcing coverage belongs only to this content scan.
fn validate_allow(
    result: &ContextCheckResult,
    expected_phase: CheckPhase,
) -> Result<(), ManagedOutcome> {
    if result.schema != pc_gateway_types::CONTEXT_CHECK_SCHEMA {
        return Err(ManagedOutcome::GatePaused(
            "malformed_verdict: schema mismatch".into(),
        ));
    }
    if result.phase != expected_phase {
        return Err(ManagedOutcome::GatePaused(
            "malformed_verdict: phase mismatch".into(),
        ));
    }
    if result.mode != ProtectionMode::Enforcing || !result.coverage.complete {
        return Err(ManagedOutcome::GatePaused(
            "malformed_verdict: incomplete coverage on enforcing scan".into(),
        ));
    }
    Ok(())
}

/// Fixed logical text insertion into the provider carrier already scanned above.
/// No provider rendering or dynamic guidance is performed after this operation.
fn inject_payload(
    payload: &mut RenderedPayload,
    pristine: &CanonicalRequest,
    list_key: &str,
    block: &str,
) -> Result<(), ManagedOutcome> {
    let invalid = || ManagedOutcome::Blocked {
        reason_codes: vec!["invalid_injection_carrier".into()],
    };
    let Some(index) = last_user_index(pristine) else {
        return Ok(());
    };
    let mut body: serde_json::Value =
        serde_json::from_slice(&payload.bytes).map_err(|_| invalid())?;
    let message = body
        .get_mut(list_key)
        .and_then(serde_json::Value::as_array_mut)
        .and_then(|messages| messages.get_mut(index))
        .ok_or_else(invalid)?;
    if message.get("role").and_then(serde_json::Value::as_str) != Some("user") {
        return Err(invalid());
    }
    let content = message.get_mut("content").ok_or_else(invalid)?;
    if let Some(text) = content.as_str() {
        *content = serde_json::json!(format!("{block}\n\n{text}"));
    } else if let Some(parts) = content.as_array_mut() {
        let Some(part) = parts.iter_mut().find(|part| is_text_part(part)) else {
            return Ok(());
        };
        let text = part
            .get("text")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(invalid)?;
        part["text"] = serde_json::json!(format!("{block}\n\n{text}"));
    } else {
        return Ok(());
    }
    payload.bytes = serde_json::to_vec(&body).map_err(|_| invalid())?.into();
    Ok(())
}

fn classify_gate_error(e: GateError) -> String {
    match e {
        GateError::GateUnavailable(_) => "gate_unavailable".into(),
        GateError::Malformed(_) => "malformed_gate_response".into(),
        GateError::GateRejected(status) => format!("gate rejected: HTTP {status}"),
    }
}

fn last_user_text(request: &CanonicalRequest) -> Option<String> {
    let i = last_user_index(request)?;
    match request.messages[i].content.as_slice() {
        [serde_json::Value::String(s)] => Some(s.clone()),
        // typed content parts：[{"type":"text"或"input_text","text":"..."},...] → 拼接 text 字段。
        // 这是 Chat 与 Responses 的合法形态；不处理会导致沉淀 user 为空 + 注入被跳过。
        parts if !parts.is_empty() => {
            let texts: Vec<_> = parts.iter().filter_map(text_part).collect();
            if texts.is_empty() {
                None
            } else {
                Some(texts.join("\n"))
            }
        }
        _ => None,
    }
}

/// 一个用户回合的稳定标识：Scope、可信会话 ID 与截至最后一条用户消息的注入前消息。同一回合的重试、重复或并发的
/// 终止请求得到同一个回合摘要；Source ID 另含规范化记录摘要。没有可信会话时返回 `None`：调用方退回到每次放行
/// 各自的标识。
fn turn_digest(call: &ManagedCall, pristine: &CanonicalRequest) -> Option<String> {
    let conversation = call.conversation_id.as_deref()?;
    let last_user = last_user_index(pristine)?;
    let messages = serde_json::to_string(&pristine.messages[..=last_user]).ok()?;
    Some(simple_digest(&format!(
        "{}\n{}\n{}\n{messages}",
        call.scope_id.len(),
        call.scope_id,
        conversation
    )))
}

fn simple_digest(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in input.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
