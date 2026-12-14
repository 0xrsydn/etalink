//! Object synchronization, verification, and ranged reads against real
//! filesystem stores, with fault-injecting wrappers for short reads and
//! storage errors.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use etalink_core::{Error, FileId, VersionId};
use etalink_server::transfer::{ranged_stream, sync_objects, verify};
use etalink_store::{
    ByteRange, FilesystemObjectStore, MultipartListing, MultipartUploadId, ObjectExpectation,
    ObjectKey, ObjectKeyPrefix, ObjectListing, ObjectMetadata, ObjectStore, PartRef, StoreLimits,
    StoredObject,
};

type TestFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn store(root: &Path) -> Arc<dyn ObjectStore> {
    let limits = StoreLimits::new(1 << 20, 64).unwrap();
    Arc::new(FilesystemObjectStore::new(root, limits).unwrap())
}

async fn put(store: &Arc<dyn ObjectStore>, key: &ObjectKey, data: &'static [u8]) {
    let body: etalink_store::ByteStream =
        Box::pin(futures_util::stream::iter([Ok(Bytes::from_static(data))]));
    store
        .put(key, body, ObjectExpectation::of_size(data.len() as u64))
        .await
        .unwrap();
}

async fn keys(store: &Arc<dyn ObjectStore>) -> Vec<ObjectKey> {
    let page = store
        .list(&ObjectKeyPrefix::versions(), None, 100)
        .await
        .unwrap();
    page.objects.into_iter().map(|object| object.key).collect()
}

#[derive(Clone, Copy)]
enum ReadFault {
    Short,
    Error,
}

struct FaultStore {
    inner: Arc<dyn ObjectStore>,
    fault: ReadFault,
}

impl ObjectStore for FaultStore {
    fn put<'a, 'b, 'f>(
        &'a self,
        _key: &'b ObjectKey,
        _body: etalink_store::ByteStream,
        _expected: ObjectExpectation,
    ) -> TestFuture<'f, Result<StoredObject, Error>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Error::unsupported("test store write")) })
    }

    fn get_range<'a, 'b, 'f>(
        &'a self,
        key: &'b ObjectKey,
        range: ByteRange,
    ) -> TestFuture<'f, Result<etalink_store::ByteStream, Error>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        Box::pin(async move {
            if matches!(self.fault, ReadFault::Error) {
                return Err(Error::Unavailable("synthetic read failure".to_owned()));
            }
            use futures_util::StreamExt as _;
            let mut stream = self.inner.get_range(key, range).await?;
            let Some(bytes) = stream.next().await else {
                let body: etalink_store::ByteStream = Box::pin(futures_util::stream::empty());
                return Ok(body);
            };
            let bytes = bytes?;
            let shortened = bytes.slice(..bytes.len().saturating_sub(1));
            let body: etalink_store::ByteStream =
                Box::pin(futures_util::stream::iter([Ok(shortened)]));
            Ok(body)
        })
    }

    fn head<'a, 'b, 'f>(
        &'a self,
        _key: &'b ObjectKey,
    ) -> TestFuture<'f, Result<ObjectMetadata, Error>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Error::unsupported("test store head")) })
    }

    fn delete<'a, 'b, 'f>(&'a self, _key: &'b ObjectKey) -> TestFuture<'f, Result<(), Error>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Error::unsupported("test store delete")) })
    }

    fn create_multipart<'a, 'b, 'f>(
        &'a self,
        _key: &'b ObjectKey,
    ) -> TestFuture<'f, Result<MultipartUploadId, Error>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Error::unsupported("test store multipart")) })
    }

    fn upload_part<'a, 'b, 'c, 'f>(
        &'a self,
        _key: &'b ObjectKey,
        _upload: &'c MultipartUploadId,
        _part_number: u32,
        _body: etalink_store::ByteStream,
        _expected: ObjectExpectation,
    ) -> TestFuture<'f, Result<PartRef, Error>>
    where
        'a: 'f,
        'b: 'f,
        'c: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Error::unsupported("test store multipart")) })
    }

    fn complete_multipart<'a, 'b, 'c, 'd, 'f>(
        &'a self,
        _key: &'b ObjectKey,
        _upload: &'c MultipartUploadId,
        _parts: &'d [PartRef],
        _expected: ObjectExpectation,
    ) -> TestFuture<'f, Result<StoredObject, Error>>
    where
        'a: 'f,
        'b: 'f,
        'c: 'f,
        'd: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Error::unsupported("test store multipart")) })
    }

    fn abort_multipart<'a, 'b, 'c, 'f>(
        &'a self,
        _key: &'b ObjectKey,
        _upload: &'c MultipartUploadId,
    ) -> TestFuture<'f, Result<(), Error>>
    where
        'a: 'f,
        'b: 'f,
        'c: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Error::unsupported("test store multipart")) })
    }

    fn list<'a, 'b, 'c, 'f>(
        &'a self,
        prefix: &'b ObjectKeyPrefix,
        start_after: Option<&'c ObjectKey>,
        limit: u32,
    ) -> TestFuture<'f, Result<ObjectListing, Error>>
    where
        'a: 'f,
        'b: 'f,
        'c: 'f,
        Self: 'f,
    {
        Box::pin(async move { self.inner.list(prefix, start_after, limit).await })
    }

    fn list_multipart_uploads<'a, 'b, 'c, 'd, 'f>(
        &'a self,
        _prefix: &'b ObjectKeyPrefix,
        _start_after: Option<(&'c ObjectKey, &'d MultipartUploadId)>,
        _limit: u32,
    ) -> TestFuture<'f, Result<MultipartListing, Error>>
    where
        'a: 'f,
        'b: 'f,
        'c: 'f,
        'd: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Error::unsupported("test store multipart listing")) })
    }
}

fn fault_store(inner: &Arc<dyn ObjectStore>, fault: ReadFault) -> Arc<dyn ObjectStore> {
    Arc::new(FaultStore {
        inner: Arc::clone(inner),
        fault,
    })
}

async fn read_all(store: &Arc<dyn ObjectStore>, key: &ObjectKey, size: u64, chunk: u64) -> Vec<u8> {
    use futures_util::StreamExt as _;
    let mut body = ranged_stream(Arc::clone(store), key.clone(), size, chunk);
    let mut received = Vec::new();
    while let Some(bytes) = body.next().await {
        received.extend_from_slice(&bytes.unwrap());
    }
    received
}

#[tokio::test]
async fn sync_copies_skips_and_prunes() {
    let directory = tempfile::tempdir().unwrap();
    let source = store(&directory.path().join("source"));
    let target = store(&directory.path().join("target"));
    let version = VersionId::generate().unwrap();
    let first = ObjectKey::for_version_file(&version, &FileId::generate().unwrap());
    let second = ObjectKey::for_version_file(&version, &FileId::generate().unwrap());
    // Larger than one 64-byte range, so the copy streams several ranges.
    put(&source, &first, &[7u8; 200]).await;
    put(&source, &second, b"second").await;

    let counts = sync_objects(Arc::clone(&source), target.as_ref(), true, 64)
        .await
        .unwrap();
    assert_eq!((counts.copied, counts.skipped, counts.removed), (2, 0, 0));
    assert_eq!(counts.bytes, 206);
    assert_eq!(target.head(&first).await.unwrap().size_bytes, 200);
    let copied = etalink_store::ByteRange::new(136, 199).unwrap();
    let mut body = target.get_range(&first, copied).await.unwrap();
    let mut received = Vec::new();
    while let Some(chunk) = futures_util::StreamExt::next(&mut body).await {
        received.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(received, vec![7u8; 64]);

    let again = sync_objects(Arc::clone(&source), target.as_ref(), true, 64)
        .await
        .unwrap();
    assert_eq!((again.copied, again.skipped, again.removed), (0, 2, 0));

    source.delete(&second).await.unwrap();
    let without_prune = sync_objects(Arc::clone(&source), target.as_ref(), false, 64)
        .await
        .unwrap();
    assert_eq!(without_prune.removed, 0);
    assert_eq!(keys(&target).await.len(), 2);
    let pruned = sync_objects(Arc::clone(&source), target.as_ref(), true, 64)
        .await
        .unwrap();
    assert_eq!(pruned.removed, 1);
    assert_eq!(keys(&target).await, vec![first]);
}

#[tokio::test]
async fn verify_rejects_same_length_content_mismatch_before_repair() {
    let directory = tempfile::tempdir().unwrap();
    let source = store(&directory.path().join("source"));
    let target = store(&directory.path().join("target"));
    let key = ObjectKey::for_version_file(
        &VersionId::generate().unwrap(),
        &FileId::generate().unwrap(),
    );
    put(&source, &key, b"source bytes").await;
    put(&target, &key, b"target bytes").await;

    let verification = verify(source.as_ref(), target.as_ref(), 4).await.unwrap();
    assert_eq!(verification.checked, 1);
    assert_eq!(verification.missing, 0);
    assert_eq!(verification.mismatched, 1);
    assert!(!verification.complete());
}

#[tokio::test]
async fn sync_repairs_corruption_and_skips_identical_content_on_rerun() {
    let directory = tempfile::tempdir().unwrap();
    let source = store(&directory.path().join("source"));
    let target = store(&directory.path().join("target"));
    let key = ObjectKey::for_version_file(
        &VersionId::generate().unwrap(),
        &FileId::generate().unwrap(),
    );
    put(&source, &key, b"correct content").await;
    put(&target, &key, b"corrupt content").await;

    let before = verify(source.as_ref(), target.as_ref(), 64).await.unwrap();
    assert_eq!(before.mismatched, 1);
    assert!(!before.complete());

    let repaired = sync_objects(Arc::clone(&source), target.as_ref(), false, 64)
        .await
        .unwrap();
    assert_eq!((repaired.copied, repaired.skipped), (1, 0));
    assert_eq!(
        read_all(&target, &key, 15, 64).await,
        b"correct content".to_vec()
    );
    assert!(
        verify(source.as_ref(), target.as_ref(), 64)
            .await
            .unwrap()
            .complete()
    );

    let rerun = sync_objects(Arc::clone(&source), target.as_ref(), false, 64)
        .await
        .unwrap();
    assert_eq!((rerun.copied, rerun.skipped), (0, 1));
}

#[tokio::test]
async fn sync_and_verify_handle_empty_and_exact_chunk_boundary_objects() {
    let directory = tempfile::tempdir().unwrap();
    let source = store(&directory.path().join("source"));
    let target = store(&directory.path().join("target"));
    let version = VersionId::generate().unwrap();
    let empty = ObjectKey::for_version_file(&version, &FileId::generate().unwrap());
    let boundary = ObjectKey::for_version_file(&version, &FileId::generate().unwrap());
    static DATA: [u8; 128] = [0xA5; 128];
    put(&source, &empty, b"").await;
    put(&source, &boundary, &DATA).await;

    let copied = sync_objects(Arc::clone(&source), target.as_ref(), false, 64)
        .await
        .unwrap();
    assert_eq!((copied.copied, copied.bytes), (2, 128));
    assert_eq!(target.head(&empty).await.unwrap().size_bytes, 0);
    assert_eq!(
        read_all(&target, &boundary, DATA.len() as u64, 64).await,
        DATA.to_vec()
    );
    assert!(
        verify(source.as_ref(), target.as_ref(), 64)
            .await
            .unwrap()
            .complete()
    );
}

#[tokio::test]
async fn sync_propagates_short_source_reads() {
    let directory = tempfile::tempdir().unwrap();
    let source = store(&directory.path().join("source"));
    let target = store(&directory.path().join("target"));
    let key = ObjectKey::for_version_file(
        &VersionId::generate().unwrap(),
        &FileId::generate().unwrap(),
    );
    put(&source, &key, b"short reads must fail").await;
    let faulty_source = fault_store(&source, ReadFault::Short);

    let result = sync_objects(faulty_source, target.as_ref(), false, 64).await;
    assert!(matches!(result, Err(Error::InvalidRequest(_))));
}

#[tokio::test]
async fn sync_propagates_target_head_errors() {
    let directory = tempfile::tempdir().unwrap();
    let source = store(&directory.path().join("source"));
    let target = store(&directory.path().join("target"));
    let key = ObjectKey::for_version_file(
        &VersionId::generate().unwrap(),
        &FileId::generate().unwrap(),
    );
    put(&source, &key, b"head errors must fail").await;
    let faulty_target = fault_store(&target, ReadFault::Error);

    let result = sync_objects(Arc::clone(&source), faulty_target.as_ref(), false, 64).await;
    assert_eq!(result, Err(Error::unsupported("test store head")));
}

#[tokio::test]
async fn verify_marks_short_target_reads_as_mismatched() {
    let directory = tempfile::tempdir().unwrap();
    let source = store(&directory.path().join("source"));
    let target = store(&directory.path().join("target"));
    let key = ObjectKey::for_version_file(
        &VersionId::generate().unwrap(),
        &FileId::generate().unwrap(),
    );
    put(&source, &key, b"short reads must fail").await;
    put(&target, &key, b"short reads must fail").await;
    let faulty_target = fault_store(&target, ReadFault::Short);

    let verification = verify(source.as_ref(), faulty_target.as_ref(), 64)
        .await
        .unwrap();
    assert_eq!(verification.mismatched, 1);
    assert!(!verification.complete());
}

#[tokio::test]
async fn verify_propagates_storage_read_errors() {
    let directory = tempfile::tempdir().unwrap();
    let source = store(&directory.path().join("source"));
    let target = store(&directory.path().join("target"));
    let key = ObjectKey::for_version_file(
        &VersionId::generate().unwrap(),
        &FileId::generate().unwrap(),
    );
    put(&source, &key, b"read failure").await;
    put(&target, &key, b"read failure").await;
    let faulty_target = fault_store(&target, ReadFault::Error);

    let result = verify(source.as_ref(), faulty_target.as_ref(), 64).await;
    assert_eq!(
        result,
        Err(Error::Unavailable("synthetic read failure".to_owned()))
    );
}
