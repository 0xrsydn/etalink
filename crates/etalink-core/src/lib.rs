//! Shared contract types for the Etalink prototype.
//!
//! This crate holds the types that `etalink-server`, `etalink-store`,
//! `etalink-db`, and `etalink-cli` agree on: identifiers, manifests,
//! inventories, limits, the private API DTOs, and the shared error type. It
//! performs no I/O, holds no credentials, and implements no authorization.
//!
//! Scope of the bootstrap (A0) plus bundle validation (B1):
//!
//! - Structural validation only: identifier and digest syntax, media-type
//!   syntax, wire decoding that rejects unknown request fields.
//! - Bundle validation ([`bundle`], [`paths`], [`manifest`], [`inventory`],
//!   [`limits`]): manifest schema and kind, canonical paths, the reserved
//!   server-route namespace, manifest/file-set relationships, per-kind media
//!   allowlists, and positive bounded limits.
//! - No policy decisions and no storage access. Those belong to tasks B2
//!   (`etalink-db`) and B3 (`etalink-store`).
//!
//! Nothing in this crate is evidence that any security control is implemented.
//! See `docs/API_CONTRACT.md` for the wire contract and `docs/reference-design/SECURITY.md`
//! for the requirements the feature tasks must satisfy.

#![forbid(unsafe_code)]

mod hex;

pub mod auth;
pub mod bundle;
pub mod dto;
pub mod error;
pub mod ids;
pub mod inventory;
pub mod legacy;
pub mod limits;
pub mod manifest;
pub mod media;
pub mod net;
pub mod parquet;
pub mod paths;
pub mod profile;
pub mod slug;
pub mod time;

pub use auth::{CredentialSecret, MAX_CREDENTIAL_SECRET_BYTES, Namespace, Principal, Scope};
pub use bundle::{ValidatedBundle, ValidatedFile, validate_bundle, validate_upload_request};
pub use dto::{
    AccessState, ArtifactDetail, ArtifactList, ArtifactListEntry, ArtifactListQuery, ArtifactViews,
    BuildIdentity, CapabilitiesResponse, CreateUploadRequest, DailyViews, DeclaredFile,
    DeleteResponse, FinalizeResponse, HealthResponse, HealthStatus, LifecycleState,
    MAX_ARTIFACT_QUERY_CHARS, MAX_ARTIFACTS_PER_LISTING, MAX_DELETE_IN_SECONDS,
    MAX_PUBLICATION_REQUEST_BYTES, MAX_RETENTION_REQUEST_BYTES, MAX_VERSIONS_PER_LISTING,
    MAX_VIEW_DAYS, ProfileCapability, PublicationRequest, PublicationResponse, RetentionRequest,
    RetentionResponse, StoredFile, TransferLimits, UploadFile, UploadReservation, UploadState,
    UploadStatus, VersionDetail, VersionList, VersionSummary, ViewTotals,
};
pub use error::{Error, ErrorBody, ErrorCode, ErrorEnvelope, WIRE_SCHEMA_VERSION};
pub use ids::{
    ArtifactId, CredentialId, FileId, IdempotencyKey, MAX_IDEMPOTENCY_KEY_BYTES, PublicationId,
    UploadId, VersionId,
};
pub use inventory::{
    ArtifactInventory, InventoryEntry, MODEL_AND_ARCHIVE_MEDIA_TYPES, MediaType, Sha256Digest,
    approve_entrypoint_media_type, approve_media_type, approve_media_type_in_profile,
    approve_preview_image_media_type, is_model_or_archive, validate_inventory,
    validate_inventory_in_profile,
};
pub use limits::Limits;
pub use manifest::{
    ArtifactKind, ArtifactManifest, MANIFEST_SCHEMA_VERSION, MAX_DESCRIPTION_CHARS, parse_kind,
    validate_description, validate_manifest_document, validate_title,
};
pub use paths::{BundlePath, RESERVED_ACTIVATION_SEGMENT, RESERVED_FIRST_SEGMENT_PREFIXES};
pub use profile::{PresentationProfile, parse_presentation_profile};
pub use slug::{
    MAX_SLUG_BYTES, PublicationSegment, parse_publication_segment, publication_segment,
};
pub use time::Timestamp;
