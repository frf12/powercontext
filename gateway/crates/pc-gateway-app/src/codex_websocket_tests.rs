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

// The subscription endpoint is pinned. Exercise the production renderer, Executor and transport
// with synthetic upstream headers instead of sending a subscription credential to a test peer.
use super::*;
use axum::{routing::post, Router};
use futures_util::{SinkExt, StreamExt};
use pc_gateway_core::{DegradePolicy, Executor, HttpGateClient};
use pc_gateway_evidence::{BufferedEvidenceSink, EvidenceEvent};
use pc_gateway_protocol::{GatewayRenderer, SseFramer, SubscriptionProtocol, SubscriptionRenderer};
use pc_gateway_transport::{LiveOutput, ReqwestTransport};
use std::{num::NonZeroU32, sync::Mutex, time::Duration};
use tokio::net::TcpListener;
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        handshake::server::{Callback, ErrorResponse, Request as Upgrade, Response as Switching},
        Message,
    },
};

#[derive(Default)]
struct Core {
    queries: Mutex<Vec<String>>,
    admitted: Mutex<Vec<Value>>,
    captures: Mutex<Vec<Value>>,
}

async fn prepare(State(core): State<Arc<Core>>, Json(request): Json<Value>) -> Json<Value> {
    let mut queries = core.queries.lock().unwrap();
    queries.push(request["query"].as_str().unwrap().to_owned());
    let content = format!("Prepared memory {}", queries.len());
    Json(json!({
        "schema":"powercontext.prepared-context-with-reuse.v1",
        "context":{"schema":"powercontext.prepared-context.v1","status":"ready",
            "content":content,"content_bytes":content.len()},
        "reuse":{"schema":"powercontext.context-reuse.v1","expires_at":"2999-01-01T00:00:00Z",
            "binding":format!("reuse-{}",queries.len())}
    }))
}

async fn check(State(core): State<Arc<Core>>, Json(envelope): Json<Value>) -> Json<Value> {
    assert_eq!(envelope["phase"], "before_send");
    let body = envelope["payload"]["body"].as_str().unwrap();
    assert_eq!(
        envelope["prepared_contexts"][0]["binding"],
        format!("reuse-{}", core.queries.lock().unwrap().len())
    );
    core.admitted
        .lock()
        .unwrap()
        .push(serde_json::from_str(body).unwrap());
    Json(json!({
        "schema":"powercontext.context-check.v1", "phase":"before_send",
        "decision":"allow", "reason_codes":[], "early_release":true, "gateway_finalization":true,
        "coverage":{"profile":"text-and-tools.v1","complete":true},
        "policy_version":"test", "valid_until":"2999-01-01T00:00:00Z", "binding":"test"
    }))
}

async fn capture(State(core): State<Arc<Core>>, Json(body): Json<Value>) -> Json<Value> {
    core.captures.lock().unwrap().push(body);
    Json(json!({}))
}

struct RouteHandshake;

impl Callback for RouteHandshake {
    fn on_request(self, req: &Upgrade, mut res: Switching) -> Result<Switching, ErrorResponse> {
        assert_eq!(req.headers()["session-id"], "session-a");
        res.headers_mut()
            .insert("x-codex-turn-state", "route-a".parse().unwrap());
        Ok(res)
    }
}

async fn serve_provider(listener: TcpListener, replies: Vec<Value>) -> Vec<Value> {
    let (tcp, _) = listener.accept().await.unwrap();
    let mut ws = accept_hdr_async(tcp, RouteHandshake).await.unwrap();
    let mut frames = Vec::new();
    for reply in replies {
        loop {
            let frame = ws.next().await.unwrap().unwrap();
            if frame.is_ping() {
                ws.flush().await.unwrap();
                continue;
            }
            frames.push(serde_json::from_str(frame.to_text().unwrap()).unwrap());
            break;
        }
        for event in [
            json!({"type":"response.output_item.done","output_index":0,"item":reply["output"][0]}),
            json!({"type":"response.completed","response":reply}),
        ] {
            ws.send(Message::text(event.to_string())).await.unwrap();
        }
    }
    frames
}

fn managed_call(target: &str, turn: &str, input: Value, output: LiveOutput) -> ManagedCall {
    let mut request: OpenAiResponsesRequest = serde_json::from_value(json!({
        "model":"test-model","input":input,"stream":true,"prompt_cache_key":"session-a",
        "client_metadata":{"thread_id":"thread-a","turn_id":turn,"x-codex-turn-state":"untrusted"}
    }))
    .unwrap();
    crate::steering::insert(&mut request.input, "fixed steering");
    let mut headers = codex_task_headers(&HeaderMap::new(), request.extra.get("client_metadata"));
    headers.extend([
        ("authorization".into(), "Bearer synthetic".into()),
        ("chatgpt-account-id".into(), "test-account".into()),
        ("session-id".into(), "session-a".into()),
    ]);
    let request =
        responses_for_upstream(request, true, Some(pc_gateway_auth::Subscription::Codex)).unwrap();
    ManagedCall {
        live: Some(output),
        target_protocol: "openai-responses".into(),
        target_url: target.into(),
        credential_target: Some(target.into()),
        scope_id: "test".into(),
        target_profile: "test".into(),
        request,
        headers,
        degrade_policy: DegradePolicy::Pause,
        inject_context: true,
        include_code: false,
        capture_prefix: true,
        conversation_id: Some("codex-thread:thread-a".into()),
        sediment: true,
        internal: false,
        prepared_contexts: vec![],
    }
}

#[tokio::test]
async fn codex_websocket_continuation_preserves_admission_steering_capture_and_usage() {
    let core = Arc::new(Core::default());
    let router = Router::new()
        .route("/v1/context/prepare", post(prepare))
        .route("/v1/context/check", post(check))
        .route("/v1/sources/content/batch", post(capture))
        .with_state(core.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!(
        "http://{}/backend-api/codex/responses",
        provider.local_addr().unwrap()
    );

    let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"Find the beacon"}]});
    let call = json!({"type":"function_call","call_id":"c1","name":"read","arguments":"{}"});
    let result = json!({"type":"function_call_output","call_id":"c1","output":"Beacon seven"});
    let answer = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Found it."}]});
    let next_user = json!({"role":"user","content":"Locate the harbor"});
    // The CLI drops the provider's output ID and completion status on its next request.
    let mut provider_call = call.clone();
    provider_call["id"] = json!("fc1");
    provider_call["status"] = json!("completed");
    let replies: Vec<_> = [&provider_call, &answer, &answer].into_iter().enumerate().map(|(i, item)| {
        json!({"id":format!("r{i}"),"status":"completed","object":"response","model":"test-model",
            "output":[item],"usage":{"input_tokens":5000+i, "output_tokens":33+i,
            "input_tokens_details":{"cached_tokens":1024*i}}})
    }).collect();
    let upstream = tokio::spawn(serve_provider(provider, replies.clone()));

    let executor = Executor::new(
        HttpGateClient::with_token(base, None).with_gateway_finalization(true),
        ReqwestTransport::new(Duration::from_secs(3))
            .with_proxy(None)
            .with_subscription_responses_sse(true)
            .with_codex_websocket(true),
        NonZeroU32::new(1).unwrap(),
    )
    .with_core_enforcement(false)
    .with_gateway_managed_response(true);
    let renderer = SubscriptionRenderer {
        inner: GatewayRenderer::Responses(Default::default()),
        subscription: Some(SubscriptionProtocol::Codex),
    };
    let evidence = Arc::new(BufferedEvidenceSink::new());
    let mut state = super::tests::channel_state(None);
    Arc::get_mut(&mut state).unwrap().telemetry = Arc::new(crate::telemetry::Telemetry::new(
        evidence.clone(),
        None,
        None,
    ));

    for (i, input) in [
        json!([user]),
        json!([user, call, result]),
        // The caller only appends. Moving recall to the next user prompt rewrites the
        // rendered prefix, so the third creation must send the full new history.
        json!([user, call, result, answer, next_user]),
    ]
    .into_iter()
    .enumerate()
    {
        let (output, mut live) = LiveOutput::channel();
        let turn = if i == 2 { "turn-b" } else { "turn-a" };
        let managed = managed_call(&target, turn, input, output);
        let control =
            RequestControl::new(tokio::time::Instant::now() + Duration::from_secs(5), None);
        let meter = state.telemetry.call(
            evidence.clone(),
            &HeaderMap::new(),
            pc_gateway_evidence::ClientRoute::Responses,
            control.observation().call_id(),
        );
        let outcome = executor
            .run(control, managed, &renderer, meter.as_ref())
            .await;
        let ManagedOutcome::Released {
            status: 200, body, ..
        } = outcome
        else {
            panic!("turn {i} was not released: {outcome:?}");
        };
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), replies[i]);
        let mut framer = SseFramer::default();
        while let Some(chunk) = live.next().await {
            framer.push(&chunk);
        }
        assert!(live.complete());
        let events: Vec<Value> = framer
            .take_events()
            .iter()
            .map(|e| serde_json::from_slice(&e.data).unwrap())
            .collect();
        assert_eq!(events[0]["item"], replies[i]["output"][0]);
        assert_eq!(events.last().unwrap()["response"], replies[i]);
        assert_eq!(core.captures.lock().unwrap().len(), i);
    }
    let frames = upstream.await.unwrap();
    assert_eq!(
        frames[0]["client_metadata"]["x-codex-turn-state"],
        "route-a"
    );
    server.abort();
    let metrics =
        crate::telemetry::scrape(State((state, crate::proxy::ProxyState::from_env(1024))))
            .await
            .into_response();
    let body = axum::body::to_bytes(metrics.into_body(), usize::MAX)
        .await
        .unwrap();
    let report = std::str::from_utf8(&body).unwrap();
    for sample in [
        r#"powercontext_gateway_tokens_total{direction="input",completeness="known"} 15003"#,
        r#"powercontext_gateway_tokens_total{direction="output",completeness="known"} 102"#,
        r#"powercontext_gateway_tokens_total{direction="cache_read",completeness="known"} 3072"#,
        r#"powercontext_gateway_cache_reuse_tokens_total{direction="input"} 15003"#,
        r#"powercontext_gateway_cache_reuse_tokens_total{direction="cache_read"} 3072"#,
        r#"powercontext_gateway_cache_responses_total{population="complete"} 3"#,
        r#"powercontext_gateway_cache_responses_total{population="hit"} 2"#,
    ] {
        assert!(
            report.lines().any(|line| line == sample),
            "missing {sample}"
        );
    }
    let checked = core.admitted.lock().unwrap();
    assert_eq!(checked.len(), 3);
    assert_eq!(
        *core.queries.lock().unwrap(),
        ["Find the beacon", "Locate the harbor"]
    );
    assert_eq!(checked[0]["input"][1], checked[1]["input"][1]);
    assert_eq!(
        checked[1]["input"][1]["content"][0]["text"],
        "Prepared memory 1\n\nFind the beacon"
    );
    assert_eq!(checked[2]["input"][1]["content"], user["content"]);
    assert_eq!(
        checked[2]["input"][5]["content"][0]["text"],
        "Prepared memory 2\n\nLocate the harbor"
    );
    assert_eq!(checked[1]["input"][2], call);
    assert_eq!(checked[1]["input"][3], result);
    for (i, wire) in frames.iter().enumerate() {
        assert_eq!(wire["type"], "response.create");
        assert!(!wire.to_string().contains("untrusted"));
        assert_eq!(checked[i]["input"][0]["role"], "developer");
        assert_eq!(checked[i].to_string().matches("fixed steering").count(), 1);
        assert!(checked[i].get("previous_response_id").is_none());
        if i == 1 {
            assert_eq!(wire["previous_response_id"], "r0");
            assert_eq!(wire["input"], json!([result]));
            assert_eq!(wire["client_metadata"]["x-codex-turn-state"], "route-a");
        } else {
            assert!(wire.get("previous_response_id").is_none());
            if i == 2 {
                assert!(wire["client_metadata"].get("x-codex-turn-state").is_none());
            }
            assert_eq!(wire["input"], checked[i]["input"]);
        }
    }
    let captured = core.captures.lock().unwrap();
    let source = &captured[0]["sources"][0];
    let content = source["content"].as_str().unwrap();
    assert!(content.contains("Find the beacon") && content.contains("Found it."));
    assert!(content.contains("Beacon seven"));
    assert!(!content.contains("fixed steering"));
    assert!(!content.contains("Prepared memory"));
    let metadata = &source["metadata"];
    assert_eq!(metadata["prefix_input_tokens"], 5001);
    assert_eq!(metadata["prefix_output_tokens"], 34);
    let prefix = executor
        .prefix(metadata["prefix_handle"].as_str().unwrap(), "test")
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&prefix.request_body).unwrap(),
        checked[1]
    );
    let PrefixOutput::Responses(items) = &prefix.response_output else {
        panic!("expected the Responses prefix");
    };
    assert_eq!(items, &[answer]);
    let calls = evidence.calls();
    assert_eq!(calls.len(), 3);
    let attempts: Vec<_> = evidence
        .events()
        .into_iter()
        .filter_map(|e| match e {
            EvidenceEvent::Attempt(a) => Some(a),
            _ => None,
        })
        .collect();
    assert_eq!(attempts.len(), 3);
    let mut socket_tag = None;
    for (i, (call, attempt)) in calls.iter().zip(attempts).enumerate() {
        let encoded = serde_json::to_value(&attempt).unwrap();
        let trace = &encoded["transport"];
        assert_eq!(trace["protocol"], "websocket");
        assert_eq!(trace["stage"], "complete");
        assert_eq!(trace["reused"], i != 0);
        assert_eq!(trace["incremental"], i == 1);
        assert_eq!(trace["upgrade_attempts"], u64::from(i == 0));
        assert!(trace.get("failure").is_none());
        let tag = trace["socket_tag"].as_u64().unwrap();
        assert_eq!(*socket_tag.get_or_insert(tag), tag);
        assert!(
            trace["write_completed_ms"].as_u64().unwrap()
                <= trace["first_event_ms"].as_u64().unwrap()
        );
        assert_eq!(attempt.http_status, None);
        assert_eq!(
            attempt.request_body_bytes,
            Some(frames[i].to_string().len() as u64)
        );
        assert_eq!(call.usage, attempt.usage);
        assert_eq!(call.usage.input.tokens, Some(5000 + i as u64));
        assert_eq!(call.usage.output.tokens, Some(33 + i as u64));
        assert_eq!(call.usage.cache_read.tokens, Some(1024 * i as u64));
    }
}
