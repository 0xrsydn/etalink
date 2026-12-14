//! Private download: conditional requests, single bounded ranges, and the
//! bounded storage reader behind them.
//!
//! The route handler fetches the committed version and authorizes the request
//! before calling [`respond`], so everything in this module runs after the
//! credential, scope, and namespace checks have already passed. A `304` and a
//! `416` are therefore never produced for a caller that is not allowed to read
//! the version.
//!
//! Range handling is deliberately narrow: exactly one `bytes=start-end`,
//! `bytes=start-`, or `bytes=-suffix` range, never more. A request that asks
//! for several ranges is refused rather than answered partially, and one range
//! may not exceed `maxRangeBytes`. `If-Range` is refused with `400` unless the
//! presentation accepts it ([`Presentation::accepts_if_range`]): every public
//! view does, because Chromium's HTTP cache adds it to the range reads of a
//! reader such as a PMTiles map or DuckDB-WASM, and the private download route
//! does not. Where it is accepted, a strong entity tag equal to the file's
//! honors the range, and any other validator makes the server ignore `Range`
//! and send the whole file, as RFC 9110 section 13.1.5 requires. A request
//! without a
//! `Range` header streams the whole file, in storage calls bounded by
//! `maxRangeBytes` each, so a file larger than one range is still served without
//! ever buffering it.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::Stream;

use etalink_core::{Error, InventoryEntry, Sha256Digest, VersionDetail};
use etalink_store::{ByteRange, ByteStream, ObjectKey, ObjectStore};

use crate::AppState;
use crate::error::{ApiError, ApiResult, restricted_headers};

/// One syntactically valid range request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeSpec {
    /// `bytes=start-end`, both offsets absolute.
    FromTo(u64, u64),
    /// `bytes=start-`: from `start` to the end of the file.
    From(u64),
    /// `bytes=-suffix`: the last `suffix` bytes.
    Suffix(u64),
}

/// How a response presents the bytes it carries.
///
/// The private API always sends an attachment with the restricted headers. The
/// public viewer decides the type, disposition, and security headers per file.
pub(crate) trait Presentation: Sync {
    /// The `Content-Type` to send for `entry`.
    fn content_type(&self, entry: &InventoryEntry) -> String;
    /// Adds every header other than the transfer headers to a response,
    /// including a `304`.
    fn apply(&self, entry: &InventoryEntry, headers: &mut HeaderMap);
    /// Whether `If-Range` is evaluated rather than refused with `400`.
    fn accepts_if_range(&self) -> bool {
        false
    }
    /// Whether a `HEAD` may describe a range larger than `maxRangeBytes`.
    ///
    /// A `HEAD` opens no storage stream, so the bound protects nothing there;
    /// every `GET` range stays bounded either way.
    fn head_ranges_unbounded(&self) -> bool {
        false
    }
}

/// The private API presentation: the recorded type, as an attachment.
pub(crate) struct PrivateAttachment;

impl Presentation for PrivateAttachment {
    fn content_type(&self, entry: &InventoryEntry) -> String {
        entry.media_type.as_str().to_owned()
    }

    fn apply(&self, _entry: &InventoryEntry, headers: &mut HeaderMap) {
        headers.insert(
            header::CONTENT_DISPOSITION,
            header::HeaderValue::from_static("attachment"),
        );
        restricted_headers(headers);
    }
}

/// Builds the response for one committed inventory entry.
///
/// `include_body` is `false` for a `HEAD`, which answers from committed metadata
/// and opens no storage stream.
pub(crate) async fn respond(
    state: &AppState,
    headers: &HeaderMap,
    version: &VersionDetail,
    entry: &InventoryEntry,
    include_body: bool,
    presentation: &dyn Presentation,
) -> ApiResult<Response> {
    let limits = state.limits();
    let etag = etag_for(&entry.sha256);

    if if_none_match_matches(headers, &etag) {
        // The validator matched after authorization succeeded, so answering
        // `304` discloses nothing to a caller that could not read the file.
        let mut response = not_modified(&etag);
        presentation.apply(entry, response.headers_mut());
        return Ok(response);
    }
    let honor_range = match if_range_validator(headers)? {
        None => true,
        Some(_) if !presentation.accepts_if_range() => {
            return Err(Error::InvalidRequest(
                "If-Range is not supported; repeat the request without it".to_owned(),
            )
            .into());
        }
        // Only a strong entity tag can satisfy If-Range, compared exactly. A
        // weak tag or a date (no Last-Modified is ever sent) does not match.
        Some(validator) => headers.contains_key(header::RANGE) && validator == etag,
    };
    // An unmatched If-Range means "send the whole representation": the Range
    // header is ignored, not parsed.
    let requested = if honor_range {
        range_header(headers)?
    } else {
        None
    };

    let (status, range, content_range) = match requested {
        Some(spec) => {
            let bound = if !include_body && presentation.head_ranges_unbounded() {
                u64::MAX
            } else {
                limits.max_range_bytes
            };
            let range = resolve_range(spec, entry.size_bytes, bound)?;
            let content_range = format!(
                "bytes {}-{}/{}",
                range.start(),
                range.end_inclusive(),
                entry.size_bytes
            );
            (StatusCode::PARTIAL_CONTENT, range, Some(content_range))
        }
        None => (StatusCode::OK, full_range(entry.size_bytes)?, None),
    };

    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, presentation.content_type(entry))
        .header(header::CONTENT_LENGTH, range.len())
        .header(header::ETAG, &etag)
        .header(header::ACCEPT_RANGES, "bytes");
    if let Some(content_range) = &content_range {
        response = response.header(header::CONTENT_RANGE, content_range);
    }
    let mut response = response
        .body(if include_body {
            let stream = RangedReader::open(
                Arc::clone(state.objects()),
                ObjectKey::for_version_file(&version.version_id, &entry.file_id),
                range,
                limits.max_range_bytes,
            )
            .await?;
            Body::from_stream(stream)
        } else {
            Body::empty()
        })
        .map_err(|error| ApiError::new(Error::Internal(error.to_string())))?;
    presentation.apply(entry, response.headers_mut());
    Ok(response)
}

/// The quoted entity tag of a committed digest.
pub(crate) fn etag_for(digest: &Sha256Digest) -> String {
    format!("\"{digest}\"")
}

/// True when `If-None-Match` matches `etag`.
///
/// Weak comparison is used, as the header requires: an optional `W/` prefix on
/// either side is ignored. A value that cannot be parsed as a list of entity tags
/// simply does not match, which is the safe direction — the client receives the
/// representation instead of a `304`.
pub(crate) fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    for value in headers.get_all(header::IF_NONE_MATCH) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for candidate in text.split(',') {
            let candidate = candidate.trim();
            if candidate == "*" {
                return true;
            }
            let candidate = candidate.strip_prefix("W/").unwrap_or(candidate).trim();
            if candidate == etag {
                return true;
            }
        }
    }
    false
}

/// The `If-Range` value, if the request carries one. Several values are a
/// malformed request.
fn if_range_validator(headers: &HeaderMap) -> Result<Option<String>, Error> {
    let mut values = headers.get_all(header::IF_RANGE).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(Error::InvalidRequest(
            "a request may carry at most one If-Range header".to_owned(),
        ));
    }
    // An entity tag may carry opaque non-ASCII bytes. Such a value cannot equal
    // the ASCII ETag this server generates, so it is kept as a validator that
    // never matches: the full representation, never a `400`.
    // Only HTTP whitespace (space, tab) is trimmed, on bytes: a Unicode space
    // around a correct tag must not make it match.
    let bytes = value.as_bytes();
    let is_space = |byte: &u8| matches!(byte, b' ' | b'\t');
    let start = bytes
        .iter()
        .position(|byte| !is_space(byte))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !is_space(byte))
        .map_or(start, |end| end + 1);
    Ok(Some(
        String::from_utf8_lossy(&bytes[start..end]).into_owned(),
    ))
}

/// Parses the `Range` header, if the request carries one.
fn range_header(headers: &HeaderMap) -> Result<Option<RangeSpec>, Error> {
    let mut values = headers.get_all(header::RANGE).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(Error::InvalidRequest(
            "a request may carry at most one Range header".to_owned(),
        ));
    }
    let text = value
        .to_str()
        .map_err(|_| Error::InvalidRequest("Range must be ASCII text".to_owned()))?;
    parse_range(text).map(Some)
}

fn parse_range(text: &str) -> Result<RangeSpec, Error> {
    let malformed = || {
        Error::InvalidRequest(
            "Range must be a single \"bytes=start-end\", \"bytes=start-\", or \"bytes=-suffix\" \
             range"
                .to_owned(),
        )
    };
    let (unit, spec) = text.split_once('=').ok_or_else(malformed)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return Err(malformed());
    }
    if spec.contains(',') {
        // Several ranges in one request are refused, never answered partially.
        return Err(malformed());
    }
    let (start, end) = spec.split_once('-').ok_or_else(malformed)?;
    if start.is_empty() {
        return Ok(RangeSpec::Suffix(decimal(end).ok_or_else(malformed)?));
    }
    let start = decimal(start).ok_or_else(malformed)?;
    if end.is_empty() {
        return Ok(RangeSpec::From(start));
    }
    let end = decimal(end).ok_or_else(malformed)?;
    if end < start {
        return Err(malformed());
    }
    Ok(RangeSpec::FromTo(start, end))
}

fn decimal(text: &str) -> Option<u64> {
    if text.is_empty() || text.len() > 20 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok()
}

/// Resolves a range request against the committed length.
///
/// An unsatisfiable range is `416` with the `invalid_request` code; a range above
/// `maxRangeBytes` is `413 limit_exceeded`, so one request cannot ask the server
/// for an unbounded amount of work.
fn resolve_range(spec: RangeSpec, size: u64, max_range_bytes: u64) -> Result<ByteRange, ApiError> {
    let unsatisfiable = || {
        ApiError::with_status(
            Error::InvalidRequest("the requested range is not satisfiable".to_owned()),
            StatusCode::RANGE_NOT_SATISFIABLE,
        )
    };
    if size == 0 {
        return Err(unsatisfiable());
    }
    let (start, end) = match spec {
        RangeSpec::FromTo(start, end) => {
            if start >= size {
                return Err(unsatisfiable());
            }
            (start, end.min(size - 1))
        }
        RangeSpec::From(start) => {
            if start >= size {
                return Err(unsatisfiable());
            }
            (start, size - 1)
        }
        RangeSpec::Suffix(suffix) => {
            if suffix == 0 {
                return Err(unsatisfiable());
            }
            let length = suffix.min(size);
            (size - length, size - 1)
        }
    };
    let range = ByteRange::new(start, end).map_err(|_| unsatisfiable())?;
    if !range.is_within(max_range_bytes) {
        return Err(ApiError::new(Error::LimitExceeded(format!(
            "the requested range exceeds maxRangeBytes ({max_range_bytes})"
        ))));
    }
    Ok(range)
}

/// The range covering a whole stored file.
fn full_range(size: u64) -> Result<ByteRange, Error> {
    let end = size
        .checked_sub(1)
        .ok_or_else(|| Error::Internal("a committed inventory entry has no bytes".to_owned()))?;
    ByteRange::new(0, end)
}

/// A `304 Not Modified` for a matching conditional request.
///
/// The response deliberately carries no `Content-Length`. A `304` has no
/// content, and RFC 9110 permits a length there only when it equals what a `200`
/// would have sent; axum would otherwise derive `0` from the empty body and
/// claim the representation is empty. A stream body has no exact size, so no such
/// header is invented. The caller adds the presentation headers.
fn not_modified(etag: &str) -> Response {
    let mut response = (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    *response.body_mut() = Body::from_stream(futures_util::stream::empty::<Result<Bytes, Error>>());
    response
}

/// Streams one byte range from storage in bounded pieces.
///
/// The storage interface serves at most `maxRangeBytes` per call, so a larger
/// range — including the whole file of a request without a `Range` header — is
/// read as a sequence of adjacent chunks. At most one chunk is in memory at a
/// time, and dropping the stream (a client that disconnects before the transfer
/// finishes) drops the adapter's stream with it.
struct RangedReader {
    objects: Arc<dyn ObjectStore>,
    key: ObjectKey,
    /// Next byte offset that has not been delivered yet.
    next_offset: u64,
    /// Last byte offset of the requested range, inclusive.
    end_inclusive: u64,
    /// Largest number of bytes requested per storage call.
    chunk_bytes: u64,
    state: ReaderState,
}

/// A storage call that has been started but has not answered yet.
type OpenFuture = Pin<Box<dyn Future<Output = Result<ByteStream, Error>> + Send>>;

enum ReaderState {
    Opening(OpenFuture),
    Streaming(ByteStream),
    Finished,
}

impl RangedReader {
    /// Opens the first chunk eagerly.
    ///
    /// Opening the first storage call here keeps a missing object a `404` or
    /// `503` rather than a `200` whose body stops immediately.
    async fn open(
        objects: Arc<dyn ObjectStore>,
        key: ObjectKey,
        range: ByteRange,
        chunk_bytes: u64,
    ) -> Result<ByteStream, Error> {
        let chunk_bytes = chunk_bytes.max(1);
        let first = chunk_range(range.start(), range.end_inclusive(), chunk_bytes)?;
        let first = objects.get_range(&key, first).await?;
        Ok(Box::pin(Self {
            objects,
            key,
            next_offset: range.start(),
            end_inclusive: range.end_inclusive(),
            chunk_bytes,
            state: ReaderState::Streaming(first),
        }))
    }

    /// The state that continues the transfer after the current chunk ends.
    fn next_state(&self) -> ReaderState {
        if self.next_offset > self.end_inclusive {
            return ReaderState::Finished;
        }
        let Ok(range) = chunk_range(self.next_offset, self.end_inclusive, self.chunk_bytes) else {
            return ReaderState::Finished;
        };
        let objects = Arc::clone(&self.objects);
        let key = self.key.clone();
        ReaderState::Opening(Box::pin(
            async move { objects.get_range(&key, range).await },
        ))
    }
}

/// The next chunk of a range: at most `chunk_bytes`, never past `end_inclusive`.
fn chunk_range(start: u64, end_inclusive: u64, chunk_bytes: u64) -> Result<ByteRange, Error> {
    let end = start.saturating_add(chunk_bytes - 1).min(end_inclusive);
    ByteRange::new(start, end)
}

impl Stream for RangedReader {
    type Item = Result<Bytes, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            // The state is moved out so a new state can be assigned below
            // without overlapping borrows.
            match std::mem::replace(&mut this.state, ReaderState::Finished) {
                ReaderState::Finished => return Poll::Ready(None),
                ReaderState::Opening(mut future) => match future.as_mut().poll(cx) {
                    Poll::Ready(Ok(stream)) => this.state = ReaderState::Streaming(stream),
                    Poll::Ready(Err(error)) => return Poll::Ready(Some(Err(error))),
                    Poll::Pending => {
                        this.state = ReaderState::Opening(future);
                        return Poll::Pending;
                    }
                },
                ReaderState::Streaming(mut stream) => match stream.as_mut().poll_next(cx) {
                    Poll::Ready(Some(Ok(chunk))) => {
                        let remaining = this.end_inclusive - this.next_offset + 1;
                        if chunk.len() as u64 > remaining {
                            return Poll::Ready(Some(Err(Error::Internal(
                                "storage returned more bytes than were requested".to_owned(),
                            ))));
                        }
                        this.next_offset += chunk.len() as u64;
                        this.state = ReaderState::Streaming(stream);
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                    Poll::Ready(None) => this.state = this.next_state(),
                    Poll::Pending => {
                        this.state = ReaderState::Streaming(stream);
                        return Poll::Pending;
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use etalink_core::Limits;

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

    fn limits() -> Limits {
        Limits::conservative_defaults()
    }

    #[test]
    fn malformed_and_multi_part_ranges_are_rejected() {
        for text in [
            "",
            "bytes",
            "bytes=",
            "bytes=-",
            "bytes=1",
            "bytes=1-2,3-4",
            "items=1-2",
            "bytes=2-1",
            "bytes=1-2-3",
            "bytes=a-b",
            "bytes=-1-2",
            "bytes=+1-2",
            "bytes=1-2 ",
            "bytes=18446744073709551616-",
        ] {
            assert!(parse_range(text).is_err(), "accepted {text:?}");
        }
    }

    #[test]
    fn ranges_resolve_against_the_stored_length() {
        let limits = limits();
        let range = resolve_range(RangeSpec::FromTo(0, 9), 10, limits.max_range_bytes).unwrap();
        assert_eq!((range.start(), range.end_inclusive()), (0, 9));
        // An end past the stored length is clamped, not rejected.
        let range =
            resolve_range(RangeSpec::FromTo(0, u64::MAX), 10, limits.max_range_bytes).unwrap();
        assert_eq!((range.start(), range.end_inclusive()), (0, 9));
        let range = resolve_range(RangeSpec::From(4), 10, limits.max_range_bytes).unwrap();
        assert_eq!((range.start(), range.end_inclusive()), (4, 9));
        let range = resolve_range(RangeSpec::Suffix(3), 10, limits.max_range_bytes).unwrap();
        assert_eq!((range.start(), range.end_inclusive()), (7, 9));
        // A suffix longer than the file is the whole file.
        let range = resolve_range(RangeSpec::Suffix(u64::MAX), 10, limits.max_range_bytes).unwrap();
        assert_eq!((range.start(), range.end_inclusive()), (0, 9));
    }

    #[test]
    fn at_most_one_if_range_is_read_and_it_is_trimmed_not_rewritten() {
        assert_eq!(if_range_validator(&headers(&[])).unwrap(), None);
        assert_eq!(
            if_range_validator(&headers(&[("if-range", " \"sha256:ab\" ")])).unwrap(),
            Some("\"sha256:ab\"".to_owned())
        );
        assert_eq!(
            if_range_validator(&headers(&[("if-range", "W/\"sha256:ab\"")])).unwrap(),
            Some("W/\"sha256:ab\"".to_owned())
        );
        assert!(
            if_range_validator(&headers(&[("if-range", "\"a\""), ("if-range", "\"b\"")])).is_err()
        );
    }

    #[test]
    fn entity_tag_matching_handles_lists_and_weak_validators() {
        let etag = "\"sha256:abc\"";
        for value in [
            "\"sha256:abc\"",
            "W/\"sha256:abc\"",
            "\"other\", \"sha256:abc\"",
            "*",
        ] {
            assert!(
                if_none_match_matches(&headers(&[("if-none-match", value)]), etag),
                "{value} did not match"
            );
        }
        for value in ["\"other\"", "", "garbage", "\"sha256:ab\""] {
            assert!(
                !if_none_match_matches(&headers(&[("if-none-match", value)]), etag),
                "{value} matched"
            );
        }
        assert!(!if_none_match_matches(&headers(&[]), etag));
    }
}
