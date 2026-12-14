//! Schema, migrations, and database-level guarantees.

mod common;

use etalink_core::{Error, Limits, Scope};
use etalink_db::{MetadataStore, SqliteMetadataStore};

use common::{
    FixedClock, TestStore, declared, digest, raw_pool, store_all_files, timestamp, write_pool,
};

#[tokio::test]
async fn opening_twice_is_idempotent_and_the_database_uses_wal() {
    let test = TestStore::new().await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "schema-reopen",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    test.store.close().await;

    // Re-opening applies no migration twice and keeps the recorded state.
    let reopened = SqliteMetadataStore::open_with_clock(
        test.path(),
        Limits::conservative_defaults(),
        test.clock.clone(),
    )
    .await
    .unwrap();
    let status = reopened
        .get_upload(&principal, &reservation.upload_id)
        .await
        .unwrap();
    assert_eq!(status.reservation.artifact_id, reservation.artifact_id);

    let pool = raw_pool(&test.path()).await;
    let applied: Vec<(i64, String)> =
        sqlx::query_as("SELECT version, name FROM schema_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        applied,
        vec![
            (1, "0001_initial".to_owned()),
            (2, "0002_tombstone_cleanup".to_owned()),
            (3, "0003_publications".to_owned()),
            (4, "0004_artifact_publications".to_owned()),
            (5, "0005_publication_expiry".to_owned()),
            (6, "0006_artifact_retention".to_owned()),
            (7, "0007_link_preview_fields".to_owned()),
            (8, "0008_presentation_profile".to_owned()),
            (9, "0009_publication_views".to_owned()),
        ],
    );
    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(journal_mode, "wal");
    pool.close().await;
}

#[tokio::test]
async fn a_database_from_a_newer_schema_version_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("metadata.sqlite");
    let pool = write_pool(&path).await;
    sqlx::raw_sql(
        "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, \
         applied_at INTEGER NOT NULL); \
         INSERT INTO schema_migrations (version, name, applied_at) VALUES (99, 'future', 0);",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let error = SqliteMetadataStore::open_with_clock(
        &path,
        Limits::conservative_defaults(),
        FixedClock::new(),
    )
    .await
    .expect_err("a newer schema version was accepted");
    assert_eq!(error.code(), etalink_core::ErrorCode::Unavailable);
    assert!(error.to_string().contains("99"), "{error}");
}

#[tokio::test]
async fn a_missing_directory_or_invalid_limits_prevent_opening() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory
        .path()
        .join("no-such-directory")
        .join("metadata.sqlite");
    let error = SqliteMetadataStore::open_with_clock(
        &missing,
        Limits::conservative_defaults(),
        FixedClock::new(),
    )
    .await
    .expect_err("a missing directory was accepted");
    assert_eq!(error.code(), etalink_core::ErrorCode::Unavailable);

    let limits = Limits {
        max_files: 0,
        ..Limits::conservative_defaults()
    };
    let error = SqliteMetadataStore::open(directory.path().join("other.sqlite"), limits)
        .await
        .expect_err("invalid limits were accepted");
    assert_eq!(error.code(), etalink_core::ErrorCode::Unavailable);
}

#[tokio::test]
async fn the_schema_rejects_foreign_keys_states_and_kinds_the_store_never_writes() {
    let test = TestStore::new().await;
    let pool = write_pool(&test.path()).await;

    // The migration declares the ownership edges.
    let upload_foreign_keys: Vec<(String, String)> =
        sqlx::query_as("SELECT \"table\", \"from\" FROM pragma_foreign_key_list('uploads')")
            .fetch_all(&pool)
            .await
            .unwrap();
    let referenced: Vec<&str> = upload_foreign_keys
        .iter()
        .map(|(table, _)| table.as_str())
        .collect();
    assert!(referenced.contains(&"artifacts"), "{upload_foreign_keys:?}");
    assert!(
        referenced.contains(&"credentials"),
        "{upload_foreign_keys:?}"
    );

    sqlx::query(
        "INSERT INTO credentials (credential_id, namespace, secret_hash, created_at, expires_at, revoked_at) \
         VALUES ('cred_00000000000000000000000000000001', 'owner-b', ?, 1, NULL, NULL)",
    )
    .bind("a".repeat(64))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO artifacts (artifact_id, namespace, created_at) VALUES (?, 'owner-b', 1)",
    )
    .bind("art_00000000000000000000000000000001")
    .execute(&pool)
    .await
    .unwrap();

    // A free-form state is rejected by the schema.
    let bad_state = sqlx::query(
        "INSERT INTO uploads (upload_id, artifact_id, version_id, credential_id, namespace, \
         state, created_at, expires_at, title, kind, entrypoint) \
         VALUES ('upl_00000000000000000000000000000001', 'art_00000000000000000000000000000001', \
         'ver_00000000000000000000000000000001', 'cred_00000000000000000000000000000001', \
         'owner-b', 'in-progress', 1, 2, 't', 'file', NULL)",
    )
    .execute(&pool)
    .await;
    assert!(bad_state.is_err(), "a free-form state was accepted");

    // A state without its timestamp, and a kind this build does not know, are
    // rejected too.
    for (state, kind) in [("finalized", "file"), ("pending", "wasm")] {
        let insert = sqlx::query(
            "INSERT INTO uploads (upload_id, artifact_id, version_id, credential_id, namespace, \
             state, created_at, expires_at, title, kind, entrypoint) \
             VALUES ('upl_00000000000000000000000000000002', 'art_00000000000000000000000000000001', \
             'ver_00000000000000000000000000000002', 'cred_00000000000000000000000000000001', \
             'owner-b', ?, 1, 2, 't', ?, NULL)",
        )
        .bind(state)
        .bind(kind)
        .execute(&pool)
        .await;
        assert!(
            insert.is_err(),
            "state {state} and kind {kind} were accepted"
        );
    }

    // An upload that references no credential is rejected by the foreign key.
    let orphan = sqlx::query(
        "INSERT INTO uploads (upload_id, artifact_id, version_id, credential_id, namespace, \
         state, created_at, expires_at, title, kind, entrypoint) \
         VALUES ('upl_00000000000000000000000000000003', 'art_00000000000000000000000000000001', \
         'ver_00000000000000000000000000000003', 'cred_00000000000000000000000000000009', \
         'owner-b', 'pending', 1, 2, 't', 'file', NULL)",
    )
    .execute(&pool)
    .await;
    assert!(orphan.is_err(), "an orphan upload was accepted");

    // `upload_files` ties the approved media type to the stored progress: an
    // approved type before the bytes exist, and stored bytes without a type, are
    // both rejected — including for a writer that bypasses the store.
    sqlx::query(
        "INSERT INTO uploads (upload_id, artifact_id, version_id, credential_id, namespace, \
         state, created_at, expires_at, title, kind, entrypoint) \
         VALUES ('upl_00000000000000000000000000000004', 'art_00000000000000000000000000000001', \
         'ver_00000000000000000000000000000004', 'cred_00000000000000000000000000000001', \
         'owner-b', 'pending', 1, 2, 't', 'web', 'index.html')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let type_without_bytes = sqlx::query(
        "INSERT INTO upload_files \
         (upload_id, file_id, position, path, declared_size_bytes, media_type) \
         VALUES ('upl_00000000000000000000000000000004', \
         'fl_00000000000000000000000000000001', 0, 'index.html', 4, 'text/html')",
    )
    .execute(&pool)
    .await;
    assert!(
        type_without_bytes.is_err(),
        "a media type without stored bytes was accepted"
    );
    let bytes_without_type = sqlx::query(
        "INSERT INTO upload_files \
         (upload_id, file_id, position, path, declared_size_bytes, stored_size_bytes, \
          stored_sha256, stored_at) \
         VALUES ('upl_00000000000000000000000000000004', \
         'fl_00000000000000000000000000000002', 1, 'app.js', 4, 4, ?, 1)",
    )
    .bind("a".repeat(64))
    .execute(&pool)
    .await;
    assert!(
        bytes_without_type.is_err(),
        "stored bytes without a media type were accepted"
    );

    // Cleanup completion is only meaningful once the reservation is aborted.
    let completion_while_pending = sqlx::query(
        "UPDATE uploads SET cleanup_completed_at = 1 \
         WHERE upload_id = 'upl_00000000000000000000000000000004'",
    )
    .execute(&pool)
    .await;
    assert!(
        completion_while_pending.is_err(),
        "cleanup completion was accepted for a pending reservation"
    );
    pool.close().await;
}

#[tokio::test]
async fn state_survives_a_reopen_with_the_same_clock() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "schema-durable",
        vec![declared("index.html", 6)],
        test.now(),
    )
    .await
    .unwrap();
    store_all_files(&test.store, &principal, &reservation, test.now())
        .await
        .unwrap();
    let published = test
        .store
        .finalize_upload(&principal, &reservation.upload_id, test.now())
        .await
        .unwrap();
    test.store.close().await;

    let reopened = SqliteMetadataStore::open_with_clock(
        test.path(),
        Limits::conservative_defaults(),
        test.clock.clone(),
    )
    .await
    .unwrap();
    let detail = reopened
        .get_version(&principal, &published.artifact_id, &published.version_id)
        .await
        .unwrap();
    assert_eq!(detail.inventory.len(), 1);
    assert_eq!(detail.inventory.entries()[0].sha256, digest(0));

    // An idempotent replay still returns the stored reservation after a restart.
    let replay = common::reserve(
        &reopened,
        &principal,
        "schema-durable",
        vec![declared("index.html", 6)],
        timestamp(common::NOW),
    )
    .await
    .unwrap();
    assert_eq!(replay.upload_id, reservation.upload_id);
    assert_eq!(replay.version_id, published.version_id);
    assert_eq!(replay.state, etalink_core::UploadState::Finalized);
}

#[tokio::test]
async fn a_revoked_credential_stays_revoked_after_a_reopen() {
    let test = TestStore::new().await;
    let (credential_id, secret) = test.seed("owner-b", &[Scope::Upload], None).await;
    test.store
        .revoke_credential(&credential_id, test.now())
        .await
        .unwrap();
    test.store.close().await;

    let reopened = SqliteMetadataStore::open_with_clock(
        test.path(),
        Limits::conservative_defaults(),
        test.clock.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        reopened.authenticate(&secret).await.unwrap_err(),
        Error::Unauthorized
    );
}
