//! The object-storage interface used by the server.

use async_trait::async_trait;

use etalink_core::Error;

use crate::object::{
    ByteRange, ByteStream, MultipartListing, MultipartUploadId, ObjectExpectation, ObjectKey,
    ObjectKeyPrefix, ObjectListing, ObjectMetadata, PartRef, StoredObject,
};

/// Server-side object storage.
///
/// Implementations must be safe to share across tasks (`Send + Sync`), must
/// stream without buffering whole objects, and must fail closed: an unexpected
/// condition is an error, never a partial success.
///
/// Authorization is not part of this interface. The server authorizes every
/// request before calling any method here, including for `head` and range reads.
///
/// Every write is bounded twice over: by the caller's [`ObjectExpectation`] and
/// by the adapter's configured limits. `Content-Length` is never the only limit.
#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// Stores a complete object of exactly `expected.size_bytes()` bytes.
    ///
    /// The implementation counts bytes as they arrive, computes SHA-256 while
    /// streaming, and fails without leaving a readable object when
    ///
    /// - more bytes arrive than declared or than the configured maximum
    ///   ([`Error::LimitExceeded`]),
    /// - the stream ends early ([`Error::InvalidRequest`]),
    /// - `expected.sha256()` is set and the streamed bytes hash to another value
    ///   ([`Error::InvalidRequest`]),
    /// - or the body stream itself fails (that error is returned).
    ///
    /// On success the returned [`StoredObject`] carries the adapter-computed
    /// length and digest.
    async fn put(
        &self,
        key: &ObjectKey,
        body: ByteStream,
        expected: ObjectExpectation,
    ) -> Result<StoredObject, Error>;

    /// Reads one bounded range of an existing object.
    ///
    /// The returned stream yields exactly `range.len()` bytes and fails instead
    /// of truncating silently. A missing object is [`Error::NotFound`]. A range
    /// that starts at or beyond the stored length, or ends beyond it, is
    /// [`Error::InvalidRequest`]; a range larger than the configured maximum is
    /// [`Error::LimitExceeded`]. Implementations must validate `range` against
    /// the stored length and must never read the whole object to answer it.
    async fn get_range(&self, key: &ObjectKey, range: ByteRange) -> Result<ByteStream, Error>;

    /// Returns object metadata without reading the body.
    ///
    /// A missing object is [`Error::NotFound`]. The result never contains a
    /// storage-native validator: length is the only metadata this wave exposes.
    async fn head(&self, key: &ObjectKey) -> Result<ObjectMetadata, Error>;

    /// Deletes an object. Deleting a missing object succeeds.
    async fn delete(&self, key: &ObjectKey) -> Result<(), Error>;

    /// Starts a multipart upload for a large object.
    ///
    /// The returned identifier is opaque and is only valid for `key`.
    async fn create_multipart(&self, key: &ObjectKey) -> Result<MultipartUploadId, Error>;

    /// Uploads one part. Part numbers are one-based and must be distinct.
    ///
    /// The same bounds and integrity rules as [`ObjectStore::put`] apply to the
    /// part body. Re-sending a part number replaces the stored part while the
    /// upload is open.
    async fn upload_part(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
        part_number: u32,
        body: ByteStream,
        expected: ObjectExpectation,
    ) -> Result<PartRef, Error>;

    /// Completes a multipart upload from the given parts, in ascending order.
    ///
    /// The assembled object must be exactly `expected.size_bytes()` bytes; when
    /// `expected.sha256()` is set, the implementation also verifies the
    /// assembled bytes against that digest. Either mismatch fails the call and
    /// must leave no readable object. Implementations may keep the uploaded parts
    /// after a failed completion so that the caller can retry, but a failed
    /// completion never publishes bytes.
    ///
    /// Part tags are storage-native selectors, never integrity evidence; the
    /// returned digest is what the adapter computed over the assembled bytes.
    async fn complete_multipart(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
        parts: &[PartRef],
        expected: ObjectExpectation,
    ) -> Result<StoredObject, Error>;

    /// Aborts a multipart upload and discards its parts.
    ///
    /// Aborting an unknown upload succeeds so that cleanup can retry without
    /// special cases.
    async fn abort_multipart(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
    ) -> Result<(), Error>;

    /// Lists up to `limit` objects under `prefix`, in ascending key order.
    ///
    /// `start_after` is exclusive and lets a caller page through a prefix
    /// without repeating entries; [`ObjectListing::truncated`] reports whether
    /// more objects remain. Implementations must not retain more than one page
    /// plus one entry of matching objects while answering, whatever the prefix
    /// holds; bounded traversal cursor state (for example one directory iterator
    /// per level of the key tree) is allowed, but traversal work is not part of
    /// the bound. The listing is for cleanup and reconciliation, not for
    /// authorization: it returns keys and sizes of objects that the caller must
    /// already be authorized to address.
    async fn list(
        &self,
        prefix: &ObjectKeyPrefix,
        start_after: Option<&ObjectKey>,
        limit: u32,
    ) -> Result<ObjectListing, Error>;

    /// Lists up to `limit` open multipart uploads whose key is under `prefix`.
    ///
    /// `start_after` is the exclusive provider cursor returned in
    /// [`MultipartListing::next_cursor`]. Pass it back unchanged; reconstructing
    /// it from the last upload can skip uploads that share a key.
    ///
    /// Cleanup uses this to abort abandoned uploads; the adapter applies no
    /// expiry policy of its own.
    async fn list_multipart_uploads(
        &self,
        prefix: &ObjectKeyPrefix,
        start_after: Option<(&ObjectKey, &MultipartUploadId)>,
        limit: u32,
    ) -> Result<MultipartListing, Error>;
}
