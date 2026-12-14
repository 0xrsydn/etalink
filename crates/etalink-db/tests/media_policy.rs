//! The media-policy boundary between the metadata store and task B1.
//!
//! The store never derives a media type from a path or an extension: the caller
//! supplies the type approved for the stored bytes, and the store decides
//! whether it may be recorded and, again, whether it may be committed. These
//! tests both exercise the rejections and pass the inventory SQLite produced
//! through the same `etalink-core` rules the server uses, so a change to the
//! allowlist or to the entrypoint rule cannot let the two drift apart.

mod common;

use common::{TestStore, declared, digest, publish};
use etalink_core::{
    ArtifactInventory, ArtifactKind, Error, ErrorCode, MediaType, Principal, Scope, VersionDetail,
    approve_entrypoint_media_type, validate_inventory,
};
use etalink_db::MetadataStore;

/// A media type for an explicit test input.
fn media(text: &str) -> MediaType {
    MediaType::parse(text).expect("valid media type")
}

/// Reads the committed version back from SQLite and requires that its inventory
/// satisfies the B1 rules: the per-kind allowlist for every entry and the
/// entrypoint rule for the declared entrypoint.
async fn committed_version_matches_b1(
    test: &TestStore,
    principal: &Principal,
    published: &etalink_core::FinalizeResponse,
) -> VersionDetail {
    let detail = test
        .store
        .get_version(principal, &published.artifact_id, &published.version_id)
        .await
        .expect("the committed version is readable");
    validate_inventory(detail.kind, &detail.inventory, &test.store.limits()).unwrap_or_else(
        |error| panic!("the SQLite-produced inventory violates B1 validation: {error}"),
    );
    if let Some(entrypoint) = detail.entrypoint.as_deref() {
        let entry = entrypoint_entry(&detail.inventory, entrypoint);
        approve_entrypoint_media_type(detail.kind, &entry.media_type).unwrap_or_else(|error| {
            panic!("the committed entrypoint type violates B1's entrypoint rule: {error}")
        });
    }
    detail
}

/// The inventory entry named by `entrypoint`.
fn entrypoint_entry<'a>(
    inventory: &'a ArtifactInventory,
    entrypoint: &str,
) -> &'a etalink_core::InventoryEntry {
    inventory
        .entries()
        .iter()
        .find(|entry| entry.path == entrypoint)
        .expect("the committed inventory contains its entrypoint")
}

/// Records one declared file of a reservation.
async fn record(
    test: &TestStore,
    principal: &Principal,
    reservation: &etalink_core::UploadReservation,
    file_index: usize,
    size_bytes: u64,
    media_type: &MediaType,
) -> Result<(), Error> {
    test.store
        .record_stored_file(
            principal,
            &reservation.upload_id,
            &reservation.files[file_index].file_id,
            size_bytes,
            digest(u8::try_from(file_index).expect("small index") + 1),
            media_type,
            test.now(),
        )
        .await
}

#[tokio::test]
async fn a_web_inventory_from_sqlite_passes_b1_validation() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let published = publish(
        &test.store,
        &principal,
        "media-web-ok",
        vec![declared("index.html", 11), declared("app.js", 7)],
        test.now(),
    )
    .await
    .expect("an approved web bundle commits");

    let detail = committed_version_matches_b1(&test, &principal, &published).await;
    assert_eq!(detail.kind, ArtifactKind::Web);
    assert_eq!(detail.entrypoint.as_deref(), Some("index.html"));
    // The committed types are the ones the caller supplied, not a guess from the
    // path: `app.js` was recorded as `text/javascript` by the fixture, and the
    // store copies that value into the inventory.
    assert_eq!(
        detail.inventory.entries()[0].media_type.as_str(),
        "text/html"
    );
    assert_eq!(
        detail.inventory.entries()[1].media_type.as_str(),
        "text/javascript"
    );
}

#[tokio::test]
async fn web_kind_refuses_xml_and_opaque_media_types() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "media-web-svg",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();

    // XML other than an SVG image is no web asset and opaque bytes prove
    // nothing: neither is an approved web type, so neither may even be
    // recorded.
    for rejected in ["application/xml", "application/octet-stream"] {
        assert_eq!(
            record(&test, &principal, &reservation, 0, 4, &media(rejected))
                .await
                .unwrap_err()
                .code(),
            ErrorCode::Unsupported,
            "{rejected} must not be recordable for kind web"
        );
    }

    // Nothing was recorded, so the reservation cannot commit and no version
    // exists.
    assert_eq!(
        test.store
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        test.store
            .get_artifact(&principal, &reservation.artifact_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );

    // The same reservation still commits with an approved type: a rejection is
    // not a poisoned reservation.
    record(&test, &principal, &reservation, 0, 4, &media("text/html"))
        .await
        .expect("an approved type is recorded");
    let published = test
        .store
        .finalize_upload(&principal, &reservation.upload_id, test.now())
        .await
        .expect("the reservation commits after a valid record");
    committed_version_matches_b1(&test, &principal, &published).await;
}

#[tokio::test]
async fn file_kind_accepts_octet_stream_and_refuses_html() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;

    // A `file` artifact is always served as an attachment, so its stored type is
    // exactly application/octet-stream; a concrete type such as text/html is
    // refused even though the path ends in `.html`.
    let rejected = common::reserve_file(
        &test.store,
        &principal,
        "media-file-html",
        vec![declared("page.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    assert_eq!(
        record(&test, &principal, &rejected, 0, 4, &media("text/html"))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Unsupported
    );
    assert_eq!(
        test.store
            .finalize_upload(&principal, &rejected.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );

    let accepted = common::reserve_file(
        &test.store,
        &principal,
        "media-file-bin",
        vec![declared("payload.bin", 5)],
        test.now(),
    )
    .await
    .unwrap();
    record(
        &test,
        &principal,
        &accepted,
        0,
        5,
        &media("application/octet-stream"),
    )
    .await
    .expect("application/octet-stream is the approved type for kind file");
    let published = test
        .store
        .finalize_upload(&principal, &accepted.upload_id, test.now())
        .await
        .expect("the file bundle commits");

    let detail = committed_version_matches_b1(&test, &principal, &published).await;
    assert_eq!(detail.kind, ArtifactKind::File);
    assert_eq!(detail.entrypoint, None);
    assert_eq!(
        detail.inventory.entries()[0].media_type.as_str(),
        "application/octet-stream"
    );
}

#[tokio::test]
async fn a_web_entrypoint_must_be_html_even_when_its_type_is_approved() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "media-entrypoint-type",
        vec![declared("index.html", 4), declared("app.js", 3)],
        test.now(),
    )
    .await
    .unwrap();

    // `text/css` is on the web allowlist for assets, so recording it succeeds.
    // The entrypoint rule is stricter: the isolated page must be text/html.
    record(&test, &principal, &reservation, 0, 4, &media("text/css"))
        .await
        .expect("text/css is an approved web asset type");
    record(
        &test,
        &principal,
        &reservation,
        1,
        3,
        &media("text/javascript"),
    )
    .await
    .expect("text/javascript is an approved web asset type");
    assert_eq!(
        test.store
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Unsupported
    );

    // No version was committed, and the reservation is still usable with the
    // right entrypoint type.
    assert_eq!(
        test.store
            .get_artifact(&principal, &reservation.artifact_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
    record(&test, &principal, &reservation, 0, 4, &media("text/html"))
        .await
        .expect("the entrypoint may be re-recorded with its approved type");
    let published = test
        .store
        .finalize_upload(&principal, &reservation.upload_id, test.now())
        .await
        .expect("the corrected bundle commits");
    committed_version_matches_b1(&test, &principal, &published).await;
}

#[tokio::test]
async fn finalize_rejects_an_unapproved_type_that_bypassed_recording() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let reservation = common::reserve(
        &test.store,
        &principal,
        "media-bypass",
        vec![declared("index.html", 4)],
        test.now(),
    )
    .await
    .unwrap();
    record(&test, &principal, &reservation, 0, 4, &media("text/html"))
        .await
        .expect("text/html is approved");

    // Simulate a row written before the policy existed (or by any path that
    // bypasses `record_stored_file`): the finalize gate must still refuse it.
    let pool = common::write_pool(&test.path()).await;
    let replaced = sqlx::query("UPDATE upload_files SET media_type = ? WHERE upload_id = ?")
        .bind("application/pdf")
        .bind(reservation.upload_id.as_str())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(replaced.rows_affected(), 1);

    assert_eq!(
        test.store
            .finalize_upload(&principal, &reservation.upload_id, test.now())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Unsupported
    );
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    let files: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM version_files")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((versions, files), (0, 0));
    assert_eq!(
        test.store
            .get_artifact(&principal, &reservation.artifact_id)
            .await
            .unwrap_err(),
        Error::NotFound
    );
}

#[tokio::test]
async fn media_kind_refuses_types_outside_its_allowlist() {
    let test = TestStore::new().await;
    let principal = test
        .seed_principal("owner-b", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let request = common::kind_request(
        ArtifactKind::Media,
        Some("clip.mp4"),
        vec![declared("clip.mp4", 6)],
    );
    let reservation =
        common::reserve_request(&test.store, &principal, "media-kind", &request, test.now())
            .await
            .unwrap();

    // `text/html` is not a media type: the store refuses it for this kind.
    assert_eq!(
        record(&test, &principal, &reservation, 0, 6, &media("text/html"))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Unsupported
    );
    record(&test, &principal, &reservation, 0, 6, &media("video/mp4"))
        .await
        .expect("video/mp4 is an approved media type");
    let published = test
        .store
        .finalize_upload(&principal, &reservation.upload_id, test.now())
        .await
        .expect("the media bundle commits");
    let detail = committed_version_matches_b1(&test, &principal, &published).await;
    assert_eq!(detail.kind, ArtifactKind::Media);
    assert_eq!(
        detail.inventory.entries()[0].media_type.as_str(),
        "video/mp4"
    );
}
