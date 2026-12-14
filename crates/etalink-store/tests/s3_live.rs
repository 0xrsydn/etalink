//! Live qualification of the S3 adapter against a real endpoint.
//!
//! Skipped unless `ETALINK_S3_LIVE=1`. Then every `ETALINK_S3_*` variable
//! must name a **disposable** bucket: the test writes, overwrites, lists, and
//! deletes objects under a random `versions/` prefix and cleans up after itself.
//!
//! Qualified so far: Garage 1.3.1 (single node, region `garage`) and Cloudflare
//! R2 (2026-10-01, private Standard bucket in APAC, default jurisdiction,
//! region `auto`). See `docs/DEVELOPMENT.md`.

mod common;

use common::{chunked, digest, pattern, read_all, stream};
use etalink_core::{ErrorCode, FileId, VersionId};
use etalink_store::{
    ByteRange, ObjectExpectation, ObjectKey, ObjectKeyPrefix, ObjectStore, S3Config, S3ObjectStore,
    StoreLimits,
};

fn live_store() -> Option<S3ObjectStore> {
    if std::env::var("ETALINK_S3_LIVE").ok().as_deref() != Some("1") {
        eprintln!("skipping: set ETALINK_S3_LIVE=1 and ETALINK_S3_* to run");
        return None;
    }
    let config = S3Config::from_env().expect("ETALINK_S3_* configuration");
    let limits = StoreLimits::new(64 << 20, 16 << 20).expect("limits");
    Some(S3ObjectStore::new(config, limits).expect("adapter"))
}

fn fresh_key(version: &VersionId) -> ObjectKey {
    ObjectKey::for_version_file(version, &FileId::generate().unwrap())
}

#[tokio::test]
async fn put_head_range_list_overwrite_and_delete() {
    let Some(store) = live_store() else { return };
    let version = VersionId::generate().unwrap();
    let prefix = ObjectKeyPrefix::parse(&format!("versions/{version}/")).unwrap();

    // Sizes cover empty-adjacent, one chunk, several chunks, and > 1 MiB.
    let mut keys = Vec::new();
    for size in [1usize, 64 * 1024, 300_001, 3 << 20] {
        let key = fresh_key(&version);
        let data = pattern(size);
        let stored = store
            .put(
                &key,
                stream(chunked(&data, 17_000)),
                ObjectExpectation::verified(size as u64, digest(&data)),
            )
            .await
            .unwrap_or_else(|error| panic!("put {size} bytes: {error}"));
        assert_eq!(stored.size_bytes, size as u64);
        assert_eq!(stored.sha256, digest(&data));
        assert_eq!(store.head(&key).await.unwrap().size_bytes, size as u64);

        let whole = read_all(
            store
                .get_range(&key, ByteRange::new(0, size as u64 - 1).unwrap())
                .await
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(whole, data, "full read of {size} bytes");
        if size > 10 {
            let middle = read_all(
                store
                    .get_range(&key, ByteRange::new(3, 9).unwrap())
                    .await
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(middle.as_ref(), &data[3..=9]);
        }
        keys.push(key);
    }

    let listing = store.list(&prefix, None, 100).await.unwrap();
    let mut listed: Vec<_> = listing.objects.iter().map(|o| o.key.clone()).collect();
    listed.sort();
    let mut expected = keys.clone();
    expected.sort();
    assert_eq!(listed, expected);
    assert!(!listing.truncated);

    // Pagination.
    let first = store.list(&prefix, None, 2).await.unwrap();
    assert_eq!(first.objects.len(), 2);
    assert!(first.truncated);
    let rest = store
        .list(&prefix, Some(&first.objects[1].key), 100)
        .await
        .unwrap();
    assert_eq!(rest.objects.len(), keys.len() - 2);

    // Overwrite replaces the bytes.
    let replacement = pattern(1234);
    store
        .put(
            &keys[0],
            stream(chunked(&replacement, 500)),
            ObjectExpectation::of_size(1234),
        )
        .await
        .unwrap();
    assert_eq!(store.head(&keys[0]).await.unwrap().size_bytes, 1234);

    // A short body fails and the adapter reports it.
    let short = fresh_key(&version);
    let error = store
        .put(
            &short,
            stream(vec![pattern(10)]),
            ObjectExpectation::of_size(20),
        )
        .await
        .unwrap_err();
    assert_ne!(error.code(), ErrorCode::Internal, "{error}");
    assert_eq!(
        store.head(&short).await.unwrap_err().code(),
        ErrorCode::NotFound
    );

    // Delete is idempotent; a missing object is not found.
    for key in &keys {
        store.delete(key).await.unwrap();
        store.delete(key).await.unwrap();
        assert_eq!(
            store.head(key).await.unwrap_err().code(),
            ErrorCode::NotFound
        );
    }
    assert!(
        store
            .list(&prefix, None, 100)
            .await
            .unwrap()
            .objects
            .is_empty()
    );
}

#[tokio::test]
async fn multipart_uploads_complete_and_abort() {
    let Some(store) = live_store() else { return };
    let version = VersionId::generate().unwrap();
    let prefix = ObjectKeyPrefix::parse(&format!("versions/{version}/")).unwrap();
    let key = fresh_key(&version);

    let first = pattern(5 << 20);
    let second = pattern(1 << 20);
    let mut whole = first.to_vec();
    whole.extend_from_slice(&second);

    let upload = store.create_multipart(&key).await.unwrap();
    let listed = store
        .list_multipart_uploads(&prefix, None, 100)
        .await
        .unwrap();
    // R2 can return a different opaque identifier for the same upload in a
    // listing. Test the key and use the listed identifier, not token equality.
    let listed_upload = &listed
        .uploads
        .iter()
        .find(|entry| entry.key == key)
        .expect("the created multipart upload is listed")
        .upload;
    let part1 = store
        .upload_part(
            &key,
            listed_upload,
            1,
            stream(chunked(&first, 1 << 20)),
            ObjectExpectation::of_size(first.len() as u64),
        )
        .await
        .unwrap();
    let part2 = store
        .upload_part(
            &key,
            &upload,
            2,
            stream(vec![second.clone()]),
            ObjectExpectation::of_size(second.len() as u64),
        )
        .await
        .unwrap();
    let stored = store
        .complete_multipart(
            &key,
            &upload,
            &[part1, part2],
            ObjectExpectation::verified(whole.len() as u64, digest(&whole)),
        )
        .await
        .unwrap();
    assert_eq!(stored.size_bytes, whole.len() as u64);
    let read = read_all(
        store
            .get_range(&key, ByteRange::new(0, whole.len() as u64 - 1).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(read.as_ref(), whole.as_slice());

    // Abort leaves nothing readable.
    let aborted = fresh_key(&version);
    let upload = store.create_multipart(&aborted).await.unwrap();
    store.abort_multipart(&aborted, &upload).await.unwrap();
    assert_eq!(
        store.head(&aborted).await.unwrap_err().code(),
        ErrorCode::NotFound
    );

    // Clean up every object under the prefix, including staging leftovers.
    for object in store.list(&prefix, None, 100).await.unwrap().objects {
        store.delete(&object.key).await.unwrap();
    }
    assert!(
        store
            .list(&prefix, None, 100)
            .await
            .unwrap()
            .objects
            .is_empty()
    );
}

#[tokio::test]
async fn multipart_listing_cursors_and_identifiers_support_cleanup() {
    let Some(store) = live_store() else { return };
    let version = VersionId::generate().unwrap();
    let prefix = ObjectKeyPrefix::parse(&format!("versions/{version}/")).unwrap();
    let first = fresh_key(&version);
    let second = fresh_key(&version);
    store.create_multipart(&first).await.unwrap();
    store.create_multipart(&first).await.unwrap();
    store.create_multipart(&second).await.unwrap();

    let mut cursor = None;
    let mut listed = Vec::new();
    for _ in 0..4 {
        let start = cursor.as_ref().map(|(key, upload)| (key, upload));
        let page = store
            .list_multipart_uploads(&prefix, start, 1)
            .await
            .unwrap();
        assert!(page.uploads.len() <= 1, "multipart page exceeds its limit");
        cursor = page.next_cursor;
        listed.extend(page.uploads);
        if cursor.is_none() {
            break;
        }
    }
    let mut actual: Vec<_> = listed.iter().map(|entry| entry.key.clone()).collect();
    actual.sort();
    let mut expected = vec![first.clone(), first.clone(), second];
    expected.sort();
    assert_eq!(
        actual, expected,
        "multipart pagination repeats or skips uploads"
    );

    for entry in listed {
        store
            .abort_multipart(&entry.key, &entry.upload)
            .await
            .unwrap();
    }
    assert!(
        store
            .list_multipart_uploads(&prefix, None, 100)
            .await
            .unwrap()
            .uploads
            .is_empty(),
        "aborting the listed identifiers must remove every upload"
    );
    assert_eq!(
        store.head(&first).await.unwrap_err().code(),
        ErrorCode::NotFound
    );
}
