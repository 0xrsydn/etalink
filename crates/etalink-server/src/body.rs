//! Bounded request-body handling and the upload transfer deadline.
//!
//! Three rules are implemented here, and all three are enforced while bytes
//! arrive rather than from a declared header:
//!
//! - A JSON request body is read into memory only up to a bound derived from the
//!   configured limits. The bound exists because the bundle description is the
//!   one body this build decodes as a whole; file bytes are never buffered.
//! - `Content-Length` is used as an early rejection hint and for nothing else. A
//!   client that understates, overstates, or omits it changes no outcome,
//!   because every transfer is counted as it is read.
//! - An upload transfer stops at `maxUploadDurationSeconds`, and earlier when no
//!   chunk arrives for `transferIdleTimeoutSeconds`. Both are armed on the timer
//!   wheel, so a client that stalls without sending a byte is still cut off, and
//!   the storage adapter sees a typed error instead of being abandoned
//!   mid-write.
//! - A body the server decodes as a whole, or requires to be empty, must arrive
//!   within `requestHeadTimeoutSeconds`.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use axum::http::{HeaderMap, header};
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use tokio::time::{Instant, Sleep};

use etalink_core::{Error, Limits};
use etalink_store::{ByteStream, STREAM_CHUNK_BYTES};

/// The declared request body length, when the request carries a usable one.
///
/// Returns [`Error::InvalidRequest`] for an unparseable value or for two
/// `Content-Length` values that disagree. The result is a hint for early
/// rejection only; [`read_bounded`] counts what actually arrives.
pub(crate) fn declared_body_bytes(headers: &HeaderMap) -> Result<Option<u64>, Error> {
    let mut values = headers.get_all(header::CONTENT_LENGTH).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let declared = parse_content_length(value.to_str().map_err(|_| malformed_length())?)?;
    for value in values {
        let other = parse_content_length(value.to_str().map_err(|_| malformed_length())?)?;
        if other != declared {
            return Err(malformed_length());
        }
    }
    Ok(Some(declared))
}

fn parse_content_length(text: &str) -> Result<u64, Error> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(malformed_length());
    }
    text.parse::<u64>().map_err(|_| malformed_length())
}

fn malformed_length() -> Error {
    Error::InvalidRequest("Content-Length must be a single non-negative integer".to_owned())
}

/// Reads a request body into memory, failing once it exceeds `limit` bytes or
/// has not arrived within `requestHeadTimeoutSeconds`.
///
/// Use only for the bounded JSON request bodies this build decodes. File and
/// bundle bytes are streamed to storage instead.
pub(crate) async fn read_bounded(
    headers: &HeaderMap,
    body: Body,
    limit: u64,
    limits: &Limits,
) -> Result<Bytes, Error> {
    if declared_body_bytes(headers)?.is_some_and(|declared| declared > limit) {
        return Err(body_too_large(limit));
    }
    within_request_deadline(limits, async {
        let mut stream = body.into_data_stream();
        let mut buffer = BytesMut::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| unreadable_body())?;
            let received = buffer.len() as u64 + chunk.len() as u64;
            if received > limit {
                return Err(body_too_large(limit));
            }
            buffer.extend_from_slice(&chunk);
        }
        Ok(buffer.freeze())
    })
    .await
}

/// Requires an empty request body, confirmed within
/// `requestHeadTimeoutSeconds`.
pub(crate) async fn ensure_empty(
    headers: &HeaderMap,
    body: Body,
    limits: &Limits,
) -> Result<(), Error> {
    if declared_body_bytes(headers)?.is_some_and(|declared| declared > 0) {
        return Err(Error::InvalidRequest(
            "this request must not carry a body".to_owned(),
        ));
    }
    within_request_deadline(limits, async {
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| unreadable_body())?;
            if !chunk.is_empty() {
                return Err(Error::InvalidRequest(
                    "this request must not carry a body".to_owned(),
                ));
            }
        }
        Ok(())
    })
    .await
}

/// Runs the read of one whole request body under `requestHeadTimeoutSeconds`.
async fn within_request_deadline<T>(
    limits: &Limits,
    read: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    let deadline = Duration::from_secs(limits.request_head_timeout_seconds);
    match tokio::time::timeout(deadline, read).await {
        Ok(result) => result,
        Err(_) => Err(Error::LimitExceeded(
            "request body was not received within requestHeadTimeoutSeconds".to_owned(),
        )),
    }
}

/// Wraps a request body with the upload duration deadline and the idle limit.
///
/// The returned stream fails with [`Error::LimitExceeded`] once
/// `maxUploadDurationSeconds` has passed, or once no chunk has arrived for
/// `transferIdleTimeoutSeconds`. Both are timers, not merely checks on arrival:
/// a stalled client wakes this stream when one fires, so the storage adapter
/// gets an error it can clean up after instead of a future that is dropped
/// mid-write.
pub(crate) fn deadline_body(body: Body, limits: &Limits) -> ByteStream {
    let now = Instant::now();
    let idle = Duration::from_secs(limits.transfer_idle_timeout_seconds);
    Box::pin(DeadlineBody {
        inner: body.into_data_stream(),
        deadline: Box::pin(tokio::time::sleep_until(
            now + Duration::from_secs(limits.max_upload_duration_seconds),
        )),
        idle,
        stalled: Box::pin(tokio::time::sleep_until(now + idle)),
        expired: false,
    })
}

/// Reads the leading bytes of a stream and hands the whole stream back.
///
/// The returned prefix is at most `limit` bytes, and the returned stream yields
/// those same bytes again, in order, followed by the bytes that had not arrived
/// yet. Nothing past the prefix is buffered: the bytes read are the first chunk
/// of the transfer, and the file itself is still streamed to storage one chunk at
/// a time.
///
/// The call returns as soon as `limit` bytes have arrived, so a caller that asks
/// for no more bytes than the transfer declares never waits for a client that has
/// already sent everything. A stream error ends the call with that error: the
/// caller has not stored anything yet, which is the fail-closed order.
pub(crate) async fn peek_prefix(
    mut stream: ByteStream,
    limit: usize,
) -> Result<(Bytes, ByteStream), Error> {
    let mut prefix: Vec<u8> = Vec::with_capacity(limit.min(STREAM_CHUNK_BYTES));
    let mut buffered: Vec<Bytes> = Vec::new();
    while prefix.len() < limit {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = chunk?;
        let take = (limit - prefix.len()).min(chunk.len());
        prefix.extend_from_slice(&chunk[..take]);
        match chunk.len().cmp(&take) {
            std::cmp::Ordering::Equal => buffered.push(chunk),
            std::cmp::Ordering::Greater => {
                buffered.push(chunk.slice(..take));
                buffered.push(chunk.slice(take..));
            }
            std::cmp::Ordering::Less => {
                unreachable!("a chunk is never shorter than what was taken")
            }
        }
    }
    let replay = futures_util::stream::iter(buffered.into_iter().map(Ok::<Bytes, Error>));
    Ok((Bytes::from(prefix), Box::pin(replay.chain(stream))))
}

fn body_too_large(limit: u64) -> Error {
    Error::LimitExceeded(format!("request body exceeds the {limit} byte bound"))
}

fn unreadable_body() -> Error {
    Error::InvalidRequest("request body could not be read".to_owned())
}

/// A request body that fails once its deadline has passed.
struct DeadlineBody {
    inner: BodyDataStream,
    /// Armed timer; polling it is what makes a stalled client fail.
    deadline: Pin<Box<Sleep>>,
    /// Longest wait for the next chunk.
    idle: Duration,
    /// Armed timer for the next chunk; reset each time one arrives.
    stalled: Pin<Box<Sleep>>,
    /// Set once a timer error has been emitted, so the stream ends next.
    expired: bool,
}

impl Stream for DeadlineBody {
    type Item = Result<Bytes, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.expired {
            return Poll::Ready(None);
        }
        if this.deadline.as_mut().poll(cx).is_ready() {
            this.expired = true;
            return Poll::Ready(Some(Err(Error::LimitExceeded(
                "upload transfer exceeded maxUploadDurationSeconds".to_owned(),
            ))));
        }
        match this.inner.poll_next_unpin(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.stalled.as_mut().reset(Instant::now() + this.idle);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(_))) => Poll::Ready(Some(Err(unreadable_body()))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                if this.stalled.as_mut().poll(cx).is_ready() {
                    this.expired = true;
                    return Poll::Ready(Some(Err(Error::LimitExceeded(
                        "upload transfer made no progress for transferIdleTimeoutSeconds"
                            .to_owned(),
                    ))));
                }
                Poll::Pending
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut builder = Request::builder();
        for (name, value) in pairs {
            builder = builder.header(*name, *value);
        }
        builder
            .body(())
            .map_err(|error| error.to_string())
            .unwrap()
            .into_parts()
            .0
            .headers
    }

    #[tokio::test]
    async fn content_length_is_a_hint_and_never_the_limit() {
        let body = Body::from("12345678");
        // A declared length above the bound is refused before the body is read.
        let limits = Limits::conservative_defaults();
        let error = read_bounded(&headers(&[("content-length", "9")]), body, 8, &limits)
            .await
            .unwrap_err();
        assert_eq!(error.code(), etalink_core::ErrorCode::LimitExceeded);

        // A declared length inside the bound does not stop the counted read.
        let body = Body::from("123456789");
        let error = read_bounded(&headers(&[("content-length", "1")]), body, 8, &limits)
            .await
            .unwrap_err();
        assert_eq!(error.code(), etalink_core::ErrorCode::LimitExceeded);
    }

    #[tokio::test]
    async fn multiple_content_length_values_must_agree() {
        let agreeing = headers(&[("content-length", "1"), ("content-length", "1")]);
        assert_eq!(declared_body_bytes(&agreeing).unwrap(), Some(1));
        let conflicting = headers(&[("content-length", "1"), ("content-length", "2")]);
        assert!(declared_body_bytes(&conflicting).is_err());
        let malformed = headers(&[("content-length", "one")]);
        assert!(declared_body_bytes(&malformed).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_transfer_that_drips_past_the_deadline_fails() {
        let limits = Limits {
            max_upload_duration_seconds: 5,
            ..Limits::conservative_defaults()
        };
        let chunks = futures_util::stream::iter(vec![
            Ok::<Bytes, Error>(Bytes::from_static(b"ab")),
            Ok::<Bytes, Error>(Bytes::from_static(b"cd")),
        ])
        .chain(futures_util::stream::pending());
        let mut body = deadline_body(Body::from_stream(chunks), &limits);
        assert_eq!(body.next().await.unwrap().unwrap().as_ref(), b"ab");
        tokio::time::advance(Duration::from_secs(6)).await;
        let error = body
            .next()
            .await
            .expect("stream ended without an error")
            .expect_err("the deadline did not fire");
        assert_eq!(error.code(), etalink_core::ErrorCode::LimitExceeded);
    }

    #[tokio::test(start_paused = true)]
    async fn a_transfer_that_stalls_between_chunks_fails_before_the_deadline() {
        let limits = Limits {
            max_upload_duration_seconds: 600,
            transfer_idle_timeout_seconds: 5,
            ..Limits::conservative_defaults()
        };
        let chunks =
            futures_util::stream::iter(vec![Ok::<Bytes, Error>(Bytes::from_static(b"ab"))])
                .chain(futures_util::stream::pending());
        let mut body = deadline_body(Body::from_stream(chunks), &limits);
        // A chunk that arrives inside the idle limit restarts it.
        tokio::time::advance(Duration::from_secs(4)).await;
        assert_eq!(body.next().await.unwrap().unwrap().as_ref(), b"ab");
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(futures_util::poll!(body.next()).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        let error = body
            .next()
            .await
            .expect("stream ended without an error")
            .expect_err("the idle limit did not fire");
        assert_eq!(error.code(), etalink_core::ErrorCode::LimitExceeded);
        assert!(error.to_string().contains("transferIdleTimeoutSeconds"));
        assert!(body.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_whole_body_that_does_not_arrive_in_time_is_refused() {
        let limits = Limits {
            request_head_timeout_seconds: 5,
            ..Limits::conservative_defaults()
        };
        let stalled = || {
            Body::from_stream(
                futures_util::stream::iter(vec![Ok::<Bytes, Error>(Bytes::from_static(b"{"))])
                    .chain(futures_util::stream::pending()),
            )
        };
        let error = read_bounded(&HeaderMap::new(), stalled(), 64, &limits)
            .await
            .unwrap_err();
        assert_eq!(error.code(), etalink_core::ErrorCode::LimitExceeded);
        assert!(error.to_string().contains("requestHeadTimeoutSeconds"));

        let never = Body::from_stream(futures_util::stream::pending::<Result<Bytes, Error>>());
        let error = ensure_empty(&HeaderMap::new(), never, &limits)
            .await
            .unwrap_err();
        assert_eq!(error.code(), etalink_core::ErrorCode::LimitExceeded);
    }
}
