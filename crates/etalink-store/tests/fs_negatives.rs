//! Filesystem adapter: negative and boundary cases.
//!
//! Each test asserts the observable failure *and* that no readable object was
//! left behind. These tests exercise the filesystem adapter only; they are not
//! evidence of S3 or Garage behaviour.

mod common;

use bytes::Bytes;

use etalink_core::{ErrorCode, Sha256Digest, Timestamp};
use etalink_store::{
    ByteRange, MAX_LIST_LIMIT, MAX_PART_NUMBER, ObjectExpectation, ObjectKeyPrefix, ObjectStore,
};

use common::{TestStorage, digest, key, pattern, read_all, stream_of, unpolled_stream};

fn wrong_digest() -> Sha256Digest {
    // A valid digest for other content, so only the digest check can reject it.
    digest(b"different content")
}

async fn head_is_missing(storage: &TestStorage, key: &etalink_store::ObjectKey) {
    assert_eq!(
        storage
            .store
            .head(key)
            .await
            .expect_err("head should fail after a failed write")
            .code(),
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn a_stream_past_the_configured_maximum_is_aborted_with_nothing_left() {
    let storage = TestStorage::with_limits(1_024, 256);
    let key = key(1, 1);
    let oversized = pattern(4_096);
    let error = storage
        .store
        .put(
            &key,
            stream_of(oversized),
            ObjectExpectation::of_size(1_024),
        )
        .await
        .expect_err("over-limit stream accepted");
    assert_eq!(error.code(), ErrorCode::LimitExceeded);
    head_is_missing(&storage, &key).await;
    let listing = storage
        .store
        .list(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list");
    assert!(
        listing.objects.is_empty(),
        "an aborted write left a listed object"
    );
}

#[tokio::test]
async fn a_declared_size_above_the_maximum_is_rejected_before_reading() {
    let storage = TestStorage::with_limits(1_024, 256);
    let key = key(1, 2);
    let error = storage
        .store
        .put(&key, unpolled_stream(), ObjectExpectation::of_size(2_048))
        .await
        .expect_err("over-limit declaration accepted");
    assert_eq!(error.code(), ErrorCode::LimitExceeded);
    head_is_missing(&storage, &key).await;
}

#[tokio::test]
async fn a_short_transfer_is_rejected() {
    let storage = TestStorage::new();
    let key = key(1, 3);
    let error = storage
        .store
        .put(
            &key,
            stream_of(Bytes::from_static(b"abc")),
            ObjectExpectation::verified(4, digest(b"abcd")),
        )
        .await
        .expect_err("short transfer accepted");
    assert_eq!(error.code(), ErrorCode::InvalidRequest);
    head_is_missing(&storage, &key).await;
}

#[tokio::test]
async fn a_long_transfer_is_rejected_even_when_it_names_a_matching_prefix() {
    let storage = TestStorage::new();
    let key = key(1, 4);
    let error = storage
        .store
        .put(
            &key,
            stream_of(Bytes::from_static(b"abcd")),
            ObjectExpectation::verified(3, digest(b"abc")),
        )
        .await
        .expect_err("long transfer accepted");
    assert_eq!(error.code(), ErrorCode::LimitExceeded);
    head_is_missing(&storage, &key).await;
}

#[tokio::test]
async fn a_digest_mismatch_is_rejected() {
    let storage = TestStorage::new();
    let key = key(1, 5);
    let data = pattern(64);
    let error = storage
        .store
        .put(
            &key,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, wrong_digest()),
        )
        .await
        .expect_err("digest mismatch accepted");
    assert_eq!(error.code(), ErrorCode::InvalidRequest);
    head_is_missing(&storage, &key).await;
    let listing = storage
        .store
        .list(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list");
    assert!(listing.objects.is_empty(), "mismatched write was published");
}

#[tokio::test]
async fn a_failing_body_stream_removes_the_partial_object() {
    let storage = TestStorage::new();
    let key = key(1, 6);
    let chunks = vec![
        Ok(Bytes::from_static(b"partial")),
        Err(etalink_core::Error::InvalidRequest(
            "client aborted".to_owned(),
        )),
    ];
    let body = Box::pin(futures_util::stream::iter(chunks));
    let error = storage
        .store
        .put(&key, body, ObjectExpectation::of_size(64))
        .await
        .expect_err("aborted body accepted");
    assert_eq!(error.code(), ErrorCode::InvalidRequest);
    head_is_missing(&storage, &key).await;
}

#[tokio::test]
async fn head_ranges_and_partial_reads_never_behave_as_if_bytes_existed() {
    let storage = TestStorage::new();
    let missing = key(9, 9);
    assert_eq!(
        storage.store.head(&missing).await.expect_err("head").code(),
        ErrorCode::NotFound
    );
    assert_eq!(
        storage
            .store
            .get_range(&missing, ByteRange::new(0, 0).expect("range"))
            .await
            .err()
            .expect("range")
            .code(),
        ErrorCode::NotFound
    );
    // Deleting a missing object is not an error.
    storage.store.delete(&missing).await.expect("delete");
    // Aborting an unknown upload is not an error either.
    let upload = etalink_store::MultipartUploadId::new("not-an-upload").expect("id");
    storage
        .store
        .abort_multipart(&missing, &upload)
        .await
        .expect("abort");
}

#[tokio::test]
async fn ranges_outside_the_object_are_rejected() {
    let storage = TestStorage::new();
    let key = key(1, 7);
    let data = pattern(10);
    storage
        .store
        .put(
            &key,
            stream_of(data.clone()),
            ObjectExpectation::verified(10, digest(&data)),
        )
        .await
        .expect("put");

    for range in [
        ByteRange::new(10, 10).expect("range"), // first byte past the end
        ByteRange::new(0, 10).expect("range"),  // one byte past the end
        ByteRange::new(5, 1_000).expect("range"), // extends past the end
    ] {
        assert_eq!(
            storage
                .store
                .get_range(&key, range)
                .await
                .err()
                .expect("range beyond EOF accepted")
                .code(),
            ErrorCode::InvalidRequest
        );
    }
    // An inverted range cannot even be constructed.
    assert!(ByteRange::new(5, 4).is_err());
}

#[tokio::test]
async fn a_range_above_max_range_bytes_is_rejected() {
    let storage = TestStorage::with_limits(1 << 20, 8);
    let key = key(1, 8);
    let data = pattern(64);
    storage
        .store
        .put(
            &key,
            stream_of(data.clone()),
            ObjectExpectation::verified(64, digest(&data)),
        )
        .await
        .expect("put");
    let error = storage
        .store
        .get_range(&key, ByteRange::new(0, 8).expect("range"))
        .await
        .err()
        .expect("oversized range accepted");
    assert_eq!(error.code(), ErrorCode::LimitExceeded);
    // A range exactly at the limit is served.
    let read = read_all(
        storage
            .store
            .get_range(&key, ByteRange::new(0, 7).expect("range"))
            .await
            .expect("range at the limit"),
    )
    .await
    .expect("body");
    assert_eq!(read, data.slice(0..8));
}

#[tokio::test]
async fn multipart_abort_leaves_no_completed_object() {
    let storage = TestStorage::new();
    let key = key(2, 1);
    let data = pattern(128);
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    let part = storage
        .store
        .upload_part(
            &key,
            &upload,
            1,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, digest(&data)),
        )
        .await
        .expect("upload part");
    storage
        .store
        .abort_multipart(&key, &upload)
        .await
        .expect("abort");
    head_is_missing(&storage, &key).await;
    assert_eq!(
        storage
            .store
            .complete_multipart(
                &key,
                &upload,
                std::slice::from_ref(&part),
                ObjectExpectation::of_size(data.len() as u64),
            )
            .await
            .expect_err("completed an aborted upload")
            .code(),
        ErrorCode::NotFound
    );
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list uploads");
    assert!(listing.uploads.is_empty(), "aborted upload still listed");
}

#[tokio::test]
async fn multipart_requires_ascending_distinct_parts_and_a_matching_total() {
    let storage = TestStorage::new();
    let key = key(2, 2);
    let data = pattern(64);
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    let first = storage
        .store
        .upload_part(
            &key,
            &upload,
            1,
            stream_of(data.clone()),
            ObjectExpectation::of_size(64),
        )
        .await
        .expect("part 1");
    let second = storage
        .store
        .upload_part(
            &key,
            &upload,
            2,
            stream_of(data.clone()),
            ObjectExpectation::of_size(64),
        )
        .await
        .expect("part 2");

    // No parts at all.
    assert_eq!(
        storage
            .store
            .complete_multipart(&key, &upload, &[], ObjectExpectation::of_size(0))
            .await
            .expect_err("empty part list accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
    // Descending order.
    assert_eq!(
        storage
            .store
            .complete_multipart(
                &key,
                &upload,
                &[second.clone(), first.clone()],
                ObjectExpectation::of_size(128),
            )
            .await
            .expect_err("descending parts accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
    // Duplicate part numbers.
    assert_eq!(
        storage
            .store
            .complete_multipart(
                &key,
                &upload,
                &[first.clone(), first.clone()],
                ObjectExpectation::of_size(128),
            )
            .await
            .expect_err("duplicate parts accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
    // Total size that does not match the declared size.
    assert_eq!(
        storage
            .store
            .complete_multipart(
                &key,
                &upload,
                &[first.clone(), second.clone()],
                ObjectExpectation::of_size(64),
            )
            .await
            .expect_err("size mismatch accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
    head_is_missing(&storage, &key).await;

    // A tampered part reference is rejected and leaves nothing readable.
    let mut tampered = first.clone();
    tampered.sha256 = wrong_digest();
    assert_eq!(
        storage
            .store
            .complete_multipart(
                &key,
                &upload,
                &[tampered, second.clone()],
                ObjectExpectation::of_size(128),
            )
            .await
            .expect_err("tampered part reference accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
    head_is_missing(&storage, &key).await;

    // A mismatch against the caller's expected digest also fails closed.
    assert_eq!(
        storage
            .store
            .complete_multipart(
                &key,
                &upload,
                &[first, second],
                ObjectExpectation::verified(128, wrong_digest()),
            )
            .await
            .expect_err("digest mismatch accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
    head_is_missing(&storage, &key).await;
}

#[tokio::test]
async fn multipart_part_numbers_and_bounds_are_enforced() {
    let storage = TestStorage::with_limits(512, 128);
    let key = key(2, 3);
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    for part_number in [0, MAX_PART_NUMBER + 1] {
        assert_eq!(
            storage
                .store
                .upload_part(
                    &key,
                    &upload,
                    part_number,
                    stream_of(pattern(8)),
                    ObjectExpectation::of_size(8),
                )
                .await
                .expect_err("invalid part number accepted")
                .code(),
            ErrorCode::InvalidRequest
        );
    }
    // An oversized part is rejected without leaving a completed object.
    assert_eq!(
        storage
            .store
            .upload_part(
                &key,
                &upload,
                1,
                stream_of(pattern(4_096)),
                ObjectExpectation::of_size(512),
            )
            .await
            .expect_err("oversized part accepted")
            .code(),
        ErrorCode::LimitExceeded
    );
    head_is_missing(&storage, &key).await;
}

#[tokio::test]
async fn an_upload_belongs_to_exactly_one_key() {
    let storage = TestStorage::new();
    let owner = key(2, 4);
    let other = key(2, 5);
    let data = pattern(8);
    let upload = storage
        .store
        .create_multipart(&owner)
        .await
        .expect("create multipart");
    assert_eq!(
        storage
            .store
            .upload_part(
                &other,
                &upload,
                1,
                stream_of(data.clone()),
                ObjectExpectation::of_size(data.len() as u64),
            )
            .await
            .expect_err("cross-key part upload accepted")
            .code(),
        ErrorCode::NotFound
    );
    // A valid, nonempty part of the owning key must not complete under another
    // key: the ownership check has to reject the reference itself, not the
    // empty part list.
    let part = storage
        .store
        .upload_part(
            &owner,
            &upload,
            1,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, digest(&data)),
        )
        .await
        .expect("upload part of the owning key");
    assert_eq!(
        storage
            .store
            .complete_multipart(
                &other,
                &upload,
                std::slice::from_ref(&part),
                ObjectExpectation::verified(data.len() as u64, digest(&data)),
            )
            .await
            .expect_err("cross-key completion accepted")
            .code(),
        ErrorCode::NotFound
    );
    head_is_missing(&storage, &other).await;
    head_is_missing(&storage, &owner).await;
    // The upload itself survives the rejected completion.
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list uploads");
    assert_eq!(
        listing.uploads.len(),
        1,
        "rejected completion lost the upload"
    );
    assert_eq!(listing.uploads[0].key, owner);
}

#[tokio::test]
async fn upload_identifiers_from_outside_the_adapter_are_not_paths() {
    let storage = TestStorage::new();
    let key = key(2, 6);
    for hostile in ["../../etc", "..", "a/b", "UPPER"] {
        let upload = etalink_store::MultipartUploadId::new(hostile).expect("id");
        assert_eq!(
            storage
                .store
                .upload_part(
                    &key,
                    &upload,
                    1,
                    stream_of(pattern(4)),
                    ObjectExpectation::of_size(4),
                )
                .await
                .expect_err("hostile upload id accepted")
                .code(),
            ErrorCode::NotFound
        );
        // Aborting it stays a no-op rather than touching another path.
        storage
            .store
            .abort_multipart(&key, &upload)
            .await
            .expect("abort");
    }
}

#[test]
fn multipart_upload_identifiers_are_bounded() {
    use etalink_store::MultipartUploadId;

    assert!(MultipartUploadId::new("").is_err(), "empty id accepted");
    assert!(MultipartUploadId::new("upload-1").is_ok());
    assert!(
        MultipartUploadId::new("u".repeat(MultipartUploadId::MAX_BYTES)).is_ok(),
        "an id at the bound was refused"
    );
    assert!(
        MultipartUploadId::new("u".repeat(MultipartUploadId::MAX_BYTES + 1)).is_err(),
        "an id above the bound was accepted"
    );
}

#[tokio::test]
async fn list_limits_are_bounded() {
    let storage = TestStorage::new();
    let prefix = ObjectKeyPrefix::versions();
    assert_eq!(
        storage
            .store
            .list(&prefix, None, 0)
            .await
            .expect_err("zero limit accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        storage
            .store
            .list(&prefix, None, MAX_LIST_LIMIT + 1)
            .await
            .expect_err("oversized limit accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        storage
            .store
            .list_multipart_uploads(&prefix, None, 0)
            .await
            .expect_err("zero upload limit accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
}

#[tokio::test]
async fn parts_declared_larger_than_their_bytes_are_rejected() {
    let storage = TestStorage::new();
    let key = key(2, 7);
    let before = Timestamp::now().expect("clock");
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    let after = Timestamp::now().expect("clock");
    assert_eq!(
        storage
            .store
            .upload_part(
                &key,
                &upload,
                1,
                stream_of(Bytes::from_static(b"short")),
                ObjectExpectation::of_size(6),
            )
            .await
            .expect_err("short part accepted")
            .code(),
        ErrorCode::InvalidRequest
    );
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list uploads");
    assert_eq!(listing.uploads.len(), 1, "upload lost after a failed part");
    assert_eq!(listing.uploads[0].key, key);
    let recorded = listing.uploads[0].created_at;
    assert!(
        before <= recorded && recorded <= after,
        "recorded creation time {recorded} is outside the observed window"
    );
}

/// Polls a write until the adapter has created its staging file.
///
/// The write is built from a stalled body, so it is suspended with its staging
/// file present when this returns; dropping it there exercises the cancellation
/// path where a leaked staging file would be observable.
async fn poll_until_staged<F: Future>(
    mut write: std::pin::Pin<&mut F>,
    temporary: &std::path::Path,
) {
    for _ in 0..2_000 {
        assert!(
            futures_util::poll!(write.as_mut()).is_pending(),
            "a write with a stalled body completed"
        );
        if !common::entry_names(temporary).is_empty() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the write never created a staging file");
}

#[tokio::test]
async fn a_cancelled_put_leaves_no_staging_file() {
    let storage = TestStorage::new();
    let key = key(8, 1);
    let temporary = storage.path().join("temporary");
    // `Box::pin` so that dropping the handle drops the future itself: dropping a
    // `Pin<&mut _>` would leave the write running.
    let mut write = Box::pin(storage.store.put(
        &key,
        common::stalled_stream(pattern(4)),
        ObjectExpectation::of_size(64),
    ));
    poll_until_staged(write.as_mut(), &temporary).await;
    drop(write);
    assert!(
        common::entry_names(&temporary).is_empty(),
        "a cancelled put left a staging file behind"
    );
    head_is_missing(&storage, &key).await;
}

#[tokio::test]
async fn a_cancelled_part_upload_leaves_no_staging_file() {
    let storage = TestStorage::new();
    let key = key(8, 2);
    let temporary = storage.path().join("temporary");
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    // `Box::pin` so that dropping the handle drops the future itself.
    let mut part = Box::pin(storage.store.upload_part(
        &key,
        &upload,
        1,
        common::stalled_stream(pattern(4)),
        ObjectExpectation::of_size(64),
    ));
    poll_until_staged(part.as_mut(), &temporary).await;
    drop(part);
    assert!(
        common::entry_names(&temporary).is_empty(),
        "a cancelled part upload left a staging file behind"
    );
    // The upload keeps only its key record; no part half-exists.
    let multipart = storage.path().join("multipart");
    let directories = common::entry_names(&multipart);
    assert_eq!(
        directories.len(),
        1,
        "multipart staging changed: {directories:?}"
    );
    assert_eq!(
        common::entry_names(&multipart.join(&directories[0])),
        vec!["key".to_owned()],
        "a cancelled part upload published a part file"
    );
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list uploads");
    assert_eq!(listing.uploads.len(), 1, "cancelled part lost the upload");
}

#[tokio::test]
async fn a_cancelled_completion_leaves_no_staging_file() {
    let storage = TestStorage::with_limits(1 << 22, 1 << 20);
    let key = key(8, 3);
    let temporary = storage.path().join("temporary");
    // Large enough that assembly spans many polling turns, so the future is
    // dropped while it is still copying parts.
    let data = pattern(2 << 20);
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    let part = storage
        .store
        .upload_part(
            &key,
            &upload,
            1,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, digest(&data)),
        )
        .await
        .expect("upload part");
    // `Box::pin` so that dropping the handle drops the future itself.
    let mut completion = Box::pin(storage.store.complete_multipart(
        &key,
        &upload,
        std::slice::from_ref(&part),
        ObjectExpectation::verified(data.len() as u64, digest(&data)),
    ));
    poll_until_staged(completion.as_mut(), &temporary).await;
    drop(completion);
    assert!(
        common::entry_names(&temporary).is_empty(),
        "a cancelled completion left a staging file behind"
    );
    head_is_missing(&storage, &key).await;
    // The parts survive, so the caller can retry completion.
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list uploads");
    assert_eq!(
        listing.uploads.len(),
        1,
        "cancelled completion lost the upload"
    );
}

/// A write that holds every declared byte and has not been published yet.
///
/// The body yields the declared bytes and then never produces another item, so
/// the adapter is suspended one stream end away from publication. Dropping the
/// write there is the cancellation that is closest to the rename itself: it must
/// leave no object, no staging file, and no publication that appears later.
#[tokio::test]
async fn a_write_holding_every_declared_byte_publishes_nothing_until_it_ends() {
    let storage = TestStorage::new();
    let key = key(9, 1);
    let temporary = storage.path().join("temporary");
    let data = pattern(64);
    let mut write = Box::pin(storage.store.put(
        &key,
        common::stalled_stream(data.clone()),
        ObjectExpectation::verified(data.len() as u64, digest(&data)),
    ));
    let mut staged = false;
    for _ in 0..2_000 {
        assert!(
            futures_util::poll!(write.as_mut()).is_pending(),
            "a write with a stalled body completed"
        );
        staged = common::entry_names(&temporary).iter().any(|name| {
            std::fs::metadata(temporary.join(name))
                .map(|metadata| metadata.len() == data.len() as u64)
                .unwrap_or(false)
        });
        if staged {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(staged, "the adapter never staged the declared bytes");

    drop(write);
    assert!(
        common::entry_names(&temporary).is_empty(),
        "a cancelled write left a staging file behind"
    );
    head_is_missing(&storage, &key).await;
    // Publication is not left running behind the caller: nothing appears once the
    // future that started it is gone.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    head_is_missing(&storage, &key).await;
    assert!(
        common::entry_names(&temporary).is_empty(),
        "a detached publication appeared after the caller was dropped"
    );
}

/// A publication that cannot rename leaves no staging file and no object.
#[tokio::test]
async fn a_publication_that_cannot_rename_leaves_no_staging_file() {
    let storage = TestStorage::new();
    let key = key(9, 2);
    // A directory where the object key maps makes the publication rename fail.
    let destination = storage.path().join("objects").join(key.as_str());
    std::fs::create_dir_all(&destination).expect("a blocked destination");
    let data = pattern(16);
    let error = storage
        .store
        .put(
            &key,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, digest(&data)),
        )
        .await
        .expect_err("a publication onto a directory fails");
    assert_eq!(error.code(), ErrorCode::Unavailable);
    assert!(
        common::entry_names(&storage.path().join("temporary")).is_empty(),
        "a failed publication left a staging file behind"
    );
    assert!(
        destination.is_dir() && common::entry_names(&destination).is_empty(),
        "a failed publication changed the destination"
    );
}

/// A part publication that cannot rename leaves no staging file.
#[tokio::test]
async fn a_part_publication_that_cannot_rename_leaves_no_staging_file() {
    let storage = TestStorage::new();
    let key = key(9, 3);
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    // A directory where the part file belongs makes the publication rename fail.
    let part_path = storage
        .path()
        .join("multipart")
        .join(upload.as_str())
        .join("part-00001");
    std::fs::create_dir_all(&part_path).expect("a blocked part destination");
    let data = pattern(16);
    let error = storage
        .store
        .upload_part(
            &key,
            &upload,
            1,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, digest(&data)),
        )
        .await
        .expect_err("a part publication onto a directory fails");
    assert_eq!(error.code(), ErrorCode::Unavailable);
    assert!(
        common::entry_names(&storage.path().join("temporary")).is_empty(),
        "a failed part publication left a staging file behind"
    );
    assert!(
        part_path.is_dir() && common::entry_names(&part_path).is_empty(),
        "a failed part publication changed the destination"
    );
}

/// A completion publication that cannot rename leaves no staging file.
#[tokio::test]
async fn a_completion_publication_that_cannot_rename_leaves_no_staging_file() {
    let storage = TestStorage::new();
    let key = key(9, 4);
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    let data = pattern(16);
    let expected = ObjectExpectation::verified(data.len() as u64, digest(&data));
    let part = storage
        .store
        .upload_part(
            &key,
            &upload,
            1,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, digest(&data)),
        )
        .await
        .expect("upload part");
    // A directory where the assembled object belongs makes the publication fail.
    let destination = storage.path().join("objects").join(key.as_str());
    std::fs::create_dir_all(&destination).expect("a blocked destination");
    let error = storage
        .store
        .complete_multipart(&key, &upload, std::slice::from_ref(&part), expected)
        .await
        .expect_err("a completion publication onto a directory fails");
    assert_eq!(error.code(), ErrorCode::Unavailable);
    assert!(
        common::entry_names(&storage.path().join("temporary")).is_empty(),
        "a failed completion left a staging file behind"
    );
    assert!(
        destination.is_dir() && common::entry_names(&destination).is_empty(),
        "a failed completion changed the destination"
    );
    // The parts survive, so the caller can retry completion once it can publish.
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list uploads");
    assert_eq!(
        listing.uploads.len(),
        1,
        "a failed completion lost the upload"
    );
}
