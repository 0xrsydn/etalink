//! SQLite-backed metadata and policy storage.
//!
//! [`SqliteMetadataStore`] implements [`MetadataStore`]
//! against one SQLite database in WAL mode with foreign keys enforced. Every
//! state transition runs in a single `BEGIN IMMEDIATE` transaction, so a failure
//! leaves no half-applied change and no client-visible partial state.
//!
//! Policy enforced here, in addition to each method's contract:
//!
//! - Every scoped method re-reads the credential row and its scopes from the
//!   database before touching resource state; there is no positive authorization
//!   cache. A credential that was revoked, expired, or had a scope removed since
//!   a previous call is rejected by the next call.
//! - Namespace comparison is exact: no trimming, case folding, prefix, or
//!   wildcard matching. A resource in another namespace is reported as
//!   [`Error::NotFound`], identical to an unknown identifier.
//! - Credentials store a SHA-256 digest of the secret only, compared without an
//!   early exit. Credential secrets never appear in this crate's errors, audit
//!   rows, or logs.
//! - Media types are never derived from a path or an extension: the caller
//!   supplies the type approved for the stored bytes, and finalization
//!   re-validates the whole inventory — including the entrypoint's type —
//!   against task B1's per-kind rules before anything is committed.
//! - A credential's byte quota is charged with the declared bytes of its pending
//!   reservations plus the committed bytes of its live versions, and admission
//!   is decided in the same transaction that records the reservation.
//! - Cleanup eligibility ends only when a cleanup run is acknowledged through
//!   `cleanup_completed_at`, never when no stored-file record remains.
//!
//! [`Error`] is [`etalink_core::Error`].

pub(crate) mod artifacts;
pub(crate) mod cleanup;
pub(crate) mod credentials;
pub(crate) mod error;
pub(crate) mod fingerprint;
pub(crate) mod inventory_cache;
pub(crate) mod publications;
pub(crate) mod schema;
pub mod secrets;
pub(crate) mod uploads;
pub(crate) mod views;

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::pool::PoolConnection;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Connection, Row, Sqlite, SqliteConnection, Transaction};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::Instrument;

use etalink_core::{
    ArtifactDetail, ArtifactId, ArtifactKind, CredentialId, CredentialSecret, DeleteResponse,
    Error, FileId, FinalizeResponse, Limits, MediaType, Namespace, PresentationProfile, Principal,
    PublicationId, Scope, Sha256Digest, Timestamp, UploadId, UploadReservation, UploadState,
    UploadStatus, VersionDetail, VersionId, VersionList,
};
use etalink_core::{ArtifactViews, ViewTotals};

use crate::store::{BeginUpload, CleanupCandidate, MetadataStore, UploadFileTarget};
use crate::store::{
    ListedArtifact, Publication, ResolvedPublication, TombstoneCleanupCandidate, ViewTally,
};

pub use cleanup::MAX_CLEANUP_BATCH;
pub use credentials::CredentialRecord;
use error::{map_db_error, map_open_error};

/// Connections kept in the pool. SQLite allows one writer at a time; the pool
/// exists so concurrent reads, and tests that need two connections, do not
/// serialize on a single one.
pub(crate) const POOL_CONNECTIONS: u32 = 5;

/// How long a caller waits for a connection, or for a write lock that another
/// process holds, before failing. Writers inside this process queue on
/// [`SqliteMetadataStore::begin_write`] instead and do not use this allowance.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long opening the database may take: creating the file, switching it to
/// WAL, and applying migrations, each with a synchronous write to disk. No
/// request waits on it, and on a slow or busy disk it takes longer than
/// [`BUSY_TIMEOUT`].
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Current time source for the operations that do not take a caller-supplied
/// timestamp: `authenticate` and `get_upload`. Every other operation uses the
/// timestamp the caller passes, so tests are deterministic and no operation
/// silently substitutes its own clock for the caller's.
pub trait Clock: fmt::Debug + Send + Sync {
    /// The current time.
    fn now(&self) -> Result<Timestamp, Error>;
}

/// The operating-system clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Result<Timestamp, Error> {
        Timestamp::now()
    }
}

/// Metadata and policy storage backed by one SQLite database file.
pub struct SqliteMetadataStore {
    pool: SqlitePool,
    /// Queue of this process's writers; see [`SqliteMetadataStore::begin_write`].
    writers: Arc<Mutex<()>>,
    limits: Limits,
    clock: Arc<dyn Clock>,
    /// Bounds the audit rows that failed authentication may append.
    auth_failure_audit: credentials::AuthFailureAuditBudget,
    /// Committed inventories, which never change once written.
    inventories: inventory_cache::InventoryCache,
}

/// The span of one store operation.
///
/// Every log line written while the operation runs carries its name, so a
/// database failure says which operation met it. The span is at the error
/// level so that no log filter that shows the failure hides its context.
fn operation(name: &'static str) -> tracing::Span {
    tracing::error_span!("store", op = name)
}

/// A write transaction that holds this process's turn to write.
///
/// The turn passes to the next writer when the transaction commits, rolls back,
/// or is dropped.
pub(crate) struct WriteTransaction {
    // Declared first so the transaction ends before the turn is released.
    transaction: Transaction<'static, Sqlite>,
    _turn: OwnedMutexGuard<()>,
}

impl WriteTransaction {
    /// Commits the transaction.
    pub(crate) async fn commit(self) -> Result<(), sqlx::Error> {
        self.transaction.commit().await
    }

    /// Rolls the transaction back.
    pub(crate) async fn rollback(self) -> Result<(), sqlx::Error> {
        self.transaction.rollback().await
    }
}

impl std::ops::Deref for WriteTransaction {
    type Target = SqliteConnection;

    fn deref(&self) -> &SqliteConnection {
        &self.transaction
    }
}

impl std::ops::DerefMut for WriteTransaction {
    fn deref_mut(&mut self) -> &mut SqliteConnection {
        &mut self.transaction
    }
}

impl fmt::Debug for SqliteMetadataStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteMetadataStore")
            .field("limits", &self.limits)
            .field("clock", &self.clock)
            .finish_non_exhaustive()
    }
}

impl SqliteMetadataStore {
    /// Opens (or creates) the metadata database at `path` and applies migrations.
    ///
    /// The parent directory must exist; the store never creates directories and
    /// never falls back to an in-memory database. Invalid limits, an unreadable
    /// path, or a database written by a newer schema version are errors, not
    /// permissive defaults.
    pub async fn open(path: impl AsRef<Path>, limits: Limits) -> Result<Self, Error> {
        Self::open_with_clock(path, limits, Arc::new(SystemClock)).await
    }

    /// Opens the database with an explicit clock.
    ///
    /// Tests use a fixed clock to exercise credential expiry and reservation
    /// expiry without sleeping.
    pub async fn open_with_clock(
        path: impl AsRef<Path>,
        limits: Limits,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        limits.validate()?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);
        // The first connection creates and migrates the database outside the
        // pool, under OPEN_TIMEOUT; the pool's connections, opened when
        // requests need them, find it ready and wait at most BUSY_TIMEOUT.
        tokio::time::timeout(OPEN_TIMEOUT, Self::prepare(&options))
            .await
            .map_err(|_| {
                Error::Unavailable(format!(
                    "metadata database could not be opened: not ready within {} seconds",
                    OPEN_TIMEOUT.as_secs()
                ))
            })??;
        let pool = SqlitePoolOptions::new()
            .max_connections(POOL_CONNECTIONS)
            .acquire_timeout(BUSY_TIMEOUT)
            .connect_lazy_with(options);
        Ok(Self {
            pool,
            writers: Arc::new(Mutex::new(())),
            limits,
            clock,
            auth_failure_audit: credentials::AuthFailureAuditBudget::new(),
            inventories: inventory_cache::InventoryCache::new(),
        })
    }

    /// Creates the database if it is missing, switches it to WAL, and applies
    /// migrations, on one connection that is closed afterwards.
    async fn prepare(options: &SqliteConnectOptions) -> Result<(), Error> {
        let mut connection = SqliteConnection::connect_with(options)
            .await
            .map_err(map_open_error)?;
        let applied = schema::apply(&mut connection).await;
        // A failure to close leaves nothing behind that the pool would reuse.
        let _ = connection.close().await;
        applied
    }

    /// Closes the pool and waits for in-flight statements to finish.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// The cache of committed inventories.
    pub(crate) fn inventories(&self) -> &inventory_cache::InventoryCache {
        &self.inventories
    }

    /// The limits this store enforces on reservations and stored files.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// The clock used by `authenticate` and `get_upload`.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Acquires a read connection.
    pub(crate) async fn read(&self) -> Result<PoolConnection<Sqlite>, Error> {
        self.pool.acquire().await.map_err(map_db_error)
    }

    /// Starts a write transaction with `BEGIN IMMEDIATE`.
    ///
    /// Taking the write lock up front avoids the deferred-transaction upgrade
    /// failure two concurrent writers would otherwise provoke. Dropping the
    /// transaction without committing rolls it back.
    ///
    /// SQLite allows one writer at a time and makes the others poll for the
    /// lock, in no order, until `busy_timeout` fails them. On a slow disk a
    /// burst of writers therefore starved one of them into an error. This
    /// process's writers wait here instead, first come first served and before
    /// they take a pool connection, so a burst costs time, not a failure, and
    /// leaves the other connections to readers. `busy_timeout` still bounds
    /// the wait for a lock held by another process.
    ///
    /// The start runs as its own task, so it finishes even when the caller is
    /// dropped part-way, as a request is when its client disconnects. `sqlx`
    /// checks a custom `BEGIN` after the statement has run; a caller dropped
    /// between the two left the transaction open on a pooled connection, which
    /// held the write lock and failed every later writer until a restart. A
    /// start that outlives its caller is rolled back when its result drops.
    pub(crate) async fn begin_write(&self) -> Result<WriteTransaction, Error> {
        let pool = self.pool.clone();
        let writers = Arc::clone(&self.writers);
        let start = tokio::spawn(async move {
            let turn = writers.lock_owned().await;
            let transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
            Ok::<_, sqlx::Error>(WriteTransaction {
                transaction,
                _turn: turn,
            })
        });
        match start.await {
            Ok(started) => started.map_err(map_db_error),
            Err(_) => {
                tracing::error!(kind = "begin_task_failed", "metadata database error");
                Err(Error::Internal("metadata database error".to_owned()))
            }
        }
    }

    /// Re-reads the credential named by `principal` and requires `scope`.
    ///
    /// Returns the namespace recorded for the credential, which every caller
    /// uses for its resource filters: the namespace inside the `Principal` value
    /// is only cross-checked, never trusted as the scope of a query.
    ///
    /// * unknown, revoked, or expired credential → [`Error::Unauthorized`]
    /// * principal namespace differing from the stored one → [`Error::Unauthorized`]
    /// * missing scope → [`Error::Forbidden`]
    /// * an unknown or reserved scope grants nothing: only the scope a caller
    ///   requires is accepted.
    pub(crate) async fn authorize(
        &self,
        connection: &mut SqliteConnection,
        principal: &Principal,
        scope: Scope,
    ) -> Result<Namespace, Error> {
        let now = self.clock.now()?.unix_seconds();
        let row = sqlx::query(
            "SELECT namespace, expires_at, revoked_at FROM credentials WHERE credential_id = ?",
        )
        .bind(principal.credential_id.as_str())
        .fetch_optional(&mut *connection)
        .await
        .map_err(map_db_error)?
        .ok_or(Error::Unauthorized)?;

        let revoked: Option<i64> = row.try_get("revoked_at").map_err(map_db_error)?;
        let expires: Option<i64> = row.try_get("expires_at").map_err(map_db_error)?;
        if revoked.is_some() || expires.is_some_and(|expires| expires <= now) {
            return Err(Error::Unauthorized);
        }
        let namespace: String = row.try_get("namespace").map_err(map_db_error)?;
        let namespace = stored(Namespace::parse(&namespace), "credential namespace")?;
        if namespace != principal.namespace {
            return Err(Error::Unauthorized);
        }
        let scopes = credentials::load_scopes(connection, &principal.credential_id).await?;
        if !scopes.contains(&scope) {
            return Err(Error::Forbidden);
        }
        Ok(namespace)
    }
}

/// One audit row to append inside the caller's transaction.
///
/// `detail` carries identifiers, counts, and result codes only. A credential
/// secret, a request body, an artifact path, or artifact content must never be
/// passed here.
pub(crate) struct AuditEvent<'a> {
    /// When the event happened.
    pub at: Timestamp,
    /// Stable action name, for example `upload_reserved`.
    pub action: &'a str,
    /// `allowed` or `denied`.
    pub outcome: &'a str,
    /// Credential responsible, when it is known.
    pub actor_credential_id: Option<&'a CredentialId>,
    /// Namespace the action applied to, when it is known.
    pub namespace: Option<&'a Namespace>,
    /// Identifier the action applied to, for example an upload identifier.
    pub subject: Option<&'a str>,
    /// Secret-free detail, for example `bytes=4096`.
    pub detail: Option<&'a str>,
}

/// Appends one audit row.
pub(crate) async fn audit(
    connection: &mut SqliteConnection,
    event: AuditEvent<'_>,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO audit_events \
         (at, action, outcome, actor_credential_id, namespace, subject, detail) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(event.at.unix_seconds())
    .bind(event.action)
    .bind(event.outcome)
    .bind(event.actor_credential_id.map(CredentialId::as_str))
    .bind(event.namespace.map(Namespace::as_str))
    .bind(event.subject)
    .bind(event.detail)
    .execute(&mut *connection)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

/// Converts a value read from the database, treating a parse failure as an
/// internal state error rather than a client error.
pub(crate) fn stored<T>(parsed: Result<T, Error>, what: &str) -> Result<T, Error> {
    parsed.map_err(|_| Error::Internal(format!("stored {what} is malformed")))
}

/// Converts a byte count to the SQLite integer representation.
pub(crate) fn as_sql_integer(value: u64, what: &str) -> Result<i64, Error> {
    i64::try_from(value).map_err(|_| Error::Internal(format!("{what} does not fit an integer")))
}

/// Converts a SQLite integer to an unsigned count.
pub(crate) fn as_byte_count(value: i64, what: &str) -> Result<u64, Error> {
    u64::try_from(value).map_err(|_| Error::Internal(format!("stored {what} is negative")))
}

/// Parses a stored credential scope.
pub(crate) fn parse_scope(text: &str) -> Result<Scope, Error> {
    match text {
        "upload" => Ok(Scope::Upload),
        "read_private" => Ok(Scope::ReadPrivate),
        "delete" => Ok(Scope::Delete),
        "share" => Ok(Scope::Share),
        "publish_public" => Ok(Scope::PublishPublic),
        "revoke" => Ok(Scope::Revoke),
        _ => Err(Error::Internal(
            "stored credential scope is unknown".to_owned(),
        )),
    }
}

/// Parses a stored upload state.
pub(crate) fn parse_upload_state(text: &str) -> Result<UploadState, Error> {
    match text {
        "pending" => Ok(UploadState::Pending),
        "finalized" => Ok(UploadState::Finalized),
        "expired" => Ok(UploadState::Expired),
        "aborted" => Ok(UploadState::Aborted),
        _ => Err(Error::Internal("stored upload state is unknown".to_owned())),
    }
}

/// The stored form of an artifact kind.
///
/// A unit test keeps this in step with the wire representation, so a change to
/// the serde spelling cannot silently change stored rows or recorded request
/// fingerprints.
pub(crate) fn kind_text(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Web => "web",
        ArtifactKind::Media => "media",
        ArtifactKind::File => "file",
    }
}

/// Parses a stored Presentation Profile: NULL is the default profile.
///
/// A value this build does not know is a malformed stored value, so the read
/// fails closed rather than serving the version under another profile.
pub(crate) fn parse_stored_profile(
    text: Option<&str>,
) -> Result<Option<PresentationProfile>, Error> {
    text.map(|text| {
        stored(
            etalink_core::parse_presentation_profile(text),
            "presentation profile",
        )
    })
    .transpose()
}

/// Parses a stored artifact kind.
pub(crate) fn parse_kind(text: &str) -> Result<ArtifactKind, Error> {
    match text {
        "web" => Ok(ArtifactKind::Web),
        "media" => Ok(ArtifactKind::Media),
        "file" => Ok(ArtifactKind::File),
        _ => Err(Error::Internal(
            "stored artifact kind is unknown".to_owned(),
        )),
    }
}

#[async_trait]
impl MetadataStore for SqliteMetadataStore {
    async fn authenticate(&self, secret: &CredentialSecret) -> Result<Principal, Error> {
        credentials::authenticate(self, secret)
            .instrument(operation("authenticate"))
            .await
    }

    async fn begin_upload(&self, request: BeginUpload<'_>) -> Result<UploadReservation, Error> {
        uploads::begin_upload(self, request)
            .instrument(operation("begin_upload"))
            .await
    }

    async fn get_upload(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
    ) -> Result<UploadStatus, Error> {
        uploads::get_upload(self, principal, upload_id)
            .instrument(operation("get_upload"))
            .await
    }

    async fn get_upload_file(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        file_id: &FileId,
    ) -> Result<UploadFileTarget, Error> {
        uploads::get_upload_file(self, principal, upload_id, file_id)
            .instrument(operation("get_upload_file"))
            .await
    }

    async fn prepare_stored_file(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        file_id: &FileId,
        media_type: &MediaType,
        prepared_at: Timestamp,
    ) -> Result<(), Error> {
        uploads::prepare_stored_file(self, principal, upload_id, file_id, media_type, prepared_at)
            .instrument(operation("prepare_stored_file"))
            .await
    }

    async fn record_stored_file(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        file_id: &FileId,
        size_bytes: u64,
        sha256: Sha256Digest,
        media_type: &MediaType,
        stored_at: Timestamp,
    ) -> Result<(), Error> {
        uploads::record_stored_file(
            self, principal, upload_id, file_id, size_bytes, sha256, media_type, stored_at,
        )
        .instrument(operation("record_stored_file"))
        .await
    }

    async fn finalize_upload(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        finalized_at: Timestamp,
    ) -> Result<FinalizeResponse, Error> {
        uploads::finalize_upload(self, principal, upload_id, finalized_at)
            .instrument(operation("finalize_upload"))
            .await
    }

    async fn abort_upload(
        &self,
        principal: &Principal,
        upload_id: &UploadId,
        now: Timestamp,
    ) -> Result<(), Error> {
        uploads::abort_upload(self, principal, upload_id, now)
            .instrument(operation("abort_upload"))
            .await
    }

    async fn get_artifact(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
    ) -> Result<ArtifactDetail, Error> {
        artifacts::get_artifact(self, principal, artifact_id)
            .instrument(operation("get_artifact"))
            .await
    }

    async fn list_artifacts(
        &self,
        principal: &Principal,
        query: &etalink_core::ArtifactListQuery,
    ) -> Result<Vec<ListedArtifact>, Error> {
        artifacts::list_artifacts(self, principal, query)
            .instrument(operation("list_artifacts"))
            .await
    }

    async fn list_versions(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
    ) -> Result<VersionList, Error> {
        artifacts::list_versions(self, principal, artifact_id)
            .instrument(operation("list_versions"))
            .await
    }

    async fn get_version(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        version_id: &VersionId,
    ) -> Result<VersionDetail, Error> {
        artifacts::get_version(self, principal, artifact_id, version_id)
            .instrument(operation("get_version"))
            .await
    }

    async fn tombstone_artifact(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        deleted_at: Timestamp,
    ) -> Result<DeleteResponse, Error> {
        artifacts::tombstone_artifact(self, principal, artifact_id, deleted_at)
            .instrument(operation("tombstone_artifact"))
            .await
    }

    async fn set_retention(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        delete_after: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<Option<Timestamp>, Error> {
        artifacts::set_retention(self, principal, artifact_id, delete_after, now)
            .instrument(operation("set_retention"))
            .await
    }

    async fn publish_version(
        &self,
        principal: &Principal,
        version_id: &VersionId,
        published_at: Timestamp,
        expires_at: Option<Timestamp>,
    ) -> Result<Publication, Error> {
        publications::publish_version(self, principal, version_id, published_at, expires_at)
            .instrument(operation("publish_version"))
            .await
    }

    async fn publish_artifact(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        published_at: Timestamp,
        expires_at: Option<Timestamp>,
    ) -> Result<Publication, Error> {
        publications::publish_artifact(self, principal, artifact_id, published_at, expires_at)
            .instrument(operation("publish_artifact"))
            .await
    }

    async fn withdraw_artifact_publications(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
        withdrawn_at: Timestamp,
    ) -> Result<(), Error> {
        publications::withdraw_artifact_publications(self, principal, artifact_id, withdrawn_at)
            .instrument(operation("withdraw_artifact_publications"))
            .await
    }

    async fn withdraw_publication(
        &self,
        principal: &Principal,
        version_id: &VersionId,
        withdrawn_at: Timestamp,
    ) -> Result<(), Error> {
        publications::withdraw_publication(self, principal, version_id, withdrawn_at)
            .instrument(operation("withdraw_publication"))
            .await
    }

    async fn resolve_publication(
        &self,
        publication_id: &PublicationId,
    ) -> Result<ResolvedPublication, Error> {
        publications::resolve_publication(self, publication_id)
            .instrument(operation("resolve_publication"))
            .await
    }

    async fn record_publication_views(&self, tallies: &[ViewTally]) -> Result<(), Error> {
        views::record_publication_views(self, tallies)
            .instrument(operation("record_publication_views"))
            .await
    }

    async fn artifact_view_totals(
        &self,
        principal: &Principal,
        artifact_ids: &[ArtifactId],
    ) -> Result<Vec<(ArtifactId, ViewTotals)>, Error> {
        views::artifact_view_totals(self, principal, artifact_ids)
            .instrument(operation("artifact_view_totals"))
            .await
    }

    async fn artifact_views(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
    ) -> Result<ArtifactViews, Error> {
        views::artifact_views(self, principal, artifact_id)
            .instrument(operation("artifact_views"))
            .await
    }

    async fn cleanup_eligible(
        &self,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<CleanupCandidate>, Error> {
        cleanup::cleanup_eligible(self, now, limit)
            .instrument(operation("cleanup_eligible"))
            .await
    }

    async fn mark_upload_aborted(&self, upload_id: &UploadId, now: Timestamp) -> Result<(), Error> {
        cleanup::mark_upload_aborted(self, upload_id, now)
            .instrument(operation("mark_upload_aborted"))
            .await
    }

    async fn tombstone_overdue_artifacts(&self, now: Timestamp, limit: u32) -> Result<u64, Error> {
        artifacts::tombstone_overdue_artifacts(self, now, limit)
            .instrument(operation("tombstone_overdue_artifacts"))
            .await
    }

    async fn tombstone_cleanup_eligible(
        &self,
        limit: u32,
    ) -> Result<Vec<TombstoneCleanupCandidate>, Error> {
        cleanup::tombstone_cleanup_eligible(self, limit)
            .instrument(operation("tombstone_cleanup_eligible"))
            .await
    }

    async fn mark_tombstone_cleanup_complete(
        &self,
        artifact_id: &ArtifactId,
        now: Timestamp,
    ) -> Result<(), Error> {
        cleanup::mark_tombstone_cleanup_complete(self, artifact_id, now)
            .instrument(operation("mark_tombstone_cleanup_complete"))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without the writer queue the second writer polls SQLite for the lock
    /// and fails with `SQLITE_BUSY` once `busy_timeout` passes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_writer_waits_past_the_busy_timeout_for_its_turn() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteMetadataStore::open(
            directory.path().join("meta.db"),
            Limits::conservative_defaults(),
        )
        .await
        .unwrap();
        let store = Arc::new(store);

        let held = store.begin_write().await.unwrap();
        let waiting = tokio::spawn({
            let store = Arc::clone(&store);
            async move { store.begin_write().await.map(drop) }
        });
        std::thread::sleep(BUSY_TIMEOUT + Duration::from_millis(500));
        assert!(
            !waiting.is_finished(),
            "a second writer ran beside the first"
        );
        held.rollback().await.unwrap();

        waiting
            .await
            .unwrap()
            .expect("the queued writer got its turn");
    }

    /// A request whose client disconnects is dropped wherever it waits. A
    /// writer dropped just as its `BEGIN` succeeded must not leave the
    /// transaction open on a pooled connection: that would hold the write lock
    /// for good and fail every later writer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_writer_dropped_while_it_starts_leaves_no_open_transaction() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteMetadataStore::open(
            directory.path().join("meta.db"),
            Limits::conservative_defaults(),
        )
        .await
        .unwrap();

        // Drop a starting writer after each number of polls it can take, so
        // the drop lands on every point where a start waits.
        for polls in 0..16 {
            for _ in 0..POOL_CONNECTIONS {
                let mut start = std::pin::pin!(store.begin_write());
                let mut left = polls;
                std::future::poll_fn(|context| {
                    if left == 0 {
                        return std::task::Poll::Ready(());
                    }
                    left -= 1;
                    start.as_mut().poll(context).map(drop)
                })
                .await;
            }
        }

        // Every pooled connection must still be able to start a transaction.
        for _ in 0..POOL_CONNECTIONS * 2 {
            let transaction = store.begin_write().await.expect("a later writer starts");
            transaction.commit().await.unwrap();
        }
    }

    #[test]
    fn upload_states_parse_and_unknown_values_fail_closed() {
        for (text, state) in [
            ("pending", UploadState::Pending),
            ("finalized", UploadState::Finalized),
            ("expired", UploadState::Expired),
            ("aborted", UploadState::Aborted),
        ] {
            assert_eq!(parse_upload_state(text).unwrap(), state);
        }
        for unknown in ["PENDING", "in-progress", ""] {
            assert!(parse_upload_state(unknown).is_err(), "{unknown}");
        }
    }

    #[test]
    fn stored_helpers_fail_closed_on_malformed_values() {
        assert_eq!(stored(Ok::<_, Error>(7), "value").unwrap(), 7);
        assert_eq!(
            stored(Err::<u8, _>(Error::NotFound), "value")
                .unwrap_err()
                .code(),
            etalink_core::ErrorCode::Internal
        );
        assert_eq!(as_sql_integer(5, "value").unwrap(), 5);
        assert!(as_sql_integer(u64::MAX, "value").is_err());
        assert_eq!(as_byte_count(5, "value").unwrap(), 5);
        assert!(as_byte_count(-1, "value").is_err());
    }
}
