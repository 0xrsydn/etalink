//! View counts: daily rows, totals, namespace scoping, and removal with the
//! artifact's tombstone.

mod common;

use common::{TestStore, declared, publish, raw_pool};
use etalink_core::{ErrorCode, Principal, PublicationId, Scope, Timestamp};
use etalink_db::{MetadataStore, ViewTally};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

const DAY: i64 = 86_400;

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_unix_seconds(seconds).unwrap()
}

fn tally(
    publication_id: &PublicationId,
    day: i64,
    counts: (u64, u64, u64),
    last: Option<i64>,
) -> ViewTally {
    ViewTally {
        publication_id: publication_id.clone(),
        day: at(day),
        views: counts.0,
        visitors: counts.1,
        previews: counts.2,
        last_viewed_at: last.map(at),
    }
}

/// Commits one artifact and publishes it; returns its artifact and
/// publication identifiers.
async fn published(
    test: &TestStore,
    owner: &Principal,
    key: &str,
) -> (etalink_core::ArtifactId, PublicationId) {
    let committed = publish(
        &test.store,
        owner,
        key,
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let publication = test
        .store
        .publish_artifact(owner, &committed.artifact_id, test.now(), None)
        .await
        .unwrap();
    (committed.artifact_id, publication.publication_id)
}

async fn stored_rows(test: &TestStore) -> i64 {
    let pool = raw_pool(&test.path()).await;
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM publication_views")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    rows
}

#[tokio::test]
async fn tallies_add_up_per_day_and_report_newest_first() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let (artifact_id, publication_id) = published(&test, &owner, "k1").await;
    let day = test.now().unix_seconds().div_euclid(DAY) * DAY;

    test.store
        .record_publication_views(&[
            tally(&publication_id, day - DAY, (2, 2, 1), Some(day - 10)),
            tally(&publication_id, day, (3, 2, 0), Some(day + 50)),
        ])
        .await
        .unwrap();
    // A second batch for the same day adds to the row; an older last view
    // does not replace a newer one, and a preview-only batch keeps it.
    test.store
        .record_publication_views(&[
            tally(&publication_id, day, (1, 1, 4), Some(day + 20)),
            tally(&publication_id, day, (0, 0, 1), None),
        ])
        .await
        .unwrap();

    let views = test
        .store
        .artifact_views(&owner, &artifact_id)
        .await
        .unwrap();
    assert_eq!(views.totals.views, 6);
    assert_eq!(views.totals.visitors, 5);
    assert_eq!(views.totals.previews, 6);
    assert_eq!(views.totals.last_viewed_at, Some(at(day + 50)));
    let days: Vec<(i64, u64, u64, u64)> = views
        .days
        .iter()
        .map(|row| {
            (
                row.day.unix_seconds(),
                row.views,
                row.visitors,
                row.previews,
            )
        })
        .collect();
    assert_eq!(days, vec![(day, 4, 3, 5), (day - DAY, 2, 2, 1)]);

    let totals = test
        .store
        .artifact_view_totals(&owner, std::slice::from_ref(&artifact_id))
        .await
        .unwrap();
    assert_eq!(totals, vec![(artifact_id, views.totals)]);
}

#[tokio::test]
async fn an_artifact_without_views_reports_zero() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let (artifact_id, _) = published(&test, &owner, "k1").await;
    let views = test
        .store
        .artifact_views(&owner, &artifact_id)
        .await
        .unwrap();
    assert_eq!(views.totals, etalink_core::ViewTotals::default());
    assert!(views.days.is_empty());
    assert!(
        test.store
            .artifact_view_totals(&owner, &[artifact_id])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn another_namespace_sees_nothing() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let other = test.seed_principal("other", OWNER_SCOPES).await;
    let reader = test.seed_principal("reader", &[Scope::Upload]).await;
    let (artifact_id, publication_id) = published(&test, &owner, "k1").await;
    let day = test.now().unix_seconds().div_euclid(DAY) * DAY;
    test.store
        .record_publication_views(&[tally(&publication_id, day, (1, 1, 0), Some(day))])
        .await
        .unwrap();

    let error = test
        .store
        .artifact_views(&other, &artifact_id)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotFound);
    assert!(
        test.store
            .artifact_view_totals(&other, std::slice::from_ref(&artifact_id))
            .await
            .unwrap()
            .is_empty()
    );
    let error = test
        .store
        .artifact_views(&reader, &artifact_id)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Forbidden);
}

#[tokio::test]
async fn a_day_that_is_not_midnight_adds_nothing() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let (_, publication_id) = published(&test, &owner, "k1").await;
    let day = test.now().unix_seconds().div_euclid(DAY) * DAY;
    let error = test
        .store
        .record_publication_views(&[
            tally(&publication_id, day, (1, 1, 0), None),
            tally(&publication_id, day + 1, (1, 1, 0), None),
        ])
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Internal);
    assert_eq!(stored_rows(&test).await, 0);
}

#[tokio::test]
async fn deleting_the_artifact_removes_its_rows_and_refuses_late_ones() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let (artifact_id, publication_id) = published(&test, &owner, "k1").await;
    let (_, kept_publication) = published(&test, &owner, "k2").await;
    let day = test.now().unix_seconds().div_euclid(DAY) * DAY;
    test.store
        .record_publication_views(&[
            tally(&publication_id, day, (2, 1, 0), Some(day)),
            tally(&kept_publication, day, (1, 1, 0), Some(day)),
        ])
        .await
        .unwrap();
    assert_eq!(stored_rows(&test).await, 2);

    test.store
        .tombstone_artifact(&owner, &artifact_id, test.now())
        .await
        .unwrap();
    assert_eq!(stored_rows(&test).await, 1);

    // A batch that was in flight during the deletion does not bring it back.
    test.store
        .record_publication_views(&[tally(&publication_id, day, (1, 1, 0), Some(day))])
        .await
        .unwrap();
    assert_eq!(stored_rows(&test).await, 1);

    // Neither does an unknown publication.
    let unknown = PublicationId::generate().unwrap();
    test.store
        .record_publication_views(&[tally(&unknown, day, (1, 1, 0), None)])
        .await
        .unwrap();
    assert_eq!(stored_rows(&test).await, 1);
}

#[tokio::test]
async fn a_scheduled_deletion_removes_the_rows_with_its_tombstone() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let (artifact_id, publication_id) = published(&test, &owner, "k1").await;
    let day = test.now().unix_seconds().div_euclid(DAY) * DAY;
    test.store
        .record_publication_views(&[tally(&publication_id, day, (2, 1, 0), Some(day))])
        .await
        .unwrap();
    let delete_after = at(test.now().unix_seconds() + 60);
    test.store
        .set_retention(&owner, &artifact_id, Some(delete_after), test.now())
        .await
        .unwrap();
    test.clock.advance(120);
    let recorded = test
        .store
        .tombstone_overdue_artifacts(test.now(), 10)
        .await
        .unwrap();
    assert_eq!(recorded, 1);
    assert_eq!(stored_rows(&test).await, 0);
}

#[tokio::test]
async fn a_withdrawal_keeps_the_history() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let (artifact_id, publication_id) = published(&test, &owner, "k1").await;
    let day = test.now().unix_seconds().div_euclid(DAY) * DAY;
    test.store
        .record_publication_views(&[tally(&publication_id, day, (2, 1, 0), Some(day))])
        .await
        .unwrap();
    test.store
        .withdraw_artifact_publications(&owner, &artifact_id, test.now())
        .await
        .unwrap();
    let views = test
        .store
        .artifact_views(&owner, &artifact_id)
        .await
        .unwrap();
    assert_eq!(views.totals.views, 2);
}
