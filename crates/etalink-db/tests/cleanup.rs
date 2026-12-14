//! Cleanup eligibility and abort marking.

mod common;

use etalink_core::{ErrorCode, Scope, UploadState};

use common::{
    TestStore, declared, digest, fixture_media_type, publish, raw_pool, small_limits, timestamp,
};
use etalink_db::MetadataStore;

#[tokio::test]
async fn a_reservation_is_eligible_only_after_its_expiry() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "cleanup-window",
        vec![declared("index.html", 9)],
        test.now(),
    )
    .await
    .unwrap();
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            &reservation.files[0].file_id,
            9,
            digest(1),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();

    // Before expiry: nothing to clean, even though the transfer is unfinished.
    assert!(
        test.store
            .cleanup_eligible(timestamp(common::NOW + 59), 10)
            .await
            .unwrap()
            .is_empty()
    );

    // At expiry the reservation is eligible, with the files that were stored.
    let candidates = test
        .store
        .cleanup_eligible(timestamp(common::NOW + 60), 10)
        .await
        .unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].upload_id, reservation.upload_id);
    assert_eq!(candidates[0].version_id, reservation.version_id);
    assert_eq!(
        candidates[0].file_ids,
        vec![reservation.files[0].file_id.clone()]
    );
    assert_eq!(candidates[0].expires_at, timestamp(common::NOW + 60));

    // A zero limit reports nothing and changes nothing.
    assert!(
        test.store
            .cleanup_eligible(timestamp(common::NOW + 60), 0)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn cleanup_reports_reserved_files_that_have_no_progress_record() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;

    // The crash window: the second object's bytes were written, but the process
    // died before `record_stored_file` committed its progress record. No stored
    // record mentions that object, and the reservation is then left to expire.
    let reservation = common::reserve(
        &test.store,
        &principal,
        "cleanup-crash-window",
        vec![declared("index.html", 4), declared("app.js", 6)],
        test.now(),
    )
    .await
    .unwrap();
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            &reservation.files[0].file_id,
            4,
            digest(1),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();

    // Both reserved identifiers are reported, so the unrecorded object is
    // deleted as well instead of leaking behind an aborted reservation.
    let after_expiry = timestamp(common::NOW + 60);
    let candidates = test.store.cleanup_eligible(after_expiry, 10).await.unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].upload_id, reservation.upload_id);
    assert_eq!(
        candidates[0].file_ids,
        vec![
            reservation.files[0].file_id.clone(),
            reservation.files[1].file_id.clone()
        ]
    );

    // Only the acknowledged cleanup ends eligibility; the progress record and the
    // completion mark are separate facts.
    test.store
        .mark_upload_aborted(&reservation.upload_id, after_expiry)
        .await
        .unwrap();
    assert!(
        test.store
            .cleanup_eligible(after_expiry, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let pool = raw_pool(&test.path()).await;
    let completed_at: Option<i64> =
        sqlx::query_scalar("SELECT cleanup_completed_at FROM uploads WHERE upload_id = ?")
            .bind(reservation.upload_id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(completed_at, Some(after_expiry.unix_seconds()));
    let remaining_records: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM upload_files \
         WHERE upload_id = ? AND (stored_at IS NOT NULL OR media_type IS NOT NULL)",
    )
    .bind(reservation.upload_id.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining_records, 0);
}

#[tokio::test]
async fn an_aborted_reservation_without_progress_records_stays_eligible() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;

    // An object written before the crash, with no progress record at all, and a
    // client that aborts the reservation: the old eligibility rule asked whether
    // a stored record existed, so this object became invisible as soon as the
    // reservation was aborted.
    let reservation = common::reserve(
        &test.store,
        &principal,
        "cleanup-abort-unrecorded",
        vec![declared("index.html", 8)],
        test.now(),
    )
    .await
    .unwrap();
    test.store
        .abort_upload(&principal, &reservation.upload_id, test.now())
        .await
        .unwrap();

    let after_expiry = timestamp(common::NOW + 61);
    let candidates = test.store.cleanup_eligible(after_expiry, 10).await.unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].upload_id, reservation.upload_id);
    assert_eq!(
        candidates[0].file_ids,
        vec![reservation.files[0].file_id.clone()]
    );

    // Acknowledging the cleanup run is what hides it.
    test.store
        .mark_upload_aborted(&reservation.upload_id, after_expiry)
        .await
        .unwrap();
    assert!(
        test.store
            .cleanup_eligible(after_expiry, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_committed_version_is_never_a_cleanup_candidate() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test
        .seed_principal(
            "owner-b",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
        )
        .await;
    let published = publish(
        &test.store,
        &principal,
        "cleanup-referenced",
        vec![declared("index.html", 9)],
        test.now(),
    )
    .await
    .unwrap();

    // Long after expiry, a finalized reservation stays out of the candidate set:
    // its objects belong to a committed version.
    assert!(
        test.store
            .cleanup_eligible(timestamp(common::NOW + 10_000), 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Tombstoning the artifact does not make the committed version eligible
    // either: the inventory still references the objects.
    test.store
        .tombstone_artifact(&principal, &published.artifact_id, test.now())
        .await
        .unwrap();
    assert!(
        test.store
            .cleanup_eligible(timestamp(common::NOW + 10_000), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn aborted_and_expired_reservations_stay_eligible_until_marked() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let abandoned = common::reserve(
        &test.store,
        &principal,
        "cleanup-abandoned",
        vec![declared("index.html", 9)],
        test.now(),
    )
    .await
    .unwrap();
    test.store
        .record_stored_file(
            &principal,
            &abandoned.upload_id,
            &abandoned.files[0].file_id,
            9,
            digest(1),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();
    test.store
        .abort_upload(&principal, &abandoned.upload_id, test.now())
        .await
        .unwrap();

    // An aborted reservation that still claims stored files stays reportable:
    // the objects may still exist after an interrupted cleanup run.
    let after_expiry = timestamp(common::NOW + 61);
    let candidates = test.store.cleanup_eligible(after_expiry, 10).await.unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].upload_id, abandoned.upload_id);
    assert_eq!(
        candidates[0].file_ids,
        vec![abandoned.files[0].file_id.clone()]
    );

    // Marking is idempotent and ends eligibility.
    test.store
        .mark_upload_aborted(&abandoned.upload_id, after_expiry)
        .await
        .unwrap();
    test.store
        .mark_upload_aborted(&abandoned.upload_id, after_expiry)
        .await
        .unwrap();
    assert!(
        test.store
            .cleanup_eligible(after_expiry, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let status = test
        .store
        .get_upload(&principal, &abandoned.upload_id)
        .await
        .unwrap();
    assert_eq!(status.reservation.state, UploadState::Aborted);
    assert!(status.stored_files.is_empty());
    // The declared files survive, so an idempotent replay is unchanged.
    let replay = common::reserve(
        &test.store,
        &principal,
        "cleanup-abandoned",
        vec![declared("index.html", 9)],
        after_expiry,
    )
    .await
    .unwrap();
    assert_eq!(replay.upload_id, abandoned.upload_id);
    assert_eq!(replay.state, UploadState::Aborted);
    assert_eq!(replay.files, abandoned.files);
}

#[tokio::test]
async fn eligibility_is_ordered_oldest_first_and_bounded_by_the_limit() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;

    let older = common::reserve(
        &test.store,
        &principal,
        "cleanup-order-1",
        vec![declared("a.bin", 1)],
        test.now(),
    )
    .await
    .unwrap();
    test.clock.advance(10);
    let newer = common::reserve(
        &test.store,
        &principal,
        "cleanup-order-2",
        vec![declared("b.bin", 1)],
        test.now(),
    )
    .await
    .unwrap();

    let candidates = test
        .store
        .cleanup_eligible(timestamp(common::NOW + 70), 1)
        .await
        .unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].upload_id, older.upload_id);
    // Every reserved identifier is reported, whether or not its transfer was
    // recorded: an object may exist without a progress record.
    assert_eq!(candidates[0].file_ids, vec![older.files[0].file_id.clone()]);

    let candidates = test
        .store
        .cleanup_eligible(timestamp(common::NOW + 70), 10)
        .await
        .unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0].upload_id, older.upload_id);
    assert_eq!(candidates[1].upload_id, newer.upload_id);
}

#[tokio::test]
async fn marking_an_upload_aborted_is_guarded_and_fails_closed() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;

    // Unknown reservation.
    assert_eq!(
        test.store
            .mark_upload_aborted(&common::upload_id("f"), test.now())
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );

    // A live reservation must not be destroyed by a caller bug.
    let live = common::reserve(
        &test.store,
        &principal,
        "cleanup-live",
        vec![declared("a.bin", 1)],
        test.now(),
    )
    .await
    .unwrap();
    assert_eq!(
        test.store
            .mark_upload_aborted(&live.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );

    // A finalized reservation is never aborted.
    let finalized = common::reserve(
        &test.store,
        &principal,
        "cleanup-finalized",
        vec![declared("index.html", 1)],
        test.now(),
    )
    .await
    .unwrap();
    common::store_all_files(&test.store, &principal, &finalized, test.now())
        .await
        .unwrap();
    test.store
        .finalize_upload(&principal, &finalized.upload_id, test.now())
        .await
        .unwrap();
    assert_eq!(
        test.store
            .mark_upload_aborted(&finalized.upload_id, timestamp(common::NOW + 61))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );

    // After expiry, marking succeeds and is idempotent.
    test.store
        .mark_upload_aborted(&live.upload_id, timestamp(common::NOW + 61))
        .await
        .unwrap();
    test.store
        .mark_upload_aborted(&live.upload_id, timestamp(common::NOW + 61))
        .await
        .unwrap();
    let pool = raw_pool(&test.path()).await;
    let aborted_at: Option<i64> =
        sqlx::query_scalar("SELECT aborted_at FROM uploads WHERE upload_id = ?")
            .bind(live.upload_id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(aborted_at, Some(common::NOW + 61));
}

#[tokio::test]
async fn cleanup_completion_releases_reserved_quota_for_a_new_upload() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test
        .seed_quota_principal("owner-b", &[Scope::Upload], 4)
        .await;
    let abandoned = common::reserve(
        &test.store,
        &principal,
        "quota-cleanup-old",
        vec![declared("old.bin", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let expired_at = timestamp(common::NOW + 60);
    test.store
        .mark_upload_aborted(&abandoned.upload_id, expired_at)
        .await
        .unwrap();

    let replacement = common::reserve(
        &test.store,
        &principal,
        "quota-cleanup-new",
        vec![declared("new.bin", 4)],
        expired_at,
    )
    .await
    .unwrap();
    assert_ne!(replacement.upload_id, abandoned.upload_id);
}
