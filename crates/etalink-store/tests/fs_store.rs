//! Filesystem adapter: round trips, multipart, listings, and construction guards.
//!
//! These tests exercise the filesystem adapter only. They say nothing about S3
//! or Garage behaviour; see the module documentation of `etalink_store::s3`.

mod common;

use etalink_core::{ErrorCode, Timestamp};
use etalink_store::{
    ByteRange, FilesystemObjectStore, MAX_LIST_LIMIT, ObjectExpectation, ObjectKey,
    ObjectKeyPrefix, ObjectStore, ObjectSummary, StoreLimits,
};

use common::{TestStorage, chunked, digest, key, pattern, read_all, stream, stream_of};

#[tokio::test]
async fn put_head_range_and_delete_round_trip() {
    // The range bound must admit a full-object read in two halves.
    let storage = TestStorage::with_limits(1 << 20, 1 << 20);
    let key = key(1, 1);
    let data = pattern(200_000);
    let stored = storage
        .store
        .put(
            &key,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, digest(&data)),
        )
        .await
        .expect("put");
    assert_eq!(stored.key, key);
    assert_eq!(stored.size_bytes, data.len() as u64);
    assert_eq!(stored.sha256, digest(&data));

    let head = storage.store.head(&key).await.expect("head");
    assert_eq!(head.size_bytes, data.len() as u64);

    // A single range is answered from a seek, not from the whole object.
    let range = ByteRange::new(150_000, 150_004).expect("range");
    let read = read_all(
        storage
            .store
            .get_range(&key, range)
            .await
            .expect("range read"),
    )
    .await
    .expect("range body");
    assert_eq!(read, data.slice(150_000..150_005));
    assert_eq!(read.len(), 5);

    // The whole object is readable as two bounded halves.
    let first = read_all(
        storage
            .store
            .get_range(&key, ByteRange::new(0, 99_999).expect("range"))
            .await
            .expect("first half"),
    )
    .await
    .expect("first half body");
    let second = read_all(
        storage
            .store
            .get_range(&key, ByteRange::new(100_000, 199_999).expect("range"))
            .await
            .expect("second half"),
    )
    .await
    .expect("second half body");
    let mut joined = first.to_vec();
    joined.extend_from_slice(&second);
    assert_eq!(joined, data.to_vec());

    storage.store.delete(&key).await.expect("delete");
    assert_eq!(
        storage.store.head(&key).await.expect_err("head").code(),
        ErrorCode::NotFound
    );
    // Deleting a missing object succeeds so that cleanup can retry blindly.
    storage.store.delete(&key).await.expect("second delete");
}

#[tokio::test]
async fn put_accepts_a_declared_size_without_a_digest() {
    let storage = TestStorage::new();
    let key = key(1, 2);
    let data = pattern(4_096);
    let stored = storage
        .store
        .put(
            &key,
            stream(chunked(&data, 700)),
            ObjectExpectation::of_size(data.len() as u64),
        )
        .await
        .expect("put");
    assert_eq!(stored.size_bytes, 4_096);
    assert_eq!(stored.sha256, digest(&data));
}

#[tokio::test]
async fn empty_objects_round_trip() {
    let storage = TestStorage::new();
    let key = key(1, 3);
    let stored = storage
        .store
        .put(
            &key,
            stream_of(bytes::Bytes::new()),
            ObjectExpectation::verified(0, digest(b"")),
        )
        .await
        .expect("put");
    assert_eq!(stored.size_bytes, 0);
    assert_eq!(storage.store.head(&key).await.expect("head").size_bytes, 0);
    // No range can be satisfied by an empty object.
    assert_eq!(
        storage
            .store
            .get_range(&key, ByteRange::new(0, 0).expect("range"))
            .await
            .err()
            .expect("range")
            .code(),
        ErrorCode::InvalidRequest
    );
}

#[tokio::test]
async fn multipart_round_trip_assembles_parts_in_order() {
    let storage = TestStorage::new();
    let key = key(2, 1);
    let first = pattern(1_000);
    let second = pattern(2_000);
    let third = pattern(3_000);
    let mut expected = first.to_vec();
    expected.extend_from_slice(&second);
    expected.extend_from_slice(&third);

    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    let mut parts = Vec::new();
    for (number, data) in [(1u32, &first), (2, &second), (3, &third)] {
        parts.push(
            storage
                .store
                .upload_part(
                    &key,
                    &upload,
                    number,
                    stream_of(data.clone()),
                    ObjectExpectation::verified(data.len() as u64, digest(data)),
                )
                .await
                .expect("upload part"),
        );
    }
    assert_eq!(
        parts.iter().map(|part| part.size_bytes).sum::<u64>(),
        expected.len() as u64
    );

    let stored = storage
        .store
        .complete_multipart(
            &key,
            &upload,
            &parts,
            ObjectExpectation::verified(expected.len() as u64, digest(&expected)),
        )
        .await
        .expect("complete multipart");
    assert_eq!(stored.size_bytes, expected.len() as u64);
    assert_eq!(stored.sha256, digest(&expected));

    let head = storage.store.head(&key).await.expect("head");
    assert_eq!(head.size_bytes, expected.len() as u64);
    let read = read_all(
        storage
            .store
            .get_range(&key, ByteRange::new(0, head.size_bytes - 1).expect("range"))
            .await
            .expect("range"),
    )
    .await
    .expect("body");
    assert_eq!(read.to_vec(), expected);

    // The upload no longer exists once it completed.
    let listing = storage
        .store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 16)
        .await
        .expect("list uploads");
    assert!(listing.uploads.is_empty(), "completed upload still listed");
}

#[tokio::test]
async fn upload_parts_may_replace_a_part_while_the_upload_is_open() {
    let storage = TestStorage::new();
    let key = key(2, 2);
    let upload = storage
        .store
        .create_multipart(&key)
        .await
        .expect("create multipart");
    let original = pattern(512);
    let replacement = pattern(1_024);
    storage
        .store
        .upload_part(
            &key,
            &upload,
            1,
            stream_of(original.clone()),
            ObjectExpectation::of_size(original.len() as u64),
        )
        .await
        .expect("first upload of part 1");
    let part = storage
        .store
        .upload_part(
            &key,
            &upload,
            1,
            stream_of(replacement.clone()),
            ObjectExpectation::verified(replacement.len() as u64, digest(&replacement)),
        )
        .await
        .expect("replacement upload of part 1");
    let stored = storage
        .store
        .complete_multipart(
            &key,
            &upload,
            std::slice::from_ref(&part),
            ObjectExpectation::verified(replacement.len() as u64, digest(&replacement)),
        )
        .await
        .expect("complete multipart");
    assert_eq!(stored.size_bytes, replacement.len() as u64);
    let read = read_all(
        storage
            .store
            .get_range(
                &key,
                ByteRange::new(0, replacement.len() as u64 - 1).expect("range"),
            )
            .await
            .expect("range"),
    )
    .await
    .expect("body");
    assert_eq!(read, replacement);
}

#[tokio::test]
async fn listing_pages_objects_in_ascending_key_order() {
    let storage = TestStorage::new();
    let first = key(3, 1);
    let second = key(3, 2);
    let third = key(4, 1);
    for (index, key) in [&first, &second, &third].into_iter().enumerate() {
        let data = pattern(16 + index);
        storage
            .store
            .put(
                key,
                stream_of(data.clone()),
                ObjectExpectation::verified(data.len() as u64, digest(&data)),
            )
            .await
            .expect("put");
    }

    let prefix = ObjectKeyPrefix::versions();
    let page = storage.store.list(&prefix, None, 2).await.expect("list");
    assert!(page.truncated, "first page should report more objects");
    assert_eq!(page.objects.len(), 2);
    let mut seen: Vec<ObjectSummary> = page.objects;
    assert!(seen[0].key < seen[1].key);

    let page = storage
        .store
        .list(&prefix, Some(&seen[1].key), 2)
        .await
        .expect("second page");
    assert!(!page.truncated, "second page should be complete");
    seen.extend(page.objects);
    assert_eq!(seen.len(), 3);
    let keys: Vec<_> = seen.iter().map(|object| object.key.clone()).collect();
    assert_eq!(keys, vec![first, second, third]);
    for object in &seen {
        assert!(object.created_at <= Timestamp::now().expect("clock"));
        assert!(object.size_bytes > 0);
    }

    // A prefix with no objects is an empty listing, not an error.
    let empty_prefix =
        ObjectKeyPrefix::parse("versions/ver_00000000000000000000000000000009/").expect("prefix");
    let empty = storage
        .store
        .list(&empty_prefix, None, 8)
        .await
        .expect("empty list");
    assert!(empty.objects.is_empty());
    assert!(!empty.truncated);
}

#[tokio::test]
async fn construction_refuses_foreign_or_relative_roots() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let limits = StoreLimits::new(1 << 20, 1 << 10).expect("limits");

    // Relative roots are rejected outright.
    assert!(FilesystemObjectStore::new("relative/root", limits).is_err());

    // A root holding foreign content is refused instead of adopted.
    let foreign = directory.path().join("foreign");
    std::fs::create_dir(&foreign).expect("create root");
    std::fs::write(foreign.join("unrelated.txt"), b"not storage").expect("write");
    let error = FilesystemObjectStore::new(foreign, limits).expect_err("foreign root accepted");
    assert_eq!(error.code(), ErrorCode::Unavailable);

    // A symlinked root is refused.
    let real = directory.path().join("real");
    std::fs::create_dir(&real).expect("create real root");
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    assert!(FilesystemObjectStore::new(link, limits).is_err());

    // A file where the root should be is refused.
    let file = directory.path().join("file");
    std::fs::write(&file, b"x").expect("write file");
    assert!(FilesystemObjectStore::new(file, limits).is_err());
}

#[tokio::test]
async fn reopening_an_existing_layout_keeps_objects() {
    let storage = TestStorage::new();
    let root = storage.path();
    let key = key(5, 1);
    let data = pattern(1_024);
    storage
        .store
        .put(
            &key,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, digest(&data)),
        )
        .await
        .expect("put");
    let limits = StoreLimits::new(1 << 20, 1 << 10).expect("limits");
    let reopened = FilesystemObjectStore::new(root, limits).expect("reopen");
    assert_eq!(
        reopened.head(&key).await.expect("head").size_bytes,
        data.len() as u64
    );
}

#[tokio::test]
async fn reopening_removes_abandoned_staging_files_but_keeps_foreign_entries() {
    let storage = TestStorage::new();
    let root = storage.path();
    let temporary = root.join("temporary");
    // A staging name shaped exactly like the ones the adapter generates.
    let abandoned = temporary.join(format!("s{:016x}{:08x}{:08x}", 1u64, 1u32, 2u32));
    std::fs::write(&abandoned, b"partial").expect("write abandoned staging file");
    // Entries not written by this adapter must survive recovery.
    let foreign = temporary.join("notes.txt");
    std::fs::write(&foreign, b"keep").expect("write foreign file");
    let matching_directory = temporary.join(format!("s{:016x}{:08x}{:08x}", 3u64, 3u32, 4u32));
    std::fs::create_dir(&matching_directory).expect("create matching directory");
    let key = key(9, 1);
    let data = pattern(8);
    let limits = StoreLimits::new(1 << 20, 1 << 10).expect("limits");
    let reopened = FilesystemObjectStore::new(root, limits).expect("reopen");
    assert!(!abandoned.exists(), "abandoned staging file survived");
    assert!(foreign.is_file(), "recovery removed a foreign file");
    assert!(matching_directory.is_dir(), "recovery removed a directory");
    // The recovered store still writes and publishes.
    reopened
        .put(
            &key,
            stream_of(data.clone()),
            ObjectExpectation::verified(data.len() as u64, digest(&data)),
        )
        .await
        .expect("put after recovery");
    assert_eq!(reopened.head(&key).await.expect("head").size_bytes, 8);
}

#[tokio::test]
async fn staging_recovery_is_bounded_per_open() {
    let storage = TestStorage::new();
    let temporary = storage.path().join("temporary");
    // More leftovers than one open may examine, so the bound is observable.
    let total = MAX_LIST_LIMIT as usize + 8;
    for index in 0..total {
        let name = format!("s{:016x}{:08x}{:08x}", index as u64, 0u32, 0u32);
        std::fs::write(temporary.join(name), b"partial").expect("write staging file");
    }
    let limits = StoreLimits::new(1 << 20, 1 << 10).expect("limits");

    let first = FilesystemObjectStore::new(storage.path(), limits).expect("first reopen");
    let remaining = common::entry_names(&temporary).len();
    assert!(
        remaining < total,
        "recovery removed nothing of {total} leftovers"
    );
    assert!(
        remaining >= total - MAX_LIST_LIMIT as usize,
        "recovery examined more than one bounded batch: {remaining} remain"
    );

    let second = FilesystemObjectStore::new(storage.path(), limits).expect("second reopen");
    assert!(
        common::entry_names(&temporary).is_empty(),
        "a second open did not finish recovering the rest"
    );
    // Both opened stores still work.
    drop(first);
    let key = key(9, 2);
    second
        .put(&key, stream_of(pattern(4)), ObjectExpectation::of_size(4))
        .await
        .expect("put after recovery");
}

#[tokio::test]
async fn listing_pages_a_population_far_larger_than_the_page_limit() {
    let storage = TestStorage::new();
    let prefix = ObjectKeyPrefix::versions();
    let mut expected = Vec::new();
    for version_seed in 0..20u32 {
        for file_seed in 0..10u32 {
            let key = key(100 + version_seed, file_seed);
            let data = pattern(8 + file_seed as usize % 5);
            storage
                .store
                .put(
                    &key,
                    stream_of(data.clone()),
                    ObjectExpectation::verified(data.len() as u64, digest(&data)),
                )
                .await
                .expect("put");
            expected.push(key);
        }
    }
    expected.sort();
    assert_eq!(expected.len(), 200);

    // Every page must be ascending, complete, and at most the limit; the walk
    // stops after the last entry regardless of how many entries remain.
    let limit = 7;
    let mut seen = Vec::new();
    let mut cursor: Option<ObjectKey> = None;
    let mut pages = 0;
    loop {
        let page = storage
            .store
            .list(&prefix, cursor.as_ref(), limit)
            .await
            .expect("list");
        pages += 1;
        assert!(pages < 100, "listing did not terminate");
        assert!(page.objects.len() <= limit as usize);
        assert!(
            page.objects
                .windows(2)
                .all(|pair| pair[0].key < pair[1].key)
        );
        if page.truncated {
            assert_eq!(page.objects.len(), limit as usize, "short truncated page");
        }
        cursor = page.objects.last().map(|object| object.key.clone());
        seen.extend(page.objects.into_iter().map(|object| object.key));
        if !page.truncated {
            break;
        }
    }
    assert_eq!(seen.len(), expected.len());
    assert_eq!(seen, expected);
    assert_eq!(pages, 29, "page count for 200 entries at limit 7");
}

#[tokio::test]
async fn multipart_listing_pages_a_population_far_larger_than_the_page_limit() {
    let storage = TestStorage::new();
    let prefix = ObjectKeyPrefix::versions();
    let mut expected = Vec::new();
    for seed in 0..30u32 {
        let key = key(200 + seed / 10, seed % 10);
        let upload = storage
            .store
            .create_multipart(&key)
            .await
            .expect("create multipart");
        expected.push((key, upload));
    }
    expected.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.as_str().cmp(right.1.as_str()))
    });

    let limit = 7;
    let mut seen = Vec::new();
    let mut cursor: Option<(ObjectKey, etalink_store::MultipartUploadId)> = None;
    let mut pages = 0;
    loop {
        let page = storage
            .store
            .list_multipart_uploads(
                &prefix,
                cursor.as_ref().map(|(key, upload)| (key, upload)),
                limit,
            )
            .await
            .expect("list uploads");
        pages += 1;
        assert!(pages < 100, "listing did not terminate");
        assert!(page.uploads.len() <= limit as usize);
        assert!(
            page.uploads
                .windows(2)
                .all(|pair| (&pair[0].key, pair[0].upload.as_str())
                    < (&pair[1].key, pair[1].upload.as_str()))
        );
        cursor = page.next_cursor;
        seen.extend(
            page.uploads
                .into_iter()
                .map(|upload| (upload.key, upload.upload)),
        );
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), expected.len());
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn objects_land_below_the_objects_directory_only() {
    let storage = TestStorage::new();
    let key = key(6, 1);
    let data = pattern(8);
    storage
        .store
        .put(
            &key,
            stream_of(data.clone()),
            ObjectExpectation::of_size(data.len() as u64),
        )
        .await
        .expect("put");
    let path = storage
        .path()
        .join("objects")
        .join(key.as_str().replace('/', std::path::MAIN_SEPARATOR_STR));
    assert!(path.is_file(), "object was not stored at its key path");
    let escaped = storage.path().join("etc").exists();
    assert!(!escaped, "storage wrote outside its layout");
}

#[tokio::test]
async fn a_client_supplied_path_is_never_a_storage_key() {
    // Bundle paths and URLs a client may supply are outside the key alphabet, so
    // they cannot be parsed into an `ObjectKey` at all.
    for client_value in [
        "index.html",
        "assets/app.js",
        "physics-demo/index.html",
        "../etc/passwd",
        "versions/../../etc/passwd",
        "https://example.invalid/bucket/key",
        "file:///etc/passwd",
        "/etc/passwd",
        "versions/index.html",
    ] {
        assert!(
            ObjectKey::parse(client_value).is_err(),
            "client value {client_value:?} became a storage key"
        );
    }
    // The only way to derive a key from request data is the server-side
    // constructor, which ignores anything a client supplied.
    let key = ObjectKey::for_version_file(&common::version_id(7), &common::file_id(1));
    assert_eq!(
        key.as_str(),
        "versions/ver_00000000000000000000000000000007/fl_00000000000000000000000000000001"
    );
}
