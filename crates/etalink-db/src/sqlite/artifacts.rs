//! Artifact and version reads, and tombstones.
//!
//! Reads are scoped by the namespace recorded for the credential, require
//! `read_private`, and report an unknown artifact, an artifact in another
//! namespace, and a tombstoned artifact identically as [`Error::NotFound`].
//! A version that was reserved but never committed has no row here, so an
//! unfinalized upload is invisible and no partial inventory is ever returned.
//! The disclosure state reported with each read comes from the active
//! publication rows, never from a client-supplied value.

use etalink_core::{
    AccessState, ArtifactDetail, ArtifactId, ArtifactInventory, ArtifactListEntry,
    ArtifactListQuery, DeleteResponse, Error, FileId, InventoryEntry, LifecycleState,
    MAX_VERSIONS_PER_LISTING, MediaType, Namespace, Principal, PublicationId, Scope, Sha256Digest,
    Timestamp, VersionDetail, VersionId, VersionList, VersionSummary,
};
use std::sync::Arc;

use sqlx::{Row, SqliteConnection};

use crate::store::{ListedArtifact, ListedPublication};

use super::inventory_cache::InventoryCache;
use super::publications::{active_condition, expire_publications, expiry_clock};
use super::{
    AuditEvent, SqliteMetadataStore, as_byte_count, audit, error::map_db_error, kind_text,
    parse_kind, parse_stored_profile, stored,
};

/// Fields of a readable artifact row.
pub(crate) struct ArtifactRow {
    artifact_id: String,
    created_at: i64,
    delete_after: Option<i64>,
}

/// SQL condition that holds while the artifact aliased `a` has not reached its
/// scheduled deletion at the Unix time bound to the parameter `now`.
///
/// An artifact past its `delete_after` is deleted for every caller, exactly
/// like a tombstoned one, before `cleanup` records the tombstone.
pub(crate) fn retained_condition(now: &str) -> String {
    format!("(a.delete_after IS NULL OR a.delete_after > {now})")
}

/// True when a stored `delete_after` has passed at `now`.
pub(crate) fn past_deletion(delete_after: Option<i64>, now: Timestamp) -> bool {
    delete_after.is_some_and(|delete_after| delete_after <= now.unix_seconds())
}

/// Loads an artifact this credential may read at `now`.
///
/// Unknown artifact, artifact in another namespace, artifact without a committed
/// version, tombstoned artifact, and artifact past its scheduled deletion all
/// return [`Error::NotFound`], so they cannot be told apart. The namespace comparison is exact equality on the
/// stored text, which is what makes an unfinalized reservation invisible to
/// every read path.
pub(crate) async fn readable_artifact(
    connection: &mut SqliteConnection,
    namespace: &Namespace,
    artifact_id: &ArtifactId,
    now: Timestamp,
) -> Result<ArtifactRow, Error> {
    let row = sqlx::query(
        "SELECT a.artifact_id, a.namespace, a.created_at, a.delete_after, \
                (SELECT t.deleted_at FROM tombstones t WHERE t.artifact_id = a.artifact_id) \
                    AS tombstoned_at, \
                EXISTS (SELECT 1 FROM versions v WHERE v.artifact_id = a.artifact_id) \
                    AS has_version \
         FROM artifacts a WHERE a.artifact_id = ?",
    )
    .bind(artifact_id.as_str())
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_db_error)?
    .ok_or(Error::NotFound)?;

    let stored_namespace: String = row.try_get("namespace").map_err(map_db_error)?;
    if stored_namespace != namespace.as_str() {
        return Err(Error::NotFound);
    }
    let tombstoned_at: Option<i64> = row.try_get("tombstoned_at").map_err(map_db_error)?;
    let delete_after: Option<i64> = row.try_get("delete_after").map_err(map_db_error)?;
    if tombstoned_at.is_some() || past_deletion(delete_after, now) {
        return Err(Error::NotFound);
    }
    let has_version: i64 = row.try_get("has_version").map_err(map_db_error)?;
    if has_version == 0 {
        return Err(Error::NotFound);
    }
    Ok(ArtifactRow {
        artifact_id: row.try_get("artifact_id").map_err(map_db_error)?,
        created_at: row.try_get("created_at").map_err(map_db_error)?,
        delete_after,
    })
}

/// The tombstone time of an artifact, when one exists.
async fn tombstone_time(
    connection: &mut SqliteConnection,
    artifact_id: &str,
) -> Result<Option<i64>, Error> {
    sqlx::query_scalar("SELECT deleted_at FROM tombstones WHERE artifact_id = ?")
        .bind(artifact_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(map_db_error)
}

/// Reads one artifact with the manifest fields of its newest committed version.
pub(crate) async fn get_artifact(
    store: &SqliteMetadataStore,
    principal: &Principal,
    artifact_id: &ArtifactId,
) -> Result<ArtifactDetail, Error> {
    let mut connection = store.read().await?;
    // Read the clock once the connection is held, so waiting for the pool
    // cannot move the expiry check earlier than the query.
    let now = store.clock().now()?;
    let namespace = store
        .authorize(&mut connection, principal, Scope::ReadPrivate)
        .await?;
    let artifact = readable_artifact(&mut connection, &namespace, artifact_id, now).await?;

    let newest = sqlx::query(
        "SELECT title, kind FROM versions WHERE artifact_id = ? ORDER BY seq DESC LIMIT 1",
    )
    .bind(&artifact.artifact_id)
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_db_error)?
    .ok_or(Error::NotFound)?;
    let title: String = newest.try_get("title").map_err(map_db_error)?;
    let kind: String = newest.try_get("kind").map_err(map_db_error)?;
    let version_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM versions WHERE artifact_id = ?")
            .bind(&artifact.artifact_id)
            .fetch_one(&mut *connection)
            .await
            .map_err(map_db_error)?;

    let published: i64 = sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM publications p WHERE p.artifact_id = ?1 AND {})",
        active_condition("?2")
    ))
    .bind(&artifact.artifact_id)
    .bind(now.unix_seconds())
    .fetch_one(&mut *connection)
    .await
    .map_err(map_db_error)?;

    Ok(ArtifactDetail {
        artifact_id: artifact_id.clone(),
        title,
        kind: stored(parse_kind(&kind), "artifact kind")?,
        state: LifecycleState::Active,
        access_state: if published == 0 {
            AccessState::Private
        } else {
            AccessState::Public
        },
        created_at: stored(
            Timestamp::from_unix_seconds(artifact.created_at),
            "artifact creation time",
        )?,
        version_count: as_byte_count(version_count, "version count")?,
        delete_after: artifact
            .delete_after
            .map(|seconds| stored(Timestamp::from_unix_seconds(seconds), "deletion time"))
            .transpose()?,
    })
}

/// Lists live artifacts in the caller's namespace, most recently updated first.
pub(crate) async fn list_artifacts(
    store: &SqliteMetadataStore,
    principal: &Principal,
    query: &ArtifactListQuery,
) -> Result<Vec<ListedArtifact>, Error> {
    let limit = query.validate()?;
    let mut connection = store.read().await?;
    // Read the clock once the connection is held, so waiting for the pool
    // cannot move the expiry check earlier than the query.
    let now = store.clock().now()?;
    let namespace = store
        .authorize(&mut connection, principal, Scope::ReadPrivate)
        .await?;
    // The listed publication is the artifact link when there is one, else the
    // newest pinned link; the three subqueries select the same row.
    let active = active_condition("?6");
    let retained = retained_condition("?6");
    let rows = sqlx::query(&format!(
        "SELECT a.artifact_id, a.created_at, a.delete_after, \
                v.version_id, v.title, v.kind, v.created_at AS updated_at, \
                (SELECT COUNT(*) FROM versions c WHERE c.artifact_id = a.artifact_id) \
                    AS version_count, \
                (SELECT p.publication_id FROM publications p \
                 WHERE p.artifact_id = a.artifact_id AND {active} \
                 ORDER BY p.follows_latest DESC, p.published_at DESC, p.publication_id \
                 LIMIT 1) AS publication_id, \
                (SELECT pv.title \
                 FROM publications p JOIN versions pv ON pv.version_id = p.version_id \
                 WHERE p.artifact_id = a.artifact_id AND {active} \
                 ORDER BY p.follows_latest DESC, p.published_at DESC, p.publication_id \
                 LIMIT 1) AS publication_title, \
                (SELECT p.expires_at FROM publications p \
                 WHERE p.artifact_id = a.artifact_id AND {active} \
                 ORDER BY p.follows_latest DESC, p.published_at DESC, p.publication_id \
                 LIMIT 1) AS publication_expires_at \
         FROM artifacts a \
         JOIN versions v ON v.version_id = ( \
             SELECT n.version_id FROM versions n WHERE n.artifact_id = a.artifact_id \
             ORDER BY n.seq DESC LIMIT 1) \
         WHERE a.namespace = ?1 \
           AND NOT EXISTS (SELECT 1 FROM tombstones t WHERE t.artifact_id = a.artifact_id) \
           AND {retained} \
           AND (?2 IS NULL OR v.kind = ?2) \
           AND (?3 IS NULL OR v.title LIKE ?3 ESCAPE '\\') \
           AND (?4 IS NULL OR ?4 = EXISTS (SELECT 1 FROM publications p \
                WHERE p.artifact_id = a.artifact_id AND {active})) \
         ORDER BY v.created_at DESC, a.artifact_id DESC LIMIT ?5"
    ))
    .bind(namespace.as_str())
    .bind(query.kind.map(kind_text))
    .bind(query.q.as_deref().map(like_pattern))
    .bind(
        query
            .access
            .map(|access| i64::from(access == AccessState::Public)),
    )
    .bind(i64::from(limit))
    .bind(now.unix_seconds())
    .fetch_all(&mut *connection)
    .await
    .map_err(map_db_error)?;

    let mut listed = Vec::with_capacity(rows.len());
    for row in &rows {
        let artifact_id: String = row.try_get("artifact_id").map_err(map_db_error)?;
        let created_at: i64 = row.try_get("created_at").map_err(map_db_error)?;
        let delete_after: Option<i64> = row.try_get("delete_after").map_err(map_db_error)?;
        let version_id: String = row.try_get("version_id").map_err(map_db_error)?;
        let title: String = row.try_get("title").map_err(map_db_error)?;
        let kind: String = row.try_get("kind").map_err(map_db_error)?;
        let updated_at: i64 = row.try_get("updated_at").map_err(map_db_error)?;
        let version_count: i64 = row.try_get("version_count").map_err(map_db_error)?;
        let publication_id: Option<String> = row.try_get("publication_id").map_err(map_db_error)?;
        let publication_title: Option<String> =
            row.try_get("publication_title").map_err(map_db_error)?;
        let publication_expires_at: Option<i64> = row
            .try_get("publication_expires_at")
            .map_err(map_db_error)?;
        let publication = match (publication_id, publication_title) {
            (Some(id), Some(title)) => Some(ListedPublication {
                publication_id: stored(PublicationId::parse(&id), "publication identifier")?,
                title,
                expires_at: publication_expires_at
                    .map(|seconds| stored(Timestamp::from_unix_seconds(seconds), "expiry time"))
                    .transpose()?,
            }),
            (None, None) => None,
            _ => {
                return Err(Error::Internal(
                    "stored publication has no version title".to_owned(),
                ));
            }
        };
        listed.push(ListedArtifact {
            entry: ArtifactListEntry {
                artifact_id: stored(ArtifactId::parse(&artifact_id), "artifact identifier")?,
                title,
                kind: stored(parse_kind(&kind), "artifact kind")?,
                access_state: if publication.is_some() {
                    AccessState::Public
                } else {
                    AccessState::Private
                },
                latest_version_id: stored(VersionId::parse(&version_id), "version identifier")?,
                version_count: as_byte_count(version_count, "version count")?,
                created_at: stored(Timestamp::from_unix_seconds(created_at), "creation time")?,
                updated_at: stored(Timestamp::from_unix_seconds(updated_at), "commit time")?,
                url: None,
                expires_at: publication.as_ref().and_then(|listed| listed.expires_at),
                delete_after: delete_after
                    .map(|seconds| stored(Timestamp::from_unix_seconds(seconds), "deletion time"))
                    .transpose()?,
                views: None,
            },
            publication,
        });
    }
    Ok(listed)
}

/// A `LIKE` pattern that matches `text` anywhere, with `\\`, `%`, and `_`
/// escaped so they match literally.
fn like_pattern(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len() + 2);
    pattern.push('%');
    for character in text.chars() {
        if matches!(character, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern.push('%');
    pattern
}

/// Lists committed versions of one artifact, newest first.
///
/// The listing is truncated to [`MAX_VERSIONS_PER_LISTING`]; clients must not
/// assume it is complete.
pub(crate) async fn list_versions(
    store: &SqliteMetadataStore,
    principal: &Principal,
    artifact_id: &ArtifactId,
) -> Result<VersionList, Error> {
    let mut connection = store.read().await?;
    // Read the clock once the connection is held, so waiting for the pool
    // cannot move the expiry check earlier than the query.
    let now = store.clock().now()?;
    let namespace = store
        .authorize(&mut connection, principal, Scope::ReadPrivate)
        .await?;
    let artifact = readable_artifact(&mut connection, &namespace, artifact_id, now).await?;

    let rows = sqlx::query(&format!(
        "SELECT v.version_id, v.created_at, \
                (SELECT COUNT(*) FROM version_files f WHERE f.version_id = v.version_id) AS file_count, \
                (SELECT COALESCE(SUM(f.size_bytes), 0) FROM version_files f \
                 WHERE f.version_id = v.version_id) AS size_bytes, \
                EXISTS (SELECT 1 FROM publications p \
                 WHERE {} AND ( \
                     (p.follows_latest = 0 AND p.version_id = v.version_id) \
                     OR (p.follows_latest = 1 AND p.artifact_id = v.artifact_id \
                         AND v.seq = (SELECT MAX(m.seq) FROM versions m \
                                      WHERE m.artifact_id = v.artifact_id)))) AS published \
         FROM versions v WHERE v.artifact_id = ?1 ORDER BY v.seq DESC LIMIT ?2",
        active_condition("?3")
    ))
    .bind(&artifact.artifact_id)
    .bind(MAX_VERSIONS_PER_LISTING as i64)
    .bind(now.unix_seconds())
    .fetch_all(&mut *connection)
    .await
    .map_err(map_db_error)?;

    let mut versions = Vec::with_capacity(rows.len());
    for row in &rows {
        let version_id: String = row.try_get("version_id").map_err(map_db_error)?;
        let created_at: i64 = row.try_get("created_at").map_err(map_db_error)?;
        let file_count: i64 = row.try_get("file_count").map_err(map_db_error)?;
        let size_bytes: i64 = row.try_get("size_bytes").map_err(map_db_error)?;
        let published: i64 = row.try_get("published").map_err(map_db_error)?;
        versions.push(VersionSummary {
            version_id: stored(VersionId::parse(&version_id), "version identifier")?,
            state: LifecycleState::Active,
            access_state: if published == 0 {
                AccessState::Private
            } else {
                AccessState::Public
            },
            created_at: stored(Timestamp::from_unix_seconds(created_at), "commit time")?,
            file_count: u32::try_from(file_count)
                .map_err(|_| Error::Internal("committed file count is out of range".to_owned()))?,
            size_bytes: as_byte_count(size_bytes, "committed byte total")?,
        });
    }
    Ok(VersionList {
        artifact_id: artifact_id.clone(),
        versions,
    })
}

/// Reads one committed version, including its immutable inventory.
///
/// A version of another artifact, an unfinalized version, an artifact in another
/// namespace, and a tombstoned artifact all return [`Error::NotFound`].
pub(crate) async fn get_version(
    store: &SqliteMetadataStore,
    principal: &Principal,
    artifact_id: &ArtifactId,
    version_id: &VersionId,
) -> Result<VersionDetail, Error> {
    let mut connection = store.read().await?;
    // Read the clock once the connection is held, so waiting for the pool
    // cannot move the expiry check earlier than the query.
    let now = store.clock().now()?;
    let namespace = store
        .authorize(&mut connection, principal, Scope::ReadPrivate)
        .await?;
    let artifact = readable_artifact(&mut connection, &namespace, artifact_id, now).await?;
    load_version(
        &mut connection,
        store.inventories(),
        &artifact.artifact_id,
        version_id,
        now,
    )
    .await
}

/// Loads one committed version of an artifact the caller has already been
/// allowed to read, including its immutable inventory and its disclosure state
/// at `now`.
///
/// A version of another artifact, and a reservation that never committed, are
/// [`Error::NotFound`].
pub(crate) async fn load_version(
    connection: &mut SqliteConnection,
    inventories: &InventoryCache,
    artifact_id: &str,
    version_id: &VersionId,
    now: Timestamp,
) -> Result<VersionDetail, Error> {
    let row = sqlx::query(
        "SELECT title, kind, entrypoint, description, preview_image, presentation_profile, \
         created_at FROM versions \
         WHERE version_id = ? AND artifact_id = ?",
    )
    .bind(version_id.as_str())
    .bind(artifact_id)
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_db_error)?
    .ok_or(Error::NotFound)?;
    let title: String = row.try_get("title").map_err(map_db_error)?;
    let kind: String = row.try_get("kind").map_err(map_db_error)?;
    let entrypoint: Option<String> = row.try_get("entrypoint").map_err(map_db_error)?;
    let description: Option<String> = row.try_get("description").map_err(map_db_error)?;
    let preview_image: Option<String> = row.try_get("preview_image").map_err(map_db_error)?;
    let presentation_profile: Option<String> =
        row.try_get("presentation_profile").map_err(map_db_error)?;
    let created_at: i64 = row.try_get("created_at").map_err(map_db_error)?;

    // The version row above exists, so the version is committed and its
    // inventory is immutable: a cached copy is the rows themselves.
    let entries = if let Some(cached) = inventories.get(version_id.as_str()) {
        cached
    } else {
        let rows = sqlx::query(
            "SELECT file_id, path, size_bytes, sha256, media_type FROM version_files \
             WHERE version_id = ? ORDER BY position",
        )
        .bind(version_id.as_str())
        .fetch_all(&mut *connection)
        .await
        .map_err(map_db_error)?;
        let mut entries = Vec::with_capacity(rows.len());
        for row in &rows {
            let file_id: String = row.try_get("file_id").map_err(map_db_error)?;
            let path: String = row.try_get("path").map_err(map_db_error)?;
            let size_bytes: i64 = row.try_get("size_bytes").map_err(map_db_error)?;
            let digest: String = row.try_get("sha256").map_err(map_db_error)?;
            let media_type: String = row.try_get("media_type").map_err(map_db_error)?;
            entries.push(InventoryEntry {
                file_id: stored(FileId::parse(&file_id), "file identifier")?,
                path,
                size_bytes: as_byte_count(size_bytes, "committed file size")?,
                sha256: stored(
                    Sha256Digest::parse(&format!("sha256:{digest}")),
                    "committed digest",
                )?,
                media_type: stored(MediaType::parse(&media_type), "committed media type")?,
            });
        }
        let entries: Arc<[InventoryEntry]> = entries.into();
        inventories.insert(version_id.as_str(), Arc::clone(&entries));
        entries
    };
    let inventory = ArtifactInventory::new(entries.to_vec());
    let access_state = version_access_state(connection, version_id.as_str(), now).await?;

    Ok(VersionDetail {
        artifact_id: stored(ArtifactId::parse(artifact_id), "artifact identifier")?,
        version_id: version_id.clone(),
        title,
        kind: stored(parse_kind(&kind), "artifact kind")?,
        entrypoint,
        description,
        preview_image,
        presentation_profile: parse_stored_profile(presentation_profile.as_deref())?,
        state: LifecycleState::Active,
        access_state,
        created_at: stored(Timestamp::from_unix_seconds(created_at), "commit time")?,
        size_bytes: inventory.total_bytes(),
        inventory,
    })
}

/// The disclosure state of one committed version at `now`.
pub(crate) async fn version_access_state(
    connection: &mut SqliteConnection,
    version_id: &str,
    now: Timestamp,
) -> Result<AccessState, Error> {
    let published: i64 = sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM publications p \
         WHERE {} AND ( \
             (p.follows_latest = 0 AND p.version_id = ?1) \
             OR (p.follows_latest = 1 AND p.artifact_id = \
                     (SELECT v.artifact_id FROM versions v WHERE v.version_id = ?1) \
                 AND ?1 = (SELECT n.version_id FROM versions n \
                           WHERE n.artifact_id = p.artifact_id ORDER BY n.seq DESC LIMIT 1))))",
        active_condition("?2")
    ))
    .bind(version_id)
    .bind(now.unix_seconds())
    .fetch_one(&mut *connection)
    .await
    .map_err(map_db_error)?;
    Ok(if published == 0 {
        AccessState::Private
    } else {
        AccessState::Public
    })
}

/// Commits an artifact tombstone.
///
/// Requires `delete`. After the tombstone commits, every read path reports the
/// artifact, its versions, and its version details as [`Error::NotFound`], even
/// though object deletion has not happened and may never happen. Idempotent: a
/// repeat returns the stored tombstone with its original time, and never
/// rewrites it. Deleting an artifact whose upload never finalized is allowed and
/// makes finalization fail with [`Error::Conflict`]; no version becomes visible.
pub(crate) async fn tombstone_artifact(
    store: &SqliteMetadataStore,
    principal: &Principal,
    artifact_id: &ArtifactId,
    deleted_at: Timestamp,
) -> Result<DeleteResponse, Error> {
    let mut transaction = store.begin_write().await?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::Delete)
        .await?;

    let row = sqlx::query("SELECT namespace FROM artifacts WHERE artifact_id = ?")
        .bind(artifact_id.as_str())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(map_db_error)?
        .ok_or(Error::NotFound)?;
    let stored_namespace: String = row.try_get("namespace").map_err(map_db_error)?;
    if stored_namespace != namespace.as_str() {
        return Err(Error::NotFound);
    }

    if let Some(existing) = tombstone_time(&mut transaction, artifact_id.as_str()).await? {
        let response = DeleteResponse {
            artifact_id: artifact_id.clone(),
            state: LifecycleState::Tombstoned,
            deleted_at: stored(Timestamp::from_unix_seconds(existing), "tombstone time")?,
        };
        transaction.rollback().await.map_err(map_db_error)?;
        return Ok(response);
    }

    sqlx::query("INSERT INTO tombstones (artifact_id, deleted_at) VALUES (?, ?)")
        .bind(artifact_id.as_str())
        .bind(deleted_at.unix_seconds())
        .execute(&mut *transaction)
        .await
        .map_err(map_db_error)?;
    super::views::delete_artifact_views(&mut transaction, artifact_id.as_str()).await?;
    // Public reads already deny a tombstoned artifact; withdrawing the rows as
    // well keeps the recorded disclosure state truthful. Expired rows are
    // recorded at their expiry first, so the record shows when each stopped.
    let now = expiry_clock(store, deleted_at)?;
    expire_publications(
        &mut transaction,
        principal,
        &namespace,
        artifact_id.as_str(),
        now,
    )
    .await?;
    // `MAX` keeps the withdrawal time valid against a publication clock that
    // ran ahead.
    sqlx::query(
        "UPDATE publications SET withdrawn_at = MAX(?, published_at) \
         WHERE artifact_id = ? AND withdrawn_at IS NULL",
    )
    .bind(deleted_at.unix_seconds())
    .bind(artifact_id.as_str())
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    audit(
        &mut transaction,
        AuditEvent {
            at: deleted_at,
            action: "artifact_tombstoned",
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(artifact_id.as_str()),
            detail: None,
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)?;

    Ok(DeleteResponse {
        artifact_id: artifact_id.clone(),
        state: LifecycleState::Tombstoned,
        deleted_at,
    })
}

/// Schedules or cancels an artifact's deletion.
pub(crate) async fn set_retention(
    store: &SqliteMetadataStore,
    principal: &Principal,
    artifact_id: &ArtifactId,
    delete_after: Option<Timestamp>,
    request_time: Timestamp,
) -> Result<Option<Timestamp>, Error> {
    let mut transaction = store.begin_write().await?;
    // Judge the schedule once the write lock is held, as expiry is judged.
    let now = expiry_clock(store, request_time)?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::Delete)
        .await?;
    // The same visibility as a private read: a request cannot tell an unknown
    // artifact from one that is deleted or past its schedule.
    readable_artifact(&mut transaction, &namespace, artifact_id, now).await?;
    if let Some(delete_after) = delete_after
        && delete_after <= now
    {
        return Err(Error::InvalidRequest(
            "a deletion must be scheduled after the current time".to_owned(),
        ));
    }
    sqlx::query("UPDATE artifacts SET delete_after = ? WHERE artifact_id = ?")
        .bind(delete_after.map(Timestamp::unix_seconds))
        .bind(artifact_id.as_str())
        .execute(&mut *transaction)
        .await
        .map_err(map_db_error)?;
    let detail = delete_after.map(|at| format!("delete_after={}", at.unix_seconds()));
    audit(
        &mut transaction,
        AuditEvent {
            at: now,
            action: if delete_after.is_some() {
                "artifact_retention_set"
            } else {
                "artifact_retention_cleared"
            },
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(artifact_id.as_str()),
            detail: detail.as_deref(),
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)?;
    Ok(delete_after)
}

/// Records tombstones for artifacts whose scheduled deletion has passed.
pub(crate) async fn tombstone_overdue_artifacts(
    store: &SqliteMetadataStore,
    now: Timestamp,
    limit: u32,
) -> Result<u64, Error> {
    let mut transaction = store.begin_write().await?;
    let rows = sqlx::query(
        "SELECT a.artifact_id, a.namespace, a.delete_after FROM artifacts a \
         WHERE a.delete_after IS NOT NULL AND a.delete_after <= ? \
           AND NOT EXISTS (SELECT 1 FROM tombstones t WHERE t.artifact_id = a.artifact_id) \
         ORDER BY a.delete_after, a.artifact_id LIMIT ?",
    )
    .bind(now.unix_seconds())
    .bind(i64::from(limit))
    .fetch_all(&mut *transaction)
    .await
    .map_err(map_db_error)?;

    let mut recorded = 0u64;
    for row in &rows {
        let artifact_id: String = row.try_get("artifact_id").map_err(map_db_error)?;
        let namespace: String = row.try_get("namespace").map_err(map_db_error)?;
        let delete_after: i64 = row.try_get("delete_after").map_err(map_db_error)?;
        let namespace = stored(Namespace::parse(&namespace), "namespace")?;
        sqlx::query("INSERT INTO tombstones (artifact_id, deleted_at) VALUES (?, ?)")
            .bind(&artifact_id)
            .bind(delete_after)
            .execute(&mut *transaction)
            .await
            .map_err(map_db_error)?;
        super::views::delete_artifact_views(&mut transaction, &artifact_id).await?;
        // Each link is recorded as stopped when it actually stopped: at its own
        // expiry when that came first, otherwise at the scheduled deletion.
        sqlx::query(
            "UPDATE publications SET withdrawn_at = MAX(published_at, \
                 CASE WHEN expires_at IS NOT NULL AND expires_at < ?1 \
                      THEN expires_at ELSE ?1 END) \
             WHERE artifact_id = ?2 AND withdrawn_at IS NULL",
        )
        .bind(delete_after)
        .bind(&artifact_id)
        .execute(&mut *transaction)
        .await
        .map_err(map_db_error)?;
        let detail = format!("deleted_at={delete_after}");
        audit(
            &mut transaction,
            AuditEvent {
                at: now,
                action: "artifact_retention_elapsed",
                outcome: "allowed",
                actor_credential_id: None,
                namespace: Some(&namespace),
                subject: Some(&artifact_id),
                detail: Some(&detail),
            },
        )
        .await?;
        recorded += 1;
    }
    transaction.commit().await.map_err(map_db_error)?;
    Ok(recorded)
}
