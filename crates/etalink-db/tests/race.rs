//! Races between concurrent operations, run over two SQLite connections.
//!
//! Every test here uses two store handles on the same database file, so the
//! operations really are concurrent rather than interleaved in one connection.
//! A claimed race must be observable; the assertions cover every outcome the
//! race can produce, not just the expected one.

mod common;

use etalink_core::{ErrorCode, Scope};

use common::{TestStore, declared, digest, fixture_media_type, raw_pool, store_all_files};
use etalink_db::MetadataStore;

#[tokio::test]
async fn concurrent_finalize_and_delete_never_exposes_a_tombstoned_version() {
    let test = TestStore::new().await;
    let deleter = test.seed_principal("owner-b", &[Scope::Delete]).await;
    let finalizer = test.second_handle().await;
    let remover = test.second_handle().await;

    for round in 0..25 {
        // A fresh upload credential per round: a reservation that loses the
        // race stays pending until its expiry, and it must not push a later
        // round into the credential's concurrency limit.
        let uploader = test
            .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
            .await;
        let reservation = common::reserve(
            &test.store,
            &uploader,
            &format!("race-finalize-delete-{round}"),
            vec![declared("index.html", 6)],
            test.now(),
        )
        .await
        .unwrap();
        store_all_files(&test.store, &uploader, &reservation, test.now())
            .await
            .unwrap();

        let (finalized, tombstoned) = tokio::join!(
            finalizer.finalize_upload(&uploader, &reservation.upload_id, test.now()),
            remover.tombstone_artifact(&deleter, &reservation.artifact_id, test.now()),
        );
        assert!(
            tombstoned.is_ok(),
            "round {round}: deleting the artifact failed: {tombstoned:?}"
        );

        // Whatever the order, the tombstone denies every later read.
        assert_eq!(
            test.store
                .get_artifact(&uploader, &reservation.artifact_id)
                .await
                .unwrap_err(),
            etalink_core::Error::NotFound,
            "round {round}: a tombstoned artifact became readable"
        );
        assert_eq!(
            test.store
                .get_version(&uploader, &reservation.artifact_id, &reservation.version_id)
                .await
                .unwrap_err(),
            etalink_core::Error::NotFound,
            "round {round}: a tombstoned version became readable"
        );

        let pool = raw_pool(&test.path()).await;
        let versions: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM versions WHERE artifact_id = ?")
                .bind(reservation.artifact_id.as_str())
                .fetch_one(&pool)
                .await
                .unwrap();
        pool.close().await;

        match finalized {
            Ok(response) => {
                // Finalization won the race; the version is committed and
                // unreachable through the API.
                assert_eq!(response.version_id, reservation.version_id);
                assert_eq!(versions, 1, "round {round}: a committed version is missing");
            }
            Err(error) => {
                assert_eq!(
                    error.code(),
                    ErrorCode::Conflict,
                    "round {round}: unexpected finalize failure"
                );
                assert_eq!(
                    versions, 0,
                    "round {round}: a refused finalize left a version behind"
                );
            }
        }
    }
}

#[tokio::test]
async fn concurrent_finalize_commits_exactly_one_version() {
    let test = TestStore::new().await;
    let uploader = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let first = test.second_handle().await;
    let second = test.second_handle().await;

    let reservation = common::reserve(
        &test.store,
        &uploader,
        "race-double-finalize",
        vec![declared("index.html", 6), declared("app.js", 4)],
        test.now(),
    )
    .await
    .unwrap();
    store_all_files(&test.store, &uploader, &reservation, test.now())
        .await
        .unwrap();

    let (left, right) = tokio::join!(
        first.finalize_upload(&uploader, &reservation.upload_id, test.now()),
        second.finalize_upload(&uploader, &reservation.upload_id, test.now()),
    );
    let left = left.unwrap();
    let right = right.unwrap();
    assert_eq!(
        left, right,
        "concurrent finalize returned different results"
    );
    assert_eq!(left.version_id, reservation.version_id);

    let pool = raw_pool(&test.path()).await;
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(versions, 1);
    let files: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM version_files")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(files, 2);
}

#[tokio::test]
async fn concurrent_reservation_with_one_key_creates_one_reservation() {
    let test = TestStore::new().await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let first = test.second_handle().await;
    let second = test.second_handle().await;

    let body = common::request(vec![declared("index.html", 6)]);
    let key = etalink_core::IdempotencyKey::parse("race-idempotency").unwrap();
    let (left, right) = tokio::join!(
        first.begin_upload(etalink_db::BeginUpload {
            principal: &principal,
            idempotency_key: &key,
            request: &body,
            now: test.now(),
        }),
        second.begin_upload(etalink_db::BeginUpload {
            principal: &principal,
            idempotency_key: &key,
            request: &body,
            now: test.now(),
        }),
    );
    let left = left.unwrap();
    let right = right.unwrap();
    assert_eq!(left.upload_id, right.upload_id);
    assert_eq!(left.artifact_id, right.artifact_id);
    assert_eq!(left.version_id, right.version_id);
    assert_eq!(left.files, right.files);

    let pool = raw_pool(&test.path()).await;
    let uploads: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM uploads")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        uploads, 1,
        "a concurrent replay created a second reservation"
    );
    let artifacts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifacts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(artifacts, 1);
}

#[tokio::test]
async fn concurrent_record_and_finalize_never_commits_a_partial_inventory() {
    let test = TestStore::new().await;
    let uploader = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let recorder = test.second_handle().await;
    let finalizer = test.second_handle().await;

    for round in 0..10 {
        let reservation = common::reserve(
            &test.store,
            &uploader,
            &format!("race-record-finalize-{round}"),
            vec![declared("index.html", 6), declared("app.js", 4)],
            test.now(),
        )
        .await
        .unwrap();
        // Store the first file; the second is stored concurrently with finalize.
        test.store
            .record_stored_file(
                &uploader,
                &reservation.upload_id,
                &reservation.files[0].file_id,
                6,
                digest(1),
                &fixture_media_type("index.html"),
                test.now(),
            )
            .await
            .unwrap();

        let app_js = fixture_media_type("app.js");
        let (recorded, finalized) = tokio::join!(
            recorder.record_stored_file(
                &uploader,
                &reservation.upload_id,
                &reservation.files[1].file_id,
                4,
                digest(2),
                &app_js,
                test.now()
            ),
            finalizer.finalize_upload(&uploader, &reservation.upload_id, test.now()),
        );
        assert!(recorded.is_ok(), "round {round}: {recorded:?}");

        match finalized {
            Ok(_) => {
                // Finalization observed both files: the inventory is complete.
                let detail = test
                    .store
                    .get_version(&uploader, &reservation.artifact_id, &reservation.version_id)
                    .await
                    .unwrap();
                assert_eq!(detail.inventory.len(), 2);
                assert_eq!(detail.size_bytes, 10);
            }
            Err(error) => {
                assert_eq!(error.code(), ErrorCode::InvalidRequest, "round {round}");
                let pool = raw_pool(&test.path()).await;
                let versions: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM versions WHERE artifact_id = ?")
                        .bind(reservation.artifact_id.as_str())
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                pool.close().await;
                assert_eq!(versions, 0, "round {round}: partial inventory committed");
                // The retry succeeds once the record is visible.
                let retried = test
                    .store
                    .finalize_upload(&uploader, &reservation.upload_id, test.now())
                    .await
                    .unwrap();
                assert_eq!(retried.version_id, reservation.version_id);
            }
        }
    }
}

#[tokio::test]
async fn a_second_connection_sees_committed_state_immediately() {
    let test = TestStore::new().await;
    let uploader = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let other = test.second_handle().await;

    let reservation = common::reserve(
        &test.store,
        &uploader,
        "cross-connection",
        vec![declared("index.html", 6)],
        test.now(),
    )
    .await
    .unwrap();
    // A second connection reads the same reservation without a cache.
    let status = other
        .get_upload(&uploader, &reservation.upload_id)
        .await
        .unwrap();
    assert_eq!(status.reservation.upload_id, reservation.upload_id);

    store_all_files(&test.store, &uploader, &reservation, test.now())
        .await
        .unwrap();
    let status = other
        .get_upload(&uploader, &reservation.upload_id)
        .await
        .unwrap();
    assert_eq!(status.stored_files.len(), 1);
}
