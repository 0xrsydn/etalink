//! Public Publications of committed versions.
//!
//! Creating and withdrawing a publication require `publish_public` and follow
//! the same namespace and existence-hiding rules as the private reads: a version
//! that is unknown, uncommitted, in another namespace, or whose artifact is
//! tombstoned is [`Error::NotFound`].
//!
//! Two link types exist. A pinned link (`follows_latest = 0`) always serves one
//! version. An artifact link (`follows_latest = 1`) serves the newest committed
//! version of its artifact, so republishing content keeps the same URL.
//!
//! Expiry. A publication may carry `expires_at`. It is active while it is not
//! withdrawn and `expires_at` is absent or later than the current time; see
//! [`active_condition`], which every read uses. Reads take the time from the
//! store's clock, so a link stops on its expiry second without any job. The
//! unique indexes that allow one active link per version and per artifact
//! cannot compare against the clock, so every write that touches an artifact's
//! publications first calls [`expire_publications`], which records expired rows
//! as withdrawn at their expiry time.
//!
//! [`resolve_publication`] is the only unauthenticated read in this crate. The
//! `pub_…` identifier is the capability, so an unknown identifier, a withdrawn
//! or expired one, and one whose artifact is tombstoned answer identically.

use etalink_core::{
    ArtifactId, Error, Namespace, Principal, PublicationId, Scope, Timestamp, VersionId,
};
use sqlx::{Row, SqliteConnection};

use super::artifacts::{load_version, past_deletion, retained_condition};
use super::{AuditEvent, SqliteMetadataStore, audit, error::map_db_error, stored};
use crate::store::{Publication, ResolvedPublication};

/// SQL condition that holds while the publication aliased `p` is active at the
/// Unix time bound to the parameter `now` (for example `?2`).
pub(crate) fn active_condition(now: &str) -> String {
    format!("p.withdrawn_at IS NULL AND (p.expires_at IS NULL OR p.expires_at > {now})")
}

/// The time at which a write judges expiry: the store clock, read once the
/// write lock is held, and never earlier than the request's own time.
///
/// A request stamps its time before it waits for the lock. Judging expiry by
/// that stamp would let a request that waited past a link's expiry find the
/// link still active and extend it, although reads stopped serving it.
pub(crate) fn expiry_clock(
    store: &SqliteMetadataStore,
    request_time: Timestamp,
) -> Result<Timestamp, Error> {
    Ok(store.clock().now()?.max(request_time))
}

/// Records the expired, not yet withdrawn publications of an artifact as
/// withdrawn at their expiry time, and returns how many there were.
///
/// Call inside the write transaction of any operation that creates, changes,
/// or withdraws an artifact's publications, before it looks at them, with
/// `now` from [`expiry_clock`].
pub(crate) async fn expire_publications(
    connection: &mut SqliteConnection,
    principal: &Principal,
    namespace: &Namespace,
    artifact_id: &str,
    now: Timestamp,
) -> Result<u64, Error> {
    let expired = sqlx::query(
        "UPDATE publications SET withdrawn_at = expires_at \
         WHERE artifact_id = ? AND withdrawn_at IS NULL \
           AND expires_at IS NOT NULL AND expires_at <= ?",
    )
    .bind(artifact_id)
    .bind(now.unix_seconds())
    .execute(&mut *connection)
    .await
    .map_err(map_db_error)?
    .rows_affected();
    if expired > 0 {
        audit(
            connection,
            AuditEvent {
                at: now,
                action: "publications_expired",
                outcome: "allowed",
                actor_credential_id: Some(&principal.credential_id),
                namespace: Some(namespace),
                subject: Some(artifact_id),
                detail: Some(&format!("count={expired}")),
            },
        )
        .await?;
    }
    Ok(expired)
}

/// Refuses an expiry that is not later than `now`.
fn check_expiry(now: Timestamp, expires_at: Option<Timestamp>) -> Result<(), Error> {
    match expires_at {
        Some(expires_at) if expires_at <= now => Err(Error::InvalidRequest(
            "a publication must expire after it is published".to_owned(),
        )),
        _ => Ok(()),
    }
}

/// Reads an optional stored expiry.
fn stored_expiry(row: &sqlx::sqlite::SqliteRow) -> Result<Option<Timestamp>, Error> {
    let expires_at: Option<i64> = row.try_get("expires_at").map_err(map_db_error)?;
    expires_at
        .map(|seconds| stored(Timestamp::from_unix_seconds(seconds), "expiry time"))
        .transpose()
}

/// An active publication found by [`existing_publication`].
struct ExistingPublication {
    publication_id: PublicationId,
    published_at: Timestamp,
    /// The expiry after the call.
    expires_at: Option<Timestamp>,
    /// Title of the version the link was created with.
    title: String,
}

/// The columns [`existing_publication`] reads from the `publications` row,
/// including the title of the version the link was created with.
const EXISTING_COLUMNS: &str = "publication_id, published_at, expires_at, \
     (SELECT v.title FROM versions v WHERE v.version_id = publications.version_id) AS title";

/// The active publication selected by `query`, with its expiry replaced by
/// `expires_at` when that is `Some`.
///
/// `query` must select [`EXISTING_COLUMNS`] of at most one row and bind `key`
/// as its only parameter.
async fn existing_publication(
    connection: &mut SqliteConnection,
    query: &str,
    key: &str,
    expires_at: Option<Timestamp>,
    change: AuditEvent<'_>,
) -> Result<Option<ExistingPublication>, Error> {
    let Some(row) = sqlx::query(query)
        .bind(key)
        .fetch_optional(&mut *connection)
        .await
        .map_err(map_db_error)?
    else {
        return Ok(None);
    };
    let publication_id: String = row.try_get("publication_id").map_err(map_db_error)?;
    let published_at: i64 = row.try_get("published_at").map_err(map_db_error)?;
    let title: String = row.try_get("title").map_err(map_db_error)?;
    let current = stored_expiry(&row)?;
    let effective = match expires_at {
        Some(new) if Some(new) != current => {
            sqlx::query("UPDATE publications SET expires_at = ? WHERE publication_id = ?")
                .bind(new.unix_seconds())
                .bind(&publication_id)
                .execute(&mut *connection)
                .await
                .map_err(map_db_error)?;
            let detail = format!("expires_at={}", new.unix_seconds());
            audit(
                connection,
                AuditEvent {
                    detail: Some(&detail),
                    ..change
                },
            )
            .await?;
            Some(new)
        }
        // No request, or the same expiry: nothing changes.
        _ => current,
    };
    Ok(Some(ExistingPublication {
        publication_id: stored(PublicationId::parse(&publication_id), "publication id")?,
        published_at: stored(Timestamp::from_unix_seconds(published_at), "publish time")?,
        expires_at: effective,
        title,
    }))
}

/// The audit detail recording a new publication's expiry, if it has one.
fn expiry_detail(expires_at: Option<Timestamp>) -> Option<String> {
    expires_at.map(|expires_at| format!("expires_at={}", expires_at.unix_seconds()))
}

/// A committed version that the caller's namespace may publish.
struct PublishableVersion {
    artifact_id: String,
    title: String,
}

/// Loads a committed, live version in `namespace`.
async fn publishable_version(
    connection: &mut SqliteConnection,
    namespace: &Namespace,
    version_id: &VersionId,
    now: Timestamp,
) -> Result<PublishableVersion, Error> {
    let row = sqlx::query(
        "SELECT v.artifact_id, v.title, a.namespace, a.delete_after, \
                EXISTS (SELECT 1 FROM tombstones t WHERE t.artifact_id = v.artifact_id) \
                    AS tombstoned \
         FROM versions v JOIN artifacts a ON a.artifact_id = v.artifact_id \
         WHERE v.version_id = ?",
    )
    .bind(version_id.as_str())
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_db_error)?
    .ok_or(Error::NotFound)?;
    let stored_namespace: String = row.try_get("namespace").map_err(map_db_error)?;
    if stored_namespace != namespace.as_str() {
        return Err(Error::NotFound);
    }
    let tombstoned: i64 = row.try_get("tombstoned").map_err(map_db_error)?;
    let delete_after: Option<i64> = row.try_get("delete_after").map_err(map_db_error)?;
    if tombstoned != 0 || past_deletion(delete_after, now) {
        return Err(Error::NotFound);
    }
    Ok(PublishableVersion {
        artifact_id: row.try_get("artifact_id").map_err(map_db_error)?,
        title: row.try_get("title").map_err(map_db_error)?,
    })
}

/// Publishes one committed version, or returns its active publication.
pub(crate) async fn publish_version(
    store: &SqliteMetadataStore,
    principal: &Principal,
    version_id: &VersionId,
    published_at: Timestamp,
    expires_at: Option<Timestamp>,
) -> Result<Publication, Error> {
    let mut transaction = store.begin_write().await?;
    let now = expiry_clock(store, published_at)?;
    check_expiry(now, expires_at)?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::PublishPublic)
        .await?;
    let version = publishable_version(&mut transaction, &namespace, version_id, now).await?;
    let artifact_id = stored(
        ArtifactId::parse(&version.artifact_id),
        "artifact identifier",
    )?;
    expire_publications(
        &mut transaction,
        principal,
        &namespace,
        artifact_id.as_str(),
        now,
    )
    .await?;

    // The audit subject is the version, never the publication identifier: the
    // identifier is a bearer capability and must not be copied into records that
    // outlive its withdrawal.
    let existing = existing_publication(
        &mut transaction,
        &format!(
            "SELECT {EXISTING_COLUMNS} FROM publications \
             WHERE version_id = ? AND withdrawn_at IS NULL AND follows_latest = 0"
        ),
        version_id.as_str(),
        expires_at,
        AuditEvent {
            at: published_at,
            action: "publication_expiry_changed",
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(version_id.as_str()),
            detail: None,
        },
    )
    .await?;
    if let Some(existing) = existing {
        transaction.commit().await.map_err(map_db_error)?;
        return Ok(Publication {
            publication_id: existing.publication_id,
            artifact_id,
            version_id: version_id.clone(),
            published_at: existing.published_at,
            follows_latest: false,
            title: existing.title,
            expires_at: existing.expires_at,
        });
    }

    let publication_id = PublicationId::generate()?;
    sqlx::query(
        "INSERT INTO publications \
         (publication_id, version_id, artifact_id, namespace, credential_id, published_at, \
          expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(publication_id.as_str())
    .bind(version_id.as_str())
    .bind(artifact_id.as_str())
    .bind(namespace.as_str())
    .bind(principal.credential_id.as_str())
    .bind(published_at.unix_seconds())
    .bind(expires_at.map(Timestamp::unix_seconds))
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    audit(
        &mut transaction,
        AuditEvent {
            at: published_at,
            action: "version_published",
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(version_id.as_str()),
            detail: expiry_detail(expires_at).as_deref(),
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)?;

    Ok(Publication {
        publication_id,
        artifact_id,
        version_id: version_id.clone(),
        published_at,
        follows_latest: false,
        title: version.title,
        expires_at,
    })
}

/// Loads a live artifact in `namespace` that has a committed version, and
/// returns its newest version and that version's title.
async fn publishable_artifact(
    connection: &mut SqliteConnection,
    namespace: &Namespace,
    artifact_id: &ArtifactId,
    now: Timestamp,
) -> Result<(VersionId, String), Error> {
    let row = sqlx::query(
        "SELECT a.namespace, a.delete_after, \
                EXISTS (SELECT 1 FROM tombstones t WHERE t.artifact_id = a.artifact_id) \
                    AS tombstoned, \
                (SELECT v.version_id FROM versions v WHERE v.artifact_id = a.artifact_id \
                 ORDER BY v.seq DESC LIMIT 1) AS newest, \
                (SELECT v.title FROM versions v WHERE v.artifact_id = a.artifact_id \
                 ORDER BY v.seq DESC LIMIT 1) AS newest_title \
         FROM artifacts a WHERE a.artifact_id = ?",
    )
    .bind(artifact_id.as_str())
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_db_error)?
    .ok_or(Error::NotFound)?;
    let stored_namespace: String = row.try_get("namespace").map_err(map_db_error)?;
    let tombstoned: i64 = row.try_get("tombstoned").map_err(map_db_error)?;
    let newest: Option<String> = row.try_get("newest").map_err(map_db_error)?;
    let newest_title: Option<String> = row.try_get("newest_title").map_err(map_db_error)?;
    let delete_after: Option<i64> = row.try_get("delete_after").map_err(map_db_error)?;
    if stored_namespace != namespace.as_str() || tombstoned != 0 || past_deletion(delete_after, now)
    {
        return Err(Error::NotFound);
    }
    let (Some(newest), Some(title)) = (newest, newest_title) else {
        return Err(Error::NotFound);
    };
    Ok((
        stored(VersionId::parse(&newest), "version identifier")?,
        title,
    ))
}

/// Creates the artifact link that follows the newest version, or returns the
/// active one.
pub(crate) async fn publish_artifact(
    store: &SqliteMetadataStore,
    principal: &Principal,
    artifact_id: &ArtifactId,
    published_at: Timestamp,
    expires_at: Option<Timestamp>,
) -> Result<Publication, Error> {
    let mut transaction = store.begin_write().await?;
    let now = expiry_clock(store, published_at)?;
    check_expiry(now, expires_at)?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::PublishPublic)
        .await?;
    let (newest, title) =
        publishable_artifact(&mut transaction, &namespace, artifact_id, now).await?;
    expire_publications(
        &mut transaction,
        principal,
        &namespace,
        artifact_id.as_str(),
        now,
    )
    .await?;

    let existing = existing_publication(
        &mut transaction,
        &format!(
            "SELECT {EXISTING_COLUMNS} FROM publications \
             WHERE artifact_id = ? AND withdrawn_at IS NULL AND follows_latest = 1"
        ),
        artifact_id.as_str(),
        expires_at,
        AuditEvent {
            at: published_at,
            action: "artifact_publication_expiry_changed",
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(artifact_id.as_str()),
            detail: None,
        },
    )
    .await?;
    if let Some(existing) = existing {
        // The link keeps the slug of the version it was created with, not
        // the newest title.
        transaction.commit().await.map_err(map_db_error)?;
        return Ok(Publication {
            publication_id: existing.publication_id,
            artifact_id: artifact_id.clone(),
            version_id: newest,
            published_at: existing.published_at,
            follows_latest: true,
            title: existing.title,
            expires_at: existing.expires_at,
        });
    }

    let publication_id = PublicationId::generate()?;
    sqlx::query(
        "INSERT INTO publications \
         (publication_id, version_id, artifact_id, namespace, credential_id, published_at, \
          follows_latest, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, 1, ?)",
    )
    .bind(publication_id.as_str())
    .bind(newest.as_str())
    .bind(artifact_id.as_str())
    .bind(namespace.as_str())
    .bind(principal.credential_id.as_str())
    .bind(published_at.unix_seconds())
    .bind(expires_at.map(Timestamp::unix_seconds))
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;
    audit(
        &mut transaction,
        AuditEvent {
            at: published_at,
            action: "artifact_published",
            outcome: "allowed",
            actor_credential_id: Some(&principal.credential_id),
            namespace: Some(&namespace),
            subject: Some(artifact_id.as_str()),
            detail: expiry_detail(expires_at).as_deref(),
        },
    )
    .await?;
    transaction.commit().await.map_err(map_db_error)?;

    Ok(Publication {
        publication_id,
        artifact_id: artifact_id.clone(),
        version_id: newest,
        published_at,
        follows_latest: true,
        title,
        expires_at,
    })
}

/// Withdraws every active publication of an artifact.
pub(crate) async fn withdraw_artifact_publications(
    store: &SqliteMetadataStore,
    principal: &Principal,
    artifact_id: &ArtifactId,
    withdrawn_at: Timestamp,
) -> Result<(), Error> {
    let mut transaction = store.begin_write().await?;
    let now = expiry_clock(store, withdrawn_at)?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::PublishPublic)
        .await?;
    publishable_artifact(&mut transaction, &namespace, artifact_id, now).await?;
    expire_publications(
        &mut transaction,
        principal,
        &namespace,
        artifact_id.as_str(),
        now,
    )
    .await?;

    let withdrawn = sqlx::query(
        "UPDATE publications SET withdrawn_at = MAX(?, published_at) \
         WHERE artifact_id = ? AND withdrawn_at IS NULL",
    )
    .bind(withdrawn_at.unix_seconds())
    .bind(artifact_id.as_str())
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?
    .rows_affected();
    if withdrawn > 0 {
        audit(
            &mut transaction,
            AuditEvent {
                at: withdrawn_at,
                action: "artifact_publications_withdrawn",
                outcome: "allowed",
                actor_credential_id: Some(&principal.credential_id),
                namespace: Some(&namespace),
                subject: Some(artifact_id.as_str()),
                detail: Some(&format!("count={withdrawn}")),
            },
        )
        .await?;
    }
    // Commit even when nothing was withdrawn: expiring rows is a write.
    transaction.commit().await.map_err(map_db_error)
}

/// Withdraws the active publication of one version, if there is one.
pub(crate) async fn withdraw_publication(
    store: &SqliteMetadataStore,
    principal: &Principal,
    version_id: &VersionId,
    withdrawn_at: Timestamp,
) -> Result<(), Error> {
    let mut transaction = store.begin_write().await?;
    let now = expiry_clock(store, withdrawn_at)?;
    let namespace = store
        .authorize(&mut transaction, principal, Scope::PublishPublic)
        .await?;
    let version = publishable_version(&mut transaction, &namespace, version_id, now).await?;
    expire_publications(
        &mut transaction,
        principal,
        &namespace,
        &version.artifact_id,
        now,
    )
    .await?;

    let withdrawn = sqlx::query(
        "UPDATE publications SET withdrawn_at = MAX(?, published_at) \
         WHERE version_id = ? AND withdrawn_at IS NULL AND follows_latest = 0",
    )
    .bind(withdrawn_at.unix_seconds())
    .bind(version_id.as_str())
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?
    .rows_affected();
    if withdrawn > 0 {
        audit(
            &mut transaction,
            AuditEvent {
                at: withdrawn_at,
                action: "publication_withdrawn",
                outcome: "allowed",
                actor_credential_id: Some(&principal.credential_id),
                namespace: Some(&namespace),
                subject: Some(version_id.as_str()),
                detail: None,
            },
        )
        .await?;
    }
    // Commit even when nothing was withdrawn: expiring rows is a write.
    transaction.commit().await.map_err(map_db_error)
}

/// Resolves an active publication to the version it serves now and the title
/// its URL slug comes from.
pub(crate) async fn resolve_publication(
    store: &SqliteMetadataStore,
    publication_id: &PublicationId,
) -> Result<ResolvedPublication, Error> {
    let mut connection = store.read().await?;
    // Read the clock once the connection is held, so waiting for the pool
    // cannot move the expiry check earlier than the query.
    let now = store.clock().now()?;
    let row = sqlx::query(&format!(
        "SELECT p.artifact_id, \
                CASE WHEN p.follows_latest = 1 THEN \
                    (SELECT v.version_id FROM versions v WHERE v.artifact_id = p.artifact_id \
                     ORDER BY v.seq DESC LIMIT 1) \
                ELSE p.version_id END AS version_id, \
                (SELECT v.title FROM versions v WHERE v.version_id = p.version_id) AS title \
         FROM publications p \
         WHERE p.publication_id = ?1 AND {} \
           AND NOT EXISTS (SELECT 1 FROM tombstones t WHERE t.artifact_id = p.artifact_id) \
           AND EXISTS (SELECT 1 FROM artifacts a WHERE a.artifact_id = p.artifact_id AND {})",
        active_condition("?2"),
        retained_condition("?2")
    ))
    .bind(publication_id.as_str())
    .bind(now.unix_seconds())
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_db_error)?
    .ok_or(Error::NotFound)?;
    let artifact_id: String = row.try_get("artifact_id").map_err(map_db_error)?;
    let version_id: String = row.try_get("version_id").map_err(map_db_error)?;
    let title: String = row.try_get("title").map_err(map_db_error)?;
    let version_id = stored(VersionId::parse(&version_id), "version identifier")?;
    let version = load_version(
        &mut connection,
        store.inventories(),
        &artifact_id,
        &version_id,
        now,
    )
    .await?;
    Ok(ResolvedPublication { version, title })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    use etalink_core::{
        ArtifactKind, ArtifactManifest, CreateUploadRequest, DeclaredFile, IdempotencyKey, Limits,
        MediaType, Sha256Digest,
    };

    use super::*;
    use crate::sqlite::{Clock, POOL_CONNECTIONS};
    use crate::store::{BeginUpload, MetadataStore};

    #[derive(Debug)]
    struct HandClock(AtomicI64);

    impl Clock for HandClock {
        fn now(&self) -> Result<Timestamp, Error> {
            Timestamp::from_unix_seconds(self.0.load(Ordering::SeqCst))
        }
    }

    #[tokio::test]
    async fn a_lookup_waiting_for_a_connection_judges_expiry_once_it_has_one() {
        let directory = tempfile::tempdir().unwrap();
        let start = 1_800_000_000;
        let clock = Arc::new(HandClock(AtomicI64::new(start)));
        let store = SqliteMetadataStore::open_with_clock(
            &directory.path().join("metadata.sqlite"),
            Limits::conservative_defaults(),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .await
        .unwrap();
        let at = |seconds: i64| Timestamp::from_unix_seconds(start + seconds).unwrap();

        let secret = crate::generate_credential_secret().unwrap();
        store
            .insert_credential(
                &Namespace::parse("owner").unwrap(),
                &[Scope::Upload, Scope::PublishPublic],
                None,
                None,
                &secret,
            )
            .await
            .unwrap();
        let principal = store.authenticate(&secret).await.unwrap();
        let request = CreateUploadRequest {
            artifact_id: None,
            manifest: ArtifactManifest {
                schema_version: 1,
                title: "Page".to_owned(),
                kind: ArtifactKind::Web,
                entrypoint: Some("index.html".to_owned()),
                description: None,
                preview_image: None,
                presentation_profile: None,
            },
            files: vec![DeclaredFile {
                path: "index.html".to_owned(),
                size_bytes: 4,
            }],
        };
        let reservation = store
            .begin_upload(BeginUpload {
                principal: &principal,
                idempotency_key: &IdempotencyKey::parse("page").unwrap(),
                request: &request,
                now: at(0),
            })
            .await
            .unwrap();
        store
            .record_stored_file(
                &principal,
                &reservation.upload_id,
                &reservation.files[0].file_id,
                4,
                Sha256Digest::from_bytes([1; 32]),
                &MediaType::parse("text/html").unwrap(),
                at(0),
            )
            .await
            .unwrap();
        let committed = store
            .finalize_upload(&principal, &reservation.upload_id, at(0))
            .await
            .unwrap();
        let publication = store
            .publish_version(&principal, &committed.version_id, at(0), Some(at(10)))
            .await
            .unwrap();

        // Every pooled connection is busy, so the lookup has to wait.
        let mut held = Vec::new();
        for _ in 0..POOL_CONNECTIONS {
            held.push(store.read().await.unwrap());
        }
        let mut lookup = std::pin::pin!(resolve_publication(&store, &publication.publication_id));
        tokio::select! {
            biased;
            _ = &mut lookup => panic!("the lookup finished while every connection was held"),
            () = async {
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
            } => {}
        }

        // The link expires while the lookup waits; then a connection frees up.
        clock.0.store(start + 10, Ordering::SeqCst);
        drop(held);
        assert_eq!(lookup.await.unwrap_err(), Error::NotFound);
    }
}
