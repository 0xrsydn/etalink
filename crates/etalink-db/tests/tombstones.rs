//! Tombstones: delete denies every later read, and repeats are idempotent.

mod common;

use etalink_core::{ErrorCode, LifecycleState, Scope, UploadState};

use common::{TestStore, declared, digest, fixture_media_type, publish, raw_pool, store_all_files};
use etalink_db::MetadataStore;

#[tokio::test]
async fn a_tombstone_denies_every_read_and_repeats_idempotently() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal(
            "owner-b",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
        )
        .await;
    let published = publish(
        &test.store,
        &principal,
        "tombstone",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();

    // Readable before the tombstone.
    assert!(
        test.store
            .get_artifact(&principal, &published.artifact_id)
            .await
            .is_ok()
    );

    let deleted = test
        .store
        .tombstone_artifact(&principal, &published.artifact_id, test.now())
        .await
        .unwrap();
    assert_eq!(deleted.artifact_id, published.artifact_id);
    assert_eq!(deleted.state, LifecycleState::Tombstoned);
    assert_eq!(deleted.deleted_at, test.now());

    // Every read path denies access, and object deletion has not happened.
    assert_eq!(
        test.store
            .get_artifact(&principal, &published.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .list_versions(&principal, &published.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .get_version(&principal, &published.artifact_id, &published.version_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );

    // The committed version and its inventory are still stored; access is
    // denied by the tombstone, not by deleting rows.
    let pool = raw_pool(&test.path()).await;
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(versions, 1);

    // A repeat returns the stored tombstone, not a new deletion time.
    let repeated = test
        .store
        .tombstone_artifact(
            &principal,
            &published.artifact_id,
            common::timestamp(common::NOW + 500),
        )
        .await
        .unwrap();
    assert_eq!(repeated, deleted);
    assert_eq!(repeated.deleted_at, test.now());

    let candidates = test.store.tombstone_cleanup_eligible(10).await.unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].artifact_id, published.artifact_id);
    assert_eq!(candidates[0].version_files.len(), 1);
    assert_eq!(candidates[0].version_files[0].0, published.version_id);
    test.store
        .mark_tombstone_cleanup_complete(&published.artifact_id, test.now())
        .await
        .unwrap();
    assert!(
        test.store
            .tombstone_cleanup_eligible(10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        test.store
            .get_artifact(&principal, &published.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .tombstone_artifact(
                &principal,
                &published.artifact_id,
                common::timestamp(common::NOW + 500)
            )
            .await
            .unwrap(),
        deleted
    );
}

#[tokio::test]
async fn deleting_an_unknown_or_foreign_artifact_is_not_found() {
    let test = TestStore::new().await;
    let owner = test
        .seed_principal(
            "owner-b",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
        )
        .await;
    let foreign = test.seed_principal("owner-a", &[Scope::Delete]).await;
    let published = publish(
        &test.store,
        &owner,
        "delete-foreign",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();

    let unknown = etalink_core::ArtifactId::parse("art_0000000000000000000000000000000d").unwrap();
    assert_eq!(
        test.store
            .tombstone_artifact(&owner, &unknown, test.now())
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .tombstone_artifact(&foreign, &published.artifact_id, test.now())
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    // The owner's artifact is untouched by the foreign attempt.
    assert!(
        test.store
            .get_artifact(&owner, &published.artifact_id)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_tombstoned_artifact_cannot_be_finalized() {
    let test = TestStore::new().await;
    let uploader = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let deleter = test
        .seed_principal("owner-b", &[Scope::Delete, Scope::ReadPrivate])
        .await;

    let reservation = common::reserve(
        &test.store,
        &uploader,
        "tombstoned-finalize",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    store_all_files(&test.store, &uploader, &reservation, test.now())
        .await
        .unwrap();

    // The reservation is not visible yet, but it can be deleted, and that must
    // prevent the version from ever becoming readable.
    assert_eq!(
        test.store
            .get_artifact(&deleter, &reservation.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    test.store
        .tombstone_artifact(&deleter, &reservation.artifact_id, test.now())
        .await
        .unwrap();

    assert_eq!(
        test.store
            .finalize_upload(&uploader, &reservation.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );
    // Recording more data into a tombstoned artifact is refused as well.
    assert_eq!(
        test.store
            .record_stored_file(
                &uploader,
                &reservation.upload_id,
                &reservation.files[0].file_id,
                4,
                common::digest(2),
                &common::fixture_media_type("index.html"),
                test.now()
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );
    let pool = raw_pool(&test.path()).await;
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(versions, 0);
}

#[tokio::test]
async fn a_tombstone_stops_finalize_replay_and_further_records() {
    let test = TestStore::new().await;
    let owner = test
        .seed_principal(
            "owner-b",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
        )
        .await;
    let reservation = common::reserve(
        &test.store,
        &owner,
        "tombstone-after-finalize",
        vec![declared("index.html", 6)],
        test.now(),
    )
    .await
    .unwrap();
    store_all_files(&test.store, &owner, &reservation, test.now())
        .await
        .unwrap();
    let published = test
        .store
        .finalize_upload(&owner, &reservation.upload_id, test.now())
        .await
        .unwrap();
    assert_eq!(published.version_id, reservation.version_id);

    // While the artifact is alive, repeating finalize is idempotent.
    let replay = test
        .store
        .finalize_upload(&owner, &reservation.upload_id, test.now())
        .await
        .unwrap();
    assert_eq!(replay, published);

    test.store
        .tombstone_artifact(&owner, &reservation.artifact_id, test.now())
        .await
        .unwrap();

    // After the tombstone a repeat finalize is a conflict, not a replay that
    // would echo the committed version, and further records are refused.
    assert_eq!(
        test.store
            .finalize_upload(&owner, &reservation.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );
    assert_eq!(
        test.store
            .record_stored_file(
                &owner,
                &reservation.upload_id,
                &reservation.files[0].file_id,
                6,
                digest(1),
                &fixture_media_type("index.html"),
                test.now()
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );
    assert_eq!(
        test.store
            .get_version(&owner, &reservation.artifact_id, &reservation.version_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .get_upload(&owner, &reservation.upload_id)
            .await
            .unwrap()
            .reservation
            .state,
        UploadState::Finalized
    );
    // The committed version is retained but unreachable.
    let pool = raw_pool(&test.path()).await;
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(versions, 1);
}
