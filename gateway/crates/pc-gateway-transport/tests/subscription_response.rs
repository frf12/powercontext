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

use pc_gateway_evidence::{UsageEvidence, UsageMapping};
use pc_gateway_transport::{
    AdmittedSend, LiveOutput, ReqwestTransport, ResponseHandling, SendOutcome, Transport,
    TransportObservation,
};
use serde_json::json;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

async fn accept_request(listener: TcpListener) -> TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        let length = socket.read(&mut chunk).await.unwrap();
        assert!(length > 0);
        request.extend_from_slice(&chunk[..length]);
        if request.ends_with(b"{}") {
            return socket;
        }
    }
}

async fn send(body: String, content_type: Option<&str>) -> SendOutcome {
    let content_type = content_type
        .map(|value| format!("Content-Type: {value}\r\n"))
        .unwrap_or_default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let mut socket = accept_request(listener).await;
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\n{content_type}Content-Length: {}\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        for chunk in body.as_bytes().chunks(17) {
            socket.write_all(chunk).await.unwrap();
            tokio::task::yield_now().await;
        }
    });
    let result = ReqwestTransport::default()
        .with_subscription_responses_sse(true)
        .send(AdmittedSend {
            live: None,
            binding: "admission".into(),
            payload: bytes::Bytes::from_static(b"{}"),
            target_url: format!("http://{address}/responses"),
            headers: vec![],
            stream: true,
        })
        .await;
    peer.await.unwrap();
    result
}

#[tokio::test]
async fn subscription_without_content_type_forwards_before_eof_and_counts_a_large_terminal() {
    let first = "event: response.output_text.delta\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"first\"}\r\n\r\n";
    let terminal = json!({
        "id":"resp_live","object":"response","status":"completed",
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"first"}]}],
        "tools":[{"type":"function","name":"lookup","description":"x".repeat(8 * 1024 * 1024)}],
        "usage":{"input_tokens":12345,"input_tokens_details":{"cached_tokens":8192},"output_tokens":317}
    });
    let wire = format!(
        "{first}event: response.completed\r\ndata: {}\r\n\r\n",
        json!({"type":"response.completed","response":terminal})
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (allow_terminal, delivered) = tokio::sync::oneshot::channel();
    let provider = async {
        let mut socket = accept_request(listener).await;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", wire.len());
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(first.as_bytes()).await.unwrap();
        // Neither EOF nor the terminal event is available until the consumer gets the delta.
        delivered.await.unwrap();
        socket
            .write_all(&wire.as_bytes()[first.len()..])
            .await
            .unwrap();
    };
    let (live, mut reply) = LiveOutput::channel();
    let consumer = async {
        let mut bytes = Vec::new();
        while bytes.len() < first.len() {
            bytes.extend_from_slice(&reply.next().await.unwrap());
        }
        assert_eq!(bytes, first.as_bytes());
        assert_eq!(reply.content_type(), Some("text/event-stream"));
        assert!(!reply.complete());
        assert!(reply.responses_terminal_offset().is_none());
        allow_terminal.send(()).unwrap();
        while let Some(chunk) = reply.next().await {
            bytes.extend_from_slice(&chunk);
        }
        assert!(reply.complete());
        assert_eq!(reply.responses_terminal_offset(), Some(wire.len()));
        assert!(bytes == wire.as_bytes());
    };
    let transport =
        ReqwestTransport::new(Duration::from_secs(10)).with_subscription_responses_sse(true);
    let mut observed = TransportObservation::default();
    let sending = transport.send_admitted(
        AdmittedSend {
            live: Some(live),
            binding: "admission".into(),
            payload: bytes::Bytes::from_static(b"{}"),
            target_url: format!("http://{address}/responses"),
            headers: vec![],
            stream: true,
        },
        &mut observed,
        ResponseHandling {
            responses: true,
            gateway_managed: true,
            ..Default::default()
        },
    );
    let (_, _, outcome) = tokio::join!(provider, consumer, sending);
    let SendOutcome::Delivered(raw) = outcome else {
        panic!("subscription response was not available for release checking");
    };
    assert_eq!(raw.content_type, "application/json");
    assert!(serde_json::from_slice::<serde_json::Value>(&raw.body).unwrap() == terminal);
    assert!(raw.upstream_payload.is_none());
    let usage = UsageEvidence::openai(raw.usage.as_ref(), UsageMapping::OpenAiResponses);
    assert_eq!(usage.input.tokens, Some(12345));
    assert_eq!(usage.cache_read.tokens, Some(8192));
    assert_eq!(usage.output.tokens, Some(317));
    assert_eq!(usage.cache_write.tokens, None);
}

#[tokio::test]
async fn buffered_terminal_response_contains_tools_reasoning_and_usage_for_release_check() {
    let response = json!({"id":"r1","object":"response","status":"completed","output":[
        {"type":"reasoning","encrypted_content":"opaque"},
        {"type":"function_call","call_id":"c1","name":"lookup","arguments":"{}"}
    ],"usage":{"input_tokens":10,"output_tokens":3}});
    let body=format!("event: response.created\r\ndata: {{\"type\":\"response.created\",\"response\":{{}}}}\r\n\r\nevent: response.completed\r\ndata: {}\r\n\r\ndata: [DONE]\r\n\r\n",
        json!({"type":"response.completed","response":response}));
    for content_type in [Some("text/event-stream"), None] {
        let SendOutcome::Delivered(raw) = send(body.clone(), content_type).await else {
            panic!("complete Response was lost");
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&raw.body).unwrap(),
            response
        );
        assert_eq!(raw.content_type, "application/json");
        let original = raw.upstream_payload.unwrap();
        assert_eq!(original.content_type, "text/event-stream");
        assert_eq!(original.body, body);
        assert_eq!(
            raw.usage,
            Some(json!({"input_tokens":10,"output_tokens":3}))
        );
    }
}

#[tokio::test]
async fn failed_event_cannot_turn_partial_text_into_a_completed_message() {
    let wire = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":42}}}\n\n"
    );
    let SendOutcome::Delivered(raw) = send(wire.into(), Some("text/event-stream")).await else {
        panic!("failed response lost");
    };
    let body: serde_json::Value = serde_json::from_slice(&raw.body).unwrap();
    assert_eq!(body["status"], "failed");
    assert_eq!(body["output"], json!([]));
    assert_eq!(raw.usage, Some(json!({"input_tokens":42})));
}

#[tokio::test]
async fn missing_or_conflicting_terminal_response_is_indeterminate() {
    for body in [
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n".into(),
        "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n".into(),
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\ndata: {\"type\":\"error\",\"message\":\"late error\"}\n\n".into(),
    ] {
        assert!(matches!(send(body, Some("text/event-stream")).await,SendOutcome::IncompleteResponse { .. }));
    }
}

#[tokio::test]
async fn republic_codex_original_event_vectors_preserve_text_tools_and_reasoning() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tests/fixtures/oauth/upstream/provider-vectors.json");
    let fixture: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for key in ["codex", "codex_tool_roundtrip"] {
        let case = &fixture[key];
        let mut body = String::new();
        for event in case["events"].as_array().unwrap() {
            let data = if event == "[DONE]" {
                "[DONE]".into()
            } else {
                serde_json::to_string(event).unwrap()
            };
            body.push_str(&format!("data: {data}\n\n"));
        }
        let SendOutcome::Delivered(raw) = send(body, Some("text/event-stream")).await else {
            panic!("{key} was lost");
        };
        let response: serde_json::Value = serde_json::from_slice(&raw.body).unwrap();
        if let Some(expected) = case.get("expected_text") {
            assert_eq!(
                response["output"][0]["content"][0]["text"], *expected,
                "{}",
                case["source"]["test"]
            );
            assert_eq!(response["usage"], case["expected_usage"]);
        } else {
            assert_eq!(
                response["output"], case["expected_output"],
                "{}",
                case["source"]["test"]
            );
        }
    }
}

#[tokio::test]
async fn managed_copilot_chat_with_no_mime_forwards_original_events_and_returns_final_json() {
    let wire = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":9,\"prompt_tokens_details\":{\"cached_tokens\":70}}}\n\n",
        "data: [DONE]\n\n",
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let provider = async {
        let mut socket = accept_request(listener).await;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", wire.len());
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(wire.as_bytes()).await.unwrap();
    };
    let (live, mut reply) = LiveOutput::channel();
    let consumer = async {
        let mut bytes = Vec::new();
        while let Some(chunk) = reply.next().await {
            bytes.extend_from_slice(&chunk);
        }
        assert_eq!(bytes, wire.as_bytes());
        assert_eq!(reply.content_type(), Some("text/event-stream"));
        assert!(reply.complete());
        assert!(reply.responses_terminal_offset().is_none());
    };
    let transport = ReqwestTransport::new(Duration::from_secs(10)).with_copilot_chat(true);
    let mut observed = TransportObservation::default();
    let sending = transport.send_admitted(
        AdmittedSend {
            live: Some(live),
            binding: "admission".into(),
            payload: bytes::Bytes::from_static(b"{}"),
            target_url: format!("http://{address}/chat/completions"),
            headers: vec![],
            stream: true,
        },
        &mut observed,
        ResponseHandling {
            responses: false,
            gateway_managed: true,
            ..Default::default()
        },
    );
    let (_, _, outcome) = tokio::join!(provider, consumer, sending);
    let SendOutcome::Delivered(raw) = outcome else {
        panic!("lost complete chat");
    };
    assert_eq!(raw.content_type, "application/json");
    assert!(raw.upstream_payload.is_none());
    let body: serde_json::Value = serde_json::from_slice(&raw.body).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "hi");
    let usage = UsageEvidence::openai(raw.usage.as_ref(), UsageMapping::OpenAiChat);
    assert_eq!(usage.input.tokens, Some(100));
    assert_eq!(usage.output.tokens, Some(9));
    assert_eq!(usage.cache_read.tokens, Some(70));
}
