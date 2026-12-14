//! The bootstrap metadata adapter fails closed on every operation.

use etalink_core::{
    ArtifactId, ArtifactKind, ArtifactManifest, CredentialSecret, FileId, IdempotencyKey,
    MediaType, Namespace, Principal, Sha256Digest, Timestamp, UploadId, VersionId,
};
use etalink_db::{BeginUpload, MetadataStore, UnimplementedMetadataStore};

fn principal() -> Principal {
    Principal {
        credential_id: etalink_core::CredentialId::parse("cred_00000000000000000000000000000001")
            .unwrap(),
        namespace: Namespace::parse("owner-b").unwrap(),
        scopes: vec![],
    }
}

fn upload_id() -> UploadId {
    UploadId::parse("upl_00000000000000000000000000000001").unwrap()
}

fn artifact_id() -> ArtifactId {
    ArtifactId::parse("art_00000000000000000000000000000001").unwrap()
}

fn now() -> Timestamp {
    Timestamp::from_unix_seconds(1_800_000_000).unwrap()
}

#[tokio::test]
async fn authentication_fails_closed_for_every_secret() {
    let store = UnimplementedMetadataStore::new();
    let secret = CredentialSecret::new("any-secret-value").unwrap();
    let error = store.authenticate(&secret).await.unwrap_err();
    // The bootstrap store returns `unsupported`, not `unauthorized`:
    // authentication is not implemented at all, and the failure mode must be
    // visible as such rather than disguised as a policy decision.
    assert!(error.is_unsupported());
}

#[tokio::test]
async fn every_operation_fails_closed() {
    let store = UnimplementedMetadataStore::new();
    let principal = principal();
    let request = etalink_core::CreateUploadRequest {
        artifact_id: None,
        manifest: ArtifactManifest {
            schema_version: 1,
            title: "t".to_owned(),
            kind: ArtifactKind::File,
            entrypoint: None,
            description: None,
            preview_image: None,
            presentation_profile: None,
        },
        files: vec![],
    };
    let key = IdempotencyKey::parse("retry-1").unwrap();

    assert!(
        store
            .begin_upload(BeginUpload {
                principal: &principal,
                idempotency_key: &key,
                request: &request,
                now: now(),
            })
            .await
            .is_err()
    );
    assert!(store.get_upload(&principal, &upload_id()).await.is_err());
    assert!(
        store
            .get_upload_file(
                &principal,
                &upload_id(),
                &FileId::parse("fl_00000000000000000000000000000001").unwrap(),
            )
            .await
            .is_err()
    );
    assert!(
        store
            .prepare_stored_file(
                &principal,
                &upload_id(),
                &FileId::parse("fl_00000000000000000000000000000001").unwrap(),
                &MediaType::parse("application/octet-stream").unwrap(),
                now(),
            )
            .await
            .is_err()
    );
    assert!(
        store
            .record_stored_file(
                &principal,
                &upload_id(),
                &FileId::parse("fl_00000000000000000000000000000001").unwrap(),
                1,
                Sha256Digest::from_bytes([0; 32]),
                &MediaType::parse("application/octet-stream").unwrap(),
                now(),
            )
            .await
            .is_err()
    );
    assert!(
        store
            .finalize_upload(&principal, &upload_id(), now())
            .await
            .is_err()
    );
    assert!(
        store
            .get_artifact(&principal, &artifact_id())
            .await
            .is_err()
    );
    assert!(
        store
            .list_versions(&principal, &artifact_id())
            .await
            .is_err()
    );
    let version_id = VersionId::parse("ver_00000000000000000000000000000001").unwrap();
    assert!(
        store
            .get_version(&principal, &artifact_id(), &version_id)
            .await
            .is_err()
    );
    assert!(
        store
            .tombstone_artifact(&principal, &artifact_id(), now())
            .await
            .is_err()
    );
    assert!(store.cleanup_eligible(now(), 10).await.is_err());
    assert!(
        store
            .mark_upload_aborted(&upload_id(), now())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn the_trait_object_is_usable_by_the_server() {
    let store: Box<dyn MetadataStore> = Box::new(UnimplementedMetadataStore::new());
    let secret = CredentialSecret::new("any-secret-value").unwrap();
    assert!(
        store
            .authenticate(&secret)
            .await
            .unwrap_err()
            .is_unsupported()
    );
}
