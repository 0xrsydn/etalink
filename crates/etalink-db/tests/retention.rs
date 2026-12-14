//! Scheduled deletion at the store boundary: the schedule itself, and the
//! cleanup step that turns passed schedules into tombstones.

mod common;

use etalink_core::{Error, Scope, Timestamp};

use common::{TestStore, declared, publish, raw_pool};
use etalink_db::MetadataStore;

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

fn at(test: &TestStore, seconds: i64) -> Timestamp {
    Timestamp::from_unix_seconds(test.now().unix_seconds() + seconds).unwrap()
}

#[tokio::test]
async fn a_schedule_must_lie_in_the_future() {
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
    for when in [test.now(), at(&test, -1)] {
        assert!(matches!(
            test.store
                .set_retention(&owner, &committed.artifact_id, Some(when), test.now())
                .await
                .unwrap_err(),
            Error::InvalidRequest(_)
        ));
    }
    let pool = raw_pool(&test.path()).await;
    let stored: Option<i64> = sqlx::query_scalar("SELECT delete_after FROM artifacts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, None);
}

#[tokio::test]
async fn cleanup_tombstones_passed_schedules_oldest_first_within_the_limit() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let mut artifacts = Vec::new();
    for key in ["first", "second", "third", "kept"] {
        let committed = publish(
            &test.store,
            &owner,
            key,
            vec![declared("index.html", 4)],
            test.now(),
        )
        .await
        .unwrap();
        artifacts.push(committed);
    }
    // Deletions at +30, +10, +20 (so "second" is the oldest); "kept" at +1000.
    for (committed, seconds) in artifacts.iter().zip([30, 10, 20, 1_000]) {
        test.store
            .set_retention(
                &owner,
                &committed.artifact_id,
                Some(at(&test, seconds)),
                test.now(),
            )
            .await
            .unwrap();
    }
    // "first" has a link that expires before its deletion, "third" one without
    // an expiry.
    test.store
        .publish_artifact(
            &owner,
            &artifacts[0].artifact_id,
            test.now(),
            Some(at(&test, 5)),
        )
        .await
        .unwrap();
    test.store
        .publish_artifact(&owner, &artifacts[2].artifact_id, test.now(), None)
        .await
        .unwrap();
    let start = test.now().unix_seconds();

    test.clock.advance(100);
    assert_eq!(
        test.store
            .tombstone_overdue_artifacts(test.now(), 2)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        test.store
            .tombstone_overdue_artifacts(test.now(), 2)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        test.store
            .tombstone_overdue_artifacts(test.now(), 2)
            .await
            .unwrap(),
        0
    );

    let pool = raw_pool(&test.path()).await;
    let tombstones: Vec<(String, i64)> =
        sqlx::query_as("SELECT artifact_id, deleted_at FROM tombstones ORDER BY deleted_at")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        tombstones,
        vec![
            (artifacts[1].artifact_id.as_str().to_owned(), start + 10),
            (artifacts[2].artifact_id.as_str().to_owned(), start + 20),
            (artifacts[0].artifact_id.as_str().to_owned(), start + 30),
        ],
        "oldest schedule first, each recorded at its scheduled time"
    );
    // Each link is recorded as stopped when it stopped: at its own expiry when
    // that came first, otherwise at the deletion.
    let withdrawn: Vec<(String, Option<i64>)> =
        sqlx::query_as("SELECT artifact_id, withdrawn_at FROM publications ORDER BY artifact_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    for (artifact_id, withdrawn_at) in withdrawn {
        let expected = if artifact_id == artifacts[0].artifact_id.as_str() {
            start + 5
        } else {
            start + 20
        };
        assert_eq!(withdrawn_at, Some(expected), "{artifact_id}");
    }
    let audit: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT actor_credential_id, subject FROM audit_events \
         WHERE action = 'artifact_retention_elapsed'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audit.len(), 3);
    assert!(audit.iter().all(|(actor, _)| actor.is_none()), "{audit:?}");

    // The tombstones hand the objects to the existing cleanup, and the kept
    // artifact is untouched.
    let candidates = test.store.tombstone_cleanup_eligible(10).await.unwrap();
    assert_eq!(candidates.len(), 3);
    assert!(
        test.store
            .get_artifact(&owner, &artifacts[3].artifact_id)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn scheduling_needs_the_delete_scope_and_the_namespace() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let publisher = test
        .seed_principal(
            "owner",
            &[Scope::Upload, Scope::ReadPrivate, Scope::PublishPublic],
        )
        .await;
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
    let when = Some(at(&test, 60));
    assert_eq!(
        test.store
            .set_retention(&publisher, &committed.artifact_id, when, test.now())
            .await
            .unwrap_err(),
        Error::Forbidden
    );
    for schedule in [when, None] {
        assert_eq!(
            test.store
                .set_retention(&stranger, &committed.artifact_id, schedule, test.now())
                .await
                .unwrap_err(),
            Error::NotFound
        );
    }
}

#[tokio::test]
async fn a_passed_schedule_releases_quota_on_its_second() {
    let test = TestStore::new().await;
    let owner = test.seed_quota_principal("owner", OWNER_SCOPES, 4).await;
    let committed = publish(
        &test.store,
        &owner,
        "full",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let blocked = publish(
        &test.store,
        &owner,
        "blocked",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(blocked, Error::LimitExceeded(_)), "{blocked:?}");

    test.store
        .set_retention(
            &owner,
            &committed.artifact_id,
            Some(at(&test, 10)),
            test.now(),
        )
        .await
        .unwrap();
    test.clock.advance(9);
    assert!(matches!(
        publish(
            &test.store,
            &owner,
            "still-blocked",
            vec![declared("index.html", 4)],
            test.now(),
        )
        .await
        .unwrap_err(),
        Error::LimitExceeded(_)
    ));
    // On the scheduled second the bytes are released, before any cleanup.
    test.clock.advance(1);
    publish(
        &test.store,
        &owner,
        "admitted",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
}
