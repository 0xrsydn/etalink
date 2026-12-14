//! Streaming SHA-256 and byte accounting.
//!
//! Adapters hash the bytes they actually move, not a header they were given:
//! `Content-Length` is informative, and a storage-native ETag is not a digest.
//! Both the filesystem and the S3 adapter share the accumulator and the
//! stream tap in this module so the two paths cannot drift apart.

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures_core::Stream;
use sha2::{Digest, Sha256};

use etalink_core::{Error, Sha256Digest};

/// Accumulates a SHA-256 digest and a byte count as chunks pass through.
#[derive(Debug, Clone)]
pub struct DigestWriter {
    hasher: Sha256,
    written: u64,
}

impl DigestWriter {
    /// Starts an empty accumulator.
    pub fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            written: 0,
        }
    }

    /// Adds one chunk.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] when the byte count would overflow `u64`;
    /// that can only happen after an absurd amount of data.
    pub fn write(&mut self, chunk: &[u8]) -> Result<(), Error> {
        self.hasher.update(chunk);
        self.written = checked_add(self.written, chunk.len() as u64)?;
        Ok(())
    }

    /// Bytes written so far.
    pub const fn bytes_written(&self) -> u64 {
        self.written
    }

    /// Finishes, returning the byte count and the digest.
    pub fn finish(self) -> (u64, Sha256Digest) {
        let digest: [u8; 32] = self.hasher.finalize().into();
        (self.written, Sha256Digest::from_bytes(digest))
    }
}

impl Default for DigestWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn checked_add(received: u64, added: u64) -> Result<u64, Error> {
    received
        .checked_add(added)
        .ok_or_else(|| Error::Internal("byte counter overflowed".to_owned()))
}

/// Stream state shared with a third-party HTTP stack.
///
/// The S3 SDK consumes the request body on its own task, so the adapter cannot
/// inspect the stream directly. The tap records every chunk it passes on, and
/// the adapter reads the outcome back from this shared state. The first failure
/// is latched so the adapter can report the typed cause instead of the SDK's
/// opaque transport error.
#[derive(Debug)]
pub struct TapState {
    inner: Mutex<TapInner>,
}

#[derive(Debug)]
struct TapInner {
    digest: DigestWriter,
    declared: u64,
    limit: u64,
    expected: Option<Sha256Digest>,
    completed: bool,
    failure: Option<Error>,
}

impl TapState {
    /// Creates state for a transfer that must deliver exactly `declared` bytes
    /// and must not exceed `limit` bytes.
    pub fn new(declared: u64, limit: u64, expected: Option<Sha256Digest>) -> Self {
        Self {
            inner: Mutex::new(TapInner {
                digest: DigestWriter::new(),
                declared,
                limit,
                expected,
                completed: false,
                failure: None,
            }),
        }
    }

    /// Records one chunk that is being handed to the storage service.
    ///
    /// # Errors
    ///
    /// Returns [`Error::LimitExceeded`] when the transfer passes either bound and
    /// latches that failure for [`TapState::failure`].
    pub fn record(&self, chunk: &[u8]) -> Result<(), Error> {
        let mut inner = self.lock()?;
        let arrived = match checked_add(inner.digest.bytes_written(), chunk.len() as u64) {
            Ok(arrived) => arrived,
            Err(error) => {
                inner.failure.get_or_insert(error.clone());
                return Err(error);
            }
        };
        let bound = inner.declared.min(inner.limit);
        if arrived > bound {
            let error = Error::LimitExceeded(format!(
                "transfer exceeded the {} of {bound} bytes",
                if bound == inner.declared {
                    "declared size"
                } else {
                    "configured maximum"
                }
            ));
            inner.failure.get_or_insert(error.clone());
            return Err(error);
        }
        if let Err(error) = inner.digest.write(chunk) {
            inner.failure.get_or_insert(error.clone());
            return Err(error);
        }
        Ok(())
    }

    /// Verifies a completed transfer: exactly `declared` bytes and, when given,
    /// the expected digest.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidRequest`] for a short transfer or a digest
    /// mismatch, and latches the failure.
    pub fn complete(&self) -> Result<(), Error> {
        let mut inner = self.lock()?;
        let received = inner.digest.bytes_written();
        if received != inner.declared {
            let error = Error::InvalidRequest(format!(
                "transfer ended after {received} of {} declared bytes",
                inner.declared
            ));
            inner.failure.get_or_insert(error.clone());
            return Err(error);
        }
        if let Some(expected) = inner.expected {
            let digest = digest_of(&inner.digest);
            if digest != expected {
                let error = Error::InvalidRequest(
                    "streamed content does not match the expected digest".to_owned(),
                );
                inner.failure.get_or_insert(error.clone());
                return Err(error);
            }
        }
        inner.completed = true;
        Ok(())
    }

    /// Latches a failure that happened outside the stream itself.
    pub fn fail(&self, error: Error) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.failure.get_or_insert(error);
        }
    }

    /// The first failure recorded for this transfer, if any.
    pub fn failure(&self) -> Option<Error> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.failure.clone())
    }

    /// The byte count and digest of a transfer that reached completion.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] when the body was not fully consumed, which
    /// means the storage service never received all of the declared bytes.
    pub fn finish(&self) -> Result<(u64, Sha256Digest), Error> {
        let inner = self.lock()?;
        if !inner.completed {
            return Err(Error::Internal(
                "storage service did not consume the complete request body".to_owned(),
            ));
        }
        Ok((inner.digest.bytes_written(), digest_of(&inner.digest)))
    }

    /// The outcome of a transfer the storage service has acknowledged.
    ///
    /// An HTTP client stops reading a body once it has sent `Content-Length`
    /// bytes, so the tapped stream may never be polled to its end. When the
    /// service accepted the request, the tap runs the end-of-transfer checks
    /// here: the exact declared length and, when one was given, the expected
    /// digest. A tap that already failed keeps its failure.
    pub fn finish_acknowledged(&self) -> Result<(u64, Sha256Digest), Error> {
        let completed = {
            let inner = self.lock()?;
            if let Some(failure) = &inner.failure {
                return Err(failure.clone());
            }
            inner.completed
        };
        if !completed {
            self.complete()?;
        }
        self.finish()
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, TapInner>, Error> {
        self.inner
            .lock()
            .map_err(|_| Error::Internal("storage transfer state was poisoned".to_owned()))
    }
}

fn digest_of(writer: &DigestWriter) -> Sha256Digest {
    let digest: [u8; 32] = writer.hasher.clone().finalize().into();
    Sha256Digest::from_bytes(digest)
}

/// Wraps a stream so every chunk is recorded in a [`TapState`].
///
/// The stream stops with the tapped failure as soon as a bound is violated or
/// the transfer ends early, so a consumer that checks the stream error still
/// sees a typed failure rather than a silent short body.
#[derive(Debug)]
pub struct TappedStream<S> {
    inner: S,
    state: Arc<TapState>,
    finished: bool,
}

impl<S> TappedStream<S> {
    /// Wraps `inner`, recording chunks into `state`.
    pub fn new(inner: S, state: Arc<TapState>) -> Self {
        Self {
            inner,
            state,
            finished: false,
        }
    }
}

impl<S, E> Stream for TappedStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Into<Error>,
{
    type Item = Result<Bytes, Error>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;

        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        match std::pin::Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => {
                this.finished = true;
                match this.state.complete() {
                    Ok(()) => Poll::Ready(None),
                    Err(error) => Poll::Ready(Some(Err(error))),
                }
            }
            Poll::Ready(Some(Ok(chunk))) => {
                if let Err(error) = this.state.record(&chunk) {
                    this.finished = true;
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                let error = error.into();
                this.state.fail(error.clone());
                this.finished = true;
                Poll::Ready(Some(Err(error)))
            }
        }
    }
}
