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

//! Codex Responses transport. Only a completed response on this exact socket
//! can replace already-admitted history. The executor remains the retry owner.

use crate::codex_delta::{self, Previous, Shape};
use crate::{SendIndeterminateReason, TransportObservation};
use bytes::Bytes;
use futures_util::{stream, SinkExt, StreamExt};
use reqwest::{header, Body, Client, Request, Response};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_tungstenite::{
    tungstenite::{
        handshake::{client::generate_key, derive_accept_key},
        http,
        protocol::{Role, WebSocketConfig},
        Message,
    },
    WebSocketStream,
};

const STATE: &str = "x-codex-turn-state";
const TASK: &str = "x-codex-turn-metadata";
const MAX_IDLE: usize = 32;
const UPGRADE_WAIT: Duration = Duration::from_secs(15);
const QUIET: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(10 * 60);
const MAX_AGE: Duration = Duration::from_secs(55 * 60);
const ROUTE_AGE: Duration = Duration::from_secs(2 * 60 * 60);
const MAX_ROUTES: usize = 4096;
type Key = [u8; 32];
type Socket = WebSocketStream<reqwest::Upgraded>;

#[derive(Clone)]
pub(crate) struct Codex {
    enabled: bool,
    pool: Arc<Mutex<Pool>>,
}

impl std::fmt::Debug for Codex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Codex")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Pool {
    idle: HashMap<Key, Idle>,
    routes: HashMap<Key, (Instant, header::HeaderValue)>,
    // The subscription adapter has a single, pinned provider endpoint.
    refused: Option<Instant>,
}

struct Idle {
    since: Instant,
    take: oneshot::Sender<oneshot::Sender<Connection>>,
}

struct Connection {
    socket: Socket,
    opened: Instant,
    previous: Option<Previous>,
}

impl Connection {
    // TCP keepalives can end at a local proxy. A WebSocket ping crosses the
    // tunnel, but neither a ping nor a pong counts as a model event. The
    // caller still owns the first-event, read-idle and pool expiry deadlines.
    async fn read_frame(&mut self) -> Result<Message, SendIndeterminateReason> {
        use SendIndeterminateReason::LostAfterHandoff;
        loop {
            match tokio::time::timeout(QUIET, self.socket.next()).await {
                Ok(Some(Ok(frame))) => return Ok(frame),
                Ok(_) => return Err(LostAfterHandoff),
                Err(_) => self
                    .socket
                    .send(Message::Ping(Bytes::new()))
                    .await
                    .map_err(|_| LostAfterHandoff)?,
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Route {
    codex: Codex,
    conversation: Key,
    turn: Option<Key>,
}

fn header_str<'a>(req: &'a Request, key: &str) -> Option<&'a str> {
    req.headers()
        .get(key)?
        .to_str()
        .ok()
        .filter(|v| !v.is_empty())
}

fn digest(fields: &[&[u8]]) -> Key {
    let mut hash = Sha256::new();
    for field in fields {
        hash.update(field.len().to_be_bytes());
        hash.update(field);
    }
    hash.finalize().into()
}

impl Codex {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            pool: Arc::default(),
        }
    }
    pub(crate) fn reset(&mut self) {
        self.pool = Arc::default();
    }

    fn lock(&self) -> MutexGuard<'_, Pool> {
        self.pool.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn route(&self, req: &mut Request, scope: &str) -> Option<Route> {
        let session = header_str(req, "session-id").unwrap_or_default();
        let thread = header_str(req, "thread-id").unwrap_or_default();
        if session.is_empty() && thread.is_empty() {
            return None;
        }
        let conversation = digest(&[
            req.url().as_str().as_bytes(),
            scope.as_bytes(),
            header_str(req, "authorization")?.as_bytes(),
            header_str(req, "chatgpt-account-id")?.as_bytes(),
            session.as_bytes(),
            thread.as_bytes(),
        ]);
        let turn = header_str(req, TASK)
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| Some(digest(&[&conversation, v["turn_id"].as_str()?.as_bytes()])));
        req.headers_mut().remove(STATE);
        if let Some(id) = turn {
            if let Some((used, state)) = self.lock().routes.get_mut(&id) {
                if used.elapsed() < ROUTE_AGE {
                    *used = Instant::now();
                    req.headers_mut().insert(STATE, state.clone());
                }
            }
        }
        Some(Route {
            codex: self.clone(),
            conversation,
            turn,
        })
    }
}

impl Route {
    pub(crate) fn remember(&self, value: Option<&header::HeaderValue>) {
        let (Some(turn), Some(value)) = (self.turn, value) else {
            return;
        };
        if value.is_empty() || value.len() > 8192 || value.to_str().is_err() {
            return;
        }
        let mut pool = self.codex.lock();
        if pool.routes.len() >= MAX_ROUTES && !pool.routes.contains_key(&turn) {
            pool.routes
                .retain(|_, (used, _)| used.elapsed() < ROUTE_AGE);
            if pool.routes.len() >= MAX_ROUTES {
                if let Some(old) = pool
                    .routes
                    .iter()
                    .min_by_key(|(_, (t, _))| *t)
                    .map(|(k, _)| *k)
                {
                    pool.routes.remove(&old);
                }
            }
        }
        // Like the native client's OnceLock, the first state for a turn wins.
        if pool
            .routes
            .get(&turn)
            .is_none_or(|(used, _)| used.elapsed() >= ROUTE_AGE)
        {
            pool.routes.insert(turn, (Instant::now(), value.clone()));
        }
    }

    // While idle, service ping/close frames and drop the socket on expiry, eviction
    // or shutdown. No model request, delivery permit, or response body is retained.
    fn park(&self, mut conn: Connection) {
        let expires = (conn.opened + MAX_AGE).min(Instant::now() + IDLE);
        if expires <= Instant::now() {
            return;
        }
        let (take, mut requested) = oneshot::channel::<oneshot::Sender<Connection>>();
        let mut pool = self.codex.lock();
        pool.idle.retain(|_, v| !v.take.is_closed());
        pool.idle.insert(
            self.conversation,
            Idle {
                since: Instant::now(),
                take,
            },
        );
        if pool.idle.len() > MAX_IDLE {
            if let Some(oldest) = pool
                .idle
                .iter()
                .min_by_key(|(_, v)| v.since)
                .map(|(k, _)| *k)
            {
                pool.idle.remove(&oldest);
            }
        }
        drop(pool);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(expires) => break,
                    frame = conn.read_frame() => match frame {
                        Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                        Ok(Message::Text(text)) if is_trailing_control(&text) => continue,
                        _ => break,
                    },
                    result = &mut requested => {
                        if let Ok(tx) = result { let _ = tx.send(conn); }
                        break;
                    }
                }
            }
        });
    }

    async fn take(&self) -> Option<Connection> {
        let idle = self.codex.lock().idle.remove(&self.conversation)?;
        let (tx, rx) = oneshot::channel();
        idle.take.send(tx).ok()?;
        rx.await.ok()
    }

    /// Reuse the real HTTP client for CONNECT, TLS, target and proxy selection.
    /// No prompt bytes accompany this GET. Only a verified 101 can carry a model frame.
    async fn probe(client: &Client, req: &Request) -> Option<(Response, String)> {
        let key = generate_key();
        let mut upgrade = client
            .get(req.url().clone())
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, &key)
            .header("openai-beta", "responses_websockets=2026-02-06");
        for name in [
            "authorization",
            "chatgpt-account-id",
            "session-id",
            "thread-id",
        ] {
            if let Some(value) = req.headers().get(name) {
                upgrade = upgrade.header(name, value);
            }
        }
        let response = tokio::time::timeout(UPGRADE_WAIT, upgrade.send())
            .await
            .ok()?
            .ok()?;
        Some((response, key))
    }

    async fn open(
        &self,
        client: &Client,
        req: &Request,
    ) -> Option<(Connection, Option<header::HeaderValue>)> {
        // If the body-free GET never received headers, try one fresh connection
        // before falling back to a full POST. A refusal or invalid 101 is final.
        // This path cannot be entered again after writing a model frame.
        let (response, key) = match Self::probe(client, req).await {
            Some(upgrade) => upgrade,
            None => Self::probe(client, req).await?,
        };
        if response.status() != 101 {
            if matches!(
                response.status().as_u16(),
                400 | 403 | 404 | 405 | 426 | 501
            ) {
                self.codex.lock().refused = Some(Instant::now());
            }
            return None;
        }
        let headers = response.headers();
        if !headers
            .get(header::UPGRADE)?
            .as_bytes()
            .eq_ignore_ascii_case(b"websocket")
            || !headers
                .get(header::CONNECTION)?
                .to_str()
                .ok()?
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("upgrade"))
            || headers.get(header::SEC_WEBSOCKET_ACCEPT)?.as_bytes()
                != derive_accept_key(key.as_bytes()).as_bytes()
            || headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
            || headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
        {
            return None;
        }
        let state = headers
            .get(STATE)
            .filter(|v| !v.is_empty() && v.len() <= 8192)
            .cloned();
        let io = response.upgrade().await.ok()?;
        self.remember(state.as_ref());
        // Only delegated responses reach this path. Do not impose a separate limit
        // on a completed event that can legitimately contain a large output.
        let config = WebSocketConfig::default()
            .max_frame_size(None)
            .max_message_size(None);
        let socket = WebSocketStream::from_raw_socket(io, Role::Client, Some(config)).await;
        Some((
            Connection {
                socket,
                opened: Instant::now(),
                previous: None,
            },
            state,
        ))
    }

    /// None means the HTTP request can still be used. After the first write is
    /// attempted every failure is indeterminate; never replay it over HTTP.
    pub(crate) async fn start(
        &self,
        client: &Client,
        req: &Request,
        observation: &mut TransportObservation,
    ) -> Result<Option<Response>, SendIndeterminateReason> {
        if !self.codex.enabled
            || self
                .codex
                .lock()
                .refused
                .is_some_and(|when| when.elapsed() < IDLE)
        {
            return Ok(None);
        }
        let Some(fields) = req
            .body()
            .and_then(Body::as_bytes)
            .and_then(codex_delta::fields)
        else {
            return Ok(None);
        };
        let (mut conn, handshake_state) = match self.take().await {
            Some(kept) => (kept, None),
            None => match tokio::time::timeout(UPGRADE_WAIT * 2, self.open(client, req)).await {
                Ok(Some(opened)) => opened,
                _ => return Ok(None),
            },
        };
        // The handshake itself may establish the turn state for the first create.
        // A previously issued state for this turn still takes precedence.
        let state = header_str(req, STATE).or_else(|| handshake_state.as_ref()?.to_str().ok());
        let Some((frame, shape)) =
            codex_delta::prepare(fields, conn.previous.take().as_ref(), state)
        else {
            return Ok(None);
        };
        observation.request_body_bytes = Some(frame.len() as u64);
        conn.socket
            .send(Message::text(frame))
            .await
            .map_err(|_| SendIndeterminateReason::LostAfterHandoff)?;
        let exchange = Exchange {
            route: self.clone(),
            conn,
            shape,
        };
        exchange.response().await.map(Some)
    }
}

struct Exchange {
    route: Route,
    conn: Connection,
    shape: Shape,
}

fn is_trailing_control(text: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Event<'a> {
        r#type: &'a str,
    }
    serde_json::from_str::<Event>(text).is_ok_and(|event| {
        matches!(
            event.r#type,
            "codex.rate_limits" | "responsesapi.websocket_timing"
        )
    })
}

impl Exchange {
    async fn event(&mut self) -> Result<Value, SendIndeterminateReason> {
        use SendIndeterminateReason::LostAfterHandoff;
        loop {
            let text = match self.conn.read_frame().await? {
                Message::Text(text) => text,
                Message::Ping(_) | Message::Pong(_) => continue,
                _ => return Err(LostAfterHandoff),
            };
            let mut event: Value = serde_json::from_str(&text).map_err(|_| LostAfterHandoff)?;
            match event["type"].as_str().ok_or(LostAfterHandoff)? {
                "response.metadata" | "codex.response.metadata" => {
                    let state = event["headers"].as_object().and_then(|headers| {
                        let (_, val) = headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(STATE))?;
                        val.as_str().or_else(|| val[0].as_str())?.parse().ok()
                    });
                    self.route.remember(state.as_ref());
                }
                "codex.rate_limits" | "responsesapi.websocket_timing" => {}
                "error" => {
                    // Provider error envelopes can contain private response headers at
                    // either level, including when an SSE body has already started.
                    if let Some(outer) = event.as_object_mut() {
                        outer.remove("headers");
                        if let Some(inner) = outer.get_mut("error").and_then(Value::as_object_mut) {
                            inner.remove("headers");
                        }
                    }
                    return Ok(event);
                }
                _ => return Ok(event),
            }
        }
    }

    // Feed a single SSE stream through the HTTP path's assembly, capture, usage
    // and delivery logic. The terminal event ends the body, not the connection.
    async fn response(mut self) -> Result<Response, SendIndeterminateReason> {
        let mut first = self.event().await?;
        if first["type"] == "error" {
            let status = first
                .get("status")
                .or_else(|| first.get("status_code"))
                .and_then(Value::as_u64)
                .filter(|n| (400..=599).contains(n))
                .unwrap_or(502);
            let body = serde_json::json!({"error":first["error"].take()});
            return http::Response::builder()
                .status(status as u16)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .map(Into::into)
                .map_err(|_| SendIndeterminateReason::LostAfterHandoff);
        }
        let stream =
            stream::try_unfold((Some(self), Some(first)), |(exchange, first)| async move {
                let Some(mut exchange) = exchange else {
                    return Ok::<_, SendIndeterminateReason>(None);
                };
                let event = match first {
                    Some(event) => event,
                    None => exchange.event().await?,
                };
                let kind = event["type"]
                    .as_str()
                    .ok_or(SendIndeterminateReason::LostAfterHandoff)?;
                if !kind
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                {
                    return Err(SendIndeterminateReason::LostAfterHandoff);
                }
                let chunk = Bytes::from(format!("event: {kind}\ndata: {event}\n\n"));
                let next = match kind {
                    "response.completed" => {
                        exchange.conn.previous = exchange.shape.finish(&event["response"]);
                        exchange.route.park(exchange.conn);
                        None
                    }
                    "response.failed" | "response.incomplete" | "error" => None,
                    _ => {
                        if kind == "response.output_item.done" {
                            exchange.shape.observe(&event);
                        }
                        Some(exchange)
                    }
                };
                Ok(Some((chunk, (next, None))))
            });
        http::Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::wrap_stream(stream))
            .map(Into::into)
            .map_err(|_| SendIndeterminateReason::LostAfterHandoff)
    }
}
