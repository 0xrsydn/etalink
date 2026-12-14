//! The bootstrap object adapter fails closed on every operation.

use etalink_core::{FileId, VersionId};
use etalink_store::{
    ByteRange, ObjectExpectation, ObjectKey, ObjectKeyPrefix, ObjectStore, UnimplementedObjectStore,
};

fn key() -> ObjectKey {
    ObjectKey::for_version_file(
        &VersionId::parse("ver_00000000000000000000000000000001").unwrap(),
        &FileId::parse("fl_00000000000000000000000000000002").unwrap(),
    )
}

#[tokio::test]
async fn every_operation_fails_closed() {
    use futures_util::stream;
    let store = UnimplementedObjectStore::new();
    let key = key();
    let body = Box::pin(stream::empty());
    assert!(
        store
            .put(&key, body, ObjectExpectation::of_size(0))
            .await
            .is_err()
    );
    assert!(
        store
            .get_range(&key, ByteRange::new(0, 0).unwrap())
            .await
            .is_err()
    );
    assert!(store.head(&key).await.is_err());
    assert!(store.delete(&key).await.is_err());
    let upload = store.create_multipart(&key).await;
    assert!(upload.is_err());
    assert!(
        store
            .list(&ObjectKeyPrefix::versions(), None, 1)
            .await
            .is_err()
    );
    assert!(
        store
            .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 1)
            .await
            .is_err()
    );
}

#[test]
fn the_placeholder_error_names_the_missing_feature() {
    let error = UnimplementedObjectStore::error();
    assert_eq!(error.code(), etalink_core::ErrorCode::Unsupported);
    assert!(error.to_string().contains("object storage adapter"));
}
