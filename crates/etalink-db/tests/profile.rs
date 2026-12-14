//! Presentation Profiles in metadata: migration, storage round trip,
//! fingerprint, the profile's media allowlist at every approval point, and the
//! fail-closed decoding of a stored value.

mod common;

use common::{TestStore, declared, digest, raw_pool, reserve_request, write_pool};
use etalink_core::{
    ArtifactKind, ArtifactManifest, CreateUploadRequest, ErrorCode, MediaType, PresentationProfile,
    Principal, Scope, UploadReservation,
};
use etalink_db::{MetadataStore, SqliteMetadataStore};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

const PARQUET: &str = "application/vnd.apache.parquet";

fn media(text: &str) -> MediaType {
    MediaType::parse(text).expect("valid media type")
}

/// A `web` request that declares `index.html` and `data/x.parquet`.
fn request(profile: Option<PresentationProfile>) -> CreateUploadRequest {
    CreateUploadRequest {
        artifact_id: None,
        manifest: ArtifactManifest {
            schema_version: 1,
            title: "Law catalog".to_owned(),
            kind: ArtifactKind::Web,
            entrypoint: Some("index.html".to_owned()),
            description: None,
            preview_image: None,
            presentation_profile: profile,
        },
        files: vec![declared("index.html", 4), declared("data/x.parquet", 64)],
    }
}

async fn record(
    test: &TestStore,
    principal: &Principal,
    reservation: &UploadReservation,
    types: [&str; 2],
) -> Result<(), etalink_core::Error> {
    for (index, file) in reservation.files.iter().enumerate() {
        test.store
            .record_stored_file(
                principal,
                &reservation.upload_id,
                &file.file_id,
                file.size_bytes,
                digest(u8::try_from(index).expect("small index") + 1),
                &media(types[index]),
                test.now(),
            )
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_data_viewer_version_commits_parquet_and_keeps_its_profile() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let reservation = reserve_request(
        &test.store,
        &owner,
        "k1",
        &request(Some(PresentationProfile::DataViewerV1)),
        test.now(),
    )
    .await
    .unwrap();
    // `prepare_stored_file` applies the same allowlist before bytes are written.
    test.store
        .prepare_stored_file(
            &owner,
            &reservation.upload_id,
            &reservation.files[1].file_id,
            &media(PARQUET),
            test.now(),
        )
        .await
        .unwrap();
    record(&test, &owner, &reservation, ["text/html", PARQUET])
        .await
        .unwrap();
    let committed = test
        .store
        .finalize_upload(&owner, &reservation.upload_id, test.now())
        .await
        .unwrap();
    let detail = test
        .store
        .get_version(&owner, &committed.artifact_id, &committed.version_id)
        .await
        .unwrap();
    assert_eq!(
        detail.presentation_profile,
        Some(PresentationProfile::DataViewerV1)
    );
    assert_eq!(detail.inventory.entries()[1].media_type.as_str(), PARQUET);
    let wire = serde_json::to_value(&detail).unwrap();
    assert_eq!(wire["presentationProfile"], "data-viewer-v1");

    let publication = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), None)
        .await
        .unwrap();
    let resolved = test
        .store
        .resolve_publication(&publication.publication_id)
        .await
        .unwrap();
    assert_eq!(
        resolved.version.presentation_profile,
        Some(PresentationProfile::DataViewerV1)
    );
}

#[tokio::test]
async fn parquet_is_refused_at_every_approval_point_without_the_profile() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let reservation = reserve_request(&test.store, &owner, "k1", &request(None), test.now())
        .await
        .unwrap();
    let parquet_file = &reservation.files[1].file_id;
    let prepared = test
        .store
        .prepare_stored_file(
            &owner,
            &reservation.upload_id,
            parquet_file,
            &media(PARQUET),
            test.now(),
        )
        .await
        .unwrap_err();
    assert_eq!(prepared.code(), ErrorCode::Unsupported);
    let recorded = record(&test, &owner, &reservation, ["text/html", PARQUET])
        .await
        .unwrap_err();
    assert_eq!(recorded.code(), ErrorCode::Unsupported);
    // Nothing was committed: finalize refuses the incomplete reservation.
    assert!(
        test.store
            .finalize_upload(&owner, &reservation.upload_id, test.now())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn finalize_refuses_a_stored_parquet_type_without_the_profile() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let reservation = reserve_request(&test.store, &owner, "k1", &request(None), test.now())
        .await
        .unwrap();
    record(&test, &owner, &reservation, ["text/html", "text/plain"])
        .await
        .unwrap();
    // A row that reached finalize with a Parquet type the earlier approval
    // points would have refused: finalize approves it again.
    let pool = write_pool(&test.path()).await;
    sqlx::query("UPDATE upload_files SET media_type = ? WHERE path = 'data/x.parquet'")
        .bind(PARQUET)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let error = test
        .store
        .finalize_upload(&owner, &reservation.upload_id, test.now())
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Unsupported);
    let pool = raw_pool(&test.path()).await;
    for table in ["versions", "version_files"] {
        let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
}

#[tokio::test]
async fn the_profile_never_admits_opaque_bytes_or_a_non_html_entrypoint() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let profile = Some(PresentationProfile::DataViewerV1);
    let reservation = reserve_request(&test.store, &owner, "k1", &request(profile), test.now())
        .await
        .unwrap();
    let refused = record(
        &test,
        &owner,
        &reservation,
        ["text/html", "application/octet-stream"],
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code(), ErrorCode::Unsupported);

    // A Parquet entrypoint is approved as a file but not as the page.
    let reservation = reserve_request(&test.store, &owner, "k2", &request(profile), test.now())
        .await
        .unwrap();
    record(&test, &owner, &reservation, [PARQUET, PARQUET])
        .await
        .unwrap();
    let error = test
        .store
        .finalize_upload(&owner, &reservation.upload_id, test.now())
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Unsupported);
}

#[tokio::test]
async fn the_profile_is_part_of_the_idempotency_fingerprint() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let with = request(Some(PresentationProfile::DataViewerV1));
    let first = reserve_request(&test.store, &owner, "k1", &with, test.now())
        .await
        .unwrap();
    let replay = reserve_request(&test.store, &owner, "k1", &with, test.now())
        .await
        .unwrap();
    assert_eq!(first, replay);
    let conflict = reserve_request(&test.store, &owner, "k1", &request(None), test.now())
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), ErrorCode::Conflict);
    // And the other way round.
    reserve_request(&test.store, &owner, "k2", &request(None), test.now())
        .await
        .unwrap();
    let conflict = reserve_request(&test.store, &owner, "k2", &with, test.now())
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), ErrorCode::Conflict);
}

#[tokio::test]
async fn a_stored_profile_this_build_does_not_know_fails_closed() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let profile = Some(PresentationProfile::DataViewerV1);
    let reservation = reserve_request(&test.store, &owner, "k1", &request(profile), test.now())
        .await
        .unwrap();
    record(&test, &owner, &reservation, ["text/html", PARQUET])
        .await
        .unwrap();
    let committed = test
        .store
        .finalize_upload(&owner, &reservation.upload_id, test.now())
        .await
        .unwrap();
    let publication = test
        .store
        .publish_version(&owner, &committed.version_id, test.now(), None)
        .await
        .unwrap();
    test.store.close().await;

    // A newer build's profile, or a damaged row.
    let pool = write_pool(&test.path()).await;
    sqlx::query("UPDATE versions SET presentation_profile = 'data-viewer-v9'")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let reopened =
        SqliteMetadataStore::open_with_clock(test.path(), test.store.limits(), test.clock.clone())
            .await
            .unwrap();
    let read = reopened
        .get_version(&owner, &committed.artifact_id, &committed.version_id)
        .await
        .unwrap_err();
    assert_eq!(read.code(), ErrorCode::Internal);
    let resolved = reopened
        .resolve_publication(&publication.publication_id)
        .await
        .unwrap_err();
    assert_eq!(resolved.code(), ErrorCode::Internal);
}

#[tokio::test]
async fn a_version_seven_database_migrates_and_old_rows_keep_the_default_profile() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = common::publish(
        &test.store,
        &owner,
        "old",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    test.store.close().await;

    // Turn the database back into a version-7 one.
    let pool = write_pool(&test.path()).await;
    for table in ["uploads", "versions"] {
        sqlx::query(&format!(
            "ALTER TABLE {table} DROP COLUMN presentation_profile"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("DELETE FROM schema_migrations WHERE version = 8")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let reopened =
        SqliteMetadataStore::open_with_clock(test.path(), test.store.limits(), test.clock.clone())
            .await
            .unwrap();
    let detail = reopened
        .get_version(&owner, &committed.artifact_id, &committed.version_id)
        .await
        .unwrap();
    assert_eq!(detail.presentation_profile, None);
    let wire = serde_json::to_value(&detail).unwrap();
    assert!(wire.get("presentationProfile").is_none());

    let pool = raw_pool(&test.path()).await;
    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(version, 9);
    pool.close().await;
}
