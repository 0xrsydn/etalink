//! Request and response DTOs of the private API.
//!
//! The authoritative description, including routes, status codes, and semantics,
//! is `docs/API_CONTRACT.md`. Field names on the wire are camelCase.
//!
//! Request DTOs reject unknown fields: a client that sends a field this build
//! does not understand gets a `400`, never a silently ignored instruction.
//! Response DTOs accept unknown fields so a newer server can add fields without
//! breaking an older client.

use serde::{Deserialize, Serialize};

use crate::error::{Error, WIRE_SCHEMA_VERSION};
use crate::ids::{ArtifactId, FileId, PublicationId, UploadId, VersionId};
use crate::inventory::{ArtifactInventory, Sha256Digest};
use crate::limits::Limits;
use crate::manifest::{ArtifactKind, ArtifactManifest, MANIFEST_SCHEMA_VERSION};
use crate::profile::PresentationProfile;
use crate::time::Timestamp;

/// Maximum number of versions returned by one listing request.
///
/// Pagination is deferred; the server truncates at this bound and clients must
/// not assume the list is complete.
pub const MAX_VERSIONS_PER_LISTING: usize = 100;

/// Maximum number of artifacts returned by `GET /v1/artifacts`.
///
/// Pagination is deferred; the server returns the most recently updated
/// artifacts and clients must not assume the list is complete.
pub const MAX_ARTIFACTS_PER_LISTING: usize = 100;

/// `POST /v1/uploads` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateUploadRequest {
    /// Existing artifact to add this version to. Absent: create a new artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<ArtifactId>,
    /// Manifest of the bundle that will be uploaded.
    pub manifest: ArtifactManifest,
    /// Every file the client intends to upload, with its exact byte length.
    pub files: Vec<DeclaredFile>,
}

/// One file declared in [`CreateUploadRequest`].
///
/// The path is a client-supplied value that task B1 validates against the
/// canonical path rules; this type carries it unchanged. The declared length is
/// a reservation hint: the server enforces it while streaming and verifies it at
/// finalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeclaredFile {
    /// Bundle-relative path, using `/` separators.
    pub path: String,
    /// Exact number of bytes the client will send for this file.
    pub size_bytes: u64,
}

/// Lifecycle state of an upload reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UploadState {
    /// Reservation created; files may be streamed.
    Pending,
    /// Every declared file is stored and the version is committed. Terminal.
    Finalized,
    /// Reservation expired before finalization. Terminal; cleanup may delete
    /// stored objects.
    Expired,
    /// Client abandoned the reservation, or cleanup aborted it. Terminal.
    Aborted,
}

/// Disclosure state of an artifact version.
///
/// This build implements [`AccessState::Private`] and [`AccessState::Public`].
/// `Link` exists so that later tasks and clients share one vocabulary; a
/// response containing it must not appear until share grants are implemented
/// and tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessState {
    /// Owner-authorized API access only.
    Private,
    /// A version-pinned Share Grant exists. Not implemented in this wave.
    Link,
    /// An active Publication exists: anyone with its URL can read the version.
    Public,
}

/// Whether an artifact or version is still reachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleState {
    /// Reachable subject to authorization and disclosure state.
    Active,
    /// Removed: access is denied for every request that arrives after the
    /// tombstone commits, even if object deletion is still pending.
    Tombstoned,
}

/// One declared file as the server accepted it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadFile {
    /// Server-assigned identifier used by the file-streaming route.
    pub file_id: FileId,
    /// Validated bundle-relative path.
    pub path: String,
    /// Declared length in bytes.
    pub size_bytes: u64,
}

/// `POST /v1/uploads` response body and the reservation view of an upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadReservation {
    /// Reservation identifier.
    pub upload_id: UploadId,
    /// Artifact identifier reserved for this bundle. Committed at finalization.
    pub artifact_id: ArtifactId,
    /// Version identifier reserved for this bundle. Committed at finalization.
    pub version_id: VersionId,
    /// Current lifecycle state.
    pub state: UploadState,
    /// When the reservation expires. Finalization after this instant fails.
    pub expires_at: Timestamp,
    /// Sum of the declared file lengths, reserved against the credential quota.
    pub declared_bytes: u64,
    /// Declared files in commit order.
    pub files: Vec<UploadFile>,
}

/// One file the server has fully received and digested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredFile {
    /// Server-assigned file identifier.
    pub file_id: FileId,
    /// Validated bundle-relative path.
    pub path: String,
    /// Exact number of bytes received.
    pub size_bytes: u64,
    /// Digest of the received bytes, computed while streaming.
    pub sha256: Sha256Digest,
    /// When the server finished receiving the file.
    pub stored_at: Timestamp,
}

/// `GET /v1/uploads/{uploadId}` response body: the reservation plus per-file
/// progress, so a client can resume an interrupted upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadStatus {
    /// The reservation.
    pub reservation: UploadReservation,
    /// Files received so far, in commit order.
    pub stored_files: Vec<StoredFile>,
}

/// `POST /v1/uploads/{uploadId}/finalize` response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinalizeResponse {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Immutable version identifier.
    pub version_id: VersionId,
    /// Disclosure state. [`AccessState::Private`] in this wave.
    pub access_state: AccessState,
    /// Lifecycle state. [`LifecycleState::Active`] on success.
    pub state: LifecycleState,
    /// Number of committed files.
    pub file_count: u32,
    /// Total committed bytes.
    pub size_bytes: u64,
    /// When the version was committed.
    pub finalized_at: Timestamp,
}

/// One version in a listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionSummary {
    /// Immutable version identifier.
    pub version_id: VersionId,
    /// Lifecycle state.
    pub state: LifecycleState,
    /// Disclosure state.
    pub access_state: AccessState,
    /// When the version was committed.
    pub created_at: Timestamp,
    /// Number of committed files.
    pub file_count: u32,
    /// Total committed bytes.
    pub size_bytes: u64,
}

/// `GET /v1/artifacts/{artifactId}/versions` response body.
///
/// The server returns at most [`MAX_VERSIONS_PER_LISTING`] entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionList {
    /// Artifact the listed versions belong to.
    pub artifact_id: ArtifactId,
    /// Versions, newest first.
    pub versions: Vec<VersionSummary>,
}

/// `GET /v1/artifacts/{artifactId}` response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactDetail {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Title from the committed manifest of the newest version.
    pub title: String,
    /// Artifact kind from the committed manifest of the newest version.
    pub kind: ArtifactKind,
    /// Lifecycle state. Tombstoned artifacts deny every request.
    pub state: LifecycleState,
    /// Disclosure state of the newest version.
    pub access_state: AccessState,
    /// When the artifact was first created.
    pub created_at: Timestamp,
    /// Number of committed versions.
    pub version_count: u64,
    /// When the artifact is deleted. Absent when no deletion is scheduled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after: Option<Timestamp>,
}

/// `GET /v1/artifacts/{artifactId}/versions/{versionId}` response body.
///
/// Includes the committed inventory so a client can choose files to download,
/// each identified by its `fileId`. Storage placement is not disclosed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionDetail {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Version identifier.
    pub version_id: VersionId,
    /// Title from the committed manifest.
    pub title: String,
    /// Artifact kind.
    pub kind: ArtifactKind,
    /// Committed entrypoint path, when the kind has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    /// Committed link-preview description, when the manifest has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Committed link-preview image path, when the manifest has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_image: Option<String>,
    /// Committed Presentation Profile; absent for the default profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation_profile: Option<PresentationProfile>,
    /// Lifecycle state.
    pub state: LifecycleState,
    /// Disclosure state.
    pub access_state: AccessState,
    /// When the version was committed.
    pub created_at: Timestamp,
    /// Total committed bytes.
    pub size_bytes: u64,
    /// Committed inventory.
    pub inventory: ArtifactInventory,
}

/// `DELETE /v1/artifacts/{artifactId}` response body.
///
/// Deleting is idempotent: repeating it returns the same tombstone state. Object
/// deletion happens asynchronously and does not change the response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteResponse {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Always [`LifecycleState::Tombstoned`] on success.
    pub state: LifecycleState,
    /// When the tombstone was committed.
    pub deleted_at: Timestamp,
}

/// One entry of `GET /v1/artifacts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactListEntry {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Title of the newest committed version.
    pub title: String,
    /// Kind of the newest committed version.
    pub kind: ArtifactKind,
    /// `public` while any version has an active publication.
    pub access_state: AccessState,
    /// Newest committed version.
    pub latest_version_id: VersionId,
    /// Number of committed versions.
    pub version_count: u64,
    /// When the artifact was first created.
    pub created_at: Timestamp,
    /// When the newest version was committed.
    pub updated_at: Timestamp,
    /// Public URL of the most recent active publication, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// When the link that `url` names expires. Absent when it never expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// When the artifact is deleted. Absent when no deletion is scheduled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after: Option<Timestamp>,
    /// View counts of the artifact's public links, present only while the
    /// server counts views.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub views: Option<ViewTotals>,
}

/// Counted opens of an artifact's public links, over all its links.
///
/// `visitors` is an estimate: distinct visitors are told apart for one UTC
/// day and one link only, so a person who returns on another day, or opens
/// another link of the artifact, counts again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewTotals {
    /// Opens of a link by a browser.
    pub views: u64,
    /// Estimated distinct visitors among those opens.
    pub visitors: u64,
    /// Fetches by known link preview services.
    pub previews: u64,
    /// The latest counted view. Absent before the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_viewed_at: Option<Timestamp>,
}

/// Counted opens of an artifact's public links on one UTC day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyViews {
    /// 00:00 UTC of the day.
    pub day: Timestamp,
    /// Opens of a link by a browser.
    pub views: u64,
    /// Estimated distinct visitors among those opens.
    pub visitors: u64,
    /// Fetches by known link preview services.
    pub previews: u64,
}

/// Most days `GET /v1/artifacts/{artifactId}/views` reports.
pub const MAX_VIEW_DAYS: u32 = 90;

/// `GET /v1/artifacts/{artifactId}/views` response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactViews {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Totals over every recorded day.
    pub totals: ViewTotals,
    /// Days with a counted open, newest first, at most [`MAX_VIEW_DAYS`].
    pub days: Vec<DailyViews>,
}

/// `GET /v1/artifacts` response body: live artifacts in the caller's
/// namespace, most recently updated first, truncated to
/// [`MAX_ARTIFACTS_PER_LISTING`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactList {
    /// The listed artifacts.
    pub artifacts: Vec<ArtifactListEntry>,
}

/// Longest title fragment `GET /v1/artifacts?q=` accepts, in characters.
pub const MAX_ARTIFACT_QUERY_CHARS: usize = 200;

/// Filters of `GET /v1/artifacts`. Every filter is optional; together they
/// narrow the listing (logical AND).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArtifactListQuery {
    /// Only artifacts whose newest version has this kind.
    #[serde(default)]
    pub kind: Option<ArtifactKind>,
    /// Only `public` (any active link) or `private` artifacts.
    #[serde(default)]
    pub access: Option<AccessState>,
    /// Only artifacts whose newest title contains this text, ignoring ASCII
    /// case. `%` and `_` match literally.
    #[serde(default)]
    pub q: Option<String>,
    /// At most this many artifacts, `1..=MAX_ARTIFACTS_PER_LISTING`.
    #[serde(default)]
    pub limit: Option<u32>,
}

impl ArtifactListQuery {
    /// Checks the filter values and returns the effective limit.
    pub fn validate(&self) -> Result<u32, crate::error::Error> {
        if matches!(self.access, Some(AccessState::Link)) {
            return Err(crate::error::Error::unsupported(
                "filtering by link access (share grants are not implemented)",
            ));
        }
        if let Some(q) = &self.q {
            if q.is_empty() || q.chars().count() > MAX_ARTIFACT_QUERY_CHARS {
                return Err(crate::error::Error::InvalidRequest(format!(
                    "q must hold 1 to {MAX_ARTIFACT_QUERY_CHARS} characters"
                )));
            }
            if q.chars().any(char::is_control) {
                return Err(crate::error::Error::InvalidRequest(
                    "q must not contain control characters".to_owned(),
                ));
            }
        }
        let maximum = MAX_ARTIFACTS_PER_LISTING as u32;
        match self.limit {
            None => Ok(maximum),
            Some(limit) if (1..=maximum).contains(&limit) => Ok(limit),
            Some(_) => Err(crate::error::Error::InvalidRequest(format!(
                "limit must be between 1 and {maximum}"
            ))),
        }
    }
}

/// Largest request body the publication routes read, in bytes.
pub const MAX_PUBLICATION_REQUEST_BYTES: u64 = 1024;

/// Optional request body of both publication routes.
///
/// An empty body and `{}` are equivalent. `expiresInSeconds` counts from the
/// server's clock when it handles the request, so the client's clock never
/// matters. On a new link it sets the expiry; on an active link it replaces
/// the expiry, extending or shortening the same URL. Without it a new link
/// never expires and an active link keeps its expiry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicationRequest {
    /// Seconds until the link expires, `1..=maxPublicationExpirySeconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_seconds: Option<u64>,
}

impl PublicationRequest {
    /// Decodes a request body. An empty body is the default request.
    ///
    /// The body must be a JSON object: serde would otherwise also accept the
    /// sequence form of a struct, so `[]` would pass as an empty request. A
    /// field set to `null` is refused rather than read as absent.
    pub fn from_json(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.is_empty() {
            return Ok(Self::default());
        }
        // An explicit `null` would decode as "no expiry" and publish a link
        // that never ends; only an absent field means that.
        decode_object(
            bytes,
            "the publication request must be {} or {\"expiresInSeconds\": <seconds>}",
        )
    }

    /// The absolute expiry this request sets when handled at `now`, or `None`
    /// when it sets none. Zero is invalid; more than
    /// `maxPublicationExpirySeconds` exceeds the limit.
    pub fn expires_at(&self, now: Timestamp, limits: &Limits) -> Result<Option<Timestamp>, Error> {
        let Some(seconds) = self.expires_in_seconds else {
            return Ok(None);
        };
        if seconds == 0 {
            return Err(Error::InvalidRequest(
                "expiresInSeconds must be at least 1".to_owned(),
            ));
        }
        if seconds > limits.max_publication_expiry_seconds {
            return Err(Error::LimitExceeded(format!(
                "expiresInSeconds exceeds maxPublicationExpirySeconds ({})",
                limits.max_publication_expiry_seconds
            )));
        }
        now.checked_add_seconds(seconds).map(Some)
    }
}

/// Decodes a request body that must be one JSON object with no `null` field.
///
/// serde alone would also accept the sequence form of a struct (`[]`) and read
/// a `null` field as absent. Every failure is the same `invalid_request` with
/// `message`.
fn decode_object<T: serde::de::DeserializeOwned>(bytes: &[u8], message: &str) -> Result<T, Error> {
    let invalid = || Error::InvalidRequest(message.to_owned());
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let Some(object) = value.as_object() else {
        return Err(invalid());
    };
    if object.values().any(serde_json::Value::is_null) {
        return Err(invalid());
    }
    serde_json::from_value(value).map_err(|_| invalid())
}

/// Longest deletion schedule a retention request may set: 3650 days.
///
/// A fixed bound rather than a configured limit: it only guards against a
/// unit mistake (milliseconds sent as seconds), and an artifact without a
/// schedule is kept indefinitely anyway.
pub const MAX_DELETE_IN_SECONDS: u64 = 315_360_000;

/// Largest request body the retention route reads, in bytes.
pub const MAX_RETENTION_REQUEST_BYTES: u64 = 1024;

/// `PUT /v1/artifacts/{artifactId}/retention` request body.
///
/// Schedules the artifact's deletion `deleteInSeconds` after the server's
/// clock when it handles the request, replacing any earlier schedule. From
/// that second on the artifact is deleted for every reader; `cleanup` later
/// records the tombstone and removes its objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetentionRequest {
    /// Seconds until deletion, `1..=MAX_DELETE_IN_SECONDS`.
    pub delete_in_seconds: u64,
}

impl RetentionRequest {
    /// Decodes a request body: exactly `{"deleteInSeconds": N}`.
    pub fn from_json(bytes: &[u8]) -> Result<Self, Error> {
        decode_object(
            bytes,
            "the retention request must be {\"deleteInSeconds\": <seconds>}",
        )
    }

    /// The absolute deletion time this request sets when handled at `now`.
    /// Zero is invalid; more than [`MAX_DELETE_IN_SECONDS`] exceeds the limit.
    pub fn delete_after(&self, now: Timestamp) -> Result<Timestamp, Error> {
        if self.delete_in_seconds == 0 {
            return Err(Error::InvalidRequest(
                "deleteInSeconds must be at least 1".to_owned(),
            ));
        }
        if self.delete_in_seconds > MAX_DELETE_IN_SECONDS {
            return Err(Error::LimitExceeded(format!(
                "deleteInSeconds exceeds the maximum ({MAX_DELETE_IN_SECONDS})"
            )));
        }
        now.checked_add_seconds(self.delete_in_seconds)
    }
}

/// Response body of the retention routes that return one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionResponse {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// When the artifact is deleted. Absent when no deletion is scheduled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after: Option<Timestamp>,
}

/// Response body of both publication routes.
///
/// `POST /v1/artifacts/{artifactId}/publication` creates a link that follows
/// the newest version (`followsLatest: true`); `versionId` names the version it
/// serves right now. `POST /v1/versions/{versionId}/publication` pins the link
/// to one version. Publishing is idempotent: while a publication is active,
/// repeating the call returns the same publication and URL. After a
/// withdrawal, publishing again creates a new, unrelated URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicationResponse {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// The published, immutable version.
    pub version_id: VersionId,
    /// Publication identifier. It is the unguessable part of the public URL.
    pub publication_id: PublicationId,
    /// Always [`AccessState::Public`] on success.
    pub access_state: AccessState,
    /// When the publication was created.
    pub published_at: Timestamp,
    /// True when the link always serves the newest version of the artifact.
    #[serde(default)]
    pub follows_latest: bool,
    /// When the link expires. Absent when it never expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// Public read-only URL, built from the server's configured public base URL.
    pub url: String,
    /// Link-preview image URL, set when the server has link previews
    /// configured. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_image_url: Option<String>,
}

/// Status of the liveness probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    /// The process serves requests. This says nothing about the private routes,
    /// which are unimplemented in this build.
    Ok,
}

/// `GET /healthz` response body. Contains no configuration or version detail
/// beyond the wire schema version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthResponse {
    /// Always [`WIRE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Liveness status.
    pub status: HealthStatus,
}

impl HealthResponse {
    /// The response this build returns for a liveness probe.
    pub const fn ok() -> Self {
        Self {
            schema_version: WIRE_SCHEMA_VERSION,
            status: HealthStatus::Ok,
        }
    }
}

/// `GET /v1/capabilities` response body.
///
/// What this server accepts, for a client to compare with what a bundle
/// requires before it uploads anything. Advisory: the server enforces every
/// rule at admission regardless. It names no credential, namespace, quota,
/// storage backend, local path, or configuration source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesResponse {
    /// Always [`WIRE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The server build.
    pub build: BuildIdentity,
    /// Wire schema versions of the private API this server speaks.
    pub wire_schema_versions: Vec<u32>,
    /// Manifest `schemaVersion` values this server accepts.
    pub manifest_schema_versions: Vec<u32>,
    /// Presentation Profiles enabled on this server. A profile this build knows
    /// but the configuration does not enable is absent.
    pub presentation_profiles: Vec<ProfileCapability>,
    /// Whether the public listener is configured, so that publications work.
    pub public_viewer: bool,
    /// Limits that bound a transfer.
    pub limits: TransferLimits,
}

/// Identity of a server build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildIdentity {
    /// Package name, `etalink-server`.
    pub name: String,
    /// Package version. Shared by every local build, so it does not identify a
    /// deployment on its own.
    pub version: String,
    /// Source revision recorded at build time, when the build recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// One enabled Presentation Profile.
///
/// Names and kinds are strings, not this build's enums: a newer server may
/// report a profile or kind this client does not know, and that must not make
/// the whole report unreadable. A client acts only on names it knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileCapability {
    /// The profile name.
    pub name: String,
    /// Kinds that may request it.
    pub kinds: Vec<String>,
    /// Media types it admits beyond its kinds' allowlists.
    pub data_media_types: Vec<String>,
}

impl ProfileCapability {
    /// The capability entry of `profile`.
    pub fn of(profile: PresentationProfile) -> Self {
        Self {
            name: profile.as_str().to_owned(),
            kinds: profile
                .kinds()
                .iter()
                .map(|kind| kind.as_str().to_owned())
                .collect(),
            data_media_types: profile
                .data_media_types()
                .iter()
                .map(|media_type| (*media_type).to_owned())
                .collect(),
        }
    }
}

/// The transfer limits a client can check a bundle against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferLimits {
    /// `maxUploadBytes`.
    pub max_upload_bytes: u64,
    /// `maxFileBytes`.
    pub max_file_bytes: u64,
    /// `maxFiles`.
    pub max_files: u32,
    /// `maxPathBytes`.
    pub max_path_bytes: u32,
    /// `maxManifestBytes`.
    pub max_manifest_bytes: u64,
    /// `maxRangeBytes`: the largest single range a reader may request.
    pub max_range_bytes: u64,
    /// `maxUploadDurationSeconds`.
    pub max_upload_duration_seconds: u64,
}

impl TransferLimits {
    /// The transfer limits of a configuration.
    pub const fn of(limits: &Limits) -> Self {
        Self {
            max_upload_bytes: limits.max_upload_bytes,
            max_file_bytes: limits.max_file_bytes,
            max_files: limits.max_files,
            max_path_bytes: limits.max_path_bytes,
            max_manifest_bytes: limits.max_manifest_bytes,
            max_range_bytes: limits.max_range_bytes,
            max_upload_duration_seconds: limits.max_upload_duration_seconds,
        }
    }
}

impl CapabilitiesResponse {
    /// The report of a server with these enabled profiles and limits.
    pub fn new(
        build: BuildIdentity,
        profiles: &[PresentationProfile],
        public_viewer: bool,
        limits: &Limits,
    ) -> Self {
        Self {
            schema_version: WIRE_SCHEMA_VERSION,
            build,
            wire_schema_versions: vec![WIRE_SCHEMA_VERSION],
            manifest_schema_versions: vec![MANIFEST_SCHEMA_VERSION],
            presentation_profiles: profiles
                .iter()
                .copied()
                .map(ProfileCapability::of)
                .collect(),
            public_viewer,
            limits: TransferLimits::of(limits),
        }
    }

    /// True when the server reports `profile` as enabled.
    pub fn offers(&self, profile: PresentationProfile) -> bool {
        self.presentation_profiles
            .iter()
            .any(|entry| entry.name == profile.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_requests_are_empty_or_one_known_field() {
        for body in ["", "{}"] {
            assert_eq!(
                PublicationRequest::from_json(body.as_bytes()).unwrap(),
                PublicationRequest::default(),
                "{body:?}"
            );
        }
        assert_eq!(
            PublicationRequest::from_json(br#"{"expiresInSeconds":604800}"#)
                .unwrap()
                .expires_in_seconds,
            Some(604_800)
        );
        for body in [
            "null",
            "[]",
            r#"{"expiresInSeconds":null}"#,
            "not json",
            r#"{"expiresInSeconds":-1}"#,
            r#"{"expiresInSeconds":1.5}"#,
            r#"{"expiresInSeconds":"7d"}"#,
            r#"{"expiresInSeconds":18446744073709551616}"#,
            r#"{"expiresAt":1800000000}"#,
            r#"{"expiresInSeconds":60,"public":true}"#,
        ] {
            let error = PublicationRequest::from_json(body.as_bytes()).unwrap_err();
            assert_eq!(error.code(), crate::ErrorCode::InvalidRequest, "{body}");
        }
    }

    #[test]
    fn a_requested_expiry_is_counted_from_now_and_bounded() {
        let limits = Limits::conservative_defaults();
        let now = Timestamp::from_unix_seconds(1_800_000_000).unwrap();
        let request = |seconds| PublicationRequest {
            expires_in_seconds: Some(seconds),
        };
        assert_eq!(
            PublicationRequest::default()
                .expires_at(now, &limits)
                .unwrap(),
            None
        );
        assert_eq!(
            request(60).expires_at(now, &limits).unwrap(),
            Some(Timestamp::from_unix_seconds(1_800_000_060).unwrap())
        );
        let longest = limits.max_publication_expiry_seconds;
        assert!(request(longest).expires_at(now, &limits).is_ok());
        assert_eq!(
            request(0).expires_at(now, &limits).unwrap_err().code(),
            crate::ErrorCode::InvalidRequest
        );
        assert_eq!(
            request(longest + 1)
                .expires_at(now, &limits)
                .unwrap_err()
                .code(),
            crate::ErrorCode::LimitExceeded
        );
    }
}
