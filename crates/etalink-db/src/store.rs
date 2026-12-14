//! The metadata and policy interface used by the server.

use async_trait::async_trait;

use etalink_core::{
    ArtifactDetail, ArtifactId, ArtifactListEntry, ArtifactListQuery, ArtifactViews,
    CreateUploadRequest, CredentialSecret, DeleteResponse, Error, FileId, FinalizeResponse,
    IdempotencyKey, MediaType, Principal, PublicationId, Sha256Digest, Timestamp, UploadFile,
    UploadId, UploadReservation, UploadState, UploadStatus, VersionDetail, VersionId, VersionList,
    ViewTotals,
};

/// Input of [`MetadataStore::begin_upload`].
#[derive(Debug)]
pub struct BeginUpload<'a> {
    /// The authenticated publisher.
    pub principal: &'a Principal,
    /// Client-supplied idempotency key, already syntax-checked by the API layer.
    pub idempotency_key: &'a IdempotencyKey,
    /// Decoded request. The store derives the request fingerprint from a
    /// deterministic canonical encoding of this value, tags it with a
    /// fingerprint-format version, and compares fingerprints for idempotent
    /// replay.
    pub request: &'a CreateUploadRequest,
    /// Current time, supplied by the caller so tests are deterministic.
    pub now: Timestamp,
}

/// What one file transfer needs to know about its reservation: the result of
/// [`MetadataStore::get_upload_file`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadFileTarget {
    /// The reservation's state now; a `pending` reservation past its expiry is
    /// reported as expired.
    pub state: UploadState,
    /// Reserved version identifier, used to derive the object key.
    pub version_id: VersionId,
    /// The declared file, or `None` when the reservation declares no file with
    /// this identifier.
    pub file: Option<UploadFile>,
}

/// An upload reservation that expired or was abandoned and may be cleaned up.
///
/// The cleanup worker (task B3 for objects, decided by D0 for scheduling) uses
/// `version_id` and `file_ids` to derive object keys, deletes them, and then
/// calls [`MetadataStore::mark_upload_aborted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupCandidate {
    /// Reservation identifier.
    pub upload_id: UploadId,
    /// Reserved version identifier, used to derive object keys.
    pub version_id: VersionId,
    /// Every reserved file identifier, in declaration order.
    ///
    /// The list is not restricted to files with a recorded transfer: an object
    /// written just before a crash has no progress record, and omitting it would
    /// leak that object invisibly. Deriving a key for a file whose object was
    /// never created must therefore be harmless for the object store.
    pub file_ids: Vec<FileId>,
    /// When the reservation expired.
    pub expires_at: Timestamp,
}

/// A tombstoned artifact whose committed objects may be physically removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TombstoneCleanupCandidate {
    /// Tombstoned artifact identifier.
    pub artifact_id: ArtifactId,
    /// Every committed version/file key component for the artifact.
    pub version_files: Vec<(VersionId, FileId)>,
}

/// An active Publication, as recorded by [`MetadataStore::publish_version`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publication {
    /// Unguessable publication identifier; the capability in the public URL.
    pub publication_id: PublicationId,
    /// Artifact of the published version.
    pub artifact_id: ArtifactId,
    /// The version the link serves now. For a link that follows the newest
    /// version, this is the newest version when the call returned.
    pub version_id: VersionId,
    /// When the publication was created.
    pub published_at: Timestamp,
    /// True for an artifact link that always serves the newest version.
    pub follows_latest: bool,
    /// Title of the version the link was created with, from which the URL's
    /// slug is derived. It never changes, so neither does the URL.
    pub title: String,
    /// When the publication expires; `None` when it never does.
    pub expires_at: Option<Timestamp>,
}

/// One artifact of [`MetadataStore::list_artifacts`].
///
/// The store does not know the public origin, so it returns the publication
/// and the server builds `entry.url` from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedArtifact {
    /// The listing entry, with `url` unset.
    pub entry: ArtifactListEntry,
    /// The most recent active publication of any of its versions.
    pub publication: Option<ListedPublication>,
}

/// The publication reported for a listed artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedPublication {
    /// Unguessable publication identifier.
    pub publication_id: PublicationId,
    /// Title of the version the link was created with, from which the URL's
    /// slug is derived.
    pub title: String,
    /// When the publication expires; `None` when it never does.
    pub expires_at: Option<Timestamp>,
}

/// Counted opens of one publication on one UTC day, added by
/// [`MetadataStore::record_publication_views`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewTally {
    /// The publication that was opened.
    pub publication_id: PublicationId,
    /// 00:00 UTC of the day.
    pub day: Timestamp,
    /// Opens by a browser.
    pub views: u64,
    /// Visitors not seen before that day.
    pub visitors: u64,
    /// Fetches by known link preview services.
    pub previews: u64,
    /// The latest of these views, when there is one.
    pub last_viewed_at: Option<Timestamp>,
}

/// A public link resolved by [`MetadataStore::resolve_publication`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPublication {
    /// The version the link serves now, reporting
    /// [`etalink_core::AccessState::Public`].
    pub version: VersionDetail,
    /// Title of the version the link was created with, from which the URL's
    /// slug is derived.
    pub title: String,
}

/// Metadata and policy storage.
///
/// Implementations must be safe to share across tasks (`Send + Sync`) and must
/// enforce the namespace and idempotency rules documented on each method.
#[async_trait]
pub trait MetadataStore: Send + Sync {
    /// Verifies a presented credential secret.
    ///
    /// Returns [`Error::Unauthorized`] for an unknown, expired, or revoked
    /// credential. Must compare secrets in constant time, must never log them,
    /// and must not distinguish "unknown credential" from "expired credential" in
    /// the response.
    async fn authenticate(&self, secret: &CredentialSecret) -> Result<Principal, Error>;

    /// Reserves upload capacity and records the declared bundle.
    ///
    /// Generates the artifact, version, and file identifiers. Idempotent for one
    /// credential and one idempotency key: replaying the same request returns the
    /// stored reservation; replaying the key with a different fingerprint fails
    /// with [`Error::Conflict`] and has no effect.
    ///
    /// Enforces the per-credential concurrency limit and, when the credential has
    /// a cumulative byte quota, that quota: the declared bytes of the
    /// credential's pending reservations plus the committed bytes of its live
    /// (not tombstoned) versions must stay within the quota. Exceeding either
    /// bound fails with [`Error::LimitExceeded`], a failure must release the
    /// reservation, and admission is decided in the same transaction that
    /// records it, so concurrent reservations cannot both slip past the quota.
    async fn begin_upload(&self, request: BeginUpload<'_>) -> Result<UploadReservation, Error>;

    /// Returns the reservation and the files stored so far.
    ///
    /// A reservation in another namespace or belonging to another credential is
    /// [`Error::NotFound`].
    async fn get_upload(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
    ) -> Result<UploadStatus, Error>;

    /// Returns the state of a reservation and one of its declared files.
    ///
    /// The answer [`MetadataStore::get_upload`] would give for that file,
    /// without reading the rest of the file list: a transfer costs the same
    /// whether the reservation declares one file or thousands. A reservation
    /// in another namespace or belonging to another credential is
    /// [`Error::NotFound`]; an undeclared file identifier is `file: None`, so
    /// the caller can report the reservation's state first.
    async fn get_upload_file(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        file_id: &FileId,
    ) -> Result<UploadFileTarget, Error>;

    /// Approves the media type of a replacement and clears the progress a
    /// previous transfer of the same file recorded.
    ///
    /// The caller takes this step *before* it publishes any bytes and records
    /// what it stored afterwards with [`MetadataStore::record_stored_file`].
    /// After this method returns, the reservation reports no stored file for
    /// `file_id` — no length, digest, media type, or store time — so a transfer
    /// that is rejected, fails, is cancelled, or is lost before its record
    /// commits cannot leave the previous attempt's metadata behind for
    /// finalization to commit against bytes that are no longer there.
    ///
    /// `media_type` follows the same rule as
    /// [`MetadataStore::record_stored_file`]: it is the type the server approved
    /// from content inspection, never one derived from a path, an extension, or a
    /// client-supplied value. A type outside the artifact kind's allowlist is
    /// [`Error::Unsupported`] and changes nothing, so a refused replacement
    /// leaves the previous progress and the previous object untouched.
    ///
    /// Enforces the authorization, namespace, pending, expiry, tombstone, and
    /// declared-file checks of `record_stored_file`; a file identifier that was
    /// not declared in this reservation is [`Error::NotFound`]. The checks and the
    /// clear are one transaction: a failed call clears nothing.
    ///
    /// Both this call and `record_stored_file` may be repeated while the
    /// reservation is pending, so a client can retry a transfer until
    /// finalization.
    async fn prepare_stored_file(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        file_id: &FileId,
        media_type: &MediaType,
        prepared_at: Timestamp,
    ) -> Result<(), Error>;

    /// Records one fully received file, with the length and digest computed while
    /// streaming.
    ///
    /// `media_type` is the type the server approved for these bytes — the result
    /// of content inspection, or `application/octet-stream` for a `file`-kind
    /// artifact. It must never be derived from the path, an extension, or a
    /// client-supplied value; a type outside the artifact kind's allowlist is
    /// rejected with [`Error::Unsupported`] and changes nothing. The recorded
    /// type becomes part of the committed inventory at finalization.
    ///
    /// A caller that cannot inspect the bytes has no approved type to supply for
    /// a `web` or `media` artifact: `application/octet-stream` is approved only
    /// for `file`, so an uninspectable file fails closed instead of being
    /// committed with a guessed type.
    ///
    /// Fails with [`Error::Conflict`] when the reservation is no longer pending,
    /// and with [`Error::NotFound`] when the file identifier was not declared in
    /// this reservation. Re-recording the same file identifier replaces the
    /// previous record, including its media type: clients may retry a failed
    /// transfer until finalization.
    #[allow(
        clippy::too_many_arguments,
        reason = "one recorded file's facts are distinct primitives; every call site names them, \
                  and a mistyped argument does not compile"
    )]
    async fn record_stored_file(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        file_id: &FileId,
        size_bytes: u64,
        sha256: Sha256Digest,
        media_type: &MediaType,
        stored_at: Timestamp,
    ) -> Result<(), Error>;

    /// Commits the immutable artifact version.
    ///
    /// Requires every declared file to be stored with its declared length. On
    /// success the version and its inventory become readable and the reservation
    /// becomes [`etalink_core::UploadState::Finalized`]. Idempotent: replaying
    /// the call returns the same result without creating a second version. Fails
    /// with [`Error::Conflict`] when the reservation expired or was aborted, and
    /// with [`Error::InvalidRequest`] when files are missing or lengths differ.
    ///
    /// Before the finalize transaction commits, the prospective inventory is
    /// checked against the artifact kind's media allowlist and, when the manifest
    /// declares an entrypoint, against the entrypoint's media policy (task B1's
    /// rules). A type that is not approved for the kind, or a declared entrypoint
    /// that is not part of the file set, fails with [`Error::Unsupported`] or
    /// [`Error::InvalidRequest`] and leaves no version, no partial inventory, and
    /// no readable artifact.
    async fn finalize_upload(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        finalized_at: Timestamp,
    ) -> Result<FinalizeResponse, Error>;

    /// Abandons a reservation the client no longer needs.
    ///
    /// Requires the `upload` scope and releases the credential's upload slot
    /// immediately: a later `finalize_upload` or file transfer on the same
    /// reservation fails with [`Error::Conflict`]. The declared files stay
    /// recorded so cleanup can delete any objects that were already stored, and
    /// `get_upload` keeps reporting the reservation as `aborted`. Idempotent,
    /// and an expired reservation can still be aborted. A finalized reservation
    /// is [`Error::Conflict`]: an artifact is removed by tombstoning it, never
    /// by aborting its upload. A reservation in another namespace or belonging
    /// to another credential is [`Error::NotFound`].
    async fn abort_upload(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        now: Timestamp,
    ) -> Result<(), Error>;

    /// Reads one artifact.
    async fn get_artifact(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
    ) -> Result<ArtifactDetail, Error>;

    /// Lists live artifacts in the caller's namespace, most recently updated
    /// first, truncated to [`etalink_core::MAX_ARTIFACTS_PER_LISTING`].
    ///
    /// Requires `read_private`. Tombstoned artifacts and reservations without a
    /// committed version are not listed. `query` narrows the listing by the
    /// newest version's kind and title and by access state; the caller has
    /// validated it with [`ArtifactListQuery::validate`].
    async fn list_artifacts(
        &self,
        principal: &Principal,
        query: &ArtifactListQuery,
    ) -> Result<Vec<ListedArtifact>, Error>;

    /// Lists versions of one artifact, newest first, truncated to
    /// [`etalink_core::MAX_VERSIONS_PER_LISTING`].
    async fn list_versions(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
    ) -> Result<VersionList, Error>;

    /// Reads one committed version, including its inventory.
    ///
    /// An unfinalized version does not exist for this method: it returns
    /// [`Error::NotFound`], never a partial inventory.
    async fn get_version(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        version_id: &VersionId,
    ) -> Result<VersionDetail, Error>;

    /// Commits an artifact tombstone.
    ///
    /// Idempotent: repeating the call returns the stored tombstone. After the
    /// commit, every request for the artifact is denied even if object deletion
    /// is still pending. The same transaction withdraws every active publication
    /// of the artifact. Revoking share grants will join it once they exist.
    async fn tombstone_artifact(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        deleted_at: Timestamp,
    ) -> Result<DeleteResponse, Error>;

    /// Schedules (`Some`) or cancels (`None`) an artifact's deletion.
    ///
    /// Requires `delete`. `delete_after` replaces any earlier schedule and must
    /// be later than `now`. An artifact that is unknown, has no committed
    /// version, is in another namespace, is tombstoned, or whose scheduled
    /// deletion has already passed is [`Error::NotFound`]: a passed schedule
    /// cannot be cancelled. Returns the schedule now in force.
    async fn set_retention(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        delete_after: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<Option<Timestamp>, Error>;

    /// Publishes one committed version.
    ///
    /// Requires `publish_public`. Idempotent: while the version has an active
    /// publication, the call returns it, with its expiry replaced by
    /// `expires_at` when that is `Some` and otherwise unchanged. A new
    /// publication expires at `expires_at`, or never when it is `None`;
    /// `expires_at` must be later than `published_at`. A version that is
    /// unknown, not committed, in another namespace, or whose artifact is
    /// tombstoned is [`Error::NotFound`].
    ///
    /// A publication whose expiry has passed is not active: the call records
    /// it as withdrawn at its expiry and creates a new one.
    async fn publish_version(
        &self,
        principal: &Principal,
        version_id: &VersionId,
        published_at: Timestamp,
        expires_at: Option<Timestamp>,
    ) -> Result<Publication, Error>;

    /// Publishes an artifact with a link that always serves its newest
    /// committed version.
    ///
    /// Requires `publish_public`. Idempotent: while the artifact has an active
    /// artifact link, the call returns it; `expires_at` behaves as in
    /// [`MetadataStore::publish_version`]. An artifact that is unknown, has no
    /// committed version, is in another namespace, or is tombstoned is
    /// [`Error::NotFound`].
    async fn publish_artifact(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        published_at: Timestamp,
        expires_at: Option<Timestamp>,
    ) -> Result<Publication, Error>;

    /// Withdraws every active publication of an artifact: its artifact link
    /// and the pinned links of all its versions.
    ///
    /// Requires `publish_public`. Idempotent; the same visibility rules as
    /// [`MetadataStore::publish_artifact`] apply.
    async fn withdraw_artifact_publications(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        withdrawn_at: Timestamp,
    ) -> Result<(), Error>;

    /// Withdraws the active publication of one version.
    ///
    /// Requires `publish_public`. Idempotent: a version without an active
    /// publication succeeds and changes nothing. The same visibility rules as
    /// [`MetadataStore::publish_version`] apply. After the commit,
    /// [`MetadataStore::resolve_publication`] denies the withdrawn identifier.
    async fn withdraw_publication(
        &self,
        principal: &Principal,
        version_id: &VersionId,
        withdrawn_at: Timestamp,
    ) -> Result<(), Error>;

    /// Resolves a public URL's publication identifier to its version.
    ///
    /// This is the only unauthenticated read: the identifier is the capability.
    /// An unknown, withdrawn, or expired identifier and a tombstoned artifact
    /// are all [`Error::NotFound`], so they cannot be told apart. Expiry is
    /// judged against the store's clock: a publication is expired from its
    /// `expires_at` second on. An artifact link
    /// resolves to the newest committed version at the time of the call. The
    /// returned version reports [`etalink_core::AccessState::Public`]; the
    /// returned title is that of the version the link was created with.
    async fn resolve_publication(
        &self,
        publication_id: &PublicationId,
    ) -> Result<ResolvedPublication, Error>;

    /// Adds counted opens to the daily rows of their publications.
    ///
    /// A tally whose publication is unknown or whose artifact is tombstoned is
    /// skipped, so a late batch cannot bring back the rows a deletion removed.
    /// A `day` that is not 00:00 UTC is [`Error::Internal`] and adds nothing.
    /// There is no principal: the public viewer counts anonymous opens.
    async fn record_publication_views(&self, tallies: &[ViewTally]) -> Result<(), Error>;

    /// View totals of the listed artifacts in the caller's namespace.
    ///
    /// Requires `read_private`. An artifact of another namespace, or without a
    /// counted open, is left out, so the result may be shorter than the input.
    async fn artifact_view_totals(
        &self,
        principal: &Principal,
        artifact_ids: &[ArtifactId],
    ) -> Result<Vec<(ArtifactId, ViewTotals)>, Error>;

    /// Totals and the daily breakdown of an artifact's public links.
    ///
    /// Requires `read_private`. An artifact the caller cannot read is
    /// [`Error::NotFound`], as for [`MetadataStore::get_artifact`].
    async fn artifact_views(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
    ) -> Result<ArtifactViews, Error>;

    /// Returns upload reservations whose objects may still exist and whose
    /// cleanup has not been acknowledged.
    ///
    /// Reported are reservations whose expiry has passed before `now`, that no
    /// committed version references, and for which
    /// [`MetadataStore::mark_upload_aborted`] has not recorded a completed
    /// cleanup. Eligibility therefore does not depend on the stored-file
    /// records: an `aborted` reservation that no cleanup run has acknowledged
    /// stays eligible, so an object written before its progress record could
    /// commit is never hidden.
    ///
    /// At most `limit` candidates are returned, oldest expiry first. This method
    /// changes no state: cleanup runs in two phases so that a crash between
    /// deleting objects and updating metadata is retryable.
    async fn cleanup_eligible(
        &self,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<CleanupCandidate>, Error>;

    /// Records that cleanup of one reservation is complete.
    ///
    /// Marks the reservation as aborted, releases its quota, and records the
    /// completion so the reservation is no longer reported by
    /// [`MetadataStore::cleanup_eligible`]. Called only after every object of the
    /// reservation has been deleted (or was never created), which is why the
    /// completion is tracked separately from the stored-file records. Idempotent.
    async fn mark_upload_aborted(&self, upload_id: &UploadId, now: Timestamp) -> Result<(), Error>;

    /// Records tombstones for at most `limit` artifacts whose scheduled
    /// deletion has passed before `now`, oldest schedule first, and returns how
    /// many it recorded.
    ///
    /// Each tombstone carries the scheduled time as its deletion time, and the
    /// artifact's publications are withdrawn in the same transaction, as
    /// [`MetadataStore::tombstone_artifact`] does. Reads already denied these
    /// artifacts; this lets [`MetadataStore::tombstone_cleanup_eligible`]
    /// remove their objects. There is no principal: `etalink-server cleanup`
    /// is an operator command.
    async fn tombstone_overdue_artifacts(&self, now: Timestamp, limit: u32) -> Result<u64, Error>;

    /// Returns bounded tombstones whose physical cleanup is not complete.
    async fn tombstone_cleanup_eligible(
        &self,
        limit: u32,
    ) -> Result<Vec<TombstoneCleanupCandidate>, Error>;

    /// Records completion after every committed object of a tombstone is absent.
    async fn mark_tombstone_cleanup_complete(
        &self,
        artifact_id: &ArtifactId,
        now: Timestamp,
    ) -> Result<(), Error>;
}
