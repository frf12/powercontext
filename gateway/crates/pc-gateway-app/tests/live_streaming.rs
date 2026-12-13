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

//! Forwarding a streamed Chat or Responses reply while it arrives, through the actual binary, a loopback Core
//! and a provider whose response body the test writes step by step.

use axum::{extract::State, routing::post, Json, Router};
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};

#[path = "support/gateway_process.rs"]
mod gateway_process;
use gateway_process::GatewayFiles;

const ROLE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n";
const TEXT: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"forwarded\"}}]}\n\n";
const STOP: &str =
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
const DONE: &str = "data: [DONE]\n\n";

/// What the provider does next with the one response it is writing.
enum Step {
    Head(u16, &'static str),
    Chunk(&'static str),
    End,
    Abort,
}

/// The auxiliary model's answer to the recall question the gateway asks before a follow-up turn.
const RECALL_QUERY: &str = "what the earlier turn settled";

struct Core {
    early_release: bool,
    delegate: AtomicBool,
    capture_delay: Duration,
    /// The provider endpoint this Core approves, when it is the one that names the destination.
    target: Option<String>,
    checks: Mutex<Vec<Value>>,
    prepares: Mutex<Vec<Value>>,
    captures: Mutex<Vec<Value>>,
}

async fn check(
    State(core): State<Arc<Core>>,
    headers: axum::http::HeaderMap,
    Json(request): Json<Value>,
) -> Json<Value> {
    let phase = request["phase"].as_str().unwrap().to_owned();
    core.checks.lock().unwrap().push(request);
    let mut verdict = json!({
        "schema": "powercontext.context-check.v1", "phase": phase, "decision": "allow",
        "reason_codes": [], "coverage": {"profile": "text-and-tools.v1", "complete": true},
        "policy_version": "test", "valid_until": "2999-01-01T00:00:00Z",
        "binding": format!("test-{phase}")
    });
    if phase == "before_send" {
        if core.early_release {
            verdict["early_release"] = json!(true);
            if core.delegate.load(Ordering::SeqCst) {
                assert_eq!(headers["x-powercontext-gateway-finalization"], "true");
                verdict["gateway_finalization"] = json!(true);
            }
        }
        if let Some(target) = &core.target {
            verdict["target_endpoint"] = json!(target);
            verdict["target_protocol"] = json!("openai-chat");
        }
    }
    Json(verdict)
}

async fn prepare(State(core): State<Arc<Core>>, Json(request): Json<Value>) -> Json<Value> {
    core.prepares.lock().unwrap().push(request);
    let content = "Recalled for the follow-up";
    Json(json!({
        "schema": "powercontext.prepared-context-with-reuse.v1",
        "context": {"schema": "powercontext.prepared-context.v1", "status": "ready",
            "content": content, "content_bytes": content.len()},
        "reuse": {"schema": "powercontext.context-reuse.v1",
            "expires_at": "2999-01-01T00:00:00Z", "binding": "test-reuse"}
    }))
}

/// Read one HTTP request from a provider connection and return its JSON body.
async fn model_request(socket: &mut tokio::net::TcpStream) -> Value {
    let mut request = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let read = socket.read(&mut buffer).await.unwrap();
        request.extend_from_slice(&buffer[..read]);
        let text = String::from_utf8_lossy(&request);
        let Some(head) = text.find("\r\n\r\n") else {
            continue;
        };
        let length: usize = text[..head]
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")?
                    .trim()
                    .parse()
                    .ok()
            })
            .unwrap();
        if request.len() >= head + 4 + length {
            return serde_json::from_slice(&request[head + 4..head + 4 + length]).unwrap();
        }
    }
}

async fn capture(State(core): State<Arc<Core>>, Json(request): Json<Value>) -> Json<Value> {
    tokio::time::sleep(core.capture_delay).await;
    core.captures.lock().unwrap().push(request);
    Json(json!({}))
}

struct Gateway {
    child: Child,
    servers: Vec<tokio::task::JoinHandle<()>>,
    core: Arc<Core>,
    provider: mpsc::UnboundedSender<Step>,
    /// The model requests the provider received, in order.
    sent: Arc<Mutex<Vec<Value>>>,
    /// Connections made to the upstream URL in the gateway's own configuration when Core names the target.
    unapproved: Arc<AtomicUsize>,
    client: reqwest::Client,
    base: String,
    files: GatewayFiles,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for server in &self.servers {
            server.abort();
        }
    }
}

impl Gateway {
    async fn start(early_release: bool, enforcing: bool, capture_delay: Duration) -> Self {
        Self::start_as(early_release, enforcing, capture_delay, false, false).await
    }

    /// With `follow_up_on_bound_target`, Core names the provider endpoint for every send, the upstream URL
    /// in the gateway's configuration leads elsewhere, and the gateway asks the model a recall question
    /// before the turn.
    async fn start_as(
        early_release: bool,
        enforcing: bool,
        capture_delay: Duration,
        follow_up_on_bound_target: bool,
        managed: bool,
    ) -> Self {
        let provider_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_url = format!(
            "http://{}/v1/chat/completions",
            provider_listener.local_addr().unwrap()
        );
        let core = Arc::new(Core {
            early_release,
            delegate: AtomicBool::new(false),
            capture_delay,
            target: follow_up_on_bound_target.then(|| provider_url.clone()),
            checks: Mutex::default(),
            prepares: Mutex::default(),
            captures: Mutex::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let core_base = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .route(
                "/v1/access/me",
                axum::routing::get(|| async {
                    Json(json!({"principal": {"type": "service", "id": "live-streaming-test"},
                        "mode": "enforced",
                        "resource_kinds": [], "provider_capabilities": [], "artifact_families": []}))
                }),
            )
            .route("/v1/context/check", post(check))
            .route("/v1/context/prepare", post(prepare))
            .route("/v1/sources/content/batch", post(capture))
            .route(
                "/v1/capabilities",
                axum::routing::get(move || async move {
                    Json(json!({"context_protection": {
                        "check_versions": if follow_up_on_bound_target {
                            vec!["powercontext.context-check.v1", "powercontext.context-target.v1"]
                        } else {
                            vec!["powercontext.context-check.v1"]
                        },
                        "payload_versions": ["powercontext.model-json-payload.v1"],
                        "reuse_versions": [], "reuse_families": [], "enforcing": enforcing,
                        "limits": {"payload_bytes": 1_048_576, "binding_bytes": 8192,
                            "gateway_managed_response": managed,
                            "prepared_contexts": 16, "dependencies": 256,
                            "send_seconds": 60, "correlate_seconds": 300, "capture_batch_sources": 128}
                    }}))
                }),
            )
            .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
            .with_state(core.clone());
        let core_server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        // The provider answers the turn's request, writing exactly the steps the test sends, when it sends
        // them. The recall question that precedes a follow-up turn is answered at once on its own connection.
        let sent = Arc::new(Mutex::new(Vec::new()));
        let received = sent.clone();
        let (provider, mut steps) = mpsc::unbounded_channel();
        let provider_server = tokio::spawn(async move {
            if follow_up_on_bound_target {
                let (mut socket, _) = provider_listener.accept().await.unwrap();
                let request = model_request(&mut socket).await;
                received.lock().unwrap().push(request);
                let decision = json!({"recall": true, "query": RECALL_QUERY}).to_string();
                let body = json!({
                    "id": "chatcmpl-test", "object": "chat.completion",
                    "choices": [{"index": 0, "finish_reason": "stop",
                        "message": {"role": "assistant", "content": decision}}]
                })
                .to_string();
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            let (mut socket, _) = provider_listener.accept().await.unwrap();
            let request = model_request(&mut socket).await;
            received.lock().unwrap().push(request);
            while let Some(step) = steps.recv().await {
                let written = match step {
                    Step::Head(status, content_type) => socket
                        .write_all(
                            format!(
                                "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await,
                    Step::Chunk(text) => socket
                        .write_all(format!("{:x}\r\n{text}\r\n", text.len()).as_bytes())
                        .await,
                    Step::End => socket.write_all(b"0\r\n\r\n").await,
                    Step::Abort => return,
                };
                // A gateway that stopped the call has closed this connection.
                if written.is_err() {
                    return;
                }
            }
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let configured_url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let unapproved = Arc::new(AtomicUsize::new(0));
        let connections = unapproved.clone();
        let unapproved_server = tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                connections.fetch_add(1, Ordering::SeqCst);
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let files = GatewayFiles::new();
        let mut command = Command::new(env!("CARGO_BIN_EXE_pc-gateway"));
        command
            .env_clear()
            .env("PC_GATEWAY_CORE_BASE", &core_base)
            .env(
                "PC_GATEWAY_UPSTREAM_URL_CHAT",
                if follow_up_on_bound_target {
                    &configured_url
                } else {
                    &provider_url
                },
            )
            .env(
                "PC_GATEWAY_UPSTREAM_URL_RESPONSES",
                provider_url.replace("chat/completions", "responses"),
            )
            .env("PC_GATEWAY_UPSTREAM_API_KEY", "provider-test-key")
            .env("PC_GATEWAY_API_KEY", "gateway-test-key")
            .env(
                "PC_GATEWAY_INJECTION",
                if follow_up_on_bound_target {
                    "on"
                } else {
                    "off"
                },
            )
            .envs(
                follow_up_on_bound_target
                    .then_some([
                        ("PC_GATEWAY_CORE_TOKEN", "core-test-key"),
                        ("PC_GATEWAY_TARGET_BINDING", "required"),
                        ("PC_GATEWAY_CONTEXT_DISAMBIGUATION", "on"),
                    ])
                    .into_iter()
                    .flatten(),
            )
            .env("PC_GATEWAY_STEERING", "off")
            .env(
                "PC_GATEWAY_PREFIX_EXTRACTION",
                if managed { "on" } else { "off" },
            )
            .env("PC_GATEWAY_SEDIMENT", "on");
        files.configure(&mut command);
        command.stdout(Stdio::from(
            std::fs::File::create(files.path().join("stdout.jsonl")).unwrap(),
        ));
        let mut gateway = Self {
            child: command.spawn().unwrap(),
            servers: vec![core_server, provider_server, unapproved_server],
            core,
            provider,
            sent,
            unapproved,
            client,
            base: String::new(),
            files,
        };
        let address = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(address) = gateway.files.bound_address(&mut gateway.child) {
                    let probe = gateway
                        .client
                        .get(format!("http://{address}/healthz"))
                        .timeout(Duration::from_millis(250))
                        .send()
                        .await;
                    if probe.is_ok_and(|response| response.status().is_success()) {
                        break address;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Gateway startup timed out:\n{}", gateway.files.read_log()));
        gateway.base = format!("http://{address}/gateway/v1");
        gateway
    }

    fn provide(&self, steps: impl IntoIterator<Item = Step>) {
        for step in steps {
            self.provider.send(step).unwrap();
        }
    }

    /// Send one streamed Chat turn; resolves when the gateway answers with response headers.
    fn turn(&self) -> tokio::task::JoinHandle<reqwest::Response> {
        let request = self
            .client
            .post(format!("{}/chat/completions", self.base))
            .bearer_auth("gateway-test-key")
            .header("X-PowerContext-Conversation-ID", "live-streaming-test")
            .json(&json!({
                "model": "test-model", "stream": true,
                "messages": [{"role": "user", "content": "say something"}]
            }));
        tokio::spawn(async move { request.send().await.unwrap() })
    }

    fn responses(&self, stream: bool) -> tokio::task::JoinHandle<reqwest::Response> {
        let request = self
            .client
            .post(format!("{}/responses", self.base))
            .bearer_auth("gateway-test-key")
            .header("X-PowerContext-Conversation-ID", "live-responses-test")
            .json(&json!({
                "model": "test-model", "stream": stream, "store": false,
                "input": [{"role":"user","content":"say something"}]
            }));
        tokio::spawn(async move { request.send().await.unwrap() })
    }

    fn captures(&self) -> usize {
        self.core.captures.lock().unwrap().len()
    }

    fn release_checks(&self) -> usize {
        let checks = self.core.checks.lock().unwrap();
        checks
            .iter()
            .filter(|check| check["phase"] == "before_release")
            .count()
    }

    /// The exported record of the only call this gateway served.
    async fn call(&self) -> Value {
        self.call_within(Duration::from_secs(5)).await
    }

    async fn call_within(&self, limit: Duration) -> Value {
        within(limit, "the call record is exported", || {
            let log = std::fs::read_to_string(self.files.path().join("stdout.jsonl")).unwrap();
            log.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|record| record["event"] == "call")
                .map(|record| record["evidence"].clone())
        })
        .await
    }
}

async fn eventually<T>(what: &str, probe: impl FnMut() -> Option<T>) -> T {
    within(Duration::from_secs(5), what, probe).await
}

async fn within<T>(limit: Duration, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Read body chunks until the text received so far ends with `end`.
async fn read_through(response: &mut reqwest::Response, received: &mut String, end: &str) {
    while !received.ends_with(end) {
        let chunk = tokio::time::timeout(Duration::from_secs(5), response.chunk())
            .await
            .unwrap_or_else(|_| panic!("no further body after {received:?}"))
            .unwrap()
            .unwrap_or_else(|| panic!("body ended after {received:?}"));
        received.push_str(std::str::from_utf8(&chunk).unwrap());
    }
}

#[tokio::test]
async fn a_permitted_reply_reaches_the_client_while_the_provider_is_still_writing_it() {
    let gateway = Gateway::start(true, false, Duration::ZERO).await;
    let turn = gateway.turn();
    gateway.provide([
        Step::Head(200, "text/event-stream; charset=utf-8"),
        Step::Chunk(ROLE),
        Step::Chunk(TEXT),
    ]);
    let mut response = turn.await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "text/event-stream; charset=utf-8"
    );
    let mut received = String::new();
    read_through(&mut response, &mut received, TEXT).await;
    // The provider has not finished: nothing can have been checked for release or captured yet.
    assert_eq!(gateway.release_checks(), 0);
    assert_eq!(gateway.captures(), 0);

    gateway.provide([Step::Chunk(STOP), Step::Chunk(DONE), Step::End]);
    read_through(&mut response, &mut received, DONE).await;
    assert!(response.chunk().await.unwrap().is_none());
    assert_eq!(received, [ROLE, TEXT, STOP, DONE].concat());

    eventually("the turn is captured", || {
        (gateway.captures() == 1).then_some(())
    })
    .await;
    assert_eq!(gateway.release_checks(), 1);
    let captured = gateway.core.captures.lock().unwrap()[0].to_string();
    assert!(captured.contains("say something") && captured.contains("forwarded"));
    let call = gateway.call().await;
    assert_eq!(call["early_release"], true);
    assert_eq!(call["terminal"], "release_authorized");
}

#[tokio::test]
async fn nothing_is_released_early_without_the_permission_or_when_the_gateway_enforces_checks() {
    for (early_release, enforcing) in [(false, false), (true, true)] {
        let gateway = Gateway::start(early_release, enforcing, Duration::ZERO).await;
        let mut turn = gateway.turn();
        gateway.provide([
            Step::Head(200, "text/event-stream"),
            Step::Chunk(ROLE),
            Step::Chunk(TEXT),
        ]);
        assert!(
            tokio::time::timeout(Duration::from_millis(400), &mut turn)
                .await
                .is_err(),
            "response started before the reply was complete ({early_release}, {enforcing})"
        );
        gateway.provide([Step::Chunk(STOP), Step::Chunk(DONE), Step::End]);
        let response = turn.await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.text().await.unwrap(),
            [ROLE, TEXT, STOP, DONE].concat()
        );
        assert_eq!(gateway.captures(), 1);
        assert_eq!(gateway.call().await["early_release"], false);
    }
}

#[tokio::test]
async fn a_client_that_closes_at_the_end_of_the_reply_still_has_its_turn_captured() {
    // Capture is slow enough that the client is certainly gone while it runs.
    let gateway = Gateway::start(true, false, Duration::from_millis(300)).await;
    let turn = gateway.turn();
    // The provider keeps its response open after the protocol end, as providers do for a moment.
    gateway.provide([
        Step::Head(200, "text/event-stream"),
        Step::Chunk(ROLE),
        Step::Chunk(TEXT),
        Step::Chunk(STOP),
        // The last event carries a comment line, as a proxy's keep-alive would add.
        Step::Chunk(": keep-alive while the provider finishes\n"),
        Step::Chunk(DONE),
    ]);
    let mut response = turn.await.unwrap();
    let mut received = String::new();
    read_through(&mut response, &mut received, DONE).await;
    drop(response);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(gateway.captures(), 0);

    gateway.provide([Step::End]);
    eventually("the turn is captured", || {
        (gateway.captures() == 1).then_some(())
    })
    .await;
    let call = gateway.call().await;
    assert_eq!(call["terminal"], "release_authorized");
    assert!(call["interruption"].is_null());
}

#[tokio::test]
async fn a_follow_up_turn_on_a_core_bound_target_is_forwarded_live_and_captured() {
    let gateway = Gateway::start_as(true, false, Duration::from_millis(300), true, false).await;
    let turn = gateway.turn();
    gateway.provide([
        Step::Head(200, "text/event-stream"),
        Step::Chunk(ROLE),
        Step::Chunk(TEXT),
        Step::Chunk(STOP),
        Step::Chunk(DONE),
    ]);
    let mut response = turn.await.unwrap();
    assert_eq!(response.status(), 200);
    let mut received = String::new();
    read_through(&mut response, &mut received, DONE).await;
    drop(response);
    // The client received the turn's reply and nothing of the answer to the recall question.
    assert_eq!(received, [ROLE, TEXT, STOP, DONE].concat());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(gateway.captures(), 0);

    gateway.provide([Step::End]);
    eventually("the turn is captured", || {
        (gateway.captures() == 1).then_some(())
    })
    .await;

    // Both model requests went to the endpoint Core approved; the configured upstream URL was never used.
    let sent = gateway.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["stream"], false);
    assert!(sent[0]["messages"]
        .to_string()
        .contains("persistent memory"));
    assert_eq!(sent[1]["stream"], true);
    assert!(sent[1]["messages"]
        .to_string()
        .contains("Recalled for the follow-up"));
    assert_eq!(gateway.unapproved.load(Ordering::SeqCst), 0);
    let prepares = gateway.core.prepares.lock().unwrap().clone();
    assert_eq!(prepares.len(), 1);
    assert_eq!(prepares[0]["query"], RECALL_QUERY);

    let calls = eventually("both call records are exported", || {
        let log = std::fs::read_to_string(gateway.files.path().join("stdout.jsonl")).unwrap();
        let calls: Vec<Value> = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|record| record["event"] == "call")
            .map(|record| record["evidence"].clone())
            .collect();
        (calls.len() == 2).then_some(calls)
    })
    .await;
    let (question, turn): (Vec<_>, Vec<_>) =
        calls.iter().partition(|call| call["internal"] == true);
    assert_eq!((question.len(), turn.len()), (1, 1));
    assert_eq!(question[0]["early_release"], false);
    assert_eq!(turn[0]["early_release"], true);
    assert_eq!(turn[0]["terminal"], "release_authorized");
    assert!(turn[0]["interruption"].is_null());
    // The answer to the recall question was checked for release like any model reply, and never captured.
    assert_eq!(gateway.release_checks(), 2);
    assert_eq!(gateway.captures(), 1);
}

#[tokio::test]
async fn a_reply_too_large_to_capture_still_ends_at_its_protocol_end() {
    let gateway = Gateway::start(true, false, Duration::ZERO).await;
    let turn = gateway.turn();
    // One event larger than the gateway's response buffer.
    let large: &'static str = Box::leak(
        format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
            "x".repeat(2 * 1024 * 1024)
        )
        .into_boxed_str(),
    );
    gateway.provide([
        Step::Head(200, "text/event-stream"),
        Step::Chunk(ROLE),
        Step::Chunk(large),
        Step::Chunk(STOP),
        Step::Chunk(DONE),
    ]);
    let mut response = turn.await.unwrap();
    let mut received = String::new();
    read_through(&mut response, &mut received, DONE).await;
    assert_eq!(received, [ROLE, large, STOP, DONE].concat());
    drop(response);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The client left after the protocol end, so the call ends as an uncaptured reply, not a cancellation.
    gateway.provide([Step::End]);
    let call = gateway.call().await;
    assert_eq!(call["terminal"], "withheld");
    assert!(call["interruption"].is_null());
    assert_eq!(gateway.captures(), 0);
}

#[tokio::test]
async fn a_capture_that_hangs_delays_neither_the_reply_nor_the_end_of_the_call() {
    // Core never finishes storing the turn.
    let gateway = Gateway::start(true, false, Duration::from_secs(120)).await;
    let turn = gateway.turn();
    gateway.provide([
        Step::Head(200, "text/event-stream"),
        Step::Chunk(ROLE),
        Step::Chunk(TEXT),
        Step::Chunk(STOP),
        Step::Chunk(DONE),
        Step::End,
    ]);
    let sent = std::time::Instant::now();
    let response = turn.await.unwrap();
    assert_eq!(
        response.text().await.unwrap(),
        [ROLE, TEXT, STOP, DONE].concat()
    );
    assert!(sent.elapsed() < Duration::from_secs(3));
    // The work left after the reply is bounded: the call ends although the capture never returned.
    let call = gateway.call_within(Duration::from_secs(20)).await;
    assert_eq!(call["sending"], "response_received");
    assert_eq!(call["early_release"], true);
    assert_eq!(gateway.captures(), 0);
}

#[tokio::test]
async fn a_client_that_leaves_during_the_reply_cancels_the_call() {
    let gateway = Gateway::start(true, false, Duration::ZERO).await;
    let turn = gateway.turn();
    gateway.provide([
        Step::Head(200, "text/event-stream"),
        Step::Chunk(ROLE),
        Step::Chunk(TEXT),
    ]);
    let mut response = turn.await.unwrap();
    let mut received = String::new();
    read_through(&mut response, &mut received, TEXT).await;
    drop(response);

    let call = gateway.call().await;
    assert_eq!(call["terminal"], json!({"stopped": "request_cancelled"}));
    assert_eq!(call["early_release"], true);
    gateway.provide([Step::Chunk(STOP), Step::Chunk(DONE), Step::End]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(gateway.release_checks(), 0);
    assert_eq!(gateway.captures(), 0);
}

#[tokio::test]
async fn a_provider_that_stops_during_the_reply_fails_the_client_stream() {
    let gateway = Gateway::start(true, false, Duration::ZERO).await;
    let turn = gateway.turn();
    gateway.provide([
        Step::Head(200, "text/event-stream"),
        Step::Chunk(ROLE),
        Step::Chunk(TEXT),
    ]);
    let mut response = turn.await.unwrap();
    let mut received = String::new();
    read_through(&mut response, &mut received, TEXT).await;

    gateway.provide([Step::Abort]);
    // The stream must not end cleanly: a client would take the partial reply for the whole one.
    let rest = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match response.chunk().await {
                Ok(Some(_)) => continue,
                other => break other,
            }
        }
    })
    .await
    .unwrap();
    assert!(rest.is_err(), "partial reply ended as a complete body");
    let call = gateway.call().await;
    assert_ne!(call["terminal"], "release_authorized");
    assert_eq!(gateway.captures(), 0);
}

#[tokio::test]
async fn a_provider_error_is_returned_whole_even_when_early_release_is_permitted() {
    let gateway = Gateway::start(true, false, Duration::ZERO).await;
    let turn = gateway.turn();
    gateway.provide([
        Step::Head(429, "application/json"),
        Step::Chunk("{\"error\":{\"message\":\"slow down\"}}"),
        Step::End,
    ]);
    let response = turn.await.unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(
        response.text().await.unwrap(),
        "{\"error\":{\"message\":\"slow down\"}}"
    );
    assert_eq!(gateway.release_checks(), 1);
    assert_eq!(gateway.captures(), 0);
    assert_eq!(gateway.call().await["early_release"], false);
}

const DELTA: &str = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"forwarded\"}\n\n";
const TERMINAL: &str = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"model\":\"test-model\",\"object\":\"response\",\"status\":\"completed\",\"output\":[{\"id\":\"m1\",\"role\":\"assistant\",\"type\":\"message\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"forwarded\",\"annotations\":[]}]}],\"usage\":{\"input_tokens\":913,\"input_tokens_details\":{\"cached_tokens\":768},\"output_tokens\":25,\"output_tokens_details\":{\"reasoning_tokens\":2}}}}\n\n";

async fn scrape(gateway: &Gateway) -> String {
    gateway
        .client
        .get(format!("{}/metrics", gateway.base.trim_end_matches("/v1")))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap()
}

async fn assert_accounting(gateway: &Gateway) {
    let log = std::fs::read_to_string(gateway.files.path().join("stdout.jsonl")).unwrap();
    let records: Vec<_> = log
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    for event in ["call", "attempt"] {
        let mut selected = records.iter().filter(|record| record["event"] == event);
        let evidence = &selected.next().expect("evidence was exported")["evidence"];
        if evidence["outcome"] == "buffer_limit_exceeded"
            || evidence["outcome"] == "lost_after_handoff"
        {
            assert_eq!(evidence["stream_complete"], true);
        }
        let usage = &evidence["usage"];
        assert_eq!(usage["input"]["tokens"], 913);
        assert_eq!(usage["cache_read"]["tokens"], 768);
        assert_eq!(usage["output"]["tokens"], 25);
        assert!(usage["cache_write"]["tokens"].is_null());
        assert!(selected.next().is_none());
    }
    let metrics = scrape(gateway).await;
    for sample in [
        r#"powercontext_gateway_tokens_total{direction="input",completeness="known"} 913"#,
        r#"powercontext_gateway_tokens_total{direction="output",completeness="known"} 25"#,
        r#"powercontext_gateway_tokens_total{direction="cache_read",completeness="known"} 768"#,
        r#"powercontext_gateway_attempt_tokens_total{direction="input"} 913"#,
        r#"powercontext_gateway_attempt_tokens_total{direction="output"} 25"#,
        r#"powercontext_gateway_attempt_tokens_total{direction="cache_read"} 768"#,
        r#"powercontext_gateway_cache_reuse_tokens_total{direction="input"} 913"#,
        r#"powercontext_gateway_cache_reuse_tokens_total{direction="cache_read"} 768"#,
        r#"powercontext_gateway_cache_responses_total{population="complete"} 1"#,
        r#"powercontext_gateway_cache_responses_total{population="paired"} 1"#,
        r#"powercontext_gateway_cache_responses_total{population="hit"} 1"#,
    ] {
        assert!(
            metrics.lines().any(|line| line == sample),
            "missing {sample}"
        );
    }
}

#[tokio::test]
async fn responses_delivery_precedes_provider_completion_and_preserves_capture_and_usage() {
    let gateway = Gateway::start_as(true, false, Duration::ZERO, false, true).await;
    let turn = gateway.responses(true);
    gateway.provide([Step::Head(200, "text/event-stream"), Step::Chunk(DELTA)]);
    // No completion or HTTP EOF is available when the first delta reaches the client.
    let mut response = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut received = String::new();
    read_through(&mut response, &mut received, DELTA).await;
    assert_eq!(gateway.sent.lock().unwrap()[0]["stream"], true);
    assert_eq!(gateway.release_checks(), 0);
    let split = TERMINAL.len() - 1;
    gateway.provide([
        Step::Chunk(&TERMINAL[..split]),
        Step::Chunk(&TERMINAL[split..]),
    ]);
    read_through(&mut response, &mut received, TERMINAL).await;
    assert_eq!(received, [DELTA, TERMINAL].concat());
    drop(response);
    tokio::time::sleep(Duration::from_millis(100)).await;
    gateway.provide([Step::End]);
    let call = gateway.call().await;
    assert_eq!(call["early_release"], true);
    assert_eq!(call["terminal"], "release_authorized");
    assert!(call["interruption"].is_null());
    assert_eq!(gateway.release_checks(), 1);
    assert_accounting(&gateway).await;
    assert_responses_capture(&gateway);
}

fn released_json(gateway: &Gateway) -> Value {
    let checks = gateway.core.checks.lock().unwrap();
    let check = checks
        .iter()
        .find(|r| r["phase"] == "before_release")
        .unwrap();
    assert_eq!(check["request_binding"], "test-before_send");
    assert!(check.get("upstream_payload").is_none());
    assert_eq!(
        check["payload"]["headers"]["content-type"],
        "application/json"
    );
    serde_json::from_str(check["payload"]["body"].as_str().unwrap()).unwrap()
}

fn assert_responses_capture(gateway: &Gateway) {
    let final_json = released_json(gateway);
    let terminal: Value = serde_json::from_str(TERMINAL.split_once("data: ").unwrap().1).unwrap();
    assert_eq!(final_json, terminal["response"]);
    assert_prefix_capture(gateway, "forwarded");
}

fn assert_prefix_capture(gateway: &Gateway, answer: &str) {
    let captured = gateway.core.captures.lock().unwrap();
    assert_eq!(captured.len(), 1);
    let source = &captured[0]["sources"][0];
    assert!(source["content"].as_str().unwrap().contains(answer));
    let meta = &source["metadata"];
    assert!(meta["prefix_handle"].is_string());
    assert_eq!(meta["prefix_input_tokens"], 913);
    assert_eq!(meta["prefix_output_tokens"], 25);
}

// Nine MiB of SSE comments exercise a large stream with a small final message.
const COMMENT_COUNT: usize = 144;
static COMMENT: LazyLock<String> = LazyLock::new(|| format!(": {}\n\n", "x".repeat(64 * 1024)));

#[tokio::test]
async fn large_responses_stream_preserves_final_capture_prefix_and_accounting() {
    let gateway = Gateway::start_as(true, false, Duration::ZERO, false, true).await;
    let turn = gateway.responses(true);
    gateway.provide([Step::Head(200, "text/event-stream"), Step::Chunk(DELTA)]);
    gateway.provide((0..COMMENT_COUNT).map(|_| Step::Chunk(&COMMENT)));
    gateway.provide([Step::Chunk(TERMINAL), Step::End]);
    let response = turn.await.unwrap();
    assert_eq!(response.status(), 200);
    let body = response.bytes().await.unwrap();
    assert_eq!(
        body.len(),
        DELTA.len() + COMMENT_COUNT * COMMENT.len() + TERMINAL.len()
    );
    assert!(body.starts_with(DELTA.as_bytes()) && body.ends_with(TERMINAL.as_bytes()));
    let call = gateway.call().await;
    assert_eq!(call["early_release"], true);
    assert!(call["interruption"].is_null());
    assert_eq!(call["terminal"], "release_authorized");
    assert_eq!(gateway.release_checks(), 1);
    assert_accounting(&gateway).await;
    assert_responses_capture(&gateway);
}

#[tokio::test]
async fn large_chat_stream_captures_the_assembled_message_and_final_usage() {
    let gateway = Gateway::start_as(true, false, Duration::ZERO, false, true).await;
    let turn = gateway.turn();
    let suffix = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" again\"}}]}\n\n";
    let usage = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":913,\"completion_tokens\":25,\"prompt_tokens_details\":{\"cached_tokens\":768}}}\n\n";
    gateway.provide([
        Step::Head(200, "text/event-stream"),
        Step::Chunk(ROLE),
        Step::Chunk(TEXT),
    ]);
    let mut response = turn.await.unwrap();
    let mut received = String::new();
    read_through(&mut response, &mut received, TEXT).await;
    assert_eq!(received, [ROLE, TEXT].concat());
    assert_eq!(gateway.release_checks(), 0);
    gateway.provide((0..COMMENT_COUNT).map(|_| Step::Chunk(&COMMENT)));
    gateway.provide([
        Step::Chunk(suffix),
        Step::Chunk(STOP),
        Step::Chunk(usage),
        Step::Chunk(DONE),
        Step::End,
    ]);
    let body = response.bytes().await.unwrap();
    let tail = [suffix, STOP, usage, DONE].concat();
    assert_eq!(body.len(), COMMENT_COUNT * COMMENT.len() + tail.len());
    assert!(body.ends_with(tail.as_bytes()));
    let call = gateway.call().await;
    assert_eq!(call["early_release"], true);
    assert_eq!(call["terminal"], "release_authorized");
    assert_eq!(gateway.release_checks(), 1);
    assert_accounting(&gateway).await;
    let final_json = released_json(&gateway);
    assert_eq!(
        final_json["choices"][0]["message"]["content"],
        "forwarded again"
    );
    assert_eq!(final_json["choices"][0]["finish_reason"], "stop");
    assert_eq!(
        final_json["usage"]["prompt_tokens_details"]["cached_tokens"],
        768
    );
    assert_prefix_capture(&gateway, "forwarded again");
}

#[tokio::test]
async fn responses_missing_per_send_permission_wait_for_the_complete_release() {
    let gateway = Gateway::start_as(false, false, Duration::ZERO, false, true).await;
    let turn = gateway.responses(true);
    gateway.provide([Step::Head(200, "text/event-stream"), Step::Chunk(DELTA)]);
    eventually("upstream was contacted", || {
        (!gateway.sent.lock().unwrap().is_empty()).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!turn.is_finished());
    gateway.provide([Step::Chunk(TERMINAL), Step::End]);
    let response = turn.await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response
        .text()
        .await
        .unwrap()
        .contains("response.completed"));
    assert_eq!(gateway.call().await["early_release"], false);
    assert_eq!(gateway.release_checks(), 1);
    assert_accounting(&gateway).await;
    let checks = gateway.core.checks.lock().unwrap();
    assert_eq!(
        checks[1]["upstream_payload"]["body"],
        [DELTA, TERMINAL].concat()
    );
    let checked: Value =
        serde_json::from_str(checks[1]["payload"]["body"].as_str().unwrap()).unwrap();
    assert_eq!(checked["output"][0]["content"][0]["text"], "forwarded");
}

#[tokio::test]
async fn responses_eof_without_terminal_is_incomplete_and_never_captured() {
    let gateway = Gateway::start_as(true, false, Duration::ZERO, false, true).await;
    let turn = gateway.responses(true);
    gateway.provide([Step::Head(200, "text/event-stream"), Step::Chunk(DELTA)]);
    let mut response = turn.await.unwrap();
    read_through(&mut response, &mut String::new(), DELTA).await;
    gateway.provide([Step::End]);
    assert!(response.chunk().await.is_err());
    let call = gateway.call().await;
    assert_ne!(call["terminal"], "release_authorized");
    assert_eq!(call["attempts"], 1);
    assert_eq!(gateway.release_checks(), 0);
    assert_eq!(gateway.captures(), 0);
    assert!(scrape(&gateway).await.lines().any(
        |line| line == r#"powercontext_gateway_cache_responses_total{population="complete"} 0"#
    ));
}

#[tokio::test]
async fn disabled_nonstreaming_json_above_one_mib_is_released_whole_with_cache_usage() {
    let gateway = Gateway::start_as(true, false, Duration::ZERO, false, true).await;
    let turn = gateway.responses(false);
    let body = json!({
        "id":"r","object":"response","output":[],"status":"completed",
        "tools":[{"description":"x".repeat(1024 * 1024)}],
        "usage":{"input_tokens":913,"input_tokens_details":{"cached_tokens":768},"output_tokens":25}
    })
    .to_string();
    let size = body.len();
    gateway.provide([
        Step::Head(200, "application/json"),
        Step::Chunk(Box::leak(body.into_boxed_str())),
        Step::End,
    ]);
    let response = turn.await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap().len(), size);
    assert_eq!(gateway.call().await["early_release"], false);
    assert_eq!(gateway.release_checks(), 1);
    assert_accounting(&gateway).await;
}

#[tokio::test]
async fn terminal_usage_survives_a_broken_http_trailer_without_resending_or_capturing() {
    let gateway = Gateway::start_as(true, false, Duration::ZERO, false, true).await;
    let turn = gateway.responses(true);
    gateway.provide([
        Step::Head(200, "text/event-stream"),
        Step::Chunk(DELTA),
        Step::Chunk(TERMINAL),
    ]);
    let mut response = turn.await.unwrap();
    read_through(&mut response, &mut String::new(), TERMINAL).await;
    gateway.provide([Step::Abort]);
    assert!(response.chunk().await.is_err());
    let call = gateway.call().await;
    assert_eq!(call["attempts"], 1);
    assert_ne!(call["terminal"], "release_authorized");
    assert_eq!(gateway.captures(), 0);
    assert_accounting(&gateway).await;
}

#[tokio::test]
async fn delegated_streams_and_json_finalize_without_a_release_rpc_and_keep_cache_usage() {
    const USAGE: &str = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":913,\"completion_tokens\":25,\"prompt_tokens_details\":{\"cached_tokens\":768}}}\n\n";
    static JSON: LazyLock<String> = LazyLock::new(|| {
        let terminal: Value =
            serde_json::from_str(TERMINAL.split_once("data: ").unwrap().1).unwrap();
        terminal["response"].to_string()
    });
    for (chat, stream, chunks) in [
        (true, true, vec![ROLE, TEXT, STOP, USAGE, DONE]),
        (false, true, vec![DELTA, TERMINAL]),
        (false, false, vec![JSON.as_str()]),
    ] {
        let gateway = Gateway::start_as(true, false, Duration::ZERO, false, true).await;
        gateway.core.delegate.store(true, Ordering::SeqCst);
        let turn = if chat {
            gateway.turn()
        } else {
            gateway.responses(stream)
        };
        let mime = if stream {
            "text/event-stream"
        } else {
            "application/json"
        };
        gateway.provide([Step::Head(200, mime)]);
        if stream {
            gateway.provide((0..COMMENT_COUNT).map(|_| Step::Chunk(&COMMENT)));
        }
        gateway.provide(chunks.iter().copied().map(Step::Chunk));
        gateway.provide([Step::End]);
        let response = turn.await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], mime);
        let actual = response.bytes().await.unwrap();
        let tail = chunks.concat();
        assert!(actual.ends_with(tail.as_bytes()));
        assert_eq!(
            actual.len(),
            tail.len()
                + if stream {
                    COMMENT_COUNT * COMMENT.len()
                } else {
                    0
                }
        );
        let call = gateway.call().await;
        assert_eq!(call["terminal"], "release_authorized");
        assert!(call["release_decision_ms"].is_null());
        assert!(call["release_authorized_ms"].is_number());
        assert_eq!(gateway.release_checks(), 0);
        assert_eq!(gateway.core.checks.lock().unwrap().len(), 1);
        assert_eq!(gateway.sent.lock().unwrap().len(), 1);
        assert_prefix_capture(&gateway, "forwarded");
        assert_accounting(&gateway).await;
    }
}
