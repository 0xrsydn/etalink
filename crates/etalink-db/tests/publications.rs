//! Publications: scope, namespace, idempotency, withdrawal, and tombstones.

mod common;

use etalink_core::{AccessState, Error, PublicationId, Scope, VersionId};

use common::{TestStore, declared, publish, raw_pool};
use etalink_db::MetadataStore;

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

#[tokio::test]
async fn publishing_is_idempotent_and_resolves_to_the_committed_version() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = publish(
        &test.store,
        &owner,
        "page",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();

    let first = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), None)
        .await
        .unwrap();
    assert_eq!(first.version_id, committed.version_id);
    assert_eq!(first.artifact_id, committed.artifact_id);

    test.clock.advance(60);
    let repeat = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), None)
        .await
        .unwrap();
    assert_eq!(repeat, first, "a repeat must return the active publication");

    let resolved = test
        .store
        .resolve_publication(&first.publication_id)
        .await
        .unwrap();
    assert_eq!(resolved.version.version_id, committed.version_id);
    assert_eq!(resolved.title, resolved.version.title);
    assert_eq!(resolved.version.access_state, AccessState::Public);
    assert_eq!(resolved.version.inventory.entries().len(), 1);

    // The private reads report the disclosure state too.
    let detail = test
        .store
        .get_artifact(&owner, &committed.artifact_id)
        .await
        .unwrap();
    assert_eq!(detail.access_state, AccessState::Public);
    let versions = test
        .store
        .list_versions(&owner, &committed.artifact_id)
        .await
        .unwrap();
    assert_eq!(versions.versions[0].access_state, AccessState::Public);
}

#[tokio::test]
async fn publishing_requires_the_publish_public_scope() {
    let test = TestStore::new().await;
    let uploader = test
        .seed_principal("owner", &[Scope::Upload, Scope::ReadPrivate, Scope::Delete])
        .await;
    let committed = publish(
        &test.store,
        &uploader,
        "page",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();

    assert_eq!(
        test.store
            .publish_version(&uploader, &committed.version_id, test.now(), None)
            .await
            .unwrap_err(),
        Error::Forbidden
    );
    assert_eq!(
        test.store
            .withdraw_publication(&uploader, &committed.version_id, test.now())
            .await
            .unwrap_err(),
        Error::Forbidden
    );
}

#[tokio::test]
async fn another_namespace_and_unknown_versions_are_not_found() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let stranger = test.seed_principal("stranger", OWNER_SCOPES).await;
    let committed = publish(
        &test.store,
        &owner,
        "page",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();

    assert_eq!(
        test.store
            .publish_version(&stranger, &committed.version_id, test.now(), None)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        test.store
            .withdraw_publication(&stranger, &committed.version_id, test.now())
            .await
            .unwrap_err(),
        Error::NotFound
    );
    let unknown = VersionId::generate().unwrap();
    assert_eq!(
        test.store
            .publish_version(&owner, &unknown, test.now(), None)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        test.store
            .resolve_publication(&PublicationId::generate().unwrap())
            .await
            .unwrap_err(),
        Error::NotFound
    );
}

#[tokio::test]
async fn withdrawal_denies_the_old_identifier_and_republishing_mints_a_new_one() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = publish(
        &test.store,
        &owner,
        "page",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let first = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), None)
        .await
        .unwrap();

    test.store
        .withdraw_publication(&owner, &committed.version_id, test.now())
        .await
        .unwrap();
    // Idempotent.
    test.store
        .withdraw_publication(&owner, &committed.version_id, test.now())
        .await
        .unwrap();
    assert_eq!(
        test.store
            .resolve_publication(&first.publication_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    let detail = test
        .store
        .get_version(&owner, &committed.artifact_id, &committed.version_id)
        .await
        .unwrap();
    assert_eq!(detail.access_state, AccessState::Private);

    let second = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), None)
        .await
        .unwrap();
    assert_ne!(second.publication_id, first.publication_id);
    assert_eq!(
        test.store
            .resolve_publication(&first.publication_id)
            .await
            .unwrap_err(),
        Error::NotFound,
        "a withdrawn identifier must never work again"
    );
    assert!(
        test.store
            .resolve_publication(&second.publication_id)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_tombstone_withdraws_publications_and_denies_public_reads() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = publish(
        &test.store,
        &owner,
        "page",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let publication = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), None)
        .await
        .unwrap();

    test.store
        .tombstone_artifact(&owner, &committed.artifact_id, test.now())
        .await
        .unwrap();
    assert_eq!(
        test.store
            .resolve_publication(&publication.publication_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        test.store
            .publish_version(&owner, &committed.version_id, test.now(), None)
            .await
            .unwrap_err(),
        Error::NotFound,
        "a tombstoned artifact cannot be published again"
    );

    let pool = raw_pool(&test.path()).await;
    let active: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM publications WHERE withdrawn_at IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(active, 0);
}

#[tokio::test]
async fn audit_rows_never_record_the_publication_identifier() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = publish(
        &test.store,
        &owner,
        "page",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let publication = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), None)
        .await
        .unwrap();
    test.store
        .withdraw_publication(&owner, &committed.version_id, test.now())
        .await
        .unwrap();

    let pool = raw_pool(&test.path()).await;
    let rows: Vec<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT action, subject, detail FROM audit_events")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        rows.iter()
            .any(|(action, ..)| action == "version_published")
    );
    assert!(
        rows.iter()
            .any(|(action, ..)| action == "publication_withdrawn")
    );
    for (_, subject, detail) in rows {
        for text in [subject, detail].into_iter().flatten() {
            assert!(
                !text.contains(publication.publication_id.as_str()),
                "an audit row recorded the capability"
            );
        }
    }
}

#[tokio::test]
async fn listing_shows_live_artifacts_in_the_namespace_with_their_publication() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let stranger = test.seed_principal("stranger", OWNER_SCOPES).await;
    let first = publish(
        &test.store,
        &owner,
        "first",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    test.clock.advance(10);
    let second = publish(
        &test.store,
        &owner,
        "second",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    test.clock.advance(10);
    let deleted = publish(
        &test.store,
        &owner,
        "deleted",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    publish(
        &test.store,
        &stranger,
        "theirs",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let publication = test
        .store
        .publish_version(&owner, &first.version_id, test.now(), None)
        .await
        .unwrap();
    test.store
        .tombstone_artifact(&owner, &deleted.artifact_id, test.now())
        .await
        .unwrap();

    let listed = test
        .store
        .list_artifacts(&owner, &Default::default())
        .await
        .unwrap();
    let ids: Vec<_> = listed
        .iter()
        .map(|item| item.entry.artifact_id.clone())
        .collect();
    assert_eq!(
        ids,
        vec![second.artifact_id.clone(), first.artifact_id.clone()]
    );
    assert_eq!(listed[0].entry.access_state, AccessState::Private);
    assert_eq!(listed[0].publication, None);
    assert_eq!(listed[1].entry.access_state, AccessState::Public);
    assert_eq!(
        listed[1].publication,
        Some(etalink_db::ListedPublication {
            publication_id: publication.publication_id,
            title: publication.title,
            expires_at: None,
        })
    );
    assert_eq!(listed[1].entry.latest_version_id, first.version_id);
    assert_eq!(listed[1].entry.version_count, 1);

    let uploader = test.seed_principal("owner", &[Scope::Upload]).await;
    assert_eq!(
        test.store
            .list_artifacts(&uploader, &Default::default())
            .await
            .unwrap_err(),
        Error::Forbidden
    );
}

/// Reserves, stores, and finalizes a new version of an existing artifact.
async fn update(
    test: &TestStore,
    principal: &etalink_core::Principal,
    key: &str,
    artifact_id: &etalink_core::ArtifactId,
) -> Result<etalink_core::FinalizeResponse, Error> {
    let mut request = common::request(vec![declared("index.html", 4)]);
    request.artifact_id = Some(artifact_id.clone());
    let reservation =
        common::reserve_request(&test.store, principal, key, &request, test.now()).await?;
    common::store_all_files(&test.store, principal, &reservation, test.now()).await?;
    test.store
        .finalize_upload(principal, &reservation.upload_id, test.now())
        .await
}

#[tokio::test]
async fn an_artifact_link_follows_the_newest_version() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let first = publish(
        &test.store,
        &owner,
        "v1",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let link = test
        .store
        .publish_artifact(&owner, &first.artifact_id, test.now(), None)
        .await
        .unwrap();
    assert!(link.follows_latest);
    assert_eq!(link.version_id, first.version_id);

    test.clock.advance(5);
    let second = update(&test, &owner, "v2", &first.artifact_id)
        .await
        .unwrap();
    assert_eq!(second.artifact_id, first.artifact_id);
    assert_ne!(second.version_id, first.version_id);

    // Same identifier, newest content.
    let resolved = test
        .store
        .resolve_publication(&link.publication_id)
        .await
        .unwrap();
    assert_eq!(resolved.version.version_id, second.version_id);
    let again = test
        .store
        .publish_artifact(&owner, &first.artifact_id, test.now(), None)
        .await
        .unwrap();
    assert_eq!(again.publication_id, link.publication_id);
    assert_eq!(again.version_id, second.version_id);

    // Only the newest version is public through the artifact link.
    let versions = test
        .store
        .list_versions(&owner, &first.artifact_id)
        .await
        .unwrap();
    assert_eq!(versions.versions[0].version_id, second.version_id);
    assert_eq!(versions.versions[0].access_state, AccessState::Public);
    assert_eq!(versions.versions[1].access_state, AccessState::Private);
    let listed = test
        .store
        .list_artifacts(&owner, &Default::default())
        .await
        .unwrap();
    assert_eq!(
        listed.len(),
        1,
        "an update must not create a second artifact"
    );
    assert_eq!(
        listed[0]
            .publication
            .as_ref()
            .map(|listed| &listed.publication_id),
        Some(&link.publication_id)
    );
    assert_eq!(listed[0].entry.version_count, 2);
}

#[tokio::test]
async fn withdrawing_an_artifact_stops_every_link() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let first = publish(
        &test.store,
        &owner,
        "v1",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let pinned = test
        .store
        .publish_version(&owner, &first.version_id, test.now(), None)
        .await
        .unwrap();
    let link = test
        .store
        .publish_artifact(&owner, &first.artifact_id, test.now(), None)
        .await
        .unwrap();
    assert_ne!(pinned.publication_id, link.publication_id);

    // Withdrawing the pinned link leaves the artifact link alone.
    test.store
        .withdraw_publication(&owner, &first.version_id, test.now())
        .await
        .unwrap();
    assert!(
        test.store
            .resolve_publication(&link.publication_id)
            .await
            .is_ok()
    );
    assert!(
        test.store
            .resolve_publication(&pinned.publication_id)
            .await
            .is_err()
    );

    test.store
        .withdraw_artifact_publications(&owner, &first.artifact_id, test.now())
        .await
        .unwrap();
    test.store
        .withdraw_artifact_publications(&owner, &first.artifact_id, test.now())
        .await
        .unwrap();
    assert_eq!(
        test.store
            .resolve_publication(&link.publication_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    let detail = test
        .store
        .get_artifact(&owner, &first.artifact_id)
        .await
        .unwrap();
    assert_eq!(detail.access_state, AccessState::Private);
}

#[tokio::test]
async fn updates_require_a_live_artifact_in_the_namespace() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let stranger = test.seed_principal("stranger", OWNER_SCOPES).await;
    let first = publish(
        &test.store,
        &owner,
        "v1",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();

    assert_eq!(
        update(&test, &stranger, "theirs", &first.artifact_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    let unknown = etalink_core::ArtifactId::generate().unwrap();
    assert_eq!(
        update(&test, &owner, "unknown", &unknown)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        test.store
            .publish_artifact(&stranger, &first.artifact_id, test.now(), None)
            .await
            .unwrap_err(),
        Error::NotFound
    );

    test.store
        .tombstone_artifact(&owner, &first.artifact_id, test.now())
        .await
        .unwrap();
    assert_eq!(
        update(&test, &owner, "after-delete", &first.artifact_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
}

/// Commits a new version of an existing artifact under a new title.
async fn retitle(
    test: &TestStore,
    principal: &etalink_core::Principal,
    key: &str,
    artifact_id: &etalink_core::ArtifactId,
    title: &str,
) -> etalink_core::FinalizeResponse {
    let mut request = common::request(vec![declared("index.html", 4)]);
    request.artifact_id = Some(artifact_id.clone());
    request.manifest.title = title.to_owned();
    let reservation = common::reserve_request(&test.store, principal, key, &request, test.now())
        .await
        .unwrap();
    common::store_all_files(&test.store, principal, &reservation, test.now())
        .await
        .unwrap();
    test.store
        .finalize_upload(principal, &reservation.upload_id, test.now())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_link_keeps_the_title_it_was_created_with() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;

    // Both links report the title they were created with, so their URLs never
    // change, although the artifact link serves the newest version.
    let linked = commit(&test, &owner, "linked-1", "First title", false).await;
    let pinned = test
        .store
        .publish_version(&owner, &linked.version_id, test.now(), None)
        .await
        .unwrap();
    let link = test
        .store
        .publish_artifact(&owner, &linked.artifact_id, test.now(), None)
        .await
        .unwrap();
    assert_eq!(pinned.title, "First title");
    assert_eq!(link.title, "First title");
    test.clock.advance(5);
    retitle(
        &test,
        &owner,
        "linked-2",
        &linked.artifact_id,
        "Second title",
    )
    .await;
    let link_again = test
        .store
        .publish_artifact(&owner, &linked.artifact_id, test.now(), None)
        .await
        .unwrap();
    let pinned_again = test
        .store
        .publish_version(&owner, &linked.version_id, test.now(), None)
        .await
        .unwrap();
    assert_eq!(link_again.publication_id, link.publication_id);
    assert_eq!(link_again.title, "First title");
    let resolved = test
        .store
        .resolve_publication(&link.publication_id)
        .await
        .unwrap();
    assert_eq!(resolved.version.title, "Second title");
    assert_eq!(resolved.title, "First title");
    assert_eq!(pinned_again.publication_id, pinned.publication_id);
    assert_eq!(pinned_again.title, "First title");

    // An artifact with only a pinned link on an older version lists that
    // version's title, not the newest one.
    test.clock.advance(5);
    let only_pinned = commit(&test, &owner, "pinned-1", "Pinned title", false).await;
    let old_link = test
        .store
        .publish_version(&owner, &only_pinned.version_id, test.now(), None)
        .await
        .unwrap();
    test.clock.advance(5);
    retitle(
        &test,
        &owner,
        "pinned-2",
        &only_pinned.artifact_id,
        "Newer title",
    )
    .await;

    let listed = test
        .store
        .list_artifacts(&owner, &Default::default())
        .await
        .unwrap();
    let find = |artifact_id: &etalink_core::ArtifactId| {
        listed
            .iter()
            .find(|item| &item.entry.artifact_id == artifact_id)
            .unwrap()
    };
    let linked_item = find(&linked.artifact_id);
    assert_eq!(linked_item.entry.title, "Second title");
    assert_eq!(
        linked_item.publication,
        Some(etalink_db::ListedPublication {
            publication_id: link.publication_id,
            title: "First title".to_owned(),
            expires_at: None,
        }),
        "the artifact link is preferred and keeps its creation title"
    );
    let pinned_item = find(&only_pinned.artifact_id);
    assert_eq!(pinned_item.entry.title, "Newer title");
    assert_eq!(
        pinned_item.publication,
        Some(etalink_db::ListedPublication {
            publication_id: old_link.publication_id,
            title: "Pinned title".to_owned(),
            expires_at: None,
        })
    );
}

/// Commits one artifact with the given title and kind.
async fn commit(
    test: &TestStore,
    principal: &etalink_core::Principal,
    key: &str,
    title: &str,
    file_kind: bool,
) -> etalink_core::FinalizeResponse {
    let mut request = if file_kind {
        common::file_request(vec![declared("data.bin", 4)])
    } else {
        common::request(vec![declared("index.html", 4)])
    };
    request.manifest.title = title.to_owned();
    let reservation = common::reserve_request(&test.store, principal, key, &request, test.now())
        .await
        .unwrap();
    common::store_all_files(&test.store, principal, &reservation, test.now())
        .await
        .unwrap();
    test.store
        .finalize_upload(principal, &reservation.upload_id, test.now())
        .await
        .unwrap()
}

#[tokio::test]
async fn listing_filters_by_kind_title_access_and_limit() {
    use etalink_core::{ArtifactKind, ArtifactListQuery};

    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let chart = commit(&test, &owner, "a", "BTC price chart", false).await;
    test.clock.advance(1);
    let report = commit(&test, &owner, "b", "Weekly report 100%", false).await;
    test.clock.advance(1);
    let data = commit(&test, &owner, "c", "raw_data dump", true).await;
    test.store
        .publish_artifact(&owner, &chart.artifact_id, test.now(), None)
        .await
        .unwrap();

    let ids = |listed: Vec<etalink_db::ListedArtifact>| -> Vec<etalink_core::ArtifactId> {
        listed
            .into_iter()
            .map(|item| item.entry.artifact_id)
            .collect()
    };
    let list = |query: ArtifactListQuery| {
        let store = &test.store;
        let owner = &owner;
        async move { store.list_artifacts(owner, &query).await }
    };

    assert_eq!(
        ids(list(ArtifactListQuery {
            kind: Some(ArtifactKind::File),
            ..Default::default()
        })
        .await
        .unwrap()),
        vec![data.artifact_id.clone()]
    );
    // Case-insensitive substring.
    assert_eq!(
        ids(list(ArtifactListQuery {
            q: Some("chart".into()),
            ..Default::default()
        })
        .await
        .unwrap()),
        vec![chart.artifact_id.clone()]
    );
    assert_eq!(
        ids(list(ArtifactListQuery {
            q: Some("WEEKLY".into()),
            ..Default::default()
        })
        .await
        .unwrap()),
        vec![report.artifact_id.clone()]
    );
    // `%` and `_` match literally, not as wildcards.
    assert_eq!(
        ids(list(ArtifactListQuery {
            q: Some("100%".into()),
            ..Default::default()
        })
        .await
        .unwrap()),
        vec![report.artifact_id.clone()]
    );
    assert_eq!(
        ids(list(ArtifactListQuery {
            q: Some("w_data".into()),
            ..Default::default()
        })
        .await
        .unwrap()),
        vec![data.artifact_id.clone()]
    );
    assert!(
        list(ArtifactListQuery {
            q: Some("%".into()),
            kind: Some(ArtifactKind::File),
            ..Default::default()
        })
        .await
        .unwrap()
        .is_empty()
    );
    // Access.
    assert_eq!(
        ids(list(ArtifactListQuery {
            access: Some(AccessState::Public),
            ..Default::default()
        })
        .await
        .unwrap()),
        vec![chart.artifact_id.clone()]
    );
    assert_eq!(
        ids(list(ArtifactListQuery {
            access: Some(AccessState::Private),
            ..Default::default()
        })
        .await
        .unwrap()),
        vec![data.artifact_id.clone(), report.artifact_id.clone()]
    );
    // Filters combine; limit truncates newest first.
    assert!(
        list(ArtifactListQuery {
            kind: Some(ArtifactKind::File),
            access: Some(AccessState::Public),
            ..Default::default()
        })
        .await
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        ids(list(ArtifactListQuery {
            limit: Some(1),
            ..Default::default()
        })
        .await
        .unwrap()),
        vec![data.artifact_id.clone()]
    );

    // Invalid filters are refused.
    for invalid in [
        ArtifactListQuery {
            limit: Some(0),
            ..Default::default()
        },
        ArtifactListQuery {
            limit: Some(101),
            ..Default::default()
        },
        ArtifactListQuery {
            q: Some(String::new()),
            ..Default::default()
        },
        ArtifactListQuery {
            q: Some("a\u{7}b".into()),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            list(invalid).await.unwrap_err(),
            Error::InvalidRequest(_)
        ));
    }
    assert!(
        list(ArtifactListQuery {
            access: Some(AccessState::Link),
            ..Default::default()
        })
        .await
        .unwrap_err()
        .is_unsupported()
    );
}

/// The store clock plus `seconds`.
fn later(test: &TestStore, seconds: i64) -> etalink_core::Timestamp {
    etalink_core::Timestamp::from_unix_seconds(test.now().unix_seconds() + seconds).unwrap()
}

#[tokio::test]
async fn an_expired_link_stops_on_its_expiry_second_everywhere() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = commit(&test, &owner, "page", "Expiring page", false).await;
    let expires_at = later(&test, 10);
    let publication = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), Some(expires_at))
        .await
        .unwrap();
    assert_eq!(publication.expires_at, Some(expires_at));

    test.clock.advance(9);
    assert!(
        test.store
            .resolve_publication(&publication.publication_id)
            .await
            .is_ok()
    );
    let listed = test
        .store
        .list_artifacts(&owner, &Default::default())
        .await
        .unwrap();
    assert_eq!(
        listed[0].publication.as_ref().unwrap().expires_at,
        Some(expires_at)
    );
    assert_eq!(listed[0].entry.expires_at, Some(expires_at));

    test.clock.advance(1);
    assert_eq!(
        test.store
            .resolve_publication(&publication.publication_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    let listed = test
        .store
        .list_artifacts(&owner, &Default::default())
        .await
        .unwrap();
    assert_eq!(listed[0].publication, None);
    assert_eq!(listed[0].entry.access_state, AccessState::Private);
    assert_eq!(listed[0].entry.expires_at, None);
    let public_only = etalink_core::ArtifactListQuery {
        access: Some(AccessState::Public),
        ..Default::default()
    };
    assert!(
        test.store
            .list_artifacts(&owner, &public_only)
            .await
            .unwrap()
            .is_empty()
    );
    let detail = test
        .store
        .get_artifact(&owner, &committed.artifact_id)
        .await
        .unwrap();
    assert_eq!(detail.access_state, AccessState::Private);
    let version = test
        .store
        .get_version(&owner, &committed.artifact_id, &committed.version_id)
        .await
        .unwrap();
    assert_eq!(version.access_state, AccessState::Private);
    let versions = test
        .store
        .list_versions(&owner, &committed.artifact_id)
        .await
        .unwrap();
    assert_eq!(versions.versions[0].access_state, AccessState::Private);
}

#[tokio::test]
async fn publishing_after_expiry_mints_a_new_link_and_records_the_old_one() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = commit(&test, &owner, "page", "Page", false).await;
    let first = test
        .store
        .publish_version(
            &owner,
            &committed.version_id,
            test.now(),
            Some(later(&test, 5)),
        )
        .await
        .unwrap();
    test.clock.advance(60);

    let second = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), None)
        .await
        .unwrap();
    assert_ne!(second.publication_id, first.publication_id);
    assert_eq!(second.expires_at, None);
    assert!(
        test.store
            .resolve_publication(&first.publication_id)
            .await
            .is_err()
    );
    assert!(
        test.store
            .resolve_publication(&second.publication_id)
            .await
            .is_ok()
    );

    // The expired row is withdrawn at its expiry, not at the later publish.
    let pool = raw_pool(&test.path()).await;
    let (withdrawn_at, expires_at): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT withdrawn_at, expires_at FROM publications WHERE publication_id = ?",
    )
    .bind(first.publication_id.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(withdrawn_at, expires_at);
    let expired: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT subject, detail FROM audit_events WHERE action = 'publications_expired'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        expired,
        vec![(
            Some(committed.artifact_id.as_str().to_owned()),
            Some("count=1".to_owned())
        )]
    );
    let audit_text: Vec<String> = sqlx::query_scalar(
        "SELECT COALESCE(subject, '') || COALESCE(detail, '') FROM audit_events",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for text in audit_text {
        assert!(!text.contains(first.publication_id.as_str()), "{text}");
    }
}

#[tokio::test]
async fn an_active_link_keeps_its_url_and_replaces_only_a_requested_expiry() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let first = commit(&test, &owner, "v1", "Report", false).await;
    let initial = later(&test, 100);
    let link = test
        .store
        .publish_artifact(&owner, &first.artifact_id, test.now(), Some(initial))
        .await
        .unwrap();

    // No expiry in the request: the link keeps the one it has.
    let kept = test
        .store
        .publish_artifact(&owner, &first.artifact_id, test.now(), None)
        .await
        .unwrap();
    assert_eq!(kept.publication_id, link.publication_id);
    assert_eq!(kept.expires_at, Some(initial));

    // A new expiry replaces it, in either direction, on the same URL.
    let extended = later(&test, 1_000);
    let longer = test
        .store
        .publish_artifact(&owner, &first.artifact_id, test.now(), Some(extended))
        .await
        .unwrap();
    assert_eq!(longer.publication_id, link.publication_id);
    assert_eq!(longer.expires_at, Some(extended));
    test.clock.advance(200);
    assert!(
        test.store
            .resolve_publication(&link.publication_id)
            .await
            .is_ok()
    );

    // A new version does not change the link's expiry.
    let second = retitle(&test, &owner, "v2", &first.artifact_id, "Report v2").await;
    let resolved = test
        .store
        .resolve_publication(&link.publication_id)
        .await
        .unwrap();
    assert_eq!(resolved.version.version_id, second.version_id);

    let shortened = later(&test, 5);
    let shorter = test
        .store
        .publish_artifact(&owner, &first.artifact_id, test.now(), Some(shortened))
        .await
        .unwrap();
    assert_eq!(shorter.publication_id, link.publication_id);
    assert_eq!(shorter.expires_at, Some(shortened));
    test.clock.advance(5);
    assert!(
        test.store
            .resolve_publication(&link.publication_id)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_expiry_that_is_not_in_the_future_is_refused() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = commit(&test, &owner, "page", "Page", false).await;
    for expires_at in [test.now(), later(&test, -1)] {
        assert!(matches!(
            test.store
                .publish_version(&owner, &committed.version_id, test.now(), Some(expires_at))
                .await
                .unwrap_err(),
            Error::InvalidRequest(_)
        ));
        assert!(matches!(
            test.store
                .publish_artifact(&owner, &committed.artifact_id, test.now(), Some(expires_at))
                .await
                .unwrap_err(),
            Error::InvalidRequest(_)
        ));
    }
    let pool = raw_pool(&test.path()).await;
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM publications")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn withdrawing_and_deleting_after_expiry_succeed() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = commit(&test, &owner, "page", "Page", false).await;
    test.store
        .publish_version(
            &owner,
            &committed.version_id,
            test.now(),
            Some(later(&test, 5)),
        )
        .await
        .unwrap();
    test.store
        .publish_artifact(
            &owner,
            &committed.artifact_id,
            test.now(),
            Some(later(&test, 5)),
        )
        .await
        .unwrap();
    test.clock.advance(10);

    test.store
        .withdraw_publication(&owner, &committed.version_id, test.now())
        .await
        .unwrap();
    test.store
        .withdraw_artifact_publications(&owner, &committed.artifact_id, test.now())
        .await
        .unwrap();
    test.store
        .tombstone_artifact(&owner, &committed.artifact_id, test.now())
        .await
        .unwrap();

    let pool = raw_pool(&test.path()).await;
    let rows: Vec<(Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT withdrawn_at, expires_at FROM publications")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows.len(), 2);
    for (withdrawn_at, expires_at) in rows {
        assert_eq!(
            withdrawn_at, expires_at,
            "recorded at expiry, not at withdrawal"
        );
    }
}

#[tokio::test]
async fn a_request_stamped_before_an_expiry_cannot_revive_the_link() {
    // A request reads the time, then waits for the write lock. If the link
    // expires meanwhile, the write must see it expired, as reads already do.
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = commit(&test, &owner, "page", "Page", false).await;
    let start = test.now().unix_seconds();
    let at = |seconds: i64| etalink_core::Timestamp::from_unix_seconds(start + seconds).unwrap();
    let link = test
        .store
        .publish_artifact(&owner, &committed.artifact_id, at(0), Some(at(10)))
        .await
        .unwrap();
    let pinned = test
        .store
        .publish_version(&owner, &committed.version_id, at(0), Some(at(10)))
        .await
        .unwrap();

    // The store clock is past the expiry; the requests carry a stale stamp.
    test.clock.advance(12);
    let relinked = test
        .store
        .publish_artifact(&owner, &committed.artifact_id, at(9), Some(at(100)))
        .await
        .unwrap();
    assert_ne!(relinked.publication_id, link.publication_id);
    let repinned = test
        .store
        .publish_version(&owner, &committed.version_id, at(9), Some(at(100)))
        .await
        .unwrap();
    assert_ne!(repinned.publication_id, pinned.publication_id);
    for expired in [&link.publication_id, &pinned.publication_id] {
        assert_eq!(
            test.store.resolve_publication(expired).await.unwrap_err(),
            Error::NotFound
        );
    }

    // An expiry that has passed by the time the lock is held is refused.
    assert!(matches!(
        test.store
            .publish_artifact(&owner, &committed.artifact_id, at(9), Some(at(11)))
            .await
            .unwrap_err(),
        Error::InvalidRequest(_)
    ));
}
