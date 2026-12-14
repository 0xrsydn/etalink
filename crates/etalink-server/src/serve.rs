//! The connection loop, with the time limits a slow client meets.
//!
//! `axum::serve` configures no timer, so a client that connects and sends
//! nothing, or stops reading a response, would hold a connection, a task, and
//! possibly a storage stream for as long as it liked. This module serves each
//! connection with two limits from [`Limits`]:
//!
//! - `requestHeadTimeoutSeconds`: the whole request head must arrive within this
//!   time, counted from the moment the server starts to wait for it. That moment
//!   is the accept for the first request and the end of the previous response
//!   for a later one, so the limit also closes an idle connection. `hyper`
//!   enforces it; this module only supplies the timer it needs.
//! - `transferIdleTimeoutSeconds`: a write that the client accepts no byte of
//!   for this long fails, which closes the connection and drops the response
//!   body with its storage stream. See `StalledWriteGuard`.
//!
//! Request bodies are limited where they are read (`body`): an upload by its
//! duration and idle limits, a decoded body by `requestHeadTimeoutSeconds`.
//!
//! A client that keeps reading a response, however slowly, is not cut off: the
//! write limit measures a stall, not a rate.
//!
//! Nothing here logs a request target: a public path is a bearer capability.

use std::future::Future;
use std::io;
use std::pin::{Pin, pin};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{Instant, Sleep};
use tower::ServiceExt;

use etalink_core::Limits;

/// Pause after an accept failure that is not about one connection, for example
/// an exhausted file-descriptor table, so the loop does not spin.
const ACCEPT_RETRY: Duration = Duration::from_secs(1);

/// Serves `app` on `listener` until `shutdown` resolves, then lets open
/// connections finish their current request.
///
/// # Errors
///
/// This function reports no error today; the result leaves room for one.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let head = Duration::from_secs(limits.request_head_timeout_seconds);
    let idle = Duration::from_secs(limits.transfer_idle_timeout_seconds);
    // `stopping` tells every connection to finish; `open` closes once the last
    // connection task has dropped its receiver.
    let (stopping, stop) = watch::channel(false);
    let (open, connection) = watch::channel(());
    let mut shutdown = pin!(shutdown);

    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) if is_connection_error(&error) => continue,
                Err(error) => {
                    tracing::warn!(%error, "cannot accept a connection");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        // A response is written as a head and then a body. With Nagle's
        // algorithm the body of a small response waits for the client to
        // acknowledge the head, and a client that delays acknowledgements
        // holds it for about 40 ms on a busy keep-alive connection.
        if let Err(error) = stream.set_nodelay(true) {
            tracing::trace!(%error, "cannot disable Nagle's algorithm on a connection");
        }
        // Handlers that need the TCP peer (view counts) read it from here.
        let service = TowerToHyperService::new(app.clone().map_request(
            move |mut request: axum::http::Request<hyper::body::Incoming>| {
                request.extensions_mut().insert(ConnectInfo(peer));
                request
            },
        ));
        let mut stop = stop.clone();
        let connection = connection.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(StalledWriteGuard::new(stream, idle));
            let mut builder = http1::Builder::new();
            builder.timer(TokioTimer::new()).header_read_timeout(head);
            let mut served = pin!(builder.serve_connection(io, service));
            let result = tokio::select! {
                result = served.as_mut() => result,
                () = stopped(&mut stop) => {
                    served.as_mut().graceful_shutdown();
                    served.await
                }
            };
            if let Err(error) = result {
                tracing::trace!(%error, "connection ended with an error");
            }
            drop(connection);
        });
    }

    drop(listener);
    let _ = stopping.send(true);
    drop(connection);
    open.closed().await;
    Ok(())
}

/// Resolves once the server is stopping, or the accept loop is gone.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

/// Accept failures that concern one connection, which the client already gave
/// up on; the next accept is tried at once.
fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// A stream whose writes fail once the peer has accepted no byte for `idle`.
///
/// The timer runs only while a write is pending and is cleared by any write
/// that makes progress, so it never fires on a connection that is waiting for a
/// handler or for the next request. Reads pass through untouched.
struct StalledWriteGuard<S> {
    inner: S,
    idle: Duration,
    /// Armed while a write is pending.
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<S> StalledWriteGuard<S> {
    fn new(inner: S, idle: Duration) -> Self {
        Self {
            inner,
            idle,
            stalled: None,
        }
    }

    /// Applies the stall limit to the outcome of one write-side poll.
    fn guard<T>(
        &mut self,
        cx: &mut Context<'_>,
        outcome: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if outcome.is_ready() {
            self.stalled = None;
            return outcome;
        }
        let idle = self.idle;
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(Instant::now() + idle)));
        if stalled.as_mut().poll(cx).is_ready() {
            self.stalled = None;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client accepted no data for transferIdleTimeoutSeconds",
            )));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for StalledWriteGuard<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buffer)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for StalledWriteGuard<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let outcome = Pin::new(&mut this.inner).poll_write(cx, buffer);
        this.guard(cx, outcome)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let outcome = Pin::new(&mut this.inner).poll_write_vectored(cx, buffers);
        this.guard(cx, outcome)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let outcome = Pin::new(&mut this.inner).poll_flush(cx);
        this.guard(cx, outcome)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let outcome = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.guard(cx, outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn a_write_the_peer_never_accepts_fails_after_the_idle_limit() {
        // A one-byte pipe: the second write cannot make progress until the peer
        // reads, and this peer never does.
        let (near, _far) = tokio::io::duplex(1);
        let mut guarded = StalledWriteGuard::new(near, Duration::from_secs(5));
        guarded.write_all(b"a").await.unwrap();

        let started = Instant::now();
        let error = guarded.write_all(b"b").await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(started.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_keeps_reading_slowly_is_not_cut_off() {
        let (near, mut far) = tokio::io::duplex(1);
        let mut guarded = StalledWriteGuard::new(near, Duration::from_secs(5));
        // Each byte is accepted four seconds after the previous one: slower than
        // the limit in total, but never stalled for the whole of it.
        let reader = tokio::spawn(async move {
            let mut received = Vec::new();
            let mut byte = [0_u8; 1];
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_secs(4)).await;
                far.read_exact(&mut byte).await.unwrap();
                received.push(byte[0]);
            }
            received
        });
        guarded.write_all(b"abcd").await.unwrap();
        assert_eq!(reader.await.unwrap(), b"abcd");
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_with_no_pending_write_is_never_timed_out() {
        let (near, mut far) = tokio::io::duplex(8);
        let mut guarded = StalledWriteGuard::new(near, Duration::from_secs(5));
        guarded.write_all(b"a").await.unwrap();
        // Long past the limit with nothing to write: a handler at work, or a
        // connection waiting for its next request.
        tokio::time::sleep(Duration::from_secs(60)).await;
        guarded.write_all(b"b").await.unwrap();
        let mut received = [0_u8; 2];
        far.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"ab");
    }
}
