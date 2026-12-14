//! Link preview fields: migration, storage round trip, fingerprint, and the
//! finalize-time media type rule for the preview image.

mod common;

use common::{TestStore, declared, digest, raw_pool, reserve_request, write_pool};
use etalink_core::{
    AccessState, ArtifactKind, ArtifactManifest, CreateUploadRequest, Error, ErrorCode, MediaType,
    Principal, Scope, UploadReservation,
};
use etalink_db::{MetadataStore, SqliteMetadataStore};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

fn media(text: &str) -> MediaType {
    MediaType::parse(text).expect("valid media type")
}

/// A `web` request that declares `index.html` and `card.png`.
fn preview_request(description: Option<&str>, preview_image: Option<&str>) -> CreateUploadRequest {
    CreateUploadRequest {
        artifact_id: None,
        manifest: ArtifactManifest {
            schema_version: 1,
            title: "Physics demo".to_owned(),
            kind: ArtifactKind::Web,
            entrypoint: Some("index.html".to_owned()),
            description: description.map(str::to_owned),
            preview_image: preview_image.map(str::to_owned),
            presentation_profile: None,
        },
        files: vec![declared("index.html", 4), declared("card.png", 8)],
    }
}

/// Records both files; `card.png` gets `image_type`.
async fn record_files(
    test: &TestStore,
    principal: &Principal,
    reservation: &UploadReservation,
    image_type: &str,
) -> Result<(), Error> {
    let types = [media("text/html"), media(image_type)];
    for (index, file) in reservation.files.iter().enumerate() {
        test.store
            .record_stored_file(
                principal,
                &reservation.upload_id,
                &file.file_id,
                file.size_bytes,
                digest(u8::try_from(index).expect("small index") + 1),
                &types[index],
                test.now(),
            )
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn the_fields_survive_finalize_read_and_publication() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let request = preview_request(Some("Ünïcode description"), Some("card.png"));
    let reservation = reserve_request(&test.store, &owner, "k1", &request, test.now())
        .await
        .unwrap();
    record_files(&test, &owner, &reservation, "image/png")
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
    assert_eq!(detail.description.as_deref(), Some("Ünïcode description"));
    assert_eq!(detail.preview_image.as_deref(), Some("card.png"));
    let wire = serde_json::to_value(&detail).unwrap();
    assert_eq!(wire["description"], "Ünïcode description");
    assert_eq!(wire["previewImage"], "card.png");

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
    assert_eq!(resolved.version.access_state, AccessState::Public);
    assert_eq!(
        resolved.version.description.as_deref(),
        Some("Ünïcode description")
    );
    assert_eq!(resolved.version.preview_image.as_deref(), Some("card.png"));
}

#[tokio::test]
async fn absent_fields_read_back_absent_and_are_omitted_from_the_wire() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let committed = common::publish(
        &test.store,
        &owner,
        "plain",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    let detail = test
        .store
        .get_version(&owner, &committed.artifact_id, &committed.version_id)
        .await
        .unwrap();
    assert_eq!(detail.description, None);
    assert_eq!(detail.preview_image, None);
    let wire = serde_json::to_value(&detail).unwrap();
    assert!(wire.get("description").is_none() && wire.get("previewImage").is_none());
}

#[tokio::test]
async fn a_version_six_database_migrates_and_old_rows_stay_readable() {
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

    // Turn the database back into a version-6 one.
    let pool = write_pool(&test.path()).await;
    for table in ["uploads", "versions"] {
        for column in ["description", "preview_image", "presentation_profile"] {
            sqlx::query(&format!("ALTER TABLE {table} DROP COLUMN {column}"))
                .execute(&pool)
                .await
                .unwrap();
        }
    }
    sqlx::query("DROP TABLE publication_views")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE version >= 7")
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
    assert_eq!(detail.description, None);
    assert_eq!(detail.preview_image, None);
    assert_eq!(detail.title, "Physics demo");

    let pool = raw_pool(&test.path()).await;
    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(version, 9);
    pool.close().await;
}

#[tokio::test]
async fn finalize_accepts_png_and_jpeg_preview_images() {
    for (index, image_type) in ["image/png", "image/jpeg"].into_iter().enumerate() {
        let test = TestStore::new().await;
        let owner = test.seed_principal("owner", OWNER_SCOPES).await;
        let request = preview_request(None, Some("card.png"));
        let reservation = reserve_request(
            &test.store,
            &owner,
            &format!("k{index}"),
            &request,
            test.now(),
        )
        .await
        .unwrap();
        record_files(&test, &owner, &reservation, image_type)
            .await
            .unwrap();
        test.store
            .finalize_upload(&owner, &reservation.upload_id, test.now())
            .await
            .unwrap_or_else(|error| panic!("{image_type} was refused: {error}"));
    }
}

#[tokio::test]
async fn finalize_refuses_other_preview_image_types_and_commits_nothing() {
    for image_type in ["image/gif", "text/html", "image/webp", "text/plain"] {
        let test = TestStore::new().await;
        let owner = test.seed_principal("owner", OWNER_SCOPES).await;
        let request = preview_request(None, Some("card.png"));
        let reservation = reserve_request(&test.store, &owner, "k", &request, test.now())
            .await
            .unwrap();
        record_files(&test, &owner, &reservation, image_type)
            .await
            .unwrap();
        let error = test
            .store
            .finalize_upload(&owner, &reservation.upload_id, test.now())
            .await
            .expect_err(image_type);
        assert_eq!(error.code(), ErrorCode::InvalidManifest, "{image_type}");

        let pool = raw_pool(&test.path()).await;
        let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(versions, 0, "{image_type} left a version behind");
        pool.close().await;
    }
}

#[tokio::test]
async fn an_svg_preview_image_never_reaches_a_commit() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let request = preview_request(None, Some("card.png"));
    let reservation = reserve_request(&test.store, &owner, "k", &request, test.now())
        .await
        .unwrap();
    // SVG is an approved web asset, so the file may be recorded; the preview
    // image rule (PNG or JPEG only) then refuses the commit.
    record_files(&test, &owner, &reservation, "image/svg+xml")
        .await
        .expect("svg is an approved web asset");
    let error = test
        .store
        .finalize_upload(&owner, &reservation.upload_id, test.now())
        .await
        .expect_err("svg was committed as a preview image");
    assert_eq!(error.code(), ErrorCode::InvalidManifest);
}

#[tokio::test]
async fn a_preview_image_outside_the_file_set_fails_closed() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let request = preview_request(None, Some("missing.png"));
    let reservation = reserve_request(&test.store, &owner, "k", &request, test.now())
        .await
        .unwrap();
    record_files(&test, &owner, &reservation, "image/png")
        .await
        .unwrap();
    let error = test
        .store
        .finalize_upload(&owner, &reservation.upload_id, test.now())
        .await
        .expect_err("a missing preview image was committed");
    assert_eq!(error.code(), ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn an_idempotent_repeat_matches_and_a_changed_field_conflicts() {
    let test = TestStore::new().await;
    let owner = test.seed_principal("owner", OWNER_SCOPES).await;
    let request = preview_request(Some("About"), Some("card.png"));
    let first = reserve_request(&test.store, &owner, "same", &request, test.now())
        .await
        .unwrap();
    let repeat = reserve_request(&test.store, &owner, "same", &request, test.now())
        .await
        .unwrap();
    assert_eq!(repeat.upload_id, first.upload_id);

    for changed in [
        preview_request(Some("Other"), Some("card.png")),
        preview_request(None, Some("card.png")),
        preview_request(Some("About"), None),
    ] {
        let error = reserve_request(&test.store, &owner, "same", &changed, test.now())
            .await
            .expect_err("a different request reused the idempotency key");
        assert_eq!(error.code(), ErrorCode::Conflict);
    }
}
