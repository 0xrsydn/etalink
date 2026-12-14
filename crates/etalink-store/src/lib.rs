//! Object storage for the Etalink prototype.
//!
//! This crate owns the storage interface ([`ObjectStore`]) and two adapters: a
//! filesystem adapter for disposable local tests and an explicitly configured
//! S3/Garage adapter. The bootstrap placeholder
//! ([`UnimplementedObjectStore`]) is kept for tests that need a store which
//! refuses everything.
//!
//! Rules the interface encodes, and that every implementation keeps:
//!
//! - Keys are server-generated from identifiers ([`ObjectKey::for_version_file`]).
//!   A client-supplied path or URL must never become a storage key.
//! - Bodies are streamed with explicit, configured bounds. No implementation may
//!   buffer a whole object, and no implementation may treat `Content-Length` as
//!   the only limit.
//! - Integrity evidence is the SHA-256 digest the adapter computes while
//!   streaming ([`StoredObject::sha256`]). Storage-native ETags and part tags are
//!   selectors, never digests.
//! - Range reads are single and bounded: the adapter validates the range against
//!   the stored length, rejects unsatisfiable ranges, and never reads a whole
//!   object to answer one.
//! - Every failure is reported as an [`etalink_core::Error`], never swallowed. A
//!   missing object is [`Error::NotFound`](etalink_core::Error::NotFound); a
//!   storage outage is [`Error::Unavailable`](etalink_core::Error::Unavailable).
//! - No presigned URLs, public objects, or public bucket access exist in this
//!   wave, and this crate has no API that could create one.
//!
//! # Qualification limits
//!
//! Passing this crate's tests does **not** qualify Garage or S3 compatibility.
//! The filesystem adapter is the only adapter exercised end to end, and it is a
//! disposable local test backend with no durability claim. The S3 adapter's data
//! path has never run against a real endpoint: its tests cover configuration and
//! construction only. Real qualification needs a disposable local bucket, an
//! explicit endpoint and credentials, and a separate test run; until then, treat
//! all Garage/S3 behaviour as unverified.

#![forbid(unsafe_code)]

pub mod cleanup;
pub mod digest;
pub mod fs;
pub mod limits;
pub mod object;
pub mod s3;
pub mod store;
pub mod unimplemented;

pub use cleanup::{
    CleanupCursor, CleanupFailure, CleanupOutcome, CleanupPolicy, CleanupTarget, ReferenceCheck,
    ReferencedObjects, cleanup,
};
pub use digest::{DigestWriter, TapState};
pub use fs::FilesystemObjectStore;
pub use limits::StoreLimits;
pub use object::{
    ByteRange, ByteStream, ByteStreamItem, Chunk, MAX_LIST_LIMIT, MAX_PART_NUMBER,
    MultipartListing, MultipartUploadId, MultipartUploadSummary, ObjectExpectation, ObjectKey,
    ObjectKeyPrefix, ObjectListing, ObjectMetadata, ObjectSummary, PartRef, STREAM_CHUNK_BYTES,
    StoredObject,
};
pub use s3::{S3Config, S3Credentials, S3ObjectStore};
pub use store::ObjectStore;
pub use unimplemented::UnimplementedObjectStore;
