//! The Parquet footer check on an upload stream.
//!
//! Content inspection proves only the leading `PAR1` magic. When the metadata
//! store approves the Parquet type for a file, the upload stream passes through
//! [`check_footer`] on its way to storage. The check keeps the last eight bytes
//! it has seen ([`TrailerCheck`]) and nothing else, so the file is never
//! buffered.
//!
//! The check runs when the declared number of bytes has arrived, before the
//! chunk that completes the file is handed on. A file whose footer fails is
//! answered with the error *in place of* that last chunk, so the object store
//! never receives the complete body and cannot publish an object, whatever its
//! adapter does after the declared length: it sees a failed stream, which every
//! adapter treats like an aborted transfer (nothing readable, nothing
//! recorded). A transfer that is shorter or longer than declared is refused by
//! the store itself, as for any other file.

use std::pin::Pin;
use std::task::{Context, Poll};

use etalink_core::parquet::TrailerCheck;
use etalink_store::{ByteStream, ByteStreamItem};
use futures_util::Stream;

/// Wraps an upload stream of `declared_bytes` with the Parquet footer check.
pub(crate) fn check_footer(inner: ByteStream, declared_bytes: u64) -> ByteStream {
    Box::pin(FooterChecked {
        inner,
        declared_bytes,
        trailer: TrailerCheck::new(),
        failed: false,
    })
}

struct FooterChecked {
    inner: ByteStream,
    declared_bytes: u64,
    trailer: TrailerCheck,
    /// Set once an error has been yielded; the stream then ends.
    failed: bool,
}

impl Stream for FooterChecked {
    type Item = ByteStreamItem;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(None);
        }
        match this.inner.as_mut().poll_next(context) {
            Poll::Ready(Some(Ok(chunk))) => {
                let before = this.trailer.size_bytes();
                this.trailer.update(&chunk);
                let completes = before < this.declared_bytes
                    && this.trailer.size_bytes() == this.declared_bytes;
                if completes && let Err(error) = this.trailer.finish() {
                    this.failed = true;
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.failed = true;
                Poll::Ready(Some(Err(error)))
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use etalink_core::{Error, ErrorCode};
    use futures_util::StreamExt;

    fn stream(chunks: Vec<&'static [u8]>) -> ByteStream {
        Box::pin(futures_util::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok::<Bytes, Error>(Bytes::from_static(chunk))),
        ))
    }

    async fn collect(stream: ByteStream) -> (Vec<u8>, Option<Error>) {
        let mut bytes = Vec::new();
        let mut stream = stream;
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                Err(error) => return (bytes, Some(error)),
            }
        }
        (bytes, None)
    }

    #[tokio::test]
    async fn a_valid_container_passes_unchanged() {
        let chunks: Vec<&'static [u8]> = vec![b"PAR1", b"\x15meta", b"\x05\x00\x00\x00PAR1"];
        let (bytes, error) = collect(check_footer(stream(chunks), 17)).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(bytes, b"PAR1\x15meta\x05\x00\x00\x00PAR1");
    }

    #[tokio::test]
    async fn a_bad_footer_replaces_the_completing_chunk() {
        for (chunks, code) in [
            (
                vec![&b"PAR1"[..], b"\x15meta", b"\x05\x00\x00\x00PAR2"],
                ErrorCode::InvalidRequest,
            ),
            (
                vec![&b"PAR1\x15meta"[..], b"\x05\x00\x00\x00PARE"],
                ErrorCode::Unsupported,
            ),
            (
                vec![&b"PAR1\x15meta\x06\x00\x00\x00PAR1"[..]],
                ErrorCode::InvalidRequest,
            ),
        ] {
            let declared = chunks.iter().map(|chunk| chunk.len() as u64).sum();
            let last = chunks.last().unwrap().len();
            let (bytes, error) = collect(check_footer(stream(chunks), declared)).await;
            assert_eq!(error.expect("the footer must fail").code(), code);
            // The completing chunk never reached the consumer.
            assert_eq!(bytes.len() as u64, declared - last as u64);
        }
    }

    #[tokio::test]
    async fn a_trailer_split_across_one_byte_chunks_is_checked() {
        let valid: &'static [u8] = b"PAR1\x15meta\x05\x00\x00\x00PAR1";
        let bad: &'static [u8] = b"PAR1\x15meta\x06\x00\x00\x00PAR1";
        for (bytes, ok) in [(valid, true), (bad, false)] {
            let chunks: Vec<&'static [u8]> = bytes.chunks(1).collect();
            let (seen, error) = collect(check_footer(stream(chunks), 17)).await;
            if ok {
                assert!(error.is_none(), "{error:?}");
                assert_eq!(seen, bytes);
            } else {
                assert_eq!(error.expect("must fail").code(), ErrorCode::InvalidRequest);
                assert_eq!(seen.len(), 16);
            }
        }
    }

    #[tokio::test]
    async fn short_and_long_transfers_are_left_to_the_store() {
        // Short: the declared length is never reached, so the store's own
        // length check fails the transfer.
        let (bytes, error) = collect(check_footer(stream(vec![b"PAR1\x15"]), 17)).await;
        assert!(error.is_none());
        assert_eq!(bytes.len(), 5);
        // Long: the check runs once, at the declared length, and the overrun is
        // the store's to refuse.
        let chunks: Vec<&'static [u8]> = vec![b"PAR1\x15meta\x05\x00\x00\x00PAR1", b"extra"];
        let (bytes, error) = collect(check_footer(stream(chunks), 17)).await;
        assert!(error.is_none());
        assert_eq!(bytes.len(), 22);
    }

    #[tokio::test]
    async fn an_upstream_error_ends_the_stream() {
        let failing: ByteStream = Box::pin(futures_util::stream::iter(vec![
            Ok(Bytes::from_static(b"PAR1")),
            Err(Error::LimitExceeded("stalled".to_owned())),
            Ok(Bytes::from_static(b"never")),
        ]));
        let mut checked = check_footer(failing, 100);
        assert!(checked.next().await.unwrap().is_ok());
        assert!(checked.next().await.unwrap().is_err());
        assert!(checked.next().await.is_none());
    }
}
