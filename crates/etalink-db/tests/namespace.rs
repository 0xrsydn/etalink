//! Namespace boundaries: exact equality only, and `not_found` across them.

mod common;

use etalink_core::{ArtifactId, Error, Scope};

use common::{TestStore, declared, publish};
use etalink_db::MetadataStore;

#[tokio::test]
async fn reads_across_namespaces_answer_exactly_like_an_unknown_identifier() {
    let test = TestStore::new().await;
    let owner_a = test
        .seed_principal("owner-a", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let owner_b = test.seed_principal("owner-b", &[Scope::ReadPrivate]).await;

    let published = publish(
        &test.store,
        &owner_a,
        "namespace-read",
        vec![declared("index.html", 16)],
        test.now(),
    )
    .await
    .unwrap();

    // The owner reads its own artifact.
    let detail = test
        .store
        .get_artifact(&owner_a, &published.artifact_id)
        .await
        .unwrap();
    assert_eq!(detail.version_count, 1);

    for (label, foreign, id) in [
        ("another namespace", &owner_b, published.artifact_id.clone()),
        (
            "unknown identifier",
            &owner_b,
            ArtifactId::parse("art_0000000000000000000000000000000f").unwrap(),
        ),
    ] {
        let error = test.store.get_artifact(foreign, &id).await.unwrap_err();
        assert_eq!(
            error,
            Error::NotFound,
            "{label} was not reported as missing"
        );
        let error = test.store.list_versions(foreign, &id).await.unwrap_err();
        assert_eq!(error, Error::NotFound, "{label} listing was not missing");
        let error = test
            .store
            .get_version(foreign, &id, &published.version_id)
            .await
            .unwrap_err();
        assert_eq!(error, Error::NotFound, "{label} version was not missing");
    }
}

#[tokio::test]
async fn a_namespace_superset_is_a_different_namespace() {
    let test = TestStore::new().await;
    let owner_b = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let owner_bb = test.seed_principal("owner-bb", &[Scope::ReadPrivate]).await;
    let owner_short = test.seed_principal("owner", &[Scope::ReadPrivate]).await;

    let published = publish(
        &test.store,
        &owner_b,
        "namespace-prefix",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();

    // "owner-bb" shares a prefix with "owner-b" and "owner" is its prefix; both
    // are unrelated namespaces. No prefix, suffix, or wildcard matching.
    for foreign in [&owner_bb, &owner_short] {
        assert_eq!(
            test.store
                .get_artifact(foreign, &published.artifact_id)
                .await
                .unwrap_err(),
            Error::NotFound
        );
        assert_eq!(
            test.store
                .get_version(foreign, &published.artifact_id, &published.version_id)
                .await
                .unwrap_err(),
            Error::NotFound
        );
    }
    // The owner still sees it.
    assert!(
        test.store
            .get_artifact(&owner_b, &published.artifact_id)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn writes_across_namespaces_are_not_found_and_change_nothing() {
    let test = TestStore::new().await;
    let owner_a = test.seed_principal("owner-a", &[Scope::Upload]).await;
    let owner_b = test
        .seed_principal(
            "owner-b",
            &[Scope::Upload, Scope::Delete, Scope::ReadPrivate],
        )
        .await;

    let reservation = common::reserve(
        &test.store,
        &owner_a,
        "namespace-write",
        vec![declared("index.html", 8)],
        test.now(),
    )
    .await
    .unwrap();

    // Another namespace cannot read progress, record a file, finalize, or abort.
    assert_eq!(
        test.store
            .get_upload(&owner_b, &reservation.upload_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        test.store
            .record_stored_file(
                &owner_b,
                &reservation.upload_id,
                &reservation.files[0].file_id,
                8,
                common::digest(1),
                &common::fixture_media_type("index.html"),
                test.now()
            )
            .await
            .unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        test.store
            .finalize_upload(&owner_b, &reservation.upload_id, test.now())
            .await
            .unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        test.store
            .abort_upload(&owner_b, &reservation.upload_id, test.now())
            .await
            .unwrap_err(),
        Error::NotFound
    );

    // Deleting another namespace's artifact is not found either, and the owner's
    // own read path keeps working.
    assert_eq!(
        test.store
            .tombstone_artifact(&owner_b, &reservation.artifact_id, test.now())
            .await
            .unwrap_err(),
        Error::NotFound
    );
    common::store_all_files(&test.store, &owner_a, &reservation, test.now())
        .await
        .unwrap();
    assert!(
        test.store
            .finalize_upload(&owner_a, &reservation.upload_id, test.now())
            .await
            .is_ok(),
        "a foreign write attempt changed the owner's reservation"
    );
}

#[tokio::test]
async fn a_reservation_belongs_to_one_credential_even_inside_one_namespace() {
    let test = TestStore::new().await;
    let first = test.seed_principal("owner-b", &[Scope::Upload]).await;
    let second = test.seed_principal("owner-b", &[Scope::Upload]).await;
    assert_ne!(first.credential_id, second.credential_id);

    let reservation = common::reserve(
        &test.store,
        &first,
        "credential-bound",
        vec![declared("index.html", 8)],
        test.now(),
    )
    .await
    .unwrap();

    // Same namespace, different credential: the reservation is not visible.
    assert_eq!(
        test.store
            .get_upload(&second, &reservation.upload_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        test.store
            .record_stored_file(
                &second,
                &reservation.upload_id,
                &reservation.files[0].file_id,
                8,
                common::digest(1),
                &common::fixture_media_type("index.html"),
                test.now()
            )
            .await
            .unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        test.store
            .finalize_upload(&second, &reservation.upload_id, test.now())
            .await
            .unwrap_err(),
        Error::NotFound
    );
}

#[tokio::test]
async fn a_namespace_label_is_never_normalized_by_the_store() {
    let test = TestStore::new().await;
    // Uppercase and underscore labels are rejected by the type, and the store
    // only ever compares the exact stored text.
    assert!(etalink_core::Namespace::parse("Owner-B").is_err());
    assert!(etalink_core::Namespace::parse("owner_b").is_err());

    let owner = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &owner,
        "no-normalization",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    common::store_all_files(&test.store, &owner, &reservation, test.now())
        .await
        .unwrap();
    test.store
        .finalize_upload(&owner, &reservation.upload_id, test.now())
        .await
        .unwrap();

    let pool = common::raw_pool(&test.path()).await;
    let stored_namespace: String =
        sqlx::query_scalar("SELECT namespace FROM artifacts WHERE artifact_id = ?")
            .bind(reservation.artifact_id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored_namespace, "owner-b");
    assert_ne!(stored_namespace, "OWNER-B");
}
