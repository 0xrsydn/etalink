//! Apache Parquet container recognition from bounded byte checks.
//!
//! A Parquet file with a plaintext footer is laid out as:
//!
//! ```text
//! "PAR1" | column chunks … | FileMetaData (Thrift) | u32 LE length | "PAR1"
//! ```
//!
//! Recognition never trusts a file name and never parses the Thrift metadata,
//! decompresses a page, or decodes a value. It checks only the bytes a reader
//! needs to find the metadata:
//!
//! | Check | Rule |
//! | --- | --- |
//! | Header | the file starts with [`MAGIC`] (content inspection, [`crate::media`]) |
//! | Encrypted footer | a [`ENCRYPTED_MAGIC`] header or trailer is refused as unsupported |
//! | Minimum length | at least [`MIN_FILE_BYTES`] bytes |
//! | Trailer | the last four bytes are [`MAGIC`] |
//! | Metadata length | the `u32` before the trailer is at least 1, at most the file length minus 12, and at most [`MAX_FOOTER_BYTES`] |
//!
//! [`TrailerCheck`] keeps only the last eight bytes it has seen, so a caller can
//! run it over a stream of any length without buffering the file.
//!
//! What a pass does not prove: a `PAR1` file can still hold encrypted columns
//! under a plaintext footer, its metadata can be malformed, and its pages can be
//! corrupt or hostile to a reader. A browser reader reports such failures; the
//! host never parses the file.

use crate::error::Error;

/// The media type recorded for a recognized Parquet file.
pub const MEDIA_TYPE: &str = "application/vnd.apache.parquet";

/// Header and trailer magic of a Parquet file with a plaintext footer.
pub const MAGIC: &[u8; 4] = b"PAR1";

/// Header and trailer magic of a Parquet file with an encrypted footer.
pub const ENCRYPTED_MAGIC: &[u8; 4] = b"PARE";

/// Shortest file accepted: header magic, one metadata byte, the metadata
/// length, and the trailer magic.
pub const MIN_FILE_BYTES: u64 = 13;

/// Largest footer metadata accepted, in bytes.
///
/// Equal to the default `maxRangeBytes`, so a reader can fetch the whole footer
/// with one range request from a server with default limits. A fixed constant
/// rather than a limit: the bound describes the files a reader can open, not a
/// resource of this server.
pub const MAX_FOOTER_BYTES: u64 = 16 * 1024 * 1024;

/// Bytes after the metadata: the length and the trailer magic.
const TRAILER_BYTES: usize = 8;

/// True when the head of a file is an encrypted-footer Parquet magic.
pub fn is_encrypted_footer_head(head: &[u8]) -> bool {
    head.starts_with(ENCRYPTED_MAGIC)
}

/// The error for an encrypted-footer Parquet file.
pub fn encrypted_footer_unsupported() -> Error {
    Error::Unsupported {
        feature: "encrypted-footer Parquet (PARE magic)",
    }
}

/// Checks the end of a file whose head was recognized as Parquet.
///
/// `size_bytes` is the whole file length and `trailer` its last bytes: eight
/// of them, or fewer only when the file is shorter than eight bytes.
pub fn check_trailer(size_bytes: u64, trailer: &[u8]) -> Result<(), Error> {
    let invalid = |reason: &str| {
        Error::InvalidRequest(format!(
            "the file is not a readable Parquet container: {reason}"
        ))
    };
    if size_bytes < MIN_FILE_BYTES || trailer.len() < TRAILER_BYTES {
        return Err(invalid(&format!(
            "it has fewer than {MIN_FILE_BYTES} bytes"
        )));
    }
    let magic = &trailer[trailer.len() - 4..];
    if magic == ENCRYPTED_MAGIC {
        return Err(encrypted_footer_unsupported());
    }
    if magic != MAGIC {
        return Err(invalid("it does not end with the PAR1 magic"));
    }
    let length_bytes: [u8; 4] = trailer[trailer.len() - 8..trailer.len() - 4]
        .try_into()
        .map_err(|_| invalid("its footer length cannot be read"))?;
    let footer = u64::from(u32::from_le_bytes(length_bytes));
    if footer == 0 {
        return Err(invalid("its footer metadata is empty"));
    }
    if footer > size_bytes - 12 {
        return Err(invalid("its footer length exceeds the file"));
    }
    if footer > MAX_FOOTER_BYTES {
        return Err(invalid(&format!(
            "its footer metadata exceeds {MAX_FOOTER_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Tracks the length and the last eight bytes of a stream.
///
/// Feed every chunk in order with [`TrailerCheck::update`], then call
/// [`TrailerCheck::finish`]. Memory use is constant.
#[derive(Debug, Clone, Default)]
pub struct TrailerCheck {
    size_bytes: u64,
    tail: [u8; TRAILER_BYTES],
    held: usize,
}

impl TrailerCheck {
    /// A check that has seen no bytes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one chunk.
    pub fn update(&mut self, chunk: &[u8]) {
        self.size_bytes = self.size_bytes.saturating_add(chunk.len() as u64);
        if chunk.len() >= TRAILER_BYTES {
            self.tail
                .copy_from_slice(&chunk[chunk.len() - TRAILER_BYTES..]);
            self.held = TRAILER_BYTES;
            return;
        }
        let keep = (TRAILER_BYTES - chunk.len()).min(self.held);
        self.tail.copy_within(self.held - keep..self.held, 0);
        self.tail[keep..keep + chunk.len()].copy_from_slice(chunk);
        self.held = keep + chunk.len();
    }

    /// Bytes seen so far.
    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    /// Applies [`check_trailer`] to everything seen.
    pub fn finish(&self) -> Result<(), Error> {
        check_trailer(self.size_bytes, &self.tail[..self.held])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    /// A container with `metadata` bytes of footer and the given trailer
    /// length field and magic.
    fn file(body: &[u8], length: u32, magic: &[u8; 4]) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(body);
        bytes.extend_from_slice(&length.to_le_bytes());
        bytes.extend_from_slice(magic);
        bytes
    }

    fn check(bytes: &[u8]) -> Result<(), Error> {
        let mut trailer = TrailerCheck::new();
        trailer.update(bytes);
        trailer.finish()
    }

    #[test]
    fn containers_are_checked_at_their_boundaries() {
        let cases: &[(&str, Vec<u8>, Option<ErrorCode>)] = &[
            ("smallest", file(b"m", 1, MAGIC), None),
            ("footer fills the file", file(b"meta", 4, MAGIC), None),
            (
                "footer one past the file",
                file(b"meta", 5, MAGIC),
                Some(ErrorCode::InvalidRequest),
            ),
            (
                "empty footer",
                file(b"meta", 0, MAGIC),
                Some(ErrorCode::InvalidRequest),
            ),
            (
                "twelve bytes",
                file(b"", 0, MAGIC),
                Some(ErrorCode::InvalidRequest),
            ),
            (
                "bare magic",
                MAGIC.to_vec(),
                Some(ErrorCode::InvalidRequest),
            ),
            (
                "no trailer magic",
                file(b"meta", 4, b"PAR2"),
                Some(ErrorCode::InvalidRequest),
            ),
            (
                "lowercase trailer",
                file(b"meta", 4, b"par1"),
                Some(ErrorCode::InvalidRequest),
            ),
            (
                "encrypted trailer",
                file(b"meta", 4, ENCRYPTED_MAGIC),
                Some(ErrorCode::Unsupported),
            ),
            (
                "length overflow",
                file(b"meta", u32::MAX, MAGIC),
                Some(ErrorCode::InvalidRequest),
            ),
        ];
        for (name, bytes, expected) in cases {
            match (check(bytes), expected) {
                (Ok(()), None) => {}
                (Err(error), Some(code)) => assert_eq!(error.code(), *code, "{name}: {error}"),
                (outcome, expected) => panic!("{name}: {outcome:?}, expected {expected:?}"),
            }
        }
    }

    #[test]
    fn the_footer_bound_is_inclusive() {
        // The bound is checked arithmetically; no 16 MiB buffer is needed.
        let at_bound = u32::try_from(MAX_FOOTER_BYTES).unwrap();
        let mut trailer = at_bound.to_le_bytes().to_vec();
        trailer.extend_from_slice(MAGIC);
        check_trailer(MAX_FOOTER_BYTES + 12, &trailer).unwrap();
        let mut over = (at_bound + 1).to_le_bytes().to_vec();
        over.extend_from_slice(MAGIC);
        assert_eq!(
            check_trailer(MAX_FOOTER_BYTES + 13, &over)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn the_trailer_is_the_same_for_any_chunking() {
        let bytes = file(b"0123456789abcdef", 16, MAGIC);
        for chunk in 1..=bytes.len() {
            let mut trailer = TrailerCheck::new();
            for piece in bytes.chunks(chunk) {
                trailer.update(piece);
            }
            assert_eq!(trailer.size_bytes(), bytes.len() as u64);
            trailer
                .finish()
                .unwrap_or_else(|error| panic!("chunk {chunk}: {error}"));
        }
        let mut broken = bytes.clone();
        *broken.last_mut().unwrap() = b'X';
        for chunk in 1..=broken.len() {
            let mut trailer = TrailerCheck::new();
            for piece in broken.chunks(chunk) {
                trailer.update(piece);
            }
            assert!(trailer.finish().is_err(), "chunk {chunk}");
        }
        // Empty chunks change nothing.
        let mut trailer = TrailerCheck::new();
        trailer.update(&bytes);
        trailer.update(b"");
        trailer.finish().unwrap();
    }

    #[test]
    fn an_encrypted_footer_head_is_named() {
        assert!(is_encrypted_footer_head(b"PARE\x00"));
        assert!(!is_encrypted_footer_head(b"PAR1\x00"));
        assert!(!is_encrypted_footer_head(b"PAR"));
        assert_eq!(
            encrypted_footer_unsupported().code(),
            ErrorCode::Unsupported
        );
    }
}
