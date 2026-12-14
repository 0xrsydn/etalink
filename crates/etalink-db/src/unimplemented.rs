//! Fail-closed placeholder adapter.
//!
//! [`UnimplementedMetadataStore`] exists so the bootstrap server can be assembled
//! and tested without a database. Every method fails with
//! [`Error::Unsupported`]. It authenticates nobody, stores nothing, and must not
//! be presented as an authorization implementation.

use async_trait::async_trait;

use etalink_core::{
    ArtifactDetail, ArtifactId, CredentialSecret, DeleteResponse, Error, FileId, FinalizeResponse,
    MediaType, Principal, PublicationId, Sha256Digest, Timestamp, UploadId, UploadReservation,
    UploadStatus, VersionDetail, VersionId, VersionList,
};
use etalink_core::{ArtifactViews, ViewTotals};

use crate::store::{
    BeginUpload, CleanupCandidate, ListedArtifact, MetadataStore, Publication, ResolvedPublication,
    UploadFileTarget, ViewTally,
};

/// Metadata storage that refuses every operation.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnimplementedMetadataStore;

impl UnimplementedMetadataStore {
    /// Creates the placeholder adapter.
    pub const fn new() -> Self {
        Self
    }

    /// The error every method returns.
    pub const fn error() -> Error {
        Error::unsupported("metadata store adapter")
    }
}

#[async_trait]
#[allow(
    clippy::unused_async,
    reason = "every method fails closed without awaiting anything"
)]
impl MetadataStore for UnimplementedMetadataStore {
    async fn authenticate(&self, _secret: &CredentialSecret) -> Result<Principal, Error> {
        Err(Self::error())
    }

    async fn begin_upload(&self, _request: BeginUpload<'_>) -> Result<UploadReservation, Error> {
        Err(Self::error())
    }

    async fn get_upload(
        &self,
        _principal: &Principal,
        _upload_id: &UploadId,
    ) -> Result<UploadStatus, Error> {
        Err(Self::error())
    }

    async fn get_upload_file(
        &self,
        _principal: &Principal,
        _upload_id: &UploadId,
        _file_id: &FileId,
    ) -> Result<UploadFileTarget, Error> {
        Err(Self::error())
    }

    async fn prepare_stored_file(
        &self,
        _principal: &Principal,
        _upload_id: &UploadId,
        _file_id: &FileId,
        _media_type: &MediaType,
        _prepared_at: Timestamp,
    ) -> Result<(), Error> {
        Err(Self::error())
    }

    async fn record_stored_file(
        &self,
        _principal: &Principal,
        _upload_id: &UploadId,
        _file_id: &FileId,
        _size_bytes: u64,
        _sha256: Sha256Digest,
        _media_type: &MediaType,
        _stored_at: Timestamp,
    ) -> Result<(), Error> {
        Err(Self::error())
    }

    async fn finalize_upload(
        &self,
        _principal: &Principal,
        _upload_id: &UploadId,
        _finalized_at: Timestamp,
    ) -> Result<FinalizeResponse, Error> {
        Err(Self::error())
    }

    async fn abort_upload(
        &self,
        _principal: &Principal,
        _upload_id: &UploadId,
        _now: Timestamp,
    ) -> Result<(), Error> {
        Err(Self::error())
    }

    async fn get_artifact(
        &self,
        _principal: &Principal,
        _artifact_id: &ArtifactId,
    ) -> Result<ArtifactDetail, Error> {
        Err(Self::error())
    }

    async fn list_versions(
        &self,
        _principal: &Principal,
        _artifact_id: &ArtifactId,
    ) -> Result<VersionList, Error> {
        Err(Self::error())
    }

    async fn get_version(
        &self,
        _principal: &Principal,
        _artifact_id: &ArtifactId,
        _version_id: &VersionId,
    ) -> Result<VersionDetail, Error> {
        Err(Self::error())
    }

    async fn tombstone_artifact(
        &self,
        _principal: &Principal,
        _artifact_id: &ArtifactId,
        _deleted_at: Timestamp,
    ) -> Result<DeleteResponse, Error> {
        Err(Self::error())
    }

    async fn list_artifacts(
        &self,
        _principal: &Principal,
        _query: &etalink_core::ArtifactListQuery,
    ) -> Result<Vec<ListedArtifact>, Error> {
        Err(Self::error())
    }

    async fn publish_version(
        &self,
        _principal: &Principal,
        _version_id: &VersionId,
        _published_at: Timestamp,
        _expires_at: Option<Timestamp>,
    ) -> Result<Publication, Error> {
        Err(Self::error())
    }

    async fn publish_artifact(
        &self,
        _principal: &Principal,
        _artifact_id: &ArtifactId,
        _published_at: Timestamp,
        _expires_at: Option<Timestamp>,
    ) -> Result<Publication, Error> {
        Err(Self::error())
    }

    async fn withdraw_artifact_publications(
        &self,
        _principal: &Principal,
        _artifact_id: &ArtifactId,
        _withdrawn_at: Timestamp,
    ) -> Result<(), Error> {
        Err(Self::error())
    }

    async fn withdraw_publication(
        &self,
        _principal: &Principal,
        _version_id: &VersionId,
        _withdrawn_at: Timestamp,
    ) -> Result<(), Error> {
        Err(Self::error())
    }

    async fn resolve_publication(
        &self,
        _publication_id: &PublicationId,
    ) -> Result<ResolvedPublication, Error> {
        Err(Self::error())
    }

    async fn record_publication_views(&self, _tallies: &[ViewTally]) -> Result<(), Error> {
        Err(Self::error())
    }

    async fn artifact_view_totals(
        &self,
        _principal: &Principal,
        _artifact_ids: &[ArtifactId],
    ) -> Result<Vec<(ArtifactId, ViewTotals)>, Error> {
        Err(Self::error())
    }

    async fn artifact_views(
        &self,
        _principal: &Principal,
        _artifact_id: &ArtifactId,
    ) -> Result<ArtifactViews, Error> {
        Err(Self::error())
    }

    async fn cleanup_eligible(
        &self,
        _now: Timestamp,
        _limit: u32,
    ) -> Result<Vec<CleanupCandidate>, Error> {
        Err(Self::error())
    }

    async fn mark_upload_aborted(
        &self,
        _upload_id: &UploadId,
        _now: Timestamp,
    ) -> Result<(), Error> {
        Err(Self::error())
    }

    async fn set_retention(
        &self,
        _principal: &Principal,
        _artifact_id: &ArtifactId,
        _delete_after: Option<Timestamp>,
        _now: Timestamp,
    ) -> Result<Option<Timestamp>, Error> {
        Err(Self::error())
    }

    async fn tombstone_overdue_artifacts(
        &self,
        _now: Timestamp,
        _limit: u32,
    ) -> Result<u64, Error> {
        Err(Self::error())
    }

    async fn tombstone_cleanup_eligible(
        &self,
        _limit: u32,
    ) -> Result<Vec<crate::store::TombstoneCleanupCandidate>, Error> {
        Err(Self::error())
    }

    async fn mark_tombstone_cleanup_complete(
        &self,
        _artifact_id: &ArtifactId,
        _now: Timestamp,
    ) -> Result<(), Error> {
        Err(Self::error())
    }
}
