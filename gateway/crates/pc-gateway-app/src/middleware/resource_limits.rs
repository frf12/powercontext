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

//! 资源限流：请求体上限 + 并发上限（对齐 PC 的 HttpResourceLimitsMiddleware）。
//! 最外层准入——被拒请求不消耗内层任何资源。/healthz 豁免并发限制
//! （编排系统探活不应因业务拥堵被拒）。

use super::{reject, GatewayMiddleware};
use axum::{extract::Request, http::StatusCode, middleware::Next, response::Response};
use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const LARGE_BODY: usize = 1024 * 1024;

struct ByteBudget {
    capacity: usize,
    available: AtomicUsize,
}

struct Reservation {
    budget: Arc<ByteBudget>,
    held: usize,
}

impl Reservation {
    fn try_grow(&mut self, size: usize) -> bool {
        // Larger than the pool but within the per-request cap: run alone.
        let wanted = size.min(self.budget.capacity);
        if size < LARGE_BODY || wanted <= self.held {
            return true;
        }
        let additional = wanted - self.held;
        if self
            .budget
            .available
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |free| {
                free.checked_sub(additional)
            })
            .is_err()
        {
            return false;
        }
        self.held = wanted;
        true
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget
            .available
            .fetch_add(self.held, Ordering::Relaxed);
    }
}

/// Both limits follow the same lifetime, including pending writes and completion work.
pub(crate) struct RequestPermit {
    _slot: OwnedSemaphorePermit,
    _bytes: Option<Arc<Mutex<Reservation>>>,
}

fn budget_exhausted() -> Response {
    reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "model_byte_budget_exhausted",
        "gateway at capacity for concurrent large model requests",
    )
}

/// Count actual bytes before buffering each frame, including requests without Content-Length.
pub(crate) async fn read_model_body(req: Request, limit: usize) -> Result<Bytes, Response> {
    let (parts, body) = req.into_parts();
    let reservation = parts.extensions.get::<Arc<Mutex<Reservation>>>();
    let mut body = http_body_util::Limited::new(body, limit);
    let mut bytes = BytesMut::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|error| {
            let (status, code) = if error.is::<http_body_util::LengthLimitError>() {
                (StatusCode::PAYLOAD_TOO_LARGE, "request_body_too_large")
            } else {
                (StatusCode::BAD_REQUEST, "invalid_body")
            };
            reject(status, code, error.to_string())
        })?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if let Some(reservation) = reservation {
            if !reservation
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .try_grow(bytes.len() + data.len())
            {
                return Err(budget_exhausted());
            }
        }
        bytes.extend_from_slice(&data);
    }
    Ok(bytes.freeze())
}

pub struct ResourceLimits {
    model_body_bytes: usize,
    fallback_body_bytes: usize,
    model_concurrent: Arc<Semaphore>,
    model_budget: Option<Arc<ByteBudget>>,
    fallback_concurrent: Arc<Semaphore>,
    /// 被拒计数（无正文证据）。
    rejected_body: AtomicU64,
    rejected_concurrency: AtomicU64,
}

impl ResourceLimits {
    pub fn new(
        model_body_bytes: usize,
        fallback_body_bytes: usize,
        max_concurrent: usize,
        model_byte_budget: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            model_body_bytes,
            fallback_body_bytes,
            model_concurrent: Arc::new(Semaphore::new(max_concurrent)),
            model_budget: (model_byte_budget > 0).then(|| {
                Arc::new(ByteBudget {
                    capacity: model_byte_budget,
                    available: AtomicUsize::new(model_byte_budget),
                })
            }),
            fallback_concurrent: Arc::new(Semaphore::new(max_concurrent)),
            rejected_body: AtomicU64::new(0),
            rejected_concurrency: AtomicU64::new(0),
        })
    }
}

impl GatewayMiddleware for ResourceLimits {
    fn name(&self) -> &'static str {
        "resource_limits"
    }

    fn handle<'a>(
        &'a self,
        mut req: Request,
        next: Next,
    ) -> Pin<Box<dyn Future<Output = Response> + Send + 'a>> {
        Box::pin(async move {
            let model_route = crate::connection::is_model_route(req.uri().path());
            let body_limit = if model_route {
                self.model_body_bytes
            } else {
                self.fallback_body_bytes
            };
            if model_route && self.fallback_body_bytes == 0 {
                return reject(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "input_capacity_disabled",
                    "PC_GATEWAY_MAX_BODY_BYTES is zero; configure a positive limit and restart",
                );
            }
            if model_route && body_limit == 0 {
                return reject(StatusCode::SERVICE_UNAVAILABLE, "input_capacity_unconfirmed",
                    "Core input capacity could not be confirmed; restart after restoring the contract");
            }
            // 1) 请求体上限：优先用 Content-Length 预检（零拷贝拒绝）。
            let content_length = req
                .headers()
                .get(axum::http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<usize>().ok());
            if let Some(len) = content_length {
                if len > body_limit {
                    self.rejected_body.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(bytes = len, limit = body_limit, "request body rejected");
                    return reject(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "request_body_too_large",
                        format!("body {len} bytes exceeds limit {}", body_limit),
                    );
                }
            }

            // 2) 并发上限：非阻塞获取；占满即拒（不排队——排队会把内存压力换成延迟压力）。
            let is_health = matches!(req.uri().path(), "/healthz" | "/gateway/metrics");
            let slot = if is_health {
                None
            } else {
                let semaphore = if model_route {
                    &self.model_concurrent
                } else {
                    &self.fallback_concurrent
                };
                match semaphore.clone().try_acquire_owned() {
                    Ok(p) => Some(p),
                    Err(_) => {
                        self.rejected_concurrency.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!("concurrency limit reached, rejecting");
                        return reject(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "concurrency_limit",
                            "gateway at max concurrent requests",
                        );
                    }
                }
            };

            let mut reservation = None;
            if let Some(budget) = self.model_budget.as_ref().filter(|_| model_route) {
                let mut bytes = Reservation {
                    budget: budget.clone(),
                    held: 0,
                };
                if !bytes.try_grow(content_length.unwrap_or(0)) {
                    return budget_exhausted();
                }
                let bytes = Arc::new(Mutex::new(bytes));
                req.extensions_mut().insert(bytes.clone());
                reservation = Some(bytes);
            }
            let mut permit = slot.map(|slot| RequestPermit {
                _slot: slot,
                _bytes: reservation,
            });

            // Transfer before polling ingress; Hyper may consume/drop the body
            // while it still owns pending writes. The connection is the owner.
            if model_route {
                if let Some(owner) = req.extensions().get::<crate::connection::ModelConnection>() {
                    if let Some(permit) = permit.take() {
                        owner.hold(permit);
                    }
                }
            }
            let resp = next.run(req).await;
            // P2 review：许可必须绑定到响应 body 的生命周期，不能在头返回时释放。
            // 流式代理（MCP/SSE）的 body 在头之后仍在传输；在头返回时 drop 许可
            // 会让活跃的 SSE 连绕不占并发配额。
            let (parts, body) = resp.into_parts();
            let permit_body = PermitBody::wrap(body, permit);
            axum::response::Response::from_parts(parts, permit_body)
        })
    }
}

/// 包装响应 body，持有并发许可直到 body 完成/失败/断开。
struct PermitBody {
    inner: axum::body::Body,
    _permit: Option<RequestPermit>,
}

impl PermitBody {
    fn wrap(inner: axum::body::Body, permit: Option<RequestPermit>) -> axum::body::Body {
        axum::body::Body::new(Self {
            inner,
            _permit: permit,
        })
    }
}

impl http_body::Body for PermitBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
        // permit 随 self（即 body）的 Drop 释放——body 消费完/连接断开时触发
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, Bytes},
        http::header,
        routing::post,
        Router,
    };
    use tower::ServiceExt;

    const MIB: usize = 1024 * 1024;
    const MODEL: &str = "/gateway/v1/responses";

    fn router() -> Router {
        crate::middleware::apply_chain(
            Router::new()
                .route(
                    MODEL,
                    post(|req: Request| async move {
                        read_model_body(req, 3 * MIB).await.map(|_| StatusCode::OK)
                    }),
                )
                .fallback(|| async { StatusCode::OK }),
            vec![ResourceLimits::new(3 * MIB, 3 * MIB, 16, 2 * MIB)],
        )
    }

    fn request(path: &str, len: usize) -> Request {
        Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_LENGTH, len)
            .body(Body::from(vec![0; len]))
            .unwrap()
    }

    async fn expect_status(app: &Router, req: Request, status: StatusCode) -> Response {
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), status);
        response
    }

    #[tokio::test]
    async fn large_bodies_share_bytes_until_their_owner_finishes() {
        use StatusCode as S;
        let app = router();
        let owner = crate::connection::ModelConnection::default();
        let mut first = request(MODEL, MIB);
        first.extensions_mut().insert(owner.clone());
        expect_status(&app, first, S::OK).await;
        let second = expect_status(&app, request(MODEL, MIB), S::OK).await;
        expect_status(&app, request(MODEL, MIB), S::SERVICE_UNAVAILABLE).await;
        for (path, size) in [(MODEL, MIB - 1), ("/healthz", 0), ("/v1/context", MIB)] {
            expect_status(&app, request(path, size), S::OK).await;
        }
        drop(second);
        expect_status(&app, request(MODEL, MIB + 1), S::SERVICE_UNAVAILABLE).await;
        drop(owner);
        let exclusive = expect_status(&app, request(MODEL, 3 * MIB), S::OK).await;
        expect_status(&app, request(MODEL, MIB), S::SERVICE_UNAVAILABLE).await;
        expect_status(&app, request(MODEL, 3 * MIB + 1), S::PAYLOAD_TOO_LARGE).await;
        drop(exclusive);
        expect_status(&app, request(MODEL, MIB), S::OK).await;
    }

    struct Chunks(tokio::sync::mpsc::UnboundedReceiver<Bytes>);

    impl http_body::Body for Chunks {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
            self.0
                .poll_recv(cx)
                .map(|frame| frame.map(|bytes| Ok(http_body::Frame::data(bytes))))
        }
    }

    fn upload() -> (tokio::sync::mpsc::UnboundedSender<Bytes>, Request) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let req = Request::builder()
            .method("POST")
            .uri(MODEL)
            .body(Body::new(Chunks(rx)))
            .unwrap();
        (tx, req)
    }

    async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
    }

    #[tokio::test]
    async fn declared_size_reserves_before_any_frame_and_cancellation_releases_it() {
        let app = router();
        let (_tx, mut req) = upload();
        req.headers_mut()
            .insert(header::CONTENT_LENGTH, (2 * MIB).into());
        let mut pending = Box::pin(app.clone().oneshot(req));
        assert!(poll_once(pending.as_mut()).await.is_pending());
        expect_status(&app, request(MODEL, MIB), StatusCode::SERVICE_UNAVAILABLE).await;
        drop(pending);
        expect_status(&app, request(MODEL, 2 * MIB), StatusCode::OK).await;
    }

    #[tokio::test]
    async fn chunked_bodies_grow_their_reservation_before_eof() {
        let app = router();
        let (tx, req) = upload();
        let mut pending = Box::pin(app.clone().oneshot(req));
        for (size, expected) in [
            (MIB - 1, StatusCode::OK),
            (1, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            tx.send(vec![0; size].into()).unwrap();
            assert!(poll_once(pending.as_mut()).await.is_pending());
            expect_status(&app, request(MODEL, MIB + 1), expected).await;
        }
        let other = expect_status(&app, request(MODEL, MIB), StatusCode::OK).await;
        tx.send(Bytes::from_static(b"x")).unwrap();
        let denied = poll_once(pending.as_mut()).await;
        assert!(
            matches!(denied, Poll::Ready(Ok(resp)) if resp.status() == StatusCode::SERVICE_UNAVAILABLE)
        );
        drop(other);
        expect_status(&app, request(MODEL, 3 * MIB), StatusCode::OK).await;
    }
}
