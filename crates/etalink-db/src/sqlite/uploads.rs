//! Upload reservations, stored files, and immutable finalization.
//!
//! Lifecycle implemented here:
//!
//! ```text
//! pending --finalize--> finalized   (version and inventory committed in one transaction)
//!    |  \___expire____> expired     (expiry reached; no version exists)
//!    \_______abort____> aborted     (client abort or cleanup; no version exists)
//! ```
//!
//! A reservation holds a bounded number of declared files and a bounded declared
//! byte total, and counts against the credential's concurrency limit while it is
//! `pending`. Finalization, expiry, and abort each release that slot by leaving
//! `pending`. An unfinalized artifact has no `versions` row, so every read path
//! reports it as missing; a partial inventory is never returned.

use std::collections::HashSet;

use etalink_core::{
    AccessState, ArtifactId, ArtifactKind, CreateUploadRequest, Error, FileId, FinalizeResponse,
    LifecycleState, Limits, MediaType, Namespace, PresentationProfile, Principal, Scope,
    Sha256Digest, StoredFile, Timestamp, UploadFile, UploadId, UploadReservation, UploadState,
    UploadStatus, VersionId, approve_entrypoint_media_type, approve_media_type_in_profile,
    approve_preview_image_media_type,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};

use crate::store::{BeginUpload, UploadFileTarget};

use super::artifacts::past_deletion;
use super::credentials::CredentialBytes;
use super::fingerprint::{FINGERPRINT_FORMAT_VERSION, fingerprint};
use super::publications::expiry_clock;
use super::{
    AuditEvent, SqliteMetadataStore, as_byte_count, as_sql_integer, audit, error::map_db_error,
    kind_text, parse_kind, parse_stored_profile, parse_upload_state, stored,
};

const UPLOAD_COLUMNS: &str = "upload_id, artifact_id, version_id, credential_id, namespace, state, expires_at, \
     title, kind, entrypoint, description, preview_image, presentation_profile";
const FILE_COLUMNS: &str = "file_id, path, declared_size_bytes, media_type, \
                             stored_size_bytes, stored_sha256, stored_at";

/// One reservation row.
struct UploadRow {
    upload_id: String,
    artifact_id: String,
    version_id: String,
    credential_id: String,
    namespace: String,
    state: UploadState,
    expires_at: i64,
    title: String,
    kind: ArtifactKind,
    entrypoint: Option<String>,
    description: Option<String>,
    preview_image: Option<String>,
    presentation_profile: Option<PresentationProfile>,
}

impl UploadRow {
    fn from_row(row: &SqliteRow) -> Result<Self, Error> {
        let state: String = row.try_get("state").map_err(map_db_error)?;
        let kind: String = row.try_get("kind").map_err(map_db_error)?;
        Ok(Self {
            upload_id: row.try_get("upload_id").map_err(map_db_error)?,
            artifact_id: row.try_get("artifact_id").map_err(map_db_error)?,
            version_id: row.try_get("version_id").map_err(map_db_error)?,
            credential_id: row.try_get("credential_id").map_err(map_db_error)?,
            namespace: row.try_get("namespace").map_err(map_db_error)?,
            state: stored(parse_upload_state(&state), "upload state")?,
            expires_at: row.try_get("expires_at").map_err(map_db_error)?,
            title: row.try_get("title").map_err(map_db_error)?,
            kind: stored(parse_kind(&kind), "artifact kind")?,
            entrypoint: row.try_get("entrypoint").map_err(map_db_error)?,
            description: row.try_get("description").map_err(map_db_error)?,
            preview_image: row.try_get("preview_image").map_err(map_db_error)?,
            presentation_profile: parse_stored_profile(
                row.try_get::<Option<String>, _>("presentation_profile")
                    .map_err(map_db_error)?
                    .as_deref(),
            )?,
        })
    }

    /// The reservation as returned to a client.
    fn reservation(&self, files: &[DeclaredFileRow], now: i64) -> Result<UploadReservation, Error> {
        let mut declared_bytes = 0u64;
        let mut declared = Vec::with_capacity(files.len());
        for file in files {
            let size_bytes = as_byte_count(file.declared_size_bytes, "declared file size")?;
            declared_bytes = declared_bytes.saturating_add(size_bytes);
            declared.push(UploadFile {
                file_id: stored(FileId::parse(&file.file_id), "file identifier")?,
                path: file.path.clone(),
                size_bytes,
            });
        }
        Ok(UploadReservation {
            upload_id: stored(UploadId::parse(&self.upload_id), "upload identifier")?,
            artifact_id: stored(ArtifactId::parse(&self.artifact_id), "artifact identifier")?,
            version_id: stored(VersionId::parse(&self.version_id), "version identifier")?,
            state: effective_state(self.state, self.expires_at, now),
            expires_at: stored(
                Timestamp::from_unix_seconds(self.expires_at),
                "reservation expiry",
            )?,
            declared_bytes,
            files: declared,
        })
    }
}

/// One declared file of a reservation, with its stored progress.
struct DeclaredFileRow {
    file_id: String,
    path: String,
    declared_size_bytes: i64,
    /// The server-approved media type, recorded with the stored bytes.
    media_type: Option<String>,
    stored_size_bytes: Option<i64>,
    stored_sha256: Option<String>,
    stored_at: Option<i64>,
}

impl DeclaredFileRow {
    fn from_row(row: &SqliteRow) -> Result<Self, Error> {
        Ok(Self {
            file_id: row.try_get("file_id").map_err(map_db_error)?,
            path: row.try_get("path").map_err(map_db_error)?,
            declared_size_bytes: row.try_get("declared_size_bytes").map_err(map_db_error)?,
            media_type: row.try_get("media_type").map_err(map_db_error)?,
            stored_size_bytes: row.try_get("stored_size_bytes").map_err(map_db_error)?,
            stored_sha256: row.try_get("stored_sha256").map_err(map_db_error)?,
            stored_at: row.try_get("stored_at").map_err(map_db_error)?,
        })
    }
}

/// Creates a bounded reservation, or replays a previous one.
///
/// Idempotency is keyed by credential and `Idempotency-Key`. A replay returns the
/// stored reservation — same identifiers, declared files, and expiry — with the
/// state that is currently effective, and never creates a second reservation,
/// version, or file set. A replay of the same key with a different fingerprint,
/// or with a record written by another fingerprint format version, is
/// [`Error::Conflict`] and has no effect.
pub(crate) async fn begin_upload(
    store: &SqliteMetadataStore,
    request: BeginUpload<'_>,
) -> Result<UploadReservation, Error> {
    let declared_bytes = validate_request(&store.limits(), request.request)?;
    let now = request.now;
    let request_fingerprint = fingerprint(request.request);

    let mut transaction = store.begin_write().await?;
    let namespace = store
        .authorize(&mut transaction, request.principal, Scope::Upload)
        .await?;

    let recorded = sqlx::query(
        "SELECT fingerprint_version, fingerprint, upload_id FROM idempotency_records \
         WHERE credential_id = ? AND idempotency_key = ?",
    )
    .bind(request.principal.credential_id.as_str())
    .bind(request.idempotency_key.as_str())
    .fetch_optional(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    if let Some(record) = recorded {
        let format_version: i64 = record
            .try_get("fingerprint_version")
            .map_err(map_db_error)?;
        let recorded_fingerprint: String = record.try_get("fingerprint").map_err(map_db_error)?;
        if format_version != FINGERPRINT_FORMAT_VERSION
            || recorded_fingerprint != request_fingerprint
        {
            return Err(Error::Conflict(
                "idempotency key was already used for a different request".to_owned(),
            ));
        }
        let stored_upload_id: String = record.try_get("upload_id").map_err(map_db_error)?;
        let row = load_upload(&mut transaction, &stored_upload_id)
            .await?
            .ok_or_else(|| {
                Error::Internal("idempotency record references a missing reservation".to_owned())
            })?;
        ensure_owned(&namespace, request.principal, &row)?;
        let files = load_files(&mut transaction, &stored_upload_id).await?;
        let reservation = row.reservation(&files, now.unix_seconds())?;
        transaction.rollback().await.map_err(map_db_error)?;
        return Ok(reservation);
    }

    sweep_expired(&mut transaction, &request.principal.credential_id, now).await?;

    // Cumulative byte quota, decided in this same transaction: the declared
    // bytes of pending reservations plus the committed bytes of live versions
    // must stay within the credential's quota. `sweep_expired` has just released
    // the reservations that expired, so the accounting matches the state the
    // client sees.
    let bytes: CredentialBytes = super::credentials::credential_bytes(
        &mut transaction,
        &request.principal.credential_id,
        expiry_clock(store, now)?,
    )
    .await?;
    if let Some(quota) = bytes.quota() {
        let used = bytes.reserved().saturating_add(bytes.retained());
        if used.saturating_add(declared_bytes) > quota {
            return Err(Error::LimitExceeded(format!(
                "reserving {declared_bytes} bytes would exceed the credential byte quota of \
                 {quota} bytes; {used} bytes are already reserved or retained"
            )));
        }
    }

    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM uploads WHERE credential_id = ? AND state = 'pending'",
    )
    .bind(request.principal.credential_id.as_str())
    .fetch_one(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    let concurrency_limit = i64::from(store.limits().max_concurrent_uploads_per_credential);
    if open >= concurrency_limit {
        return Err(Error::LimitExceeded(format!(
            "credential already has {open} open upload reservations; the limit is {concurrency_limit}"
        )));
    }

    let artifact_id = match &request.request.artifact_id {
        // A new version of an existing artifact: it must be live and in this
        // namespace. Anything else is reported like an unknown identifier.
        Some(existing) => {
            let row = sqlx::query(
                "SELECT a.namespace, a.delete_after, \
                        EXISTS (SELECT 1 FROM tombstones t WHERE t.artifact_id = a.artifact_id) \
                            AS tombstoned \
                 FROM artifacts a WHERE a.artifact_id = ?",
            )
            .bind(existing.as_str())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(map_db_error)?
            .ok_or(Error::NotFound)?;
            let stored_namespace: String = row.try_get("namespace").map_err(map_db_error)?;
            let tombstoned: i64 = row.try_get("tombstoned").map_err(map_db_error)?;
            let delete_after: Option<i64> = row.try_get("delete_after").map_err(map_db_error)?;
            if stored_namespace != namespace.as_str()
                || tombstoned != 0
                || past_deletion(delete_after, expiry_clock(store, now)?)
            {
                return Err(Error::NotFound);
            }
            existing.clone()
        }
        None => ArtifactId::generate()?,
    };
    let version_id = VersionId::generate()?;
    let upload_id = UploadId::generate()?;
    let mut files = Vec::with_capacity(request.request.files.len());
    for declared in &request.request.files {
        files.push((FileId::generate()?, declared));
    }
    let expires_at = now
        .unix_seconds()
        .checked_add(as_sql_integer(
            store.limits().upload_expiry_seconds,
            "upload expiry",
        )?)
        .ok_or_else(|| Error::Internal("reservation expiry overflowed".to_owned()))?;

    if request.request.artifact_id.is_none() {
        sqlx::query("INSERT INTO artifacts (artifact_id, namespace, created_at) VALUES (?, ?, ?)")
            .bind(artifact_id.as_str())
            .bind(namespace.as_str())
            .bind(now.unix_seconds())
            .execute(&mut *transaction)
            .await
            .map_err(map_db_error)?;
    }
    sqlx::query(
        "INSERT INTO uploads \
         (upload_id, artifact_id, version_id, credential_id, namespace, state, created_at, \
          expires_at, title, kind, entrypoint, description, preview_image, \
          presentation_profile) \
         VALUES (?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(upload_id.as_str())
    .bind(artifact_id.as_str())
    .bind(version_id.as_str())
    .bind(request.principal.credential_id.as_str())
    .bind(namespace.as_str())
    .bind(now.unix_seconds())
    .bind(expires_at)
    .bind(&request.request.manifest.title)
    .bind(kind_text(request.request.manifest.kind))
    .bind(request.request.manifest.entrypoint.as_deref())
    .bind(request.request.manifest.description.as_deref())
    .bind(request.request.manifest.preview_image.as_deref())
    .bind(
        request
            .request
            .manifest
            .presentation_profile
            .map(PresentationProfile::as_str),
    )
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;

    for (position, (file_id, declared)) in files.iter().enumerate() {
        // The media type is unknown until the bytes are stored: the caller
        // supplies it with `record_stored_file`, and this crate never derives it
        // from the path or an extension.
        sqlx::query(
            "INSERT INTO upload_files \
             (upload_id, file_id, position, path, declared_size_bytes, media_type) \
             VALUES (?, ?, ?, ?, ?, NULL)",
        )
        .bind(upload_id.as_str())
        .bind(file_id.as_str())
        .bind(as_sql_integer(position as u64, "file position")?)
        .bind(&declared.path)
        .bind(as_sql_integer(declared.size_bytes, "declared file size")?)
        .execute(&mut *transaction)
        .await
        .map_err(map_db_error)?;
    }

    sqlx::query(
        "INSERT INTO idempotency_records \
         (credential_id, idempotency_key, fingerprint_version, fingerprint, upload_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(request.principal.credential_id.as_str())
    .bind(request.idempotency_key.as_str())
    .bind(FINGERPRINT_FORMAT_VERSION)
    .bind(&request_fingerprint)
    .bind(upload_id.as_str())
    .bind(now.unix_seconds())
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;

    audit(
        &mut transaction,
        AuditEvent {
            at: now,
            action: "upload_reserved",
            outcome: "allowed",
            actor_credential_id: Some(&request.principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(upload_id.as_str()),
            detail: Some(&format!("files={} bytes={declared_bytes}", files.len())),
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)?;

    let reservation = UploadReservation {
        upload_id,
        artifact_id,
        version_id,
        state: UploadState::Pending,
        expires_at: stored(
            Timestamp::from_unix_seconds(expires_at),
            "reservation expiry",
        )?,
        declared_bytes,
        files: files
            .iter()
            .map(|(file_id, declared)| UploadFile {
                file_id: file_id.clone(),
                path: declared.path.clone(),
                size_bytes: declared.size_bytes,
            })
            .collect(),
    };
    Ok(reservation)
}

/// Returns a reservation and the files stored so far.
///
/// A reservation in another namespace or owned by another credential is
/// [`Error::NotFound`]. A `pending` reservation whose expiry has passed is
/// reported as [`UploadState::Expired`].
pub(crate) async fn get_upload(
    store: &SqliteMetadataStore,
    principal: &Principal,
    upload_id: &UploadId,
) -> Result<UploadStatus, Error> {
    let now = store.clock().now()?.unix_seconds();
    let mut connection = store.read().await?;
    let namespace = store
        .authorize(&mut connection, principal, Scope::Upload)
        .await?;
    let row = load_upload(&mut connection, upload_id.as_str())
        .await?
        .ok_or(Error::NotFound)?;
    ensure_owned(&namespace, principal, &row)?;
    let files = load_files(&mut connection, upload_id.as_str()).await?;

    let mut stored_files = Vec::new();
    for file in &files {
        let (Some(size_bytes), Some(sha256), Some(stored_at)) = (
            file.stored_size_bytes,
            file.stored_sha256.as_deref(),
            file.stored_at,
        ) else {
            continue;
        };
        stored_files.push(StoredFile {
            file_id: stored(FileId::parse(&file.file_id), "file identifier")?,
            path: file.path.clone(),
            size_bytes: as_byte_count(size_bytes, "stored file size")?,
            sha256: stored(
                Sha256Digest::parse(&format!("sha256:{sha256}")),
                "stored digest",
            )?,
            stored_at: stored(Timestamp::from_unix_seconds(stored_at), "stored time")?,
        });
    }

    Ok(UploadStatus {
        reservation: row.reservation(&files, now)?,
        stored_files,
    })
}

/// Returns a reservation's state and one of its declared files.
///
/// Reads the reservation row and one file row, so the cost does not grow with
/// the number of declared files. Ownership is checked as in [`get_upload`].
pub(crate) async fn get_upload_file(
    store: &SqliteMetadataStore,
    principal: &Principal,
    upload_id: &UploadId,
    file_id: &FileId,
) -> Result<UploadFileTarget, Error> {
    let now = store.clock().now()?.unix_seconds();
    let mut connection = store.read().await?;
    let namespace = store
        .authorize(&mut connection, principal, Scope::Upload)
        .await?;
    let row = load_upload(&mut connection, upload_id.as_str())
        .await?
        .ok_or(Error::NotFound)?;
    ensure_owned(&namespace, principal, &row)?;
    let file = sqlx::query(
        "SELECT path, declared_size_bytes FROM upload_files \
         WHERE upload_id = ? AND file_id = ?",
    )
    .bind(upload_id.as_str())
    .bind(file_id.as_str())
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_db_error)?;
    let file = match file {
        Some(file) => Some(UploadFile {
            file_id: file_id.clone(),
            path: file.try_get("path").map_err(map_db_error)?,
            size_bytes: as_byte_count(
                file.try_get("declared_size_bytes").map_err(map_db_error)?,
                "declared file size",
            )?,
        }),
        None => None,
    };
    Ok(UploadFileTarget {
        state: effective_state(row.state, row.expires_at, now),
        version_id: stored(VersionId::parse(&row.version_id), "version identifier")?,
        file,
    })
}

/// Approves a replacement's media type and clears one file's stored progress.
///
/// A file with no stored progress has nothing to clear; for it the checks run
/// on a read snapshot and nothing is written (see [`nothing_to_clear`]).
/// Otherwise this runs before the caller publishes any bytes, in one
/// transaction with every check it makes: authorization and scope, namespace ownership, the pending
/// state, expiry, the artifact tombstone, the declared file identifier, and the
/// artifact kind's media allowlist. Only after all of them pass does it clear the
/// length, digest, type, and store time a previous transfer of the same file
/// recorded. A failing call — including a refused media type — commits nothing,
/// so the previous progress and the object it describes are left untouched.
///
/// The result is the ordering invariant the server relies on: from the moment
/// this returns until [`record_stored_file`] commits, the reservation reports no
/// stored file for `file_id`, so finalization cannot commit a digest or type that
/// no longer describes the bytes at the reserved object key.
pub(crate) async fn prepare_stored_file(
    store: &SqliteMetadataStore,
    principal: &Principal,
    upload_id: &UploadId,
    file_id: &FileId,
    media_type: &MediaType,
    prepared_at: Timestamp,
) -> Result<(), Error> {
    let now = prepared_at.unix_seconds();
    if nothing_to_clear(
        store,
        principal,
        upload_id,
        file_id,
        media_type,
        prepared_at,
    )
    .await?
    {
        return Ok(());
    }
    let mut transaction = store.begin_write().await?;
    // A scheduled deletion is judged once the write lock is held: a request
    // that waited for the lock past the deletion must see the artifact deleted.
    let deletion_clock = expiry_clock(store, prepared_at)?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::Upload)
        .await?;
    let row = load_upload(&mut transaction, upload_id.as_str())
        .await?
        .ok_or(Error::NotFound)?;
    ensure_owned(&namespace, principal, &row)?;
    if tombstone(&mut transaction, &row.artifact_id, deletion_clock)
        .await?
        .is_some()
    {
        return Err(Error::Conflict(
            "the artifact was tombstoned; this reservation can no longer commit".to_owned(),
        ));
    }
    require_pending(&mut transaction, &row, now).await?;
    // One row by primary key: the cost of a transfer must not grow with the
    // number of files the reservation declares.
    let declared = sqlx::query("SELECT 1 FROM upload_files WHERE upload_id = ? AND file_id = ?")
        .bind(upload_id.as_str())
        .bind(file_id.as_str())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(map_db_error)?;
    if declared.is_none() {
        return Err(Error::NotFound);
    }
    // The same allowlist `record_stored_file` applies — the kind's, plus the
    // data types of the reservation's Presentation Profile: a type it refuses
    // is rejected here, before any progress is cleared and before the caller
    // may publish bytes.
    approve_media_type_in_profile(row.kind, row.presentation_profile, media_type)?;
    sqlx::query(
        "UPDATE upload_files SET stored_size_bytes = NULL, stored_sha256 = NULL, \
         media_type = NULL, stored_at = NULL \
         WHERE upload_id = ? AND file_id = ?",
    )
    .bind(upload_id.as_str())
    .bind(file_id.as_str())
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    audit(
        &mut transaction,
        AuditEvent {
            at: prepared_at,
            action: "file_progress_cleared",
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(file_id.as_str()),
            detail: Some(&format!("upload={upload_id}")),
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)
}

/// True when [`prepare_stored_file`] would pass every check and clear nothing.
///
/// That is the first transfer of a file, which is nearly every transfer: the
/// file has no stored progress, so the reservation already reports no stored
/// file for it and stays that way until [`record_stored_file`] commits. The
/// preparation then needs no write, and skipping it saves each file one
/// synchronous commit and one turn in the writer queue.
///
/// Every check of the preparation runs here against one read snapshot. Only a
/// pass on all of them, for a file with no stored progress, answers `true`.
/// Anything else answers `false` and writes nothing: the caller then runs the
/// preparation under the write lock, which gives the authoritative refusal and
/// records an expiry. [`record_stored_file`] repeats the checks under the write
/// lock before the file counts as stored, so a state that changes after this
/// snapshot is caught there, exactly as one that changes after a committed
/// preparation is.
async fn nothing_to_clear(
    store: &SqliteMetadataStore,
    principal: &Principal,
    upload_id: &UploadId,
    file_id: &FileId,
    media_type: &MediaType,
    prepared_at: Timestamp,
) -> Result<bool, Error> {
    let mut connection = store.read().await?;
    // A deferred transaction: the reads below see one snapshot, and it never
    // takes the write lock.
    let mut snapshot = sqlx::Connection::begin(&mut *connection)
        .await
        .map_err(map_db_error)?;
    let deletion_clock = expiry_clock(store, prepared_at)?;
    let Ok(namespace) = store
        .authorize(&mut snapshot, principal, Scope::Upload)
        .await
    else {
        return Ok(false);
    };
    let Some(row) = load_upload(&mut snapshot, upload_id.as_str()).await? else {
        return Ok(false);
    };
    if ensure_owned(&namespace, principal, &row).is_err()
        || tombstone(&mut snapshot, &row.artifact_id, deletion_clock)
            .await?
            .is_some()
        || row.state != UploadState::Pending
        || row.expires_at <= prepared_at.unix_seconds()
        || approve_media_type_in_profile(row.kind, row.presentation_profile, media_type).is_err()
    {
        return Ok(false);
    }
    let unstarted: Option<bool> = sqlx::query_scalar(
        "SELECT stored_size_bytes IS NULL AND stored_sha256 IS NULL \
         AND media_type IS NULL AND stored_at IS NULL \
         FROM upload_files WHERE upload_id = ? AND file_id = ?",
    )
    .bind(upload_id.as_str())
    .bind(file_id.as_str())
    .fetch_optional(&mut *snapshot)
    .await
    .map_err(map_db_error)?;
    Ok(unstarted == Some(true))
}

/// Records one fully received file, replacing any previous record.
///
/// The length, digest, and media type are the ones the streaming layer computed
/// and approved: this crate never derives a media type from the path or an
/// extension, and a type outside the reservation's artifact kind fails with
/// [`Error::Unsupported`] before anything is written. The length is not compared
/// with the declared length here, because finalization is the single place that
/// decides whether a reservation is complete. A reservation that is no longer
/// `pending`, or whose artifact was tombstoned, is [`Error::Conflict`]; a file
/// identifier that was not declared in this reservation is [`Error::NotFound`].
#[allow(
    clippy::too_many_arguments,
    reason = "one recorded file's facts are distinct primitives; every call site names them, and \
              a mistyped argument does not compile"
)]
pub(crate) async fn record_stored_file(
    store: &SqliteMetadataStore,
    principal: &Principal,
    upload_id: &UploadId,
    file_id: &FileId,
    size_bytes: u64,
    sha256: Sha256Digest,
    media_type: &MediaType,
    stored_at: Timestamp,
) -> Result<(), Error> {
    let now = stored_at.unix_seconds();
    let mut transaction = store.begin_write().await?;
    // A scheduled deletion is judged once the write lock is held: a request
    // that waited for the lock past the deletion must see the artifact deleted.
    let deletion_clock = expiry_clock(store, stored_at)?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::Upload)
        .await?;
    let row = load_upload(&mut transaction, upload_id.as_str())
        .await?
        .ok_or(Error::NotFound)?;
    ensure_owned(&namespace, principal, &row)?;
    if tombstone(&mut transaction, &row.artifact_id, deletion_clock)
        .await?
        .is_some()
    {
        return Err(Error::Conflict(
            "the artifact was tombstoned; this reservation can no longer commit".to_owned(),
        ));
    }
    require_pending(&mut transaction, &row, now).await?;

    let size = as_sql_integer(size_bytes, "stored file size")?;
    if size > as_sql_integer(store.limits().max_file_bytes, "maxFileBytes")? {
        return Err(Error::LimitExceeded(
            "a stored file must not exceed maxFileBytes".to_owned(),
        ));
    }
    // The artifact kind's allowlist (task B1), plus the data types of the
    // reservation's Presentation Profile, decides whether this type may ever be
    // committed; an unapproved type is refused here, before the record exists.
    approve_media_type_in_profile(row.kind, row.presentation_profile, media_type)?;
    let updated = sqlx::query(
        "UPDATE upload_files \
         SET stored_size_bytes = ?, stored_sha256 = ?, media_type = ?, stored_at = ? \
         WHERE upload_id = ? AND file_id = ?",
    )
    .bind(size)
    .bind(sha256.to_hex())
    .bind(media_type.as_str())
    .bind(now)
    .bind(upload_id.as_str())
    .bind(file_id.as_str())
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    if updated.rows_affected() != 1 {
        return Err(Error::NotFound);
    }

    audit(
        &mut transaction,
        AuditEvent {
            at: stored_at,
            action: "file_stored",
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(file_id.as_str()),
            detail: Some(&format!("upload={upload_id} bytes={size_bytes}")),
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)
}

/// Commits the immutable version, its inventory, and the finalized state.
///
/// Requires every declared file to be stored with its declared length;
/// otherwise the call fails with [`Error::InvalidRequest`] and no version is
/// created. Idempotent by `upload_id`: a replay returns the committed version's
/// result and never creates a second version. A reservation that expired, was
/// aborted, or whose artifact was tombstoned is [`Error::Conflict`].
pub(crate) async fn finalize_upload(
    store: &SqliteMetadataStore,
    principal: &Principal,
    upload_id: &UploadId,
    finalized_at: Timestamp,
) -> Result<FinalizeResponse, Error> {
    let now = finalized_at.unix_seconds();
    let mut transaction = store.begin_write().await?;
    // A scheduled deletion is judged once the write lock is held: a request
    // that waited for the lock past the deletion must see the artifact deleted.
    let deletion_clock = expiry_clock(store, finalized_at)?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::Upload)
        .await?;
    let row = load_upload(&mut transaction, upload_id.as_str())
        .await?
        .ok_or(Error::NotFound)?;
    ensure_owned(&namespace, principal, &row)?;
    if tombstone(&mut transaction, &row.artifact_id, deletion_clock)
        .await?
        .is_some()
    {
        return Err(Error::Conflict(
            "the artifact was tombstoned before finalization".to_owned(),
        ));
    }

    match row.state {
        UploadState::Finalized => {
            let response = committed_response(&mut transaction, &row.upload_id).await?;
            transaction.rollback().await.map_err(map_db_error)?;
            return Ok(response);
        }
        UploadState::Aborted => {
            return Err(Error::Conflict("upload reservation was aborted".to_owned()));
        }
        UploadState::Expired => {
            return Err(Error::Conflict("upload reservation expired".to_owned()));
        }
        UploadState::Pending => {}
    }
    if row.expires_at <= now {
        expire(&mut transaction, &row.upload_id, now).await?;
        return Err(Error::Conflict("upload reservation expired".to_owned()));
    }

    let files = load_files(&mut transaction, &row.upload_id).await?;
    let mut committed = Vec::with_capacity(files.len());
    let mut size_bytes = 0u64;
    for file in &files {
        let (Some(stored_size), Some(_), Some(_)) = (
            file.stored_size_bytes,
            file.stored_sha256.as_deref(),
            file.stored_at,
        ) else {
            return Err(Error::InvalidRequest(format!(
                "declared file {} was not stored",
                file.file_id
            )));
        };
        if stored_size != file.declared_size_bytes {
            return Err(Error::InvalidRequest(format!(
                "stored file {} does not match its declared length",
                file.file_id
            )));
        }
        size_bytes = size_bytes.saturating_add(as_byte_count(stored_size, "stored file size")?);
        committed.push(file);
    }

    // Media policy (task B1) decides what may be committed, not only what may be
    // recorded: the prospective inventory is checked here, before any version row
    // is written, so a type outside the kind's allowlist or a wrong entrypoint
    // type leaves no version, no partial inventory, and no readable artifact.
    let media_types = approved_media_types(&row, &files)?;

    let seq: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) + 1 FROM versions WHERE artifact_id = ?")
            .bind(&row.artifact_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(map_db_error)?;
    sqlx::query(
        "INSERT INTO versions \
         (version_id, artifact_id, upload_id, seq, title, kind, entrypoint, \
          description, preview_image, presentation_profile, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&row.version_id)
    .bind(&row.artifact_id)
    .bind(&row.upload_id)
    .bind(seq)
    .bind(&row.title)
    .bind(kind_text(row.kind))
    .bind(row.entrypoint.as_deref())
    .bind(row.description.as_deref())
    .bind(row.preview_image.as_deref())
    .bind(row.presentation_profile.map(PresentationProfile::as_str))
    .bind(now)
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    for (position, (file, media_type)) in committed.iter().zip(&media_types).enumerate() {
        sqlx::query(
            "INSERT INTO version_files \
             (version_id, file_id, position, path, size_bytes, sha256, media_type) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&row.version_id)
        .bind(&file.file_id)
        .bind(as_sql_integer(position as u64, "file position")?)
        .bind(&file.path)
        .bind(file.stored_size_bytes)
        .bind(&file.stored_sha256)
        .bind(media_type.as_str())
        .execute(&mut *transaction)
        .await
        .map_err(map_db_error)?;
    }

    let updated = sqlx::query(
        "UPDATE uploads SET state = 'finalized', finalized_at = ? \
         WHERE upload_id = ? AND state = 'pending'",
    )
    .bind(now)
    .bind(&row.upload_id)
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    if updated.rows_affected() != 1 {
        return Err(Error::Internal(
            "reservation state changed during finalization".to_owned(),
        ));
    }

    audit(
        &mut transaction,
        AuditEvent {
            at: finalized_at,
            action: "upload_finalized",
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(&row.upload_id),
            detail: Some(&format!(
                "version={} files={} bytes={size_bytes}",
                row.version_id,
                committed.len()
            )),
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)?;

    Ok(FinalizeResponse {
        artifact_id: stored(ArtifactId::parse(&row.artifact_id), "artifact identifier")?,
        version_id: stored(VersionId::parse(&row.version_id), "version identifier")?,
        access_state: AccessState::Private,
        state: LifecycleState::Active,
        file_count: u32::try_from(committed.len())
            .map_err(|_| Error::Internal("committed file count is out of range".to_owned()))?,
        size_bytes,
        finalized_at,
    })
}

/// Parses and approves the media type of every file of one reservation.
///
/// Returns one approved media type per file, in declaration order. A stored
/// record without a media type is an internal state error — the record path
/// always writes one — and a type outside the artifact kind's allowlist, or a
/// declared entrypoint whose type violates the entrypoint rule, fails closed
/// before the finalize transaction writes anything.
fn approved_media_types(
    row: &UploadRow,
    files: &[DeclaredFileRow],
) -> Result<Vec<MediaType>, Error> {
    let mut media_types = Vec::with_capacity(files.len());
    for file in files {
        let text = file.media_type.as_deref().ok_or_else(|| {
            Error::Internal(format!(
                "stored file record {} carries no media type",
                file.file_id
            ))
        })?;
        media_types.push(stored(MediaType::parse(text), "stored media type")?);
    }
    for media_type in &media_types {
        approve_media_type_in_profile(row.kind, row.presentation_profile, media_type)?;
    }
    // A declared entrypoint must be one of the committed files, and its type must
    // satisfy the stricter entrypoint rule; otherwise its media policy cannot be
    // approved and the commit fails closed.
    if let Some(entrypoint) = row.entrypoint.as_deref() {
        let index = files
            .iter()
            .position(|file| file.path == entrypoint)
            .ok_or_else(|| {
                Error::InvalidRequest(
                    "the declared entrypoint is not part of the declared file set".to_owned(),
                )
            })?;
        approve_entrypoint_media_type(row.kind, &media_types[index])?;
    }
    // The preview image must be a committed file whose inspected type is PNG or
    // JPEG. Both checks run before the finalize transaction writes anything.
    if let Some(preview_image) = row.preview_image.as_deref() {
        let index = files
            .iter()
            .position(|file| file.path == preview_image)
            .ok_or_else(|| {
                Error::InvalidRequest(
                    "the declared previewImage is not part of the declared file set".to_owned(),
                )
            })?;
        approve_preview_image_media_type(&media_types[index])?;
    }
    Ok(media_types)
}

/// Implements [`MetadataStore::abort_upload`](crate::MetadataStore::abort_upload).
pub(super) async fn abort_upload(
    store: &SqliteMetadataStore,
    principal: &Principal,
    upload_id: &UploadId,
    now: Timestamp,
) -> Result<(), Error> {
    let mut transaction = store.begin_write().await?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::Upload)
        .await?;
    let row = load_upload(&mut transaction, upload_id.as_str())
        .await?
        .ok_or(Error::NotFound)?;
    ensure_owned(&namespace, principal, &row)?;
    if row.state == UploadState::Finalized {
        return Err(Error::Conflict(
            "a committed version exists for this reservation".to_owned(),
        ));
    }
    if row.state != UploadState::Aborted {
        sqlx::query(
            "UPDATE uploads SET state = 'aborted', aborted_at = COALESCE(aborted_at, ?), \
             expired_at = NULL WHERE upload_id = ?",
        )
        .bind(now.unix_seconds())
        .bind(&row.upload_id)
        .execute(&mut *transaction)
        .await
        .map_err(map_db_error)?;
    }
    audit(
        &mut transaction,
        AuditEvent {
            at: now,
            action: "upload_aborted",
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(&row.upload_id),
            detail: None,
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)
}

/// Rejects a request that cannot be reserved.
///
/// These are the store's own bounds, not a replacement for task B1's bundle
/// validation: the store never rewrites, trims, or otherwise normalizes a path,
/// and a client-supplied value never becomes a storage key here.
fn validate_request(limits: &Limits, request: &CreateUploadRequest) -> Result<u64, Error> {
    request.manifest.check_schema_version()?;
    let title_chars = request.manifest.title.chars().count();
    if title_chars == 0 {
        return Err(Error::InvalidRequest(
            "manifest title must not be empty".to_owned(),
        ));
    }
    if title_chars > limits.max_title_chars as usize {
        return Err(Error::LimitExceeded(
            "manifest title exceeds maxTitleChars".to_owned(),
        ));
    }
    if request.files.is_empty() {
        return Err(Error::InvalidRequest(
            "an upload reservation must declare at least one file".to_owned(),
        ));
    }
    if request.files.len() > limits.max_files as usize {
        return Err(Error::LimitExceeded(format!(
            "declared file count exceeds maxFiles ({}); the request declared {}",
            limits.max_files,
            request.files.len()
        )));
    }

    let mut total = 0u64;
    let mut seen = HashSet::with_capacity(request.files.len());
    for file in &request.files {
        if file.path.is_empty() {
            return Err(Error::InvalidPath(
                "a declared file path must not be empty".to_owned(),
            ));
        }
        if file.path.len() > limits.max_path_bytes as usize {
            return Err(Error::LimitExceeded(
                "a declared file path exceeds maxPathBytes".to_owned(),
            ));
        }
        if file.path.bytes().any(|byte| byte.is_ascii_control()) {
            return Err(Error::InvalidPath(
                "a declared file path must not contain control bytes".to_owned(),
            ));
        }
        if file.size_bytes > limits.max_file_bytes {
            return Err(Error::LimitExceeded(
                "a declared file size exceeds maxFileBytes".to_owned(),
            ));
        }
        if !seen.insert(file.path.as_str()) {
            return Err(Error::InvalidPath(
                "a declared file path must not be repeated".to_owned(),
            ));
        }
        total = total
            .checked_add(file.size_bytes)
            .ok_or_else(|| Error::LimitExceeded("declared byte total overflowed".to_owned()))?;
        if total > limits.max_upload_bytes {
            return Err(Error::LimitExceeded(
                "declared byte total exceeds maxUploadBytes".to_owned(),
            ));
        }
    }
    Ok(total)
}

/// The state a reservation has right now, treating a `pending` reservation whose
/// expiry has passed as `expired`.
fn effective_state(state: UploadState, expires_at: i64, now: i64) -> UploadState {
    match state {
        UploadState::Pending if expires_at <= now => UploadState::Expired,
        other => other,
    }
}

/// Reads one reservation.
async fn load_upload(
    connection: &mut SqliteConnection,
    upload_id: &str,
) -> Result<Option<UploadRow>, Error> {
    let row = sqlx::query(&format!(
        "SELECT {UPLOAD_COLUMNS} FROM uploads WHERE upload_id = ?"
    ))
    .bind(upload_id)
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_db_error)?;
    row.as_ref().map(UploadRow::from_row).transpose()
}

/// Reads the declared files of one reservation, in declaration order.
async fn load_files(
    connection: &mut SqliteConnection,
    upload_id: &str,
) -> Result<Vec<DeclaredFileRow>, Error> {
    let rows = sqlx::query(&format!(
        "SELECT {FILE_COLUMNS} FROM upload_files WHERE upload_id = ? ORDER BY position"
    ))
    .bind(upload_id)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_db_error)?;
    rows.iter().map(DeclaredFileRow::from_row).collect()
}

/// Requires the reservation to belong to this credential and namespace.
///
/// A reservation owned by another credential, or in another namespace, is
/// [`Error::NotFound`] — the same answer an unknown identifier gets.
fn ensure_owned(
    namespace: &Namespace,
    principal: &Principal,
    row: &UploadRow,
) -> Result<(), Error> {
    if row.namespace == namespace.as_str() && row.credential_id == principal.credential_id.as_str()
    {
        Ok(())
    } else {
        Err(Error::NotFound)
    }
}

/// Requires a reservation that is still pending and not expired.
///
/// Writes the `expired` state when the expiry has passed, so cleanup eligibility
/// and the credential's concurrency count agree with the answer the client sees.
async fn require_pending(
    connection: &mut SqliteConnection,
    row: &UploadRow,
    now: i64,
) -> Result<(), Error> {
    match row.state {
        UploadState::Pending => {}
        UploadState::Finalized => {
            return Err(Error::Conflict("upload is already finalized".to_owned()));
        }
        UploadState::Aborted => {
            return Err(Error::Conflict("upload reservation was aborted".to_owned()));
        }
        UploadState::Expired => {
            return Err(Error::Conflict("upload reservation expired".to_owned()));
        }
    }
    if row.expires_at <= now {
        expire(connection, &row.upload_id, now).await?;
        return Err(Error::Conflict("upload reservation expired".to_owned()));
    }
    Ok(())
}

/// Marks one reservation as expired.
async fn expire(connection: &mut SqliteConnection, upload_id: &str, now: i64) -> Result<(), Error> {
    sqlx::query(
        "UPDATE uploads SET state = 'expired', expired_at = ? \
         WHERE upload_id = ? AND state = 'pending'",
    )
    .bind(now)
    .bind(upload_id)
    .execute(&mut *connection)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

/// Marks every expired reservation of one credential as expired.
///
/// This releases the credential's upload slots before the concurrency limit is
/// counted; it changes no other state.
async fn sweep_expired(
    connection: &mut SqliteConnection,
    credential_id: &etalink_core::CredentialId,
    now: Timestamp,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE uploads SET state = 'expired', expired_at = ? \
         WHERE credential_id = ? AND state = 'pending' AND expires_at <= ?",
    )
    .bind(now.unix_seconds())
    .bind(credential_id.as_str())
    .bind(now.unix_seconds())
    .execute(&mut *connection)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

/// When an artifact was deleted, if it is deleted at `now`: its tombstone
/// time, or its scheduled deletion once that has passed.
async fn tombstone(
    connection: &mut SqliteConnection,
    artifact_id: &str,
    now: Timestamp,
) -> Result<Option<i64>, Error> {
    let tombstoned: Option<i64> =
        sqlx::query_scalar("SELECT deleted_at FROM tombstones WHERE artifact_id = ?")
            .bind(artifact_id)
            .fetch_optional(&mut *connection)
            .await
            .map_err(map_db_error)?;
    if tombstoned.is_some() {
        return Ok(tombstoned);
    }
    let delete_after: Option<i64> =
        sqlx::query_scalar("SELECT delete_after FROM artifacts WHERE artifact_id = ?")
            .bind(artifact_id)
            .fetch_optional(&mut *connection)
            .await
            .map_err(map_db_error)?
            .flatten();
    Ok(delete_after.filter(|_| past_deletion(delete_after, now)))
}

/// The stored result of an already committed version.
///
/// The answer is derived from the committed rows themselves, so a repeated
/// finalize returns the same identifiers, counts, and commit time that the first
/// call returned with no second version.
async fn committed_response(
    store_connection: &mut SqliteConnection,
    upload_id: &str,
) -> Result<FinalizeResponse, Error> {
    let row = sqlx::query(
        "SELECT v.artifact_id, v.version_id, v.created_at, \
                (SELECT COUNT(*) FROM version_files f WHERE f.version_id = v.version_id) AS file_count, \
                (SELECT COALESCE(SUM(f.size_bytes), 0) FROM version_files f \
                 WHERE f.version_id = v.version_id) AS size_bytes \
         FROM versions v WHERE v.upload_id = ?",
    )
    .bind(upload_id)
    .fetch_optional(&mut *store_connection)
    .await
    .map_err(map_db_error)?
    .ok_or_else(|| {
        Error::Internal("a finalized reservation has no committed version".to_owned())
    })?;

    let artifact_id: String = row.try_get("artifact_id").map_err(map_db_error)?;
    let version_id: String = row.try_get("version_id").map_err(map_db_error)?;
    let created_at: i64 = row.try_get("created_at").map_err(map_db_error)?;
    let file_count: i64 = row.try_get("file_count").map_err(map_db_error)?;
    let size_bytes: i64 = row.try_get("size_bytes").map_err(map_db_error)?;
    Ok(FinalizeResponse {
        artifact_id: stored(ArtifactId::parse(&artifact_id), "artifact identifier")?,
        version_id: stored(VersionId::parse(&version_id), "version identifier")?,
        access_state: AccessState::Private,
        state: LifecycleState::Active,
        file_count: u32::try_from(file_count)
            .map_err(|_| Error::Internal("committed file count is out of range".to_owned()))?,
        size_bytes: as_byte_count(size_bytes, "committed byte total")?,
        finalized_at: stored(Timestamp::from_unix_seconds(created_at), "commit time")?,
    })
}

#[cfg(test)]
mod tests {
    use etalink_core::{ArtifactKind, ArtifactManifest, DeclaredFile};

    use super::*;

    fn request(paths: &[(&str, u64)]) -> CreateUploadRequest {
        CreateUploadRequest {
            artifact_id: None,
            manifest: ArtifactManifest {
                schema_version: 1,
                title: "t".to_owned(),
                kind: ArtifactKind::File,
                entrypoint: None,
                description: None,
                preview_image: None,
                presentation_profile: None,
            },
            files: paths
                .iter()
                .map(|(path, size_bytes)| DeclaredFile {
                    path: (*path).to_owned(),
                    size_bytes: *size_bytes,
                })
                .collect(),
        }
    }

    #[test]
    fn requests_are_bounded_and_never_normalized() {
        let limits = Limits::conservative_defaults();
        assert!(validate_request(&limits, &request(&[])).is_err());

        let duplicated = request(&[("a.txt", 1), ("a.txt", 2)]);
        assert_eq!(
            validate_request(&limits, &duplicated).unwrap_err().code(),
            etalink_core::ErrorCode::InvalidPath
        );

        let empty_path = request(&[("", 1)]);
        assert_eq!(
            validate_request(&limits, &empty_path).unwrap_err().code(),
            etalink_core::ErrorCode::InvalidPath
        );

        let control = request(&[("a\tb", 1)]);
        assert_eq!(
            validate_request(&limits, &control).unwrap_err().code(),
            etalink_core::ErrorCode::InvalidPath
        );

        // An uppercase or traversal-shaped path is carried unchanged, not
        // repaired: the store only applies its own bounds.
        let carried = request(&[("../Page.HTML", 1)]);
        assert_eq!(validate_request(&limits, &carried).unwrap(), 1);

        let too_many = CreateUploadRequest {
            artifact_id: None,
            manifest: request(&[]).manifest,
            files: (0..=limits.max_files)
                .map(|index| DeclaredFile {
                    path: format!("f{index}"),
                    size_bytes: 1,
                })
                .collect(),
        };
        assert_eq!(
            validate_request(&limits, &too_many).unwrap_err().code(),
            etalink_core::ErrorCode::LimitExceeded
        );

        let over_file_limit = request(&[("a.txt", limits.max_file_bytes + 1)]);
        assert_eq!(
            validate_request(&limits, &over_file_limit)
                .unwrap_err()
                .code(),
            etalink_core::ErrorCode::LimitExceeded
        );

        let over_upload_limit = request(&[
            ("a.txt", limits.max_file_bytes),
            ("b.txt", limits.max_upload_bytes),
        ]);
        assert_eq!(
            validate_request(&limits, &over_upload_limit)
                .unwrap_err()
                .code(),
            etalink_core::ErrorCode::LimitExceeded
        );
    }

    #[test]
    fn expiry_is_inclusive_and_final() {
        assert_eq!(
            effective_state(UploadState::Pending, 100, 99),
            UploadState::Pending
        );
        assert_eq!(
            effective_state(UploadState::Pending, 100, 100),
            UploadState::Expired
        );
        assert_eq!(
            effective_state(UploadState::Finalized, 100, 1_000),
            UploadState::Finalized
        );
        assert_eq!(
            effective_state(UploadState::Aborted, 100, 1_000),
            UploadState::Aborted
        );
    }

    /// A clock the test moves by hand.
    #[derive(Debug)]
    struct HandClock(std::sync::atomic::AtomicI64);

    impl crate::sqlite::Clock for HandClock {
        fn now(&self) -> Result<Timestamp, Error> {
            Timestamp::from_unix_seconds(self.0.load(std::sync::atomic::Ordering::SeqCst))
        }
    }

    #[tokio::test]
    async fn an_update_waiting_for_the_write_lock_judges_the_deletion_once_it_has_it() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicI64, Ordering};

        use crate::store::MetadataStore;

        let directory = tempfile::tempdir().unwrap();
        let start = 1_800_000_000;
        let clock = Arc::new(HandClock(AtomicI64::new(start)));
        let store = SqliteMetadataStore::open_with_clock(
            &directory.path().join("metadata.sqlite"),
            Limits::conservative_defaults(),
            Arc::clone(&clock) as Arc<dyn crate::sqlite::Clock>,
        )
        .await
        .unwrap();
        let at = |seconds: i64| Timestamp::from_unix_seconds(start + seconds).unwrap();
        let secret = crate::generate_credential_secret().unwrap();
        store
            .insert_credential(
                &Namespace::parse("owner").unwrap(),
                &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
                None,
                None,
                &secret,
            )
            .await
            .unwrap();
        let principal = store.authenticate(&secret).await.unwrap();
        let commit = |key: &'static str, artifact_id: Option<ArtifactId>| {
            let store = &store;
            let principal = &principal;
            async move {
                let mut request = request(&[("data.bin", 4)]);
                request.artifact_id = artifact_id;
                let reservation = store
                    .begin_upload(BeginUpload {
                        principal,
                        idempotency_key: &etalink_core::IdempotencyKey::parse(key).unwrap(),
                        request: &request,
                        now: at(0),
                    })
                    .await
                    .unwrap();
                store
                    .record_stored_file(
                        principal,
                        &reservation.upload_id,
                        &reservation.files[0].file_id,
                        4,
                        Sha256Digest::from_bytes([1; 32]),
                        &MediaType::parse("application/octet-stream").unwrap(),
                        at(0),
                    )
                    .await
                    .unwrap();
                reservation
            }
        };
        let first = commit("first", None).await;
        let committed = store
            .finalize_upload(&principal, &first.upload_id, at(0))
            .await
            .unwrap();
        store
            .set_retention(&principal, &committed.artifact_id, Some(at(5)), at(0))
            .await
            .unwrap();
        let update = commit("update", Some(committed.artifact_id.clone())).await;

        // Another writer holds the lock; the finalize request, stamped before
        // the deletion, waits behind it while the deletion passes.
        let held = store.begin_write().await.unwrap();
        let mut finalize = std::pin::pin!(finalize_upload(
            &store,
            &principal,
            &update.upload_id,
            at(4)
        ));
        tokio::select! {
            biased;
            _ = &mut finalize => panic!("finalize ran while another writer held the lock"),
            () = async {
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        clock.0.store(start + 10, Ordering::SeqCst);
        held.rollback().await.unwrap();
        assert!(matches!(finalize.await.unwrap_err(), Error::Conflict(_)));
    }
}
