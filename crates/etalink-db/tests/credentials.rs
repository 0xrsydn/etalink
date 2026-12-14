//! Credential provisioning, authentication, scopes, and secret storage.

mod common;

use std::path::Path;

use etalink_core::{ArtifactId, CredentialSecret, ErrorCode, FileId, Scope, VersionId};
use etalink_db::BeginUpload;

use common::{
    NOW, TestStore, declared, digest, namespace, raw_pool, request, timestamp, upload_id,
};
use etalink_db::MetadataStore;

/// Every scoped operation, attempted with one principal.
///
/// The operations use identifiers that no test seeds, so a scope failure is the
/// only reason they can be refused: a missing scope is decided before any
/// resource is looked up.
async fn operation_codes(
    store: &etalink_db::SqliteMetadataStore,
    principal: &etalink_core::Principal,
    now: etalink_core::Timestamp,
) -> Vec<(&'static str, ErrorCode)> {
    let upload = upload_id("1");
    let artifact = ArtifactId::parse("art_00000000000000000000000000000001").unwrap();
    let version = VersionId::parse("ver_00000000000000000000000000000001").unwrap();
    let file = FileId::parse("fl_00000000000000000000000000000001").unwrap();
    let key = etalink_core::IdempotencyKey::parse("scope-probe").unwrap();
    let body = request(vec![declared("index.html", 10)]);

    let mut codes = Vec::new();
    codes.push((
        "begin_upload",
        store
            .begin_upload(BeginUpload {
                principal,
                idempotency_key: &key,
                request: &body,
                now,
            })
            .await
            .unwrap_err()
            .code(),
    ));
    codes.push((
        "get_upload",
        store
            .get_upload(principal, &upload)
            .await
            .unwrap_err()
            .code(),
    ));
    codes.push((
        "record_stored_file",
        store
            .record_stored_file(
                principal,
                &upload,
                &file,
                1,
                digest(1),
                &etalink_core::MediaType::parse("text/html").unwrap(),
                now,
            )
            .await
            .unwrap_err()
            .code(),
    ));
    codes.push((
        "prepare_stored_file",
        store
            .prepare_stored_file(
                principal,
                &upload,
                &file,
                &etalink_core::MediaType::parse("text/html").unwrap(),
                now,
            )
            .await
            .unwrap_err()
            .code(),
    ));
    codes.push((
        "finalize_upload",
        store
            .finalize_upload(principal, &upload, now)
            .await
            .unwrap_err()
            .code(),
    ));
    codes.push((
        "get_artifact",
        store
            .get_artifact(principal, &artifact)
            .await
            .unwrap_err()
            .code(),
    ));
    codes.push((
        "list_versions",
        store
            .list_versions(principal, &artifact)
            .await
            .unwrap_err()
            .code(),
    ));
    codes.push((
        "get_version",
        store
            .get_version(principal, &artifact, &version)
            .await
            .unwrap_err()
            .code(),
    ));
    codes.push((
        "tombstone_artifact",
        store
            .tombstone_artifact(principal, &artifact, now)
            .await
            .unwrap_err()
            .code(),
    ));
    codes
}

fn file_bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_default()
}

fn contains_text(haystack: &[u8], needle: &str) -> bool {
    let needle = needle.as_bytes();
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

#[tokio::test]
async fn a_seeded_credential_authenticates_with_its_namespace_and_scopes() {
    let test = TestStore::new().await;
    let (credential_id, secret) = test
        .seed("owner-b", &[Scope::ReadPrivate, Scope::Upload], None)
        .await;

    let principal = test.store.authenticate(&secret).await.unwrap();
    assert_eq!(principal.credential_id, credential_id);
    assert_eq!(principal.namespace, namespace("owner-b"));
    assert!(principal.has_scope(Scope::Upload));
    assert!(principal.has_scope(Scope::ReadPrivate));
    assert!(!principal.has_scope(Scope::Delete));
    assert_eq!(principal.scopes.len(), 2);
}

#[tokio::test]
async fn unknown_expired_and_revoked_credentials_are_indistinguishable() {
    let test = TestStore::new().await;
    let (credential_id, secret) = test.seed("owner-b", &[Scope::Upload], None).await;

    // Unknown secret.
    let unknown = CredentialSecret::new("a".repeat(64)).unwrap();
    assert_eq!(
        test.store.authenticate(&unknown).await.unwrap_err(),
        etalink_core::Error::Unauthorized
    );
    // A short value and an empty value are refused by the type itself.
    assert!(CredentialSecret::new("").is_err());

    // Expired credential: expiry is inclusive, so the credential is dead at the
    // instant it expires.
    let (_, expiring_secret) = test
        .seed("owner-b", &[Scope::Upload], Some(timestamp(NOW + 60)))
        .await;
    assert!(test.store.authenticate(&expiring_secret).await.is_ok());
    test.clock.set(NOW + 59);
    assert!(test.store.authenticate(&expiring_secret).await.is_ok());
    test.clock.set(NOW + 60);
    assert_eq!(
        test.store.authenticate(&expiring_secret).await.unwrap_err(),
        etalink_core::Error::Unauthorized
    );
    test.clock.set(NOW);

    // Revoked credential: revoked after a previous successful authentication,
    // and every scoped operation re-checks the stored state.
    let principal = test.store.authenticate(&secret).await.unwrap();
    let reservation = common::reserve(
        &test.store,
        &principal,
        "before-revocation",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    test.store
        .revoke_credential(&credential_id, test.now())
        .await
        .unwrap();
    assert_eq!(
        test.store.authenticate(&secret).await.unwrap_err(),
        etalink_core::Error::Unauthorized
    );
    // The stale principal from before the revocation must not act either.
    let artifact_id = reservation.artifact_id.clone();
    assert_eq!(
        test.store
            .get_upload(&principal, &reservation.upload_id)
            .await
            .unwrap_err(),
        etalink_core::Error::Unauthorized
    );
    assert_eq!(
        test.store
            .get_artifact(&principal, &artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::Unauthorized
    );
    assert_eq!(
        test.store
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap_err(),
        etalink_core::Error::Unauthorized
    );
    // Repeating the revocation keeps the first revocation time.
    test.store
        .revoke_credential(&credential_id, timestamp(NOW + 500))
        .await
        .unwrap();
    let pool = raw_pool(&test.path()).await;
    let revoked_at: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM credentials WHERE credential_id = ?")
            .bind(credential_id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(revoked_at, Some(NOW));
    assert_eq!(
        test.store
            .revoke_credential(
                &etalink_core::CredentialId::parse("cred_00000000000000000000000000000009")
                    .unwrap(),
                test.now()
            )
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
}

#[tokio::test]
async fn provisioning_refuses_weak_or_contradictory_input() {
    let test = TestStore::new().await;
    let strong = etalink_db::generate_credential_secret().unwrap();

    // A guessable secret is refused instead of being registered.
    let weak = CredentialSecret::new("test-secret").unwrap();
    assert_eq!(
        test.store
            .insert_credential(&namespace("owner-b"), &[Scope::Upload], None, None, &weak)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );
    // No scopes, duplicate scopes, and an expiry that is already past.
    assert_eq!(
        test.store
            .insert_credential(&namespace("owner-b"), &[], None, None, &strong)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        test.store
            .insert_credential(
                &namespace("owner-b"),
                &[Scope::Upload, Scope::Upload],
                None,
                None,
                &strong
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        test.store
            .insert_credential(
                &namespace("owner-b"),
                &[Scope::Upload],
                Some(test.now()),
                None,
                &strong
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );

    // The same secret registered twice is a conflict, not a second credential:
    // authentication must resolve to exactly one credential.
    test.store
        .insert_credential(&namespace("owner-b"), &[Scope::Upload], None, None, &strong)
        .await
        .unwrap();
    assert_eq!(
        test.store
            .insert_credential(&namespace("owner-b"), &[Scope::Upload], None, None, &strong)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Conflict
    );
    assert_eq!(
        test.store.authenticate(&strong).await.unwrap().scopes,
        vec![Scope::Upload]
    );
}

#[tokio::test]
async fn only_the_digest_is_stored_and_no_secret_reaches_the_database_or_audit_rows() {
    let test = TestStore::new().await;
    let (credential_id, secret) = test.seed("owner-b", &[Scope::Upload], None).await;
    let plaintext = secret.expose_secret().to_owned();
    assert_eq!(plaintext.len(), 64, "256 bits of randomness as hex");

    // A failed authentication with another secret, so the deny path is exercised
    // too.
    let attacker = CredentialSecret::new("f".repeat(64)).unwrap();
    assert!(test.store.authenticate(&attacker).await.is_err());
    assert!(test.store.authenticate(&secret).await.is_ok());

    let pool = raw_pool(&test.path()).await;
    let stored_hash: String =
        sqlx::query_scalar("SELECT secret_hash FROM credentials WHERE credential_id = ?")
            .bind(credential_id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored_hash.len(), 64);
    assert_ne!(stored_hash, plaintext);
    let credential_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        credential_count, 1,
        "a failed authentication stored nothing"
    );

    // Audit rows: the denied attempt is recorded, and no row contains a secret.
    let rows: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT action, outcome, detail FROM audit_events ORDER BY event_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        rows.iter()
            .any(|(action, outcome, _)| action == "authentication" && outcome == "denied"),
        "failed authentication was not recorded: {rows:?}"
    );
    for (action, outcome, detail) in &rows {
        let detail = detail.clone().unwrap_or_default();
        assert!(
            !detail.contains(&plaintext),
            "audit row {action}/{outcome} contains the credential secret"
        );
    }
    pool.close().await;

    // The secret must not be present in the database file or its WAL, while the
    // digest is the stored form.
    let main = file_bytes(&test.path());
    let wal = file_bytes(&test.path().with_extension("sqlite-wal"));
    assert!(
        contains_text(&main, &stored_hash) || contains_text(&wal, &stored_hash),
        "the stored digest was not found in the database"
    );
    for (label, bytes) in [("database", &main), ("WAL", &wal)] {
        assert!(
            !contains_text(bytes, &plaintext),
            "the {label} contains the credential secret"
        );
        // The attempted attacker secret is not stored either.
        assert!(
            !contains_text(bytes, &"f".repeat(64)),
            "the {label} contains a rejected secret"
        );
    }
}

#[tokio::test]
async fn reserved_scopes_authenticate_but_grant_nothing() {
    let test = TestStore::new().await;
    let secret = test
        .seed_secret(
            "owner-b",
            &[Scope::Share, Scope::PublishPublic, Scope::Revoke],
        )
        .await;
    let principal = test.store.authenticate(&secret).await.unwrap();
    assert_eq!(principal.scopes.len(), 3);

    for (operation, code) in operation_codes(&test.store, &principal, test.now()).await {
        assert_eq!(
            code,
            ErrorCode::Forbidden,
            "reserved scopes must not authorize {operation}"
        );
    }
}

#[tokio::test]
async fn an_upload_only_credential_cannot_read_delete_or_list() {
    let test = TestStore::new().await;
    let principal = test.seed_principal("owner-b", &[Scope::Upload]).await;

    // Uploading is what this credential is for.
    let reservation = common::reserve(
        &test.store,
        &principal,
        "upload-only",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let status = test
        .store
        .get_upload(&principal, &reservation.upload_id)
        .await
        .unwrap();
    assert_eq!(status.reservation.upload_id, reservation.upload_id);
    assert!(status.stored_files.is_empty());

    // Reading, listing, deleting, and every read path are refused.
    assert_eq!(
        test.store
            .get_artifact(&principal, &reservation.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::Forbidden
    );
    assert_eq!(
        test.store
            .list_versions(&principal, &reservation.artifact_id)
            .await
            .unwrap_err(),
        etalink_core::Error::Forbidden
    );
    assert_eq!(
        test.store
            .get_version(
                &principal,
                &reservation.artifact_id,
                &reservation.version_id
            )
            .await
            .unwrap_err(),
        etalink_core::Error::Forbidden
    );
    assert_eq!(
        test.store
            .tombstone_artifact(&principal, &reservation.artifact_id, test.now())
            .await
            .unwrap_err(),
        etalink_core::Error::Forbidden
    );
}

#[tokio::test]
async fn a_read_only_credential_cannot_upload_or_delete() {
    let test = TestStore::new().await;
    let principal = test.seed_principal("owner-b", &[Scope::ReadPrivate]).await;

    // A read credential gets an ordinary `not_found` for an unknown artifact —
    // never a distinguishable answer — but cannot reserve or delete.
    let artifact = ArtifactId::parse("art_00000000000000000000000000000002").unwrap();
    assert_eq!(
        test.store
            .get_artifact(&principal, &artifact)
            .await
            .unwrap_err(),
        etalink_core::Error::NotFound
    );
    assert_eq!(
        common::reserve(
            &test.store,
            &principal,
            "read-only",
            vec![declared("index.html", 4)],
            test.now()
        )
        .await
        .unwrap_err(),
        etalink_core::Error::Forbidden
    );
    assert_eq!(
        test.store
            .tombstone_artifact(&principal, &artifact, test.now())
            .await
            .unwrap_err(),
        etalink_core::Error::Forbidden
    );
}

#[tokio::test]
async fn a_delete_only_credential_cannot_read_or_upload() {
    let test = TestStore::new().await;
    let principal = test.seed_principal("owner-b", &[Scope::Delete]).await;
    let artifact = ArtifactId::parse("art_00000000000000000000000000000003").unwrap();

    assert_eq!(
        test.store
            .get_artifact(&principal, &artifact)
            .await
            .unwrap_err(),
        etalink_core::Error::Forbidden
    );
    assert_eq!(
        common::reserve(
            &test.store,
            &principal,
            "delete-only",
            vec![declared("index.html", 4)],
            test.now()
        )
        .await
        .unwrap_err(),
        etalink_core::Error::Forbidden
    );
    assert_eq!(
        test.store
            .list_versions(&principal, &artifact)
            .await
            .unwrap_err(),
        etalink_core::Error::Forbidden
    );
}

#[tokio::test]
async fn generated_secrets_are_os_random_and_distinct() {
    let first = etalink_db::generate_credential_secret().unwrap();
    let second = etalink_db::generate_credential_secret().unwrap();
    assert_ne!(first, second);
    for secret in [&first, &second] {
        let text = secret.expose_secret();
        assert_eq!(text.len(), 64);
        assert!(
            text.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
    }
}

#[tokio::test]
async fn failed_authentication_audit_rows_are_bounded_and_the_response_is_unchanged() {
    // Mirrors `AUTH_FAILURE_AUDIT_CAP`; the test fails if the cap silently grows.
    const CAP: i64 = 512;
    const ATTEMPTS: u64 = 1_000;

    let test = TestStore::new().await;
    let (_, good) = test.seed("owner-b", &[Scope::Upload], None).await;

    for attempt in 0..ATTEMPTS {
        let bad = CredentialSecret::new(format!("{attempt:064x}")).unwrap();
        let error = test.store.authenticate(&bad).await.unwrap_err();
        assert_eq!(
            error.code(),
            ErrorCode::Unauthorized,
            "attempt {attempt} must be rejected the same way whether or not it was recorded"
        );
        assert_eq!(error.to_string(), "unauthorized");
    }

    let pool = raw_pool(&test.path()).await;
    let count = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM audit_events WHERE action = 'authentication' AND outcome = 'denied'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let recorded = count().await;
    assert!(
        recorded > 0,
        "failed authentication was not recorded at all"
    );
    assert!(
        recorded <= CAP,
        "{recorded} audit rows for {ATTEMPTS} failed attempts exceeds the cap of {CAP}"
    );

    // A valid credential is unaffected by a spent budget, and writes no row.
    assert!(test.store.authenticate(&good).await.is_ok());
    assert_eq!(count().await, recorded);

    // The budget is per window: once the window has passed, recording resumes.
    test.clock.advance(61);
    let bad = CredentialSecret::new("e".repeat(64)).unwrap();
    assert_eq!(
        test.store.authenticate(&bad).await.unwrap_err().code(),
        ErrorCode::Unauthorized
    );
    assert_eq!(count().await, recorded + 1);
    pool.close().await;
}
