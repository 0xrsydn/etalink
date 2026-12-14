//! Cleanup eligibility and completion policy for abandoned uploads and tombstones.
//!
//! Selection is authoritative metadata policy. A cleanup worker deletes only the
//! server-generated keys named by these bounded candidate queries and records
//! completion after every listed object is absent.

use etalink_core::{ArtifactId, Error, FileId, Timestamp, UploadId, UploadState, VersionId};
use sqlx::Row;

use crate::store::{CleanupCandidate, TombstoneCleanupCandidate};

use super::{
    AuditEvent, SqliteMetadataStore, audit, error::map_db_error, parse_upload_state, stored,
};

/// Maximum candidates returned by one call.
pub const MAX_CLEANUP_BATCH: u32 = 1_000;

/// Reports expired upload reservations whose objects may be deleted.
pub(crate) async fn cleanup_eligible(
    store: &SqliteMetadataStore,
    now: Timestamp,
    limit: u32,
) -> Result<Vec<CleanupCandidate>, Error> {
    let limit = i64::from(limit.min(MAX_CLEANUP_BATCH));
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut connection = store.read().await?;
    let rows = sqlx::query(
        "SELECT u.upload_id, u.version_id, u.expires_at FROM uploads u \
         WHERE u.expires_at <= ? AND u.state <> 'finalized' \
           AND u.cleanup_completed_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM versions v WHERE v.upload_id = u.upload_id) \
         ORDER BY u.expires_at ASC, u.upload_id ASC LIMIT ?",
    )
    .bind(now.unix_seconds())
    .bind(limit)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_db_error)?;

    let mut candidates = Vec::with_capacity(rows.len());
    for row in &rows {
        let upload_id: String = row.try_get("upload_id").map_err(map_db_error)?;
        let version_id: String = row.try_get("version_id").map_err(map_db_error)?;
        let expires_at: i64 = row.try_get("expires_at").map_err(map_db_error)?;
        let file_ids: Vec<String> = sqlx::query_scalar(
            "SELECT file_id FROM upload_files WHERE upload_id = ? ORDER BY position",
        )
        .bind(&upload_id)
        .fetch_all(&mut *connection)
        .await
        .map_err(map_db_error)?;
        candidates.push(CleanupCandidate {
            upload_id: stored(UploadId::parse(&upload_id), "upload identifier")?,
            version_id: stored(VersionId::parse(&version_id), "version identifier")?,
            file_ids: file_ids
                .iter()
                .map(|file_id| stored(FileId::parse(file_id), "file identifier"))
                .collect::<Result<Vec<FileId>, Error>>()?,
            expires_at: stored(
                Timestamp::from_unix_seconds(expires_at),
                "reservation expiry",
            )?,
        });
    }
    Ok(candidates)
}

/// Marks a reservation aborted after its reserved objects are absent.
pub(crate) async fn mark_upload_aborted(
    store: &SqliteMetadataStore,
    upload_id: &UploadId,
    now: Timestamp,
) -> Result<(), Error> {
    let mut transaction = store.begin_write().await?;
    let row = sqlx::query("SELECT state, expires_at FROM uploads WHERE upload_id = ?")
        .bind(upload_id.as_str())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(map_db_error)?
        .ok_or(Error::NotFound)?;
    let state: String = row.try_get("state").map_err(map_db_error)?;
    let state = stored(parse_upload_state(&state), "upload state")?;
    let expires_at: i64 = row.try_get("expires_at").map_err(map_db_error)?;
    match state {
        UploadState::Finalized => {
            return Err(Error::Conflict(
                "a committed version exists for this reservation".to_owned(),
            ));
        }
        UploadState::Pending if expires_at > now.unix_seconds() => {
            return Err(Error::Conflict(
                "upload reservation has not expired".to_owned(),
            ));
        }
        UploadState::Pending | UploadState::Expired | UploadState::Aborted => {}
    }
    sqlx::query(
        "UPDATE uploads SET state = 'aborted', aborted_at = COALESCE(aborted_at, ?), \
         expired_at = NULL, cleanup_completed_at = COALESCE(cleanup_completed_at, ?) WHERE upload_id = ?",
    )
    .bind(now.unix_seconds())
    .bind(now.unix_seconds())
    .bind(upload_id.as_str())
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    sqlx::query(
        "UPDATE upload_files SET stored_size_bytes = NULL, stored_sha256 = NULL, \
         media_type = NULL, stored_at = NULL WHERE upload_id = ?",
    )
    .bind(upload_id.as_str())
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    audit(
        &mut transaction,
        AuditEvent {
            at: now,
            action: "upload_aborted",
            outcome: "allowed",
            actor_credential_id: None,
            namespace: None,
            subject: Some(upload_id.as_str()),
            detail: Some("cleanup"),
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)
}

/// Returns tombstones with uncompleted physical cleanup, bounded by artifact count.
pub(crate) async fn tombstone_cleanup_eligible(
    store: &SqliteMetadataStore,
    limit: u32,
) -> Result<Vec<TombstoneCleanupCandidate>, Error> {
    let limit = i64::from(limit.min(MAX_CLEANUP_BATCH));
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut connection = store.read().await?;
    let artifact_ids: Vec<String> = sqlx::query_scalar(
        "SELECT artifact_id FROM tombstones WHERE cleanup_completed_at IS NULL \
         ORDER BY deleted_at, artifact_id LIMIT ?",
    )
    .bind(limit)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_db_error)?;
    let mut candidates = Vec::with_capacity(artifact_ids.len());
    for raw_id in artifact_ids {
        let artifact_id = stored(ArtifactId::parse(&raw_id), "artifact identifier")?;
        let rows = sqlx::query(
            "SELECT vf.version_id, vf.file_id FROM versions v \
             JOIN version_files vf ON vf.version_id = v.version_id \
             WHERE v.artifact_id = ? ORDER BY v.seq, vf.position",
        )
        .bind(artifact_id.as_str())
        .fetch_all(&mut *connection)
        .await
        .map_err(map_db_error)?;
        let mut version_files = Vec::with_capacity(rows.len());
        for row in rows {
            let version_id: String = row.try_get("version_id").map_err(map_db_error)?;
            let file_id: String = row.try_get("file_id").map_err(map_db_error)?;
            version_files.push((
                stored(VersionId::parse(&version_id), "version identifier")?,
                stored(FileId::parse(&file_id), "file identifier")?,
            ));
        }
        candidates.push(TombstoneCleanupCandidate {
            artifact_id,
            version_files,
        });
    }
    Ok(candidates)
}

/// Records physical cleanup completion while preserving the tombstone row.
pub(crate) async fn mark_tombstone_cleanup_complete(
    store: &SqliteMetadataStore,
    artifact_id: &ArtifactId,
    now: Timestamp,
) -> Result<(), Error> {
    let mut transaction = store.begin_write().await?;
    let result = sqlx::query(
        "UPDATE tombstones SET cleanup_completed_at = COALESCE(cleanup_completed_at, ?) \
         WHERE artifact_id = ?",
    )
    .bind(now.unix_seconds())
    .bind(artifact_id.as_str())
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    if result.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    transaction.commit().await.map_err(map_db_error)
}
