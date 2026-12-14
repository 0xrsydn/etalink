//! Fail-closed placeholder adapter.
//!
//! [`UnimplementedObjectStore`] exists so the bootstrap server can be assembled
//! and tested without a storage backend. Every method fails with
//! [`Error::Unsupported`]. It stores nothing, authorizes nothing, and must not be
//! presented as a storage implementation.

use async_trait::async_trait;

use etalink_core::Error;

use crate::object::{
    ByteRange, ByteStream, MultipartListing, MultipartUploadId, ObjectExpectation, ObjectKey,
    ObjectKeyPrefix, ObjectListing, ObjectMetadata, PartRef, StoredObject,
};
use crate::store::ObjectStore;

/// Object storage that refuses every operation.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnimplementedObjectStore;

impl UnimplementedObjectStore {
    /// Creates the placeholder adapter.
    pub const fn new() -> Self {
        Self
    }

    /// The error every method returns.
    pub const fn error() -> Error {
        Error::unsupported("object storage adapter")
    }
}

#[async_trait]
#[allow(
    clippy::unused_async,
    reason = "every method fails closed without awaiting anything"
)]
impl ObjectStore for UnimplementedObjectStore {
    async fn put(
        &self,
        _key: &ObjectKey,
        _body: ByteStream,
        _expected: ObjectExpectation,
    ) -> Result<StoredObject, Error> {
        Err(Self::error())
    }

    async fn get_range(&self, _key: &ObjectKey, _range: ByteRange) -> Result<ByteStream, Error> {
        Err(Self::error())
    }

    async fn head(&self, _key: &ObjectKey) -> Result<ObjectMetadata, Error> {
        Err(Self::error())
    }

    async fn delete(&self, _key: &ObjectKey) -> Result<(), Error> {
        Err(Self::error())
    }

    async fn create_multipart(&self, _key: &ObjectKey) -> Result<MultipartUploadId, Error> {
        Err(Self::error())
    }

    async fn upload_part(
        &self,
        _key: &ObjectKey,
        _upload: &MultipartUploadId,
        _part_number: u32,
        _body: ByteStream,
        _expected: ObjectExpectation,
    ) -> Result<PartRef, Error> {
        Err(Self::error())
    }

    async fn complete_multipart(
        &self,
        _key: &ObjectKey,
        _upload: &MultipartUploadId,
        _parts: &[PartRef],
        _expected: ObjectExpectation,
    ) -> Result<StoredObject, Error> {
        Err(Self::error())
    }

    async fn abort_multipart(
        &self,
        _key: &ObjectKey,
        _upload: &MultipartUploadId,
    ) -> Result<(), Error> {
        Err(Self::error())
    }

    async fn list(
        &self,
        _prefix: &ObjectKeyPrefix,
        _start_after: Option<&ObjectKey>,
        _limit: u32,
    ) -> Result<ObjectListing, Error> {
        Err(Self::error())
    }

    async fn list_multipart_uploads(
        &self,
        _prefix: &ObjectKeyPrefix,
        _start_after: Option<(&ObjectKey, &MultipartUploadId)>,
        _limit: u32,
    ) -> Result<MultipartListing, Error> {
        Err(Self::error())
    }
}
