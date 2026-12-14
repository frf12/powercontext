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

use futures_util::{SinkExt, StreamExt};
use pc_gateway_transport::{
    AdmittedSend, ReqwestTransport, ResponseHandling, SendOutcome, Transport, TransportObservation,
};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

fn transport() -> ReqwestTransport {
    ReqwestTransport::new(Duration::from_secs(3))
        .with_proxy(None)
        .with_subscription_responses_sse(true)
        .with_codex_websocket(true)
}

fn request(listener: &TcpListener, turn: &str) -> AdmittedSend {
    AdmittedSend {
        binding: "admitted".into(),
        payload: json!({"model":"m","store":false,"stream":true,"input":[
            {"role":"user","content":"hello"}
        ]})
        .to_string()
        .into(),
        target_url: format!(
            "http://{}/backend-api/codex/responses",
            listener.local_addr().unwrap()
        ),
        headers: vec![
            ("authorization".into(), "Bearer fake".into()),
            ("chatgpt-account-id".into(), "test-account".into()),
            ("session-id".into(), "session".into()),
            ("thread-id".into(), "thread".into()),
            (
                "x-codex-turn-metadata".into(),
                json!({"turn_id":turn}).to_string(),
            ),
        ],
        stream: true,
        live: None,
    }
}

async fn send(client: &ReqwestTransport, req: AdmittedSend, scope: &str) -> SendOutcome {
    client
        .send_admitted(
            req,
            &mut TransportObservation::default(),
            ResponseHandling {
                responses: true,
                gateway_managed: true,
                continuation_scope: Some(scope.to_owned()),
            },
        )
        .await
}

async fn read_headers(listener: &TcpListener) -> (String, BufReader<TcpStream>) {
    let (peer, _) = listener.accept().await.unwrap();
    let mut peer = BufReader::new(peer);
    let mut h = String::new();
    while !h.ends_with("\r\n\r\n") {
        assert!(peer.read_line(&mut h).await.unwrap() > 0);
    }
    (h, peer)
}

const END: &str = r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}],"usage":{"input_tokens":28,"output_tokens":3,"input_tokens_details":{"cached_tokens":12}}}}"#;

#[tokio::test]
async fn broken_upgrade_recovers_before_the_only_create() {
    for stall in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = ReqwestTransport::default()
            .with_proxy(None)
            .with_subscription_responses_sse(true)
            .with_codex_websocket(true);
        let provider = async {
            let (head, mut peer) = read_headers(&listener).await;
            assert!(head.starts_with("GET "));
            assert!(!head.to_ascii_lowercase().contains("content-length:"));
            if stall {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(16)).await;
                tokio::time::resume();
                assert_eq!(peer.read(&mut [0u8; 1]).await.unwrap(), 0);
            }
            drop(peer);
            // A transport break before the upgrade response must not force a
            // full POST on the new connection. Only a valid upgrade gets input.
            let (peer, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(peer).await.unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let body: Value = serde_json::from_slice(&frame.into_data()).unwrap();
            assert_eq!(body["type"], "response.create");
            assert_eq!(body["input"][0]["content"], "hello");
            ws.send(Message::text(END)).await.unwrap();
        };
        let (_, result) = tokio::time::timeout(Duration::from_secs(40), async {
            tokio::join!(provider, send(&client, request(&listener, "one"), "scope"))
        })
        .await
        .unwrap();
        assert!(matches!(result, SendOutcome::Delivered(_)));
    }
}

#[tokio::test]
async fn repeated_upgrade_transport_failure_uses_one_http_post() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = transport();
    let provider = async {
        for _ in 0..2 {
            let (head, peer) = read_headers(&listener).await;
            assert!(head.starts_with("GET "));
            drop(peer);
        }
        let (head, mut peer) = read_headers(&listener).await;
        assert!(head.starts_with("POST "));
        let expected = request(&listener, "one").payload;
        let mut body = vec![0; expected.len()];
        peer.read_exact(&mut body).await.unwrap();
        assert_eq!(body, expected);
        // Losing the POST after the upload must never start a new handshake.
        drop(peer);
    };
    let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(provider, send(&client, request(&listener, "one"), "scope"))
    })
    .await
    .unwrap();
    assert!(matches!(result, SendOutcome::Indeterminate(_)));
    assert!(
        tokio::time::timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn upgrade_refusal_uses_full_http_and_routes_only_the_same_task() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = transport();
    let provider = async {
        let (head, mut peer) = read_headers(&listener).await;
        assert!(head.starts_with("GET /backend-api/codex/responses HTTP/1.1"));
        assert!(head.contains("responses_websockets=2026-02-06"));
        peer.write_all(b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        drop(peer);
        for (i, expected) in [false, true, false, false].iter().enumerate() {
            let (head, mut peer) = read_headers(&listener).await;
            assert!(head.starts_with("POST "));
            assert_eq!(head.contains("x-codex-turn-state: sticky"), *expected);
            let mut body = vec![0; request(&listener, "ignored").payload.len()];
            peer.read_exact(&mut body).await.unwrap();
            assert_eq!(body, request(&listener, "ignored").payload);
            let state = if i == 0 {
                "X-Codex-Turn-State: sticky\r\n"
            } else {
                ""
            };
            let data = format!("data: {END}\n\n");
            peer.write_all(format!("HTTP/1.1 200 OK\r\n{state}Content-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{data}",data.len()).as_bytes()).await.unwrap();
        }
    };
    let calls = async {
        for (turn, scope) in [("t", "a"), ("t", "a"), ("new", "a"), ("t", "b")] {
            assert!(matches!(
                send(&client, request(&listener, turn), scope).await,
                SendOutcome::Delivered(_)
            ));
        }
    };
    tokio::join!(provider, calls);
}

#[tokio::test]
async fn after_create_disconnect_never_resends_and_error_status_is_preserved() {
    for error in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = transport();
        let provider = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(socket).await.unwrap();
            let msg = ws.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&msg.into_data()).unwrap()["type"],
                "response.create"
            );
            if error {
                ws.send(Message::text(r#"{"type":"error","status":429,"headers":{"x-codex-turn-state":"private"},"error":{"code":"rate_limit_exceeded","headers":{"X-Codex-Turn-State":"secret"}}}"#)).await.unwrap();
            }
        };
        let (_, result) = tokio::join!(provider, send(&client, request(&listener, "one"), "scope"));
        if error {
            let SendOutcome::Delivered(resp) = result else {
                panic!("missing upstream error")
            };
            assert_eq!(resp.status, 429);
            assert_eq!(
                serde_json::from_slice::<Value>(&resp.body).unwrap(),
                json!({"error":{"code":"rate_limit_exceeded"}})
            );
        } else {
            assert!(matches!(
                result,
                SendOutcome::Indeterminate(_) | SendOutcome::IncompleteResponse { .. }
            ));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(40), listener.accept())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn event_routing_and_connection_are_isolated_and_closed_sockets_never_supply_an_id() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = transport();
    let mut second = request(&listener, "one");
    let mut body: Value = serde_json::from_slice(&second.payload).unwrap();
    let completed: Value = serde_json::from_str(END).unwrap();
    body["input"].as_array_mut().unwrap().extend([
        completed["response"]["output"][0].clone(),
        json!({"role":"user","content":"again"}),
    ]);
    second.payload = body.to_string().into();
    let (ready, mut proceed) = tokio::sync::mpsc::channel(1);
    let provider = async {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(tcp).await.unwrap();
        ws.next().await.unwrap().unwrap();
        ws.send(Message::text(r#"{"type":"response.metadata","headers":{"X-Codex-Turn-State":["sticky"],"other":"private"}}"#)).await.unwrap();
        ws.send(Message::text(END)).await.unwrap();
        // Providers sometimes report limits or timing just after the terminal.
        ws.send(Message::text(r#"{"type":"codex.rate_limits"}"#))
            .await
            .unwrap();
        ws.send(Message::Ping(bytes::Bytes::from_static(b"ping")))
            .await
            .unwrap();
        loop {
            let msg = ws.next().await.unwrap().unwrap();
            if msg.is_pong() {
                ready.send(()).await.unwrap();
                continue;
            }
            let frame: Value = serde_json::from_slice(&msg.into_data()).unwrap();
            assert_eq!(frame["client_metadata"]["x-codex-turn-state"], "sticky");
            assert_eq!(frame["previous_response_id"], "resp_1");
            assert_eq!(frame["input"].as_array().unwrap().len(), 1);
            break;
        }
        ws.send(Message::text(END)).await.unwrap();
        ws.close(None).await.unwrap();
        let _ = ws.next().await;
        ready.send(()).await.unwrap();
        for n in 0..4 {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut clean = accept_async(tcp).await.unwrap();
            let frame: Value =
                serde_json::from_slice(&clean.next().await.unwrap().unwrap().into_data()).unwrap();
            assert_eq!(frame["input"].as_array().unwrap().len(), 3);
            assert!(frame.get("previous_response_id").is_none());
            assert_eq!(
                frame["client_metadata"]["x-codex-turn-state"].as_str(),
                (n == 0).then_some("sticky")
            );
            clean.send(Message::text(END)).await.unwrap();
            // Keep the prior socket alive during the next request.
            ws = clean;
        }
        drop(ws);
    };
    let calls = async {
        for n in 0..6 {
            let mut req = if n == 0 {
                request(&listener, "one")
            } else {
                second.clone()
            };
            let scope = if n == 3 { "other" } else { "scope" };
            if n == 4 {
                req.headers[1].1 = "other-account".into();
            }
            if n == 5 {
                req.headers[0].1 = "Bearer rotated".into();
            }
            let response = send(&client, req, scope).await;
            assert!(matches!(response, SendOutcome::Delivered(_)));
            if n <= 1 {
                proceed.recv().await.unwrap();
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(6), async {
        tokio::join!(provider, calls)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn explicit_opt_out_or_missing_delegation_keeps_the_http_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    for (enabled, delegated) in [(false, true), (true, false)] {
        let client = transport().with_codex_websocket(enabled);
        let provider = async {
            let (head, mut peer) = read_headers(&listener).await;
            assert!(head.starts_with("POST "));
            let mut body = vec![0; request(&listener, "t").payload.len()];
            peer.read_exact(&mut body).await.unwrap();
            assert_eq!(body, request(&listener, "t").payload);
            let data = format!("data: {END}\n\n");
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                data.len()
            );
            peer.write_all(header.as_bytes()).await.unwrap();
            peer.write_all(data.as_bytes()).await.unwrap();
        };
        let mut observation = TransportObservation::default();
        let sending = client.send_admitted(
            request(&listener, "t"),
            &mut observation,
            ResponseHandling {
                responses: true,
                gateway_managed: true,
                continuation_scope: delegated.then(|| "scope".into()),
            },
        );
        let (_, response) = tokio::join!(provider, sending);
        assert!(matches!(response, SendOutcome::Delivered(_)));
        assert_eq!(observation.http_status, Some(200));
    }
}

#[tokio::test]
async fn ws_sse_delivers_content_before_completion_and_accounts_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = transport();
    let (live, mut reader) = pc_gateway_transport::LiveOutput::channel();
    let mut req = request(&listener, "task");
    req.live = Some(live);
    let (observed, released) = tokio::sync::oneshot::channel();
    let provider = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        ws.next().await.unwrap().unwrap();
        ws.send(Message::text(
            r#"{"type":"response.output_text.delta","delta":"answer"}"#,
        ))
        .await
        .unwrap();
        released.await.unwrap();
        ws.send(Message::text(END)).await.unwrap();
    };
    let downstream = async {
        let first = reader.next().await.unwrap();
        assert!(String::from_utf8_lossy(&first).contains("answer"));
        assert!(!reader.complete());
        observed.send(()).unwrap();
        let terminal = reader.next().await.unwrap();
        assert_eq!(
            reader.responses_terminal_offset(),
            Some(first.len() + terminal.len())
        );
        assert!(reader.next().await.is_none());
        assert!(reader.complete());
    };
    let (_, _, result) = tokio::join!(provider, downstream, send(&client, req, "scope"));
    let SendOutcome::Delivered(resp) = result else {
        panic!("lost terminal response")
    };
    let expected: Value = serde_json::from_str(END).unwrap();
    assert_eq!(resp.usage.as_ref(), expected["response"].get("usage"));
}

// Advance only while the peer is known to be waiting. Keep real time enabled
// for loopback I/O so Tokio cannot auto-advance past an unread network packet.
async fn quiet_period() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(35)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn quiet_codex_stream_keeps_its_tunnel_and_reuses_the_completed_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = ReqwestTransport::default()
        .with_proxy(None)
        .with_subscription_responses_sse(true)
        .with_codex_websocket(true);
    let (live, mut reader) = pc_gateway_transport::LiveOutput::channel();
    let mut req = request(&listener, "t");
    req.live = Some(live);
    let mut next = request(&listener, "t");
    let mut body: Value = serde_json::from_slice(&next.payload).unwrap();
    let end: Value = serde_json::from_str(END).unwrap();
    body["input"].as_array_mut().unwrap().extend([
        end["response"]["output"][0].clone(),
        json!({"role":"user","content":"again"}),
    ]);
    next.payload = body.to_string().into();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let provider = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        assert!(ws.next().await.unwrap().unwrap().is_text());
        ws.send(Message::text(r#"{"type":"response.created"}"#))
            .await
            .unwrap();
        rx.await.unwrap();
        // A quiet tunnel must see control traffic even while the model is silent.
        for _ in 0..6 {
            quiet_period().await;
            let frame = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("idle tunnel expired without a keepalive")
                .unwrap()
                .unwrap();
            assert!(
                frame.is_ping(),
                "a keepalive must not resend the model request"
            );
            ws.flush().await.unwrap();
            // Synchronize with the reader before simulating another quiet interval.
            ws.send(Message::Ping(bytes::Bytes::from_static(b"probe")))
                .await
                .unwrap();
            assert!(ws.next().await.unwrap().unwrap().is_pong());
        }
        ws.send(Message::text(END)).await.unwrap();
        let follow: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        assert_eq!(follow["previous_response_id"], "resp_1");
        assert_eq!(follow["input"].as_array().unwrap().len(), 1);
        ws.send(Message::text(END)).await.unwrap();
    };
    let downstream = async {
        let first = reader.next().await.unwrap();
        assert!(String::from_utf8_lossy(&first).contains("response.created"));
        tx.send(()).unwrap();
        let last = reader.next().await.unwrap();
        assert!(String::from_utf8_lossy(&last).contains("response.completed"));
        assert!(reader.next().await.is_none());
    };
    let calls = async {
        for turn in [req, next] {
            let SendOutcome::Delivered(resp) = send(&client, turn, "scope").await else {
                panic!("lost response on quiet connection")
            };
            assert_eq!(resp.usage.as_ref(), end["response"].get("usage"));
        }
    };
    tokio::join!(provider, downstream, calls);
}

#[tokio::test]
async fn websocket_control_frames_neither_extend_the_model_deadline_nor_trigger_replay() {
    use pc_gateway_transport::SendIndeterminateReason;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = ReqwestTransport::new(Duration::from_secs(60))
        .with_proxy(None)
        .with_subscription_responses_sse(true)
        .with_codex_websocket(true);
    let (live, mut reader) = pc_gateway_transport::LiveOutput::channel();
    let mut req = request(&listener, "t");
    req.live = Some(live);
    let provider = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        assert!(ws.next().await.unwrap().unwrap().is_text());
        ws.send(Message::text(r#"{"type":"response.created"}"#))
            .await
            .unwrap();
        assert!(reader.next().await.is_some());
        quiet_period().await;
        assert!(ws.next().await.unwrap().unwrap().is_ping());
        ws.flush().await.unwrap();
        ws.send(Message::Ping(bytes::Bytes::from_static(b"probe")))
            .await
            .unwrap();
        assert!(ws.next().await.unwrap().unwrap().is_pong());
        quiet_period().await;
        ws // Keep the connection open until the response deadline fires.
    };
    let combined = async { tokio::join!(provider, send(&client, req, "scope")) };
    let (_ws, result) = tokio::time::timeout(Duration::from_secs(75), combined)
        .await
        .unwrap();
    assert!(
        matches!(
            result,
            SendOutcome::IncompleteResponse {
                reason: SendIndeterminateReason::TimeoutAwaitingResponse,
                response_first_byte_ms: Some(_),
                ..
            }
        ),
        "{result:?}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err()
    );
}
