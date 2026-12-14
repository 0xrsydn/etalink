//! Upload reservations, stored files, finalization, and idempotency.

mod common;

use etalink_core::{ErrorCode, MediaType, Scope, UploadState};

use common::{
    TestStore, declared, digest, fixture_media_type, publish, raw_pool, request, small_limits,
    store_all_files,
};
use etalink_db::MetadataStore;

#[tokio::test]
async fn a_reservation_is_bounded_by_bytes_and_file_slots() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;

    // Two declared files of 600 bytes exceed maxUploadBytes 1_000.
    assert_eq!(
        common::reserve(
            &test.store,
            &principal,
            "over-bytes",
            vec![declared("a.bin", 600), declared("b.bin", 600)],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::LimitExceeded
    );
    // One file above maxFileBytes 600.
    assert_eq!(
        common::reserve(
            &test.store,
            &principal,
            "over-file",
            vec![declared("a.bin", 601)],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::LimitExceeded
    );
    // Three declared files exceed maxFiles 2.
    assert_eq!(
        common::reserve(
            &test.store,
            &principal,
            "over-count",
            vec![
                declared("a.bin", 1),
                declared("b.bin", 1),
                declared("c.bin", 1)
            ],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::LimitExceeded
    );
    // A path above maxPathBytes.
    assert_eq!(
        common::reserve(
            &test.store,
            &principal,
            "over-path",
            vec![declared(&format!("{}.bin", "a".repeat(80)), 1)],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::LimitExceeded
    );
    // None of the rejected reservations is stored, so none holds a slot.
    let pool = raw_pool(&test.path()).await;
    let uploads: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM uploads")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(uploads, 0);
}

#[tokio::test]
async fn the_concurrency_limit_counts_open_reservations_and_is_released() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;

    let first = common::reserve_file(
        &test.store,
        &principal,
        "concurrency-1",
        vec![declared("a.bin", 10)],
        test.now(),
    )
    .await
    .unwrap();
    let second = common::reserve_file(
        &test.store,
        &principal,
        "concurrency-2",
        vec![declared("b.bin", 10)],
        test.now(),
    )
    .await
    .unwrap();
    // maxConcurrentUploadsPerCredential is 2.
    assert_eq!(
        common::reserve_file(
            &test.store,
            &principal,
            "concurrency-3",
            vec![declared("c.bin", 10)],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::LimitExceeded
    );

    // Finalizing one reservation releases its slot.
    store_all_files(&test.store, &principal, &first, test.now())
        .await
        .unwrap();
    test.store
        .finalize_upload(&principal, &first.upload_id, test.now())
        .await
        .unwrap();
    assert!(
        common::reserve_file(
            &test.store,
            &principal,
            "concurrency-3",
            vec![declared("c.bin", 10)],
            test.now()
        )
        .await
        .is_ok()
    );

    // Aborting releases a slot too.
    test.store
        .abort_upload(&principal, &second.upload_id, test.now())
        .await
        .unwrap();
    assert!(
        common::reserve_file(
            &test.store,
            &principal,
            "concurrency-4",
            vec![declared("d.bin", 10)],
            test.now()
        )
        .await
        .is_ok()
    );

    // Expiry releases the slot without any explicit action: after the expiry
    // window passes, new reservations are accepted.
    test.clock.set(common::NOW + 61);
    assert!(
        common::reserve_file(
            &test.store,
            &principal,
            "concurrency-5",
            vec![declared("e.bin", 10)],
            test.now()
        )
        .await
        .is_ok()
    );
    test.clock.set(common::NOW + 122);
    assert!(
        common::reserve_file(
            &test.store,
            &principal,
            "concurrency-6",
            vec![declared("f.bin", 10)],
            test.now()
        )
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn idempotent_replay_returns_the_stored_reservation_and_conflicts_on_other_input() {
    let test = TestStore::new().await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let key = "replay-key";

    let first = common::reserve(
        &test.store,
        &principal,
        key,
        vec![declared("index.html", 32)],
        test.now(),
    )
    .await
    .unwrap();
    let replay = common::reserve(
        &test.store,
        &principal,
        key,
        vec![declared("index.html", 32)],
        test.now(),
    )
    .await
    .unwrap();
    assert_eq!(replay.upload_id, first.upload_id);
    assert_eq!(replay.artifact_id, first.artifact_id);
    assert_eq!(replay.version_id, first.version_id);
    assert_eq!(replay.expires_at, first.expires_at);
    assert_eq!(replay.declared_bytes, first.declared_bytes);
    assert_eq!(replay.files, first.files);
    assert_eq!(replay.state, UploadState::Pending);

    // Same key, different fingerprint: conflict, and no second reservation.
    let mut changed = request(vec![declared("index.html", 32)]);
    changed.manifest.title = "Another title".to_owned();
    let error = test
        .store
        .begin_upload(etalink_db::BeginUpload {
            principal: &principal,
            idempotency_key: &etalink_core::IdempotencyKey::parse(key).unwrap(),
            request: &changed,
            now: test.now(),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Conflict);

    // A different size is a different fingerprint too.
    assert_eq!(
        common::reserve(
            &test.store,
            &principal,
            key,
            vec![declared("index.html", 33)],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::Conflict
    );

    let pool = raw_pool(&test.path()).await;
    let uploads: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM uploads")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(uploads, 1, "a conflicted replay created a reservation");
    let artifacts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifacts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(artifacts, 1);
    let records: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_records")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(records, 1);
}

#[tokio::test]
async fn an_idempotency_key_is_scoped_to_one_credential() {
    let test = TestStore::new().await;
    let first = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let second = test.seed_principal("owner-b", &[Scope::Upload]).await;

    let mine = common::reserve(
        &test.store,
        &first,
        "shared-key",
        vec![declared("index.html", 8)],
        test.now(),
    )
    .await
    .unwrap();
    let theirs = common::reserve(
        &test.store,
        &second,
        "shared-key",
        vec![declared("other.html", 8)],
        test.now(),
    )
    .await
    .unwrap();

    assert_ne!(mine.upload_id, theirs.upload_id);
    assert_ne!(mine.artifact_id, theirs.artifact_id);
    // Each credential sees only its own reservation.
    assert_eq!(
        test.store
            .get_upload(&second, &mine.upload_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .get_upload(&first, &theirs.upload_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
}

#[tokio::test]
async fn replay_after_finalization_returns_the_committed_reservation() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let files = vec![declared("index.html", 32)];
    let reservation = common::reserve(&test.store, &principal, "replay-final", files, test.now())
        .await
        .unwrap();
    store_all_files(&test.store, &principal, &reservation, test.now())
        .await
        .unwrap();
    test.store
        .finalize_upload(&principal, &reservation.upload_id, test.now())
        .await
        .unwrap();

    let replay = common::reserve(
        &test.store,
        &principal,
        "replay-final",
        vec![declared("index.html", 32)],
        test.now(),
    )
    .await
    .unwrap();
    // Same reservation, current state: a replay never creates a second upload.
    assert_eq!(replay.upload_id, reservation.upload_id);
    assert_eq!(replay.artifact_id, reservation.artifact_id);
    assert_eq!(replay.version_id, reservation.version_id);
    assert_eq!(replay.state, UploadState::Finalized);
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
        .fetch_one(&raw_pool(&test.path()).await)
        .await
        .unwrap();
    assert_eq!(versions, 1);
}

#[tokio::test]
async fn record_and_finalize_commit_an_immutable_inventory() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "inventory",
        vec![declared("index.html", 11), declared("assets/app.js", 7)],
        test.now(),
    )
    .await
    .unwrap();
    assert_eq!(reservation.declared_bytes, 18);

    // Only fully received files appear in the status.
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            &reservation.files[0].file_id,
            11,
            digest(0x11),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();
    let status = test
        .store
        .get_upload(&principal, &reservation.upload_id)
        .await
        .unwrap();
    assert_eq!(status.stored_files.len(), 1);
    assert_eq!(status.stored_files[0].size_bytes, 11);
    assert_eq!(status.stored_files[0].path, "index.html");
    assert_eq!(status.stored_files[0].sha256, digest(0x11));

    // Re-recording the same file replaces the record.
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            &reservation.files[0].file_id,
            11,
            digest(0x22),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            &reservation.files[1].file_id,
            7,
            digest(0x33),
            &MediaType::parse("text/javascript").unwrap(),
            test.now(),
        )
        .await
        .unwrap();

    let finalized = test
        .store
        .finalize_upload(&principal, &reservation.upload_id, test.now())
        .await
        .unwrap();
    assert_eq!(finalized.artifact_id, reservation.artifact_id);
    assert_eq!(finalized.version_id, reservation.version_id);
    assert_eq!(finalized.file_count, 2);
    assert_eq!(finalized.size_bytes, 18);
    assert_eq!(finalized.access_state, etalink_core::AccessState::Private);
    assert_eq!(finalized.state, etalink_core::LifecycleState::Active);
    assert_eq!(finalized.finalized_at, test.now());

    // A committed version is readable and its inventory is what was stored.
    let detail = test
        .store
        .get_version(
            &principal,
            &reservation.artifact_id,
            &reservation.version_id,
        )
        .await
        .unwrap();
    assert_eq!(detail.title, "Physics demo");
    assert_eq!(detail.entrypoint.as_deref(), Some("index.html"));
    assert_eq!(detail.size_bytes, 18);
    assert_eq!(detail.inventory.len(), 2);
    assert_eq!(
        detail.inventory.entries()[0].file_id,
        reservation.files[0].file_id
    );
    assert_eq!(detail.inventory.entries()[0].sha256, digest(0x22));
    assert_eq!(
        detail.inventory.entries()[0].media_type.as_str(),
        "text/html"
    );
    assert_eq!(
        detail.inventory.entries()[1].media_type.as_str(),
        "text/javascript"
    );

    // Repeating finalize returns the same result and creates no second version.
    let replay = test
        .store
        .finalize_upload(&principal, &reservation.upload_id, test.now())
        .await
        .unwrap();
    assert_eq!(replay, finalized);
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

    // A finalized reservation accepts no further file records.
    assert_eq!(
        test.store
            .record_stored_file(
                &principal,
                &reservation.upload_id,
                &reservation.files[0].file_id,
                11,
                digest(0x44),
                &fixture_media_type("index.html"),
                test.now()
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );
}

#[tokio::test]
async fn a_refused_replacement_preparation_leaves_the_record_in_place() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "prepared",
        vec![declared("index.html", 11)],
        test.now(),
    )
    .await
    .unwrap();
    let file = &reservation.files[0].file_id;
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            file,
            11,
            digest(0x11),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();

    // Opaque bytes are not approved for a `web` bundle, so preparing the
    // replacement fails and clears nothing: the record that still describes the
    // bytes at the reserved key survives, and so does the ability to finalize.
    assert_eq!(
        test.store
            .prepare_stored_file(
                &principal,
                &reservation.upload_id,
                file,
                &MediaType::parse("application/octet-stream").unwrap(),
                test.now(),
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Unsupported
    );
    let status = test
        .store
        .get_upload(&principal, &reservation.upload_id)
        .await
        .unwrap();
    assert_eq!(
        status.stored_files.len(),
        1,
        "a refused preparation cleared progress"
    );
    assert_eq!(status.stored_files[0].sha256, digest(0x11));
    assert_eq!(
        test.store
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap()
            .size_bytes,
        11
    );

    // A preparation for a file the reservation never declared is not found, and
    // one for a reservation that is no longer pending is a conflict.
    let other = common::reserve(
        &test.store,
        &principal,
        "prepared-other",
        vec![declared("index.html", 11)],
        test.now(),
    )
    .await
    .unwrap();
    assert_eq!(
        test.store
            .prepare_stored_file(
                &principal,
                &other.upload_id,
                file,
                &fixture_media_type("index.html"),
                test.now(),
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
    assert_eq!(
        test.store
            .prepare_stored_file(
                &principal,
                &reservation.upload_id,
                file,
                &fixture_media_type("index.html"),
                test.now(),
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );
}

#[tokio::test]
async fn a_prepared_replacement_cannot_commit_the_replaced_digest() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "replaced",
        vec![declared("index.html", 11)],
        test.now(),
    )
    .await
    .unwrap();
    let file = &reservation.files[0].file_id;
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            file,
            11,
            digest(0x11),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();

    // Preparing an approved replacement clears the old record, so a transfer
    // that fails, is cancelled, or is lost before its own record commits leaves
    // the reservation incomplete: finalization refuses instead of committing the
    // replaced digest and type against bytes that are no longer there.
    test.store
        .prepare_stored_file(
            &principal,
            &reservation.upload_id,
            file,
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();
    let status = test
        .store
        .get_upload(&principal, &reservation.upload_id)
        .await
        .unwrap();
    assert!(
        status.stored_files.is_empty(),
        "a prepared replacement kept the replaced progress: {:?}",
        status.stored_files
    );
    assert_eq!(
        test.store
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );

    // A complete retry records the new bytes and commits exactly them.
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            file,
            11,
            digest(0x22),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();
    assert_eq!(
        test.store
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap()
            .file_count,
        1
    );
    let detail = test
        .store
        .get_version(
            &principal,
            &reservation.artifact_id,
            &reservation.version_id,
        )
        .await
        .unwrap();
    assert_eq!(detail.inventory.entries()[0].sha256, digest(0x22));
}

#[tokio::test]
async fn finalization_requires_every_file_at_its_declared_length() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "strict-length",
        vec![declared("index.html", 12), declared("app.js", 8)],
        test.now(),
    )
    .await
    .unwrap();

    // Missing file: no version, no visible artifact, reservation still pending.
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            &reservation.files[0].file_id,
            12,
            digest(1),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();
    assert_eq!(
        test.store
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        test.store
            .get_artifact(&principal, &reservation.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .get_upload(&principal, &reservation.upload_id)
            .await
            .unwrap()
            .reservation
            .state,
        UploadState::Pending
    );

    // Size mismatch (short and long) also prevents finalization.
    for wrong_size in [7_u64, 9] {
        test.store
            .record_stored_file(
                &principal,
                &reservation.upload_id,
                &reservation.files[1].file_id,
                wrong_size,
                digest(2),
                &fixture_media_type("app.js"),
                test.now(),
            )
            .await
            .unwrap();
        assert_eq!(
            test.store
                .finalize_upload(&principal, &reservation.upload_id, test.now())
                .await
                .unwrap_err()
                .code(),
            ErrorCode::InvalidRequest,
            "stored size {wrong_size} was accepted"
        );
    }
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
        .fetch_one(&raw_pool(&test.path()).await)
        .await
        .unwrap();
    assert_eq!(versions, 0, "a failed finalize left a version behind");

    // Correcting the record allows finalization.
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            &reservation.files[1].file_id,
            8,
            digest(2),
            &fixture_media_type("app.js"),
            test.now(),
        )
        .await
        .unwrap();
    test.store
        .finalize_upload(&principal, &reservation.upload_id, test.now())
        .await
        .unwrap();
}

#[tokio::test]
async fn unknown_files_and_unknown_reservations_are_not_found() {
    let test = TestStore::new().await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "unknown-file",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();

    let undeclared = etalink_core::FileId::parse("fl_0000000000000000000000000000000e").unwrap();
    assert_eq!(
        test.store
            .record_stored_file(
                &principal,
                &reservation.upload_id,
                &undeclared,
                4,
                digest(1),
                &fixture_media_type("index.html"),
                test.now()
            )
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    let unknown_upload = common::upload_id("e");
    assert_eq!(
        test.store
            .get_upload(&principal, &unknown_upload)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .record_stored_file(
                &principal,
                &unknown_upload,
                &reservation.files[0].file_id,
                4,
                digest(1),
                &fixture_media_type("index.html"),
                test.now()
            )
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .finalize_upload(&principal, &unknown_upload, test.now())
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .abort_upload(&principal, &unknown_upload, test.now())
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
}

#[tokio::test]
async fn one_declared_file_is_read_without_the_rest_and_under_the_same_checks() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "one-file",
        vec![declared("index.html", 4), declared("app.js", 7)],
        test.now(),
    )
    .await
    .unwrap();

    // Each declared file answers with its own path and length.
    for file in &reservation.files {
        let target = test
            .store
            .get_upload_file(&principal, &reservation.upload_id, &file.file_id)
            .await
            .unwrap();
        assert_eq!(target.state, UploadState::Pending);
        assert_eq!(target.version_id, reservation.version_id);
        assert_eq!(target.file.as_ref(), Some(file));
    }

    // An undeclared identifier still reports the reservation, with no file;
    // preparing a transfer for it is refused.
    let undeclared = etalink_core::FileId::parse("fl_0000000000000000000000000000000e").unwrap();
    let target = test
        .store
        .get_upload_file(&principal, &reservation.upload_id, &undeclared)
        .await
        .unwrap();
    assert_eq!(target.state, UploadState::Pending);
    assert_eq!(target.file, None);
    assert_eq!(
        test.store
            .prepare_stored_file(
                &principal,
                &reservation.upload_id,
                &undeclared,
                &fixture_media_type("index.html"),
                test.now()
            )
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );

    // A file identifier of another reservation is not a file of this one.
    let other = common::reserve(
        &test.store,
        &principal,
        "one-file-other",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let target = test
        .store
        .get_upload_file(&principal, &reservation.upload_id, &other.files[0].file_id)
        .await
        .unwrap();
    assert_eq!(target.file, None);

    // An unknown reservation, another credential, another namespace, and a
    // credential without the upload scope learn nothing.
    let file_id = &reservation.files[0].file_id;
    assert_eq!(
        test.store
            .get_upload_file(&principal, &common::upload_id("e"), file_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    let sibling = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let stranger = test.seed_principal("owner-c", &[Scope::Upload]).await;
    for other in [&sibling, &stranger] {
        assert_eq!(
            test.store
                .get_upload_file(other, &reservation.upload_id, file_id)
                .await
                .unwrap_err(),
            etalink_core::Error::NotFound
        );
    }
    let reader = test.seed_principal("owner-b", &[Scope::ReadPrivate]).await;
    assert_eq!(
        test.store
            .get_upload_file(&reader, &reservation.upload_id, file_id)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Forbidden
    );

    // Past its expiry the reservation is reported expired, as `get_upload` does.
    test.clock.set(common::NOW + 60);
    let target = test
        .store
        .get_upload_file(&principal, &reservation.upload_id, file_id)
        .await
        .unwrap();
    assert_eq!(target.state, UploadState::Expired);
}

#[tokio::test]
async fn unfinalized_artifacts_are_invisible_to_every_read_path() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "invisible",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    store_all_files(&test.store, &principal, &reservation, test.now())
        .await
        .unwrap();

    assert_eq!(
        test.store
            .get_artifact(&principal, &reservation.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .list_versions(&principal, &reservation.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        test.store
            .get_version(
                &principal,
                &reservation.artifact_id,
                &reservation.version_id
            )
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
}

#[tokio::test]
async fn expired_reservations_cannot_record_or_finalize() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "expiring",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    assert_eq!(reservation.expires_at.unix_seconds(), common::NOW + 60);

    // Just before expiry the reservation is usable.
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            &reservation.files[0].file_id,
            4,
            digest(1),
            &fixture_media_type("index.html"),
            common::timestamp(common::NOW + 59),
        )
        .await
        .unwrap();

    // At expiry it is reported expired and refuses both recording and
    // finalization, even if files are complete.
    test.clock.set(common::NOW + 60);
    let status = test
        .store
        .get_upload(&principal, &reservation.upload_id)
        .await
        .unwrap();
    assert_eq!(status.reservation.state, UploadState::Expired);
    assert_eq!(
        test.store
            .record_stored_file(
                &principal,
                &reservation.upload_id,
                &reservation.files[0].file_id,
                4,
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
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );
    assert_eq!(
        test.store
            .get_artifact(&principal, &reservation.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
        .fetch_one(&raw_pool(&test.path()).await)
        .await
        .unwrap();
    assert_eq!(versions, 0);
}

#[tokio::test]
async fn aborted_reservations_cannot_finalize_and_abort_is_idempotent() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "aborting",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    store_all_files(&test.store, &principal, &reservation, test.now())
        .await
        .unwrap();

    test.store
        .abort_upload(&principal, &reservation.upload_id, test.now())
        .await
        .unwrap();
    // Idempotent.
    test.store
        .abort_upload(&principal, &reservation.upload_id, test.now())
        .await
        .unwrap();

    let status = test
        .store
        .get_upload(&principal, &reservation.upload_id)
        .await
        .unwrap();
    assert_eq!(status.reservation.state, UploadState::Aborted);
    assert_eq!(
        test.store
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );

    // A finalized reservation cannot be aborted.
    let other = common::reserve(
        &test.store,
        &principal,
        "abort-after-finalize",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    store_all_files(&test.store, &principal, &other, test.now())
        .await
        .unwrap();
    test.store
        .finalize_upload(&principal, &other.upload_id, test.now())
        .await
        .unwrap();
    assert_eq!(
        test.store
            .abort_upload(&principal, &other.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );
}

#[tokio::test]
async fn reservation_input_is_bounded_and_never_normalized() {
    let test = TestStore::new().await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;

    // A traversal-shaped, uppercase path is carried unchanged: the store never
    // rewrites a client path, and it never becomes a storage key here.
    let carried = common::reserve(
        &test.store,
        &principal,
        "carried-path",
        vec![declared("../Page.HTML", 4)],
        test.now(),
    )
    .await
    .unwrap();
    assert_eq!(carried.files[0].path, "../Page.HTML");

    for (key, label, files) in [
        ("empty-path", "empty path", vec![declared("", 4)]),
        ("control-byte", "control byte", vec![declared("a\u{7}b", 4)]),
        (
            "duplicate-path",
            "duplicate path",
            vec![declared("same.html", 4), declared("same.html", 4)],
        ),
    ] {
        assert_eq!(
            common::reserve(&test.store, &principal, key, files, test.now())
                .await
                .unwrap_err()
                .code(),
            ErrorCode::InvalidPath,
            "{label}"
        );
    }

    // No declared files is a malformed request, not an empty version.
    assert_eq!(
        common::reserve(&test.store, &principal, "no-files", vec![], test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );

    // An unsupported manifest schema version is refused by the manifest check.
    let mut unsupported = request(vec![declared("index.html", 4)]);
    unsupported.manifest.schema_version = 2;
    let mut overlong_title = request(vec![declared("index.html", 4)]);
    overlong_title.manifest.title =
        "t".repeat(etalink_core::Limits::conservative_defaults().max_title_chars as usize + 1);

    let key = etalink_core::IdempotencyKey::parse("schema").unwrap();
    assert_eq!(
        test.store
            .begin_upload(etalink_db::BeginUpload {
                principal: &principal,
                idempotency_key: &key,
                request: &unsupported,
                now: test.now(),
            })
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidManifest
    );
    let key = etalink_core::IdempotencyKey::parse("title").unwrap();
    assert_eq!(
        test.store
            .begin_upload(etalink_db::BeginUpload {
                principal: &principal,
                idempotency_key: &key,
                request: &overlong_title,
                now: test.now(),
            })
            .await
            .unwrap_err()
            .code(),
        ErrorCode::LimitExceeded
    );
}

#[tokio::test]
async fn each_reservation_commits_one_version_of_its_own_artifact() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;

    // `POST /v1/uploads` reserves a new artifact, so a second reservation creates
    // a second artifact. A multi-version listing needs the route that adds a
    // version to an existing artifact, which this wave does not have.
    let first = publish(
        &test.store,
        &principal,
        "version-1",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    test.clock.advance(10);
    let second = publish(
        &test.store,
        &principal,
        "version-2",
        vec![declared("index.html", 5)],
        test.now(),
    )
    .await
    .unwrap();
    assert_ne!(first.artifact_id, second.artifact_id);

    let detail = test
        .store
        .get_artifact(&principal, &first.artifact_id)
        .await
        .unwrap();
    assert_eq!(detail.version_count, 1);
    assert_eq!(detail.created_at, common::timestamp(common::NOW));

    let versions = test
        .store
        .list_versions(&principal, &first.artifact_id)
        .await
        .unwrap();
    assert_eq!(versions.artifact_id, first.artifact_id);
    assert_eq!(versions.versions.len(), 1);
    assert_eq!(versions.versions[0].version_id, first.version_id);
    assert_eq!(versions.versions[0].size_bytes, 4);
    assert_eq!(versions.versions[0].file_count, 1);

    // The second artifact is listed separately: the first listing did not gain a
    // version.
    let other = test
        .store
        .list_versions(&principal, &second.artifact_id)
        .await
        .unwrap();
    assert_eq!(other.versions.len(), 1);
    assert_eq!(other.versions[0].version_id, second.version_id);
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
        .fetch_one(&raw_pool(&test.path()).await)
        .await
        .unwrap();
    assert_eq!(versions, 2);
}

/// The first transfer of a file has no stored progress to clear, so preparing
/// it must not wait for the write lock or commit anything: it is the common
/// case, and a write there cost every file a synchronous commit.
#[tokio::test]
async fn preparing_a_first_transfer_writes_nothing() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-first", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "first-transfer",
        vec![declared("index.html", 11)],
        test.now(),
    )
    .await
    .unwrap();
    let file = &reservation.files[0].file_id;
    let cleared = || async {
        let pool = common::raw_pool(&test.path()).await;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE action = 'file_progress_cleared'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        count
    };

    // Another writer holds the write lock for the whole preparation.
    let writer = common::write_pool(&test.path()).await;
    let mut held = writer.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("UPDATE uploads SET title = title WHERE 0")
        .execute(&mut *held)
        .await
        .unwrap();
    test.store
        .prepare_stored_file(
            &principal,
            &reservation.upload_id,
            file,
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();
    held.rollback().await.unwrap();
    writer.close().await;
    assert_eq!(cleared().await, 0);

    // Once the file is stored, a replacement has progress to clear, and
    // clearing it is a recorded write as before.
    test.store
        .record_stored_file(
            &principal,
            &reservation.upload_id,
            file,
            11,
            digest(0x11),
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();
    test.store
        .prepare_stored_file(
            &principal,
            &reservation.upload_id,
            file,
            &fixture_media_type("index.html"),
            test.now(),
        )
        .await
        .unwrap();
    assert_eq!(cleared().await, 1);
    let status = test
        .store
        .get_upload(&principal, &reservation.upload_id)
        .await
        .unwrap();
    assert!(status.stored_files.is_empty(), "{status:?}");
}
