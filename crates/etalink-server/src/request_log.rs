//! One log span per request, and a note for a request dropped unanswered.
//!
//! Every log line written while a request is handled carries the span's
//! fields, so a failure deep in the store says which request met it:
//!
//! ```text
//! ERROR request{id=42 listener="private" method=POST route="/v1/uploads/{upload_id}/finalize"}:store{op="finalize_upload"}: metadata database error kind="database" code="5" name="SQLITE_BUSY"
//! ```
//!
//! The fields are a counter, the listener, the method, and the route template.
//! The request path, query, and headers stay out: they carry identifiers and
//! may carry secrets, and the contract restricts logs to identifiers and codes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::extract::{MatchedPath, Request};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use tracing::Instrument;

/// Numbers the requests of this process, across both listeners.
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

/// Opens the span of a request to the private listener.
pub(crate) async fn private(request: Request, next: Next) -> Response {
    traced("private", request, next).await
}

/// Opens the span of a request to the public listener.
pub(crate) async fn public(request: Request, next: Next) -> Response {
    traced("public", request, next).await
}

async fn traced(listener: &'static str, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    // At the error level, so that no log filter that shows a failure hides
    // the request it belongs to.
    let span = tracing::error_span!(
        "request",
        id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed),
        listener,
        method = %method,
        route = tracing::field::Empty,
    );
    let mut unanswered = Unanswered {
        span: span.clone(),
        reads_only: matches!(method, Method::GET | Method::HEAD | Method::OPTIONS),
        started: Instant::now(),
        armed: true,
    };
    let response = next.run(request).instrument(span).await;
    unanswered.armed = false;
    response
}

/// Records the matched route template in the request's span.
///
/// It runs inside the router that owns the routes, where the template is
/// known. A request that matches no route keeps the field empty.
pub(crate) async fn record_route(request: Request, next: Next) -> Response {
    if let Some(matched) = request.extensions().get::<MatchedPath>() {
        tracing::Span::current().record("route", matched.as_str());
    }
    next.run(request).await
}

/// Logs a request that is dropped before its handler answered.
///
/// The server drops a request's task when the client disconnects. Nothing else
/// records that: no response is built, so no status is logged. A dropped
/// request that changes state is worth a line at the default level; a dropped
/// read is routine, since browsers cancel them freely.
struct Unanswered {
    span: tracing::Span,
    reads_only: bool,
    started: Instant,
    armed: bool,
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _entered = self.span.enter();
        let elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if self.reads_only {
            tracing::debug!(elapsed_ms, "request dropped before a response");
        } else {
            tracing::info!(elapsed_ms, "request dropped before a response");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Body;
    use axum::routing::{get, post};
    use tower::ServiceExt;
    use tracing_subscriber::fmt::MakeWriter;

    use super::*;

    /// Collects what the log subscriber writes.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Captured {
        type Writer = Self;

        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    /// Routes as the listeners build them: the span outside, the route inside.
    fn router() -> Router {
        let routes = Router::new()
            .route(
                "/v1/uploads/{upload_id}/finalize",
                post(std::future::pending::<()>),
            )
            .route(
                "/v1/artifacts/{artifact_id}",
                get(std::future::pending::<()>),
            )
            .route(
                "/v1/failing/{id}",
                get(|| async { tracing::error!("a failure deep in a handler") }),
            )
            .layer(axum::middleware::from_fn(record_route));
        Router::new()
            .fallback_service(routes)
            .layer(axum::middleware::from_fn(private))
    }

    fn request(method: Method, path: &str) -> Request {
        Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap()
    }

    /// Runs `scenario` and returns the log it wrote, at `level` and above.
    async fn logged<F: Future<Output = ()>>(level: tracing::Level, scenario: F) -> String {
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(level)
            .with_ansi(false)
            .with_writer(captured.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        scenario.await;
        drop(guard);
        captured.text()
    }

    /// Polls a request until its handler waits, then drops it, as the server
    /// does when the client disconnects.
    async fn dropped(method: Method, path: &str) {
        let mut answer = std::pin::pin!(router().oneshot(request(method, path)));
        let mut polls = 0;
        std::future::poll_fn(|context| {
            polls += 1;
            if polls > 8 {
                return std::task::Poll::Ready(());
            }
            assert!(
                answer.as_mut().poll(context).is_pending(),
                "the handler answered"
            );
            context.waker().wake_by_ref();
            std::task::Poll::Pending
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_write_is_logged_with_its_route_and_not_its_path() {
        let log = logged(
            tracing::Level::INFO,
            dropped(
                Method::POST,
                "/v1/uploads/upl_secretlooking/finalize?token=hidden",
            ),
        )
        .await;
        assert!(log.contains("request dropped before a response"), "{log}");
        assert!(log.contains("listener=\"private\""), "{log}");
        assert!(log.contains("method=POST"), "{log}");
        assert!(
            log.contains("route=\"/v1/uploads/{upload_id}/finalize\""),
            "{log}"
        );
        assert!(!log.contains("upl_secretlooking"), "{log}");
        assert!(!log.contains("hidden"), "{log}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_read_is_logged_only_for_debugging() {
        let quiet = logged(
            tracing::Level::INFO,
            dropped(Method::GET, "/v1/artifacts/art_1"),
        )
        .await;
        assert_eq!(quiet, "");
        let verbose = logged(
            tracing::Level::DEBUG,
            dropped(Method::GET, "/v1/artifacts/art_1"),
        )
        .await;
        assert!(
            verbose.contains("request dropped before a response"),
            "{verbose}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_answered_request_is_not_reported_as_dropped_and_its_logs_name_it() {
        // At the error level alone, the failure still carries its request.
        let log = logged(tracing::Level::ERROR, async {
            let answer = router()
                .oneshot(request(Method::GET, "/v1/failing/42"))
                .await
                .unwrap();
            assert!(answer.status().is_success());
        })
        .await;
        assert!(log.contains("a failure deep in a handler"), "{log}");
        assert!(log.contains("method=GET"), "{log}");
        assert!(log.contains("route=\"/v1/failing/{id}\""), "{log}");
        assert!(!log.contains("dropped"), "{log}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn requests_are_numbered_apart() {
        let log = logged(tracing::Level::INFO, async {
            dropped(Method::POST, "/v1/uploads/a/finalize").await;
            dropped(Method::POST, "/v1/uploads/b/finalize").await;
        })
        .await;
        let ids: Vec<&str> = log
            .lines()
            .filter_map(|line| line.split("id=").nth(1)?.split(' ').next())
            .collect();
        assert_eq!(ids.len(), 2, "{log}");
        assert_ne!(ids[0], ids[1], "{log}");
    }
}
