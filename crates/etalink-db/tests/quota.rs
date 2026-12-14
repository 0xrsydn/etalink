//! The per-credential cumulative byte quota.
//!
//! A credential's quota bounds the sum of the declared bytes of its pending
//! reservations and the committed bytes of its live versions. Admission is
//! decided in the same transaction that records the reservation, so two
//! concurrent reservations cannot both slip past the bound, and every way a
//! reservation or a version is released frees the bytes again.

mod common;

use common::{TestStore, declared, small_limits, timestamp};
use etalink_core::{ErrorCode, Scope};
use etalink_db::MetadataStore;

/// The smallest quota the tests can exhaust with the small limits.
const QUOTA: u64 = 100;

#[tokio::test]
async fn admission_is_bounded_by_the_credential_byte_quota() {
    let test = TestStore::with_limits(small_limits()).await;
    let first = test
        .seed_quota_principal("owner-b", &[Scope::Upload], QUOTA)
        .await;
    let other = test.seed_principal("owner-b", &[Scope::Upload]).await;

    // 60 bytes reserved against a 100-byte quota.
    let held = common::reserve_file(
        &test.store,
        &first,
        "quota-1",
        vec![declared("a.bin", 60)],
        test.now(),
    )
    .await
    .unwrap();
    assert_eq!(held.declared_bytes, 60);

    // A second reservation that would exceed the quota is refused, and it
    // creates nothing: the refusal happens in the reservation transaction.
    assert_eq!(
        common::reserve_file(
            &test.store,
            &first,
            "quota-2",
            vec![declared("b.bin", 41)],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::LimitExceeded
    );
    // The bound is inclusive: exactly the remaining 40 bytes is admitted.
    let exact = common::reserve_file(
        &test.store,
        &first,
        "quota-3",
        vec![declared("c.bin", 40)],
        test.now(),
    )
    .await
    .unwrap();
    assert_eq!(exact.declared_bytes, 40);
    assert_eq!(
        common::reserve_file(
            &test.store,
            &first,
            "quota-4",
            vec![declared("d.bin", 1)],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::LimitExceeded
    );

    // The quota is per credential: a credential without one is unaffected.
    assert!(
        common::reserve_file(
            &test.store,
            &other,
            "quota-other",
            vec![declared("e.bin", 60)],
            test.now()
        )
        .await
        .is_ok()
    );

    // Aborting releases the reserved bytes without touching a committed version.
    test.store
        .abort_upload(&first, &held.upload_id, test.now())
        .await
        .unwrap();
    assert!(
        common::reserve_file(
            &test.store,
            &first,
            "quota-5",
            vec![declared("f.bin", 50)],
            test.now()
        )
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn finalization_retains_bytes_and_release_returns_them() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test
        .seed_quota_principal(
            "owner-b",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
            QUOTA,
        )
        .await;

    // A committed 60-byte version retains its bytes...
    let published = common::publish_file(
        &test.store,
        &principal,
        "quota-retain",
        vec![declared("a.bin", 60)],
        test.now(),
    )
    .await
    .expect("the bundle commits");
    // ...so only the remaining 40 bytes can be reserved.
    assert_eq!(
        common::reserve_file(
            &test.store,
            &principal,
            "quota-retain-2",
            vec![declared("b.bin", 41)],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::LimitExceeded
    );
    let reserved = common::reserve_file(
        &test.store,
        &principal,
        "quota-retain-3",
        vec![declared("c.bin", 40)],
        test.now(),
    )
    .await
    .unwrap();

    // Expiry releases a reservation with no explicit action: the next admission
    // sweeps it, so the bytes are available again.
    test.clock.set(common::NOW + 61);
    let after_expiry = common::reserve_file(
        &test.store,
        &principal,
        "quota-expired-1",
        vec![declared("d.bin", 40)],
        test.now(),
    )
    .await
    .expect("expiry released the abandoned reservation");
    test.store
        .abort_upload(&principal, &after_expiry.upload_id, test.now())
        .await
        .unwrap();
    test.store
        .abort_upload(&principal, &reserved.upload_id, test.now())
        .await
        .unwrap();

    // The retained bytes are still charged; tombstoning the artifact releases
    // them, because the objects are on their way out.
    assert_eq!(
        common::reserve_file(
            &test.store,
            &principal,
            "quota-retained",
            vec![declared("e.bin", 41)],
            test.now()
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::LimitExceeded
    );
    test.store
        .tombstone_artifact(&principal, &published.artifact_id, test.now())
        .await
        .unwrap();
    let full = common::reserve_file(
        &test.store,
        &principal,
        "quota-after-tombstone",
        vec![declared("f.bin", QUOTA)],
        test.now(),
    )
    .await
    .expect("the tombstone released the retained bytes");
    assert_eq!(full.declared_bytes, QUOTA);
}

#[tokio::test]
async fn concurrent_admissions_cannot_exceed_the_quota() {
    let test = TestStore::with_limits(small_limits()).await;
    let principal = test
        .seed_quota_principal("owner-b", &[Scope::Upload], QUOTA)
        .await;
    let second = test.second_handle().await;

    // Two reservations of 60 bytes race for a 100-byte quota, each on its own
    // connection: at most one may commit, because admission and insertion share
    // one write transaction.
    let (one, two) = tokio::join!(
        common::reserve_file(
            &test.store,
            &principal,
            "quota-race-1",
            vec![declared("a.bin", 60)],
            timestamp(common::NOW)
        ),
        common::reserve_file(
            &second,
            &principal,
            "quota-race-2",
            vec![declared("b.bin", 60)],
            timestamp(common::NOW)
        ),
    );
    let admitted = usize::from(one.is_ok()) + usize::from(two.is_ok());
    assert_eq!(admitted, 1, "{one:?} / {two:?}");
    let refused = one.err().or_else(|| two.err()).expect("one was refused");
    assert_eq!(
        refused.code(),
        ErrorCode::LimitExceeded,
        "the loser must be refused by the quota, not by a race artifact: {refused}"
    );

    // The racing credential's accounting still sums to at most the quota.
    let pool = common::raw_pool(&test.path()).await;
    let reserved: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(f.declared_size_bytes), 0) FROM upload_files f \
         JOIN uploads u ON u.upload_id = f.upload_id \
         WHERE u.state = 'pending'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        reserved <= QUOTA as i64,
        "reserved {reserved} exceeds {QUOTA}"
    );
}

#[tokio::test]
async fn a_credential_without_a_quota_is_unbounded_but_explicit() {
    let test = TestStore::with_limits(small_limits()).await;
    let (credential_id, secret) = test.seed("owner-b", &[Scope::Upload], None).await;
    let principal = test.store.authenticate(&secret).await.unwrap();

    // No quota is recorded for this credential, so reservations are bounded only
    // by the per-upload and concurrency limits. This test states that default
    // explicitly, so replacing it with a finite default stays a decision.
    let pool = common::raw_pool(&test.path()).await;
    let quota: Option<i64> =
        sqlx::query_scalar("SELECT max_total_bytes FROM credentials WHERE credential_id = ?")
            .bind(credential_id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(quota, None);

    for (index, key) in ["unbounded-1", "unbounded-2"].iter().enumerate() {
        common::reserve_file(
            &test.store,
            &principal,
            key,
            vec![declared(&format!("a{index}.bin"), 20)],
            test.now(),
        )
        .await
        .expect("a credential without a quota is admitted");
    }

    // A zero quota could never admit an upload, so provisioning refuses it.
    let contradiction = test
        .store
        .insert_credential(
            &common::namespace("owner-b"),
            &[Scope::Upload],
            None,
            Some(0),
            &etalink_db::generate_credential_secret().unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(contradiction.code(), ErrorCode::InvalidRequest);
}
