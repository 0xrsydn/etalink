//! Cleanup passes: expiry, reference checks, multipart aborts, and cursors.
//!
//! Cleanup runs against the filesystem adapter; the reference check is supplied
//! by the caller, exactly as the coordinator supplies it from the metadata store.

mod common;

use etalink_core::{ErrorCode, Timestamp};
use etalink_store::{
    CleanupCursor, CleanupPolicy, ObjectExpectation, ObjectKeyPrefix, ObjectStore,
    ReferencedObjects, cleanup,
};

use common::{TestStorage, digest, key, pattern, read_all, stream_of};

async fn store_object(storage: &TestStorage, key: &etalink_store::ObjectKey, len: usize) -> u64 {
    let data = pattern(len);
    storage
        .store
        .put(
            key,
            stream_of(data.clone()),
            ObjectExpectation::verified(len as u64, digest(&data)),
        )
        .await
        .expect("put");
    len as u64
}

fn future(seconds: i64) -> Timestamp {
    let now = Timestamp::now().expect("clock").unix_seconds();
    Timestamp::from_unix_seconds(now + seconds).expect("timestamp")
}

fn past(seconds: i64) -> Timestamp {
    let now = Timestamp::now().expect("clock").unix_seconds();
    Timestamp::from_unix_seconds(now - seconds).expect("timestamp")
}

fn policy(expired_before: Timestamp, batch_limit: u32) -> CleanupPolicy {
    CleanupPolicy {
        expired_before,
        abandoned_multipart_before: expired_before,
        batch_limit,
    }
}

#[tokio::test]
async fn expired_unreferenced_objects_are_removed() {
    let storage = TestStorage::new();
    let first = key(1, 1);
    let second = key(1, 2);
    let first_bytes = store_object(&storage, &first, 128).await;
    let second_bytes = store_object(&storage, &second, 256).await;

    let outcome = cleanup(
        &storage.store,
        &ReferencedObjects::new(),
        &policy(future(3_600), 64),
        None,
    )
    .await
    .expect("cleanup");
    assert_eq!(outcome.removed.len(), 2);
    assert_eq!(outcome.removed_bytes, first_bytes + second_bytes);
    assert_eq!(outcome.skipped_referenced, 0);
    assert_eq!(outcome.skipped_unexpired, 0);
    assert!(outcome.failures.is_empty());
    assert!(!outcome.truncated());
    assert!(outcome.cursor.is_none());

    for key in [&first, &second] {
        assert_eq!(
            storage.store.head(key).await.expect_err("head").code(),
            ErrorCode::NotFound
        );
    }
}

#[tokio::test]
async fn referenced_objects_are_never_removed() {
    let storage = TestStorage::new();
    let referenced = key(1, 3);
    let unreferenced = key(1, 4);
    store_object(&storage, &referenced, 64).await;
    store_object(&storage, &unreferenced, 64).await;

    let mut references = ReferencedObjects::new();
    references.insert(referenced.clone());
    let outcome = cleanup(
        &storage.store,
        &references,
        &policy(future(3_600), 64),
        None,
    )
    .await
    .expect("cleanup");

    assert_eq!(outcome.removed, vec![unreferenced.clone()]);
    assert_eq!(outcome.skipped_referenced, 1);
    assert_eq!(
        storage
            .store
            .head(&referenced)
            .await
            .expect("referenced object")
            .size_bytes,
        64
    );
    assert!(storage.store.head(&unreferenced).await.is_err());
}

#[tokio::test]
async fn unexpired_objects_are_kept() {
    let storage = TestStorage::new();
    let key = key(1, 5);
    store_object(&storage, &key, 32).await;

    let outcome = cleanup(
        &storage.store,
        &ReferencedObjects::new(),
        &policy(past(3_600), 64),
        None,
    )
    .await
    .expect("cleanup");
    assert!(outcome.removed.is_empty());
    assert_eq!(outcome.skipped_unexpired, 1);
    assert_eq!(
        storage
            .store
            .head(&key)
            .await
            .expect("unexpired object")
            .size_bytes,
        32
    );
}

#[tokio::test]
async fn abandoned_multipart_uploads_are_aborted_but_fresh_ones_survive() {
    let storage = TestStorage::new();
    let abandoned = key(2, 1);
    let fresh = key(2, 2);
    let abandoned_upload = storage
        .store
        .create_multipart(&abandoned)
        .await
        .expect("create abandoned upload");

    // Uploads count as abandoned while objects do not count as expired: only the
    // upload is aborted, which shows the two cutoffs are independent.
    let pass = CleanupPolicy {
        expired_before: past(3_600),
        abandoned_multipart_before: future(3_600),
        batch_limit: 64,
    };
    let outcome = cleanup(&storage.store, &ReferencedObjects::new(), &pass, None)
        .await
        .expect("cleanup");
    assert_eq!(outcome.aborted, vec![abandoned_upload.clone()]);
    assert_eq!(outcome.skipped_multipart_unexpired, 0);
    assert!(outcome.removed.is_empty());
    assert!(outcome.failures.is_empty());
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 16)
        .await
        .expect("list uploads");
    assert!(listing.uploads.is_empty(), "aborted upload still listed");

    // A fresh upload is left alone even when committed objects are expired.
    let fresh_upload = storage
        .store
        .create_multipart(&fresh)
        .await
        .expect("create fresh upload");
    store_object(&storage, &fresh, 32).await;
    let pass = CleanupPolicy {
        expired_before: future(3_600),
        abandoned_multipart_before: past(3_600),
        batch_limit: 64,
    };
    let outcome = cleanup(&storage.store, &ReferencedObjects::new(), &pass, None)
        .await
        .expect("cleanup");
    assert_eq!(outcome.skipped_multipart_unexpired, 1);
    assert!(outcome.aborted.is_empty());
    assert_eq!(outcome.removed, vec![fresh.clone()]);
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 16)
        .await
        .expect("list uploads");
    assert_eq!(listing.uploads.len(), 1);
    assert_eq!(listing.uploads[0].upload, fresh_upload);
}

#[tokio::test]
async fn aborting_staging_never_deletes_the_committed_object_of_the_same_key() {
    let storage = TestStorage::new();
    let key = key(2, 4);
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    store_object(&storage, &key, 64).await;

    // Uploads are abandoned, the committed object is not expired.
    let policy = CleanupPolicy {
        expired_before: past(3_600),
        abandoned_multipart_before: future(3_600),
        batch_limit: 64,
    };
    let outcome = cleanup(&storage.store, &ReferencedObjects::new(), &policy, None)
        .await
        .expect("cleanup");
    assert_eq!(outcome.aborted, vec![upload]);
    assert!(outcome.removed.is_empty());
    assert_eq!(outcome.skipped_unexpired, 1);
    assert_eq!(
        storage
            .store
            .head(&key)
            .await
            .expect("committed object")
            .size_bytes,
        64
    );
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list uploads");
    assert!(listing.uploads.is_empty(), "aborted upload still listed");
}

#[tokio::test]
async fn batches_report_a_cursor_and_finish_without_one() {
    let storage = TestStorage::new();
    let keys = [key(1, 10), key(1, 11), key(1, 12)];
    for key in &keys {
        store_object(&storage, key, 16).await;
    }

    let mut cursor: Option<CleanupCursor> = None;
    let mut removed = Vec::new();
    for _ in 0..keys.len() {
        let outcome = cleanup(
            &storage.store,
            &ReferencedObjects::new(),
            &policy(future(3_600), 1),
            cursor.as_ref(),
        )
        .await
        .expect("cleanup");
        removed.extend(outcome.removed);
        cursor = outcome.cursor;
    }
    assert!(cursor.is_none(), "pages did not converge");
    removed.sort();
    let mut expected = keys.to_vec();
    expected.sort();
    assert_eq!(removed, expected);
    let listing = storage
        .store
        .list(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list");
    assert!(listing.objects.is_empty(), "cleanup left objects behind");
}

#[tokio::test]
async fn completed_multipart_listing_does_not_restart_while_objects_continue() {
    let storage = TestStorage::new();
    let keys = [key(3, 10), key(3, 11), key(3, 12)];
    for key in &keys {
        store_object(&storage, key, 16).await;
    }
    let upload_key = key(3, 13);
    let upload = storage.store.create_multipart(&upload_key).await.unwrap();
    let policy = CleanupPolicy {
        expired_before: future(3_600),
        abandoned_multipart_before: past(3_600),
        batch_limit: 1,
    };

    let mut cursor = None;
    let mut removed = Vec::new();
    let mut skipped = 0;
    for _ in 0..keys.len() {
        let outcome = cleanup(
            &storage.store,
            &ReferencedObjects::new(),
            &policy,
            cursor.as_ref(),
        )
        .await
        .unwrap();
        removed.extend(outcome.removed);
        skipped += outcome.skipped_multipart_unexpired;
        cursor = outcome.cursor;
    }

    assert!(cursor.is_none(), "cleanup must finish both listings");
    assert_eq!(removed, keys);
    assert_eq!(skipped, 1, "a completed multipart listing must not restart");
    let remaining = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .unwrap();
    assert_eq!(remaining.uploads[0].upload, upload);
}

#[tokio::test]
async fn completed_object_listing_does_not_restart_while_uploads_continue() {
    let storage = TestStorage::new();
    let referenced_key = key(4, 10);
    store_object(&storage, &referenced_key, 16).await;
    let mut references = ReferencedObjects::new();
    references.insert(referenced_key.clone());
    let mut uploads = Vec::new();
    for index in 11..15 {
        let upload_key = key(4, index);
        uploads.push(storage.store.create_multipart(&upload_key).await.unwrap());
    }
    let policy = CleanupPolicy {
        expired_before: future(3_600),
        abandoned_multipart_before: past(3_600),
        batch_limit: 1,
    };

    let mut cursor = None;
    let mut referenced_skips = 0;
    let mut multipart_skips = 0;
    for _ in 0..uploads.len() {
        let outcome = cleanup(&storage.store, &references, &policy, cursor.as_ref())
            .await
            .unwrap();
        referenced_skips += outcome.skipped_referenced;
        multipart_skips += outcome.skipped_multipart_unexpired;
        assert!(outcome.removed.is_empty());
        assert!(outcome.aborted.is_empty());
        cursor = outcome.cursor;
    }

    assert!(cursor.is_none(), "cleanup must finish both listings");
    assert_eq!(referenced_skips, 1, "object scan is examined only once");
    assert_eq!(multipart_skips, uploads.len() as u32);
    let mut remaining: Vec<_> = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .unwrap()
        .uploads
        .into_iter()
        .map(|upload| upload.upload)
        .collect();
    remaining.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
    uploads.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
    assert_eq!(remaining, uploads, "all fresh multipart uploads remain");
    let body = storage
        .store
        .get_range(
            &referenced_key,
            etalink_store::ByteRange::new(0, 15).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        read_all(body).await.unwrap(),
        pattern(16),
        "referenced object remains intact"
    );
}

#[tokio::test]
async fn cleanup_rejects_an_invalid_batch_limit() {
    let storage = TestStorage::new();
    for batch_limit in [0, etalink_store::MAX_LIST_LIMIT + 1] {
        assert_eq!(
            cleanup(
                &storage.store,
                &ReferencedObjects::new(),
                &policy(future(0), batch_limit),
                None,
            )
            .await
            .expect_err("invalid batch limit accepted")
            .code(),
            ErrorCode::InvalidRequest
        );
    }
}

#[tokio::test]
async fn cleanup_keeps_referenced_objects_readable() {
    // A referenced object stays readable and is not disturbed by a pass that
    // removes its neighbour, including when the neighbour is read first.
    let storage = TestStorage::new();
    let referenced = key(1, 20);
    let doomed = key(1, 21);
    store_object(&storage, &referenced, 48).await;
    store_object(&storage, &doomed, 48).await;
    let read = read_all(
        storage
            .store
            .get_range(
                &referenced,
                etalink_store::ByteRange::new(0, 15).expect("range"),
            )
            .await
            .expect("range"),
    )
    .await
    .expect("body");
    assert_eq!(read.len(), 16);

    let mut references = ReferencedObjects::new();
    references.insert(referenced.clone());
    cleanup(&storage.store, &references, &policy(future(3_600), 8), None)
        .await
        .expect("cleanup");
    assert_eq!(
        storage
            .store
            .head(&referenced)
            .await
            .expect("kept")
            .size_bytes,
        48
    );
    assert!(storage.store.head(&doomed).await.is_err());
}
