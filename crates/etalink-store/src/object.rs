//! Storage value types: keys, prefixes, ranges, metadata, and the byte-stream
//! alias.
//!
//! Everything a caller may learn about stored bytes lives here. Two rules are
//! encoded in the types rather than in prose:
//!
//! - Keys and prefixes are server-generated ([`ObjectKey::for_version_file`],
//!   [`ObjectKeyPrefix::versions`]) and parsed strictly, so a client path, URL, or
//!   manifest value can never become a storage location.
//! - Integrity evidence is the SHA-256 digest this crate computes while
//!   streaming ([`StoredObject::sha256`], [`PartRef::sha256`]), never a
//!   storage-native ETag or part tag.

use std::pin::Pin;

use bytes::Bytes;
use futures_core::Stream;

use etalink_core::{Error, FileId, Sha256Digest, Timestamp, VersionId};

/// One chunk of a streamed body.
pub type ByteStreamItem = Result<Bytes, Error>;

/// A bounded, asynchronous byte stream.
///
/// Implementations must yield chunks of a configured maximum size and must stop
/// with an error when a stream exceeds its declared length or the configured
/// transfer limits.
pub type ByteStream = Pin<Box<dyn Stream<Item = ByteStreamItem> + Send + 'static>>;

/// Re-exported chunk type, so callers need not depend on `bytes` directly.
pub use bytes::Bytes as Chunk;

/// Largest number of bytes an adapter reads or writes per chunk.
///
/// Adapters must not accumulate larger buffers: a body is copied through
/// chunks of at most this size.
pub const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Largest page size an adapter accepts for one listing call.
///
/// A listing is bounded in what it retains: an adapter returns at most this many
/// entries and must not hold more than one page plus one entry of candidate
/// objects, however many entries exist. A traversal may additionally hold
/// bounded cursor state (the filesystem adapter keeps one directory iterator per
/// level of the key tree). Traversal work is adapter-specific: the S3 adapter
/// lets the service bound the scan, while the filesystem adapter may examine the
/// whole prefix to find the smallest keys. Callers page with `start_after`.
pub const MAX_LIST_LIMIT: u32 = 4_096;

/// Highest multipart part number an adapter accepts.
///
/// One-based, matching the S3 limit, so both adapters reject the same inputs.
pub const MAX_PART_NUMBER: u32 = 10_000;

/// An opaque server-generated object key.
///
/// Keys contain only `[a-z0-9/_-]`, never a leading or trailing `/`, never `//`
/// and never `.`. They are built from identifiers, never from client paths or
/// URLs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectKey(String);

impl ObjectKey {
    /// Maximum accepted key length in bytes.
    pub const MAX_BYTES: usize = 512;

    /// Builds the key of one committed file of one immutable version.
    ///
    /// This is the only supported way to derive a key from request data, so a
    /// bundle path can never reach storage directly.
    pub fn for_version_file(version_id: &VersionId, file_id: &FileId) -> Self {
        Self(format!("versions/{version_id}/{file_id}"))
    }

    /// Parses a key, rejecting anything outside the documented character set.
    ///
    /// The check is deliberately strict and performs no normalization: percent
    /// escapes, `.` segments, uppercase, and backslashes are rejected instead of
    /// being rewritten into an accepted key.
    pub fn parse(text: &str) -> Result<Self, Error> {
        if !key_text_is_valid(text) {
            return Err(malformed_key());
        }
        Ok(Self(text.to_owned()))
    }

    /// The key as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for ObjectKey {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

fn malformed_key() -> Error {
    Error::Internal("invalid storage key: server-generated keys are [a-z0-9/_-]".to_owned())
}

fn key_text_is_valid(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= ObjectKey::MAX_BYTES
        && !text.starts_with('/')
        && !text.ends_with('/')
        && !text.contains("//")
        && text.bytes().all(key_byte_is_valid)
}

fn key_byte_is_valid(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'/' | b'-' | b'_')
}

/// A server-generated prefix that selects a subtree of the key space.
///
/// Cleanup and listing always operate on a directory prefix, so a prefix must end
/// with `/`. The only prefix this wave writes is [`ObjectKeyPrefix::versions`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectKeyPrefix(String);

impl ObjectKeyPrefix {
    /// Maximum accepted prefix length in bytes.
    pub const MAX_BYTES: usize = ObjectKey::MAX_BYTES;

    /// The prefix of every object key written by this crate: `versions/`.
    pub fn versions() -> Self {
        Self("versions/".to_owned())
    }

    /// Parses a directory prefix: the key alphabet plus a required trailing `/`.
    ///
    /// Exactly one trailing `/` is accepted (no empty component), and the same
    /// strict character check as [`ObjectKey::parse`] applies to the rest.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let valid = !text.is_empty()
            && text.len() <= Self::MAX_BYTES
            && text.ends_with('/')
            && !text.starts_with('/')
            && !text.contains("//")
            && text.bytes().all(key_byte_is_valid);
        if !valid {
            return Err(Error::Internal(
                "invalid storage key prefix: expected [a-z0-9/_-] ending with '/'".to_owned(),
            ));
        }
        Ok(Self(text.to_owned()))
    }

    /// The prefix as text, including the trailing `/`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True when `key` lies inside this prefix.
    pub fn contains(&self, key: &ObjectKey) -> bool {
        key.as_str().starts_with(self.as_str())
    }
}

impl std::fmt::Display for ObjectKeyPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A single byte range, HTTP-style with an inclusive end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ByteRange {
    start: u64,
    end_inclusive: u64,
}

impl ByteRange {
    /// Builds a range. `end_inclusive` must be greater than or equal to `start`.
    ///
    /// A range covering the entire `u64` address space is rejected so that
    /// [`ByteRange::len`] can never overflow.
    pub fn new(start: u64, end_inclusive: u64) -> Result<Self, Error> {
        let malformed = || Error::InvalidRequest("invalid byte range".to_owned());
        if end_inclusive < start {
            return Err(malformed());
        }
        if start == 0 && end_inclusive == u64::MAX {
            return Err(malformed());
        }
        Ok(Self {
            start,
            end_inclusive,
        })
    }

    /// First byte offset.
    pub const fn start(self) -> u64 {
        self.start
    }

    /// Last byte offset, inclusive.
    pub const fn end_inclusive(self) -> u64 {
        self.end_inclusive
    }

    /// Offset one past the last byte, suitable for `Content-Range`.
    pub const fn end_exclusive(self) -> u64 {
        self.end_inclusive + 1
    }

    /// Number of bytes in the range.
    pub const fn len(self) -> u64 {
        self.end_inclusive - self.start + 1
    }

    /// Always `false`: [`ByteRange::new`] rejects an end before the start, so a
    /// range always covers at least one byte.
    pub const fn is_empty(self) -> bool {
        false
    }

    /// True when the range fits inside `limit` bytes.
    ///
    /// Callers compare against `Limits::max_range_bytes` before reading storage.
    pub const fn is_within(self, limit: u64) -> bool {
        self.len() <= limit
    }
}

/// Metadata of a stored object. Deliberately minimal: length only.
///
/// Storage-native ETags are not exposed, because callers must not treat them as
/// digests. Conditional requests use the committed inventory digest instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectMetadata {
    /// Stored length in bytes.
    pub size_bytes: u64,
}

/// What the caller requires of the bytes being written.
///
/// `size_bytes` is the exact number of bytes the transfer must deliver. The
/// optional digest is integrity evidence the adapter must confirm before it
/// publishes the object: when it is present and the streamed bytes hash to a
/// different value, the write fails and no readable object remains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectExpectation {
    size_bytes: u64,
    sha256: Option<Sha256Digest>,
}

impl ObjectExpectation {
    /// Requires exactly `size_bytes` bytes and nothing about their digest.
    pub const fn of_size(size_bytes: u64) -> Self {
        Self {
            size_bytes,
            sha256: None,
        }
    }

    /// Requires exactly `size_bytes` bytes with digest `sha256`.
    pub const fn verified(size_bytes: u64, sha256: Sha256Digest) -> Self {
        Self {
            size_bytes,
            sha256: Some(sha256),
        }
    }

    /// Adds the required digest to this expectation.
    pub const fn with_digest(self, sha256: Sha256Digest) -> Self {
        Self {
            size_bytes: self.size_bytes,
            sha256: Some(sha256),
        }
    }

    /// The declared length in bytes.
    pub const fn size_bytes(self) -> u64 {
        self.size_bytes
    }

    /// The required digest, when the caller has one.
    pub const fn sha256(self) -> Option<Sha256Digest> {
        self.sha256
    }
}

/// Result of a completed `put` or multipart upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObject {
    /// Key the object was stored under.
    pub key: ObjectKey,
    /// Bytes written.
    pub size_bytes: u64,
    /// SHA-256 digest computed by the adapter while streaming.
    ///
    /// This is the only accepted integrity evidence: a storage-native ETag is
    /// not a digest and must never be recorded as one.
    pub sha256: Sha256Digest,
}

/// Server-side identifier of an in-progress multipart upload.
///
/// Opaque; only meaningful to the implementation that created it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MultipartUploadId(String);

impl MultipartUploadId {
    /// Maximum accepted identifier length in bytes.
    pub const MAX_BYTES: usize = 1_024;

    /// Wraps a storage-native identifier returned by an implementation.
    pub fn new(value: impl Into<String>) -> Result<Self, Error> {
        let value = value.into();
        if value.is_empty() || value.len() > Self::MAX_BYTES {
            return Err(Error::Internal(
                "invalid multipart upload identifier".to_owned(),
            ));
        }
        Ok(Self(value))
    }

    /// The identifier as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for MultipartUploadId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Reference to one uploaded part, as returned by the storage implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartRef {
    /// One-based part number.
    pub part_number: u32,
    /// Storage-native part tag.
    ///
    /// It selects the stored part during completion and is not integrity
    /// evidence; [`PartRef::sha256`] is.
    pub tag: String,
    /// Bytes in this part, counted by the adapter while streaming.
    pub size_bytes: u64,
    /// SHA-256 digest of this part, computed by the adapter while streaming.
    pub sha256: Sha256Digest,
}

/// One stored object, as returned by a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectSummary {
    /// Server-generated key.
    pub key: ObjectKey,
    /// Stored length in bytes.
    pub size_bytes: u64,
    /// Time the object was created, as recorded by the storage implementation.
    ///
    /// Cleanup compares this value against a caller-supplied cutoff; the adapter
    /// applies no expiry policy of its own.
    pub created_at: Timestamp,
}

/// One in-progress multipart upload, as returned by a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartUploadSummary {
    /// Key the upload will complete under.
    pub key: ObjectKey,
    /// Storage-native upload identifier.
    pub upload: MultipartUploadId,
    /// Time the upload was created.
    pub created_at: Timestamp,
}

/// One bounded page of object listings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectListing {
    /// Objects in ascending key order, at most the requested limit.
    pub objects: Vec<ObjectSummary>,
    /// True when more objects exist after this page.
    pub truncated: bool,
}

/// One bounded page of abandoned-multipart listings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartListing {
    /// Uploads in ascending key order, at most the requested limit.
    /// Uploads sharing a key follow the storage provider's order.
    pub uploads: Vec<MultipartUploadSummary>,
    /// Exclusive provider cursor for the next page, or `None` when complete.
    ///
    /// Pass this pair back unchanged. Its upload marker need not equal the
    /// last listed upload identifier and must not be used to abort an upload.
    pub next_cursor: Option<(ObjectKey, MultipartUploadId)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_reject_client_supplied_strings() {
        for text in [
            "",
            "/etc/passwd",
            "../../etc/passwd",
            "versions/../../etc/passwd",
            "versions/./file",
            "versions//file",
            "versions/file/",
            "Versions/file",
            "versions/file name",
            "versions/file%2e%2e",
            "versions\\file",
            "versions/file?x=1",
            "versions/file#frag",
            "versions/file\u{0}",
            "versions/fl_ór",
            "versions/file;rm",
            "file:///etc/passwd",
            "https://example.invalid/bucket/key",
        ] {
            assert!(
                ObjectKey::parse(text).is_err(),
                "accepted unusable key {text:?}"
            );
        }
    }

    #[test]
    fn keys_reject_oversized_text() {
        let long = format!("versions/{}", "a".repeat(ObjectKey::MAX_BYTES));
        assert!(ObjectKey::parse(&long).is_err());
        let boundary = format!(
            "versions/{}",
            "a".repeat(ObjectKey::MAX_BYTES - "versions/".len())
        );
        assert!(ObjectKey::parse(&boundary).is_ok());
    }

    #[test]
    fn prefixes_are_directory_only() {
        assert_eq!(ObjectKeyPrefix::versions().as_str(), "versions/");
        assert!(ObjectKeyPrefix::parse("versions/").is_ok());
        assert!(ObjectKeyPrefix::parse("versions/ver_1/").is_ok());
        for text in [
            "",
            "versions",
            "/versions/",
            "versions//",
            "Versions/",
            "v/../",
        ] {
            assert!(
                ObjectKeyPrefix::parse(text).is_err(),
                "accepted unusable prefix {text:?}"
            );
        }
    }

    #[test]
    fn ranges_reject_inverted_and_overflowing_bounds() {
        assert!(ByteRange::new(5, 4).is_err());
        assert!(ByteRange::new(0, u64::MAX).is_err());
        let range = ByteRange::new(5, 9).unwrap();
        assert_eq!(range.len(), 5);
        assert_eq!(range.end_exclusive(), 10);
        assert!(ByteRange::new(0, 0).is_ok());
    }
}
