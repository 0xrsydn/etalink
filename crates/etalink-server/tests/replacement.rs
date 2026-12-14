//! Replacing a pending file: what may be published and what may be committed.
//!
//! A `PUT` of the same `fileId` replaces the stored object, and the object is
//! published before the record that describes it. These tests exercise the
//! ordering rule that keeps the two from disagreeing:
//!
//! - a replacement the media policy refuses must leave the previous record — the
//!   one that still describes the bytes at the reserved key — untouched, so a
//!   later finalize commits the verified first digest, not the rejected bytes;
//! - a replacement the policy accepts is prepared before its bytes are published,
//!   so a transfer that fails or is cancelled leaves the reservation incomplete
//!   and finalization refuses it instead of committing the replaced digest.
//!
//! Every assertion is made through the real router, the real SQLite store, and
//! the real filesystem object store; nothing is mocked.

mod support;

use axum::body::Body;
use axum::http::StatusCode;
use bytes::Bytes;
use etalink_core::Scope;
use futures_util::StreamExt;
use support::{
    INDEX_HTML, INDEX_HTML_SHA256, Published, TestCredential, TestServer, manifest, upload_body,
};
use tower::ServiceExt;

/// A server and a credential that holds every private scope in `owner-a`.
async fn owner() -> (TestServer, TestCredential) {
    let server = TestServer::start().await;
    let owner = server
        .credential(
            "owner-a",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
        )
        .await;
    (server, owner)
}

/// Reserves one `web` bundle whose only file is the `index.html` entrypoint.
async fn reserve_index(
    server: &TestServer,
    owner: &TestCredential,
    key: &str,
    size_bytes: u64,
) -> Published {
    let body = upload_body(
        &manifest("web", "fixture", Some("index.html")),
        &[("index.html", size_bytes)],
    );
    let created = server.create_upload(owner, key, &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created = created.json();
    Published {
        upload_id: created["uploadId"].as_str().unwrap().to_owned(),
        artifact_id: created["artifactId"].as_str().unwrap().to_owned(),
        version_id: created["versionId"].as_str().unwrap().to_owned(),
        file_ids: vec![created["files"][0]["fileId"].as_str().unwrap().to_owned()],
    }
}

/// The `storedFiles` array a reservation currently reports.
async fn stored_files(
    server: &TestServer,
    owner: &TestCredential,
    upload_id: &str,
) -> Vec<serde_json::Value> {
    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(owner))
        .await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.text());
    status.json()["storedFiles"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("response has no storedFiles array: {}", status.text()))
}

#[tokio::test]
async fn a_refused_same_length_replacement_keeps_the_bytes_that_are_still_there() {
    let (server, owner) = owner().await;
    // The replacement has exactly the declared length, so only the media policy
    // can tell it apart from the valid bytes it must not resurrect: a module the
    // `web` kind refuses, whose length matches the HTML document byte for byte.
    let mut rejected = b"\x00asm".to_vec();
    rejected.resize(INDEX_HTML.len(), 0);
    assert_eq!(rejected.len(), INDEX_HTML.len());
    let published = reserve_index(&server, &owner, "refused", INDEX_HTML.len() as u64).await;

    let stored = server
        .put_file(
            &owner,
            &published.upload_id,
            &published.file_ids[0],
            INDEX_HTML,
        )
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
    assert_eq!(stored.json()["sha256"], INDEX_HTML_SHA256);

    let refused = server
        .put_file(
            &owner,
            &published.upload_id,
            &published.file_ids[0],
            &rejected,
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::NOT_IMPLEMENTED,
        "{}",
        refused.text()
    );
    assert_eq!(refused.error_code(), "unsupported");

    // The refusal changed nothing: the reservation still reports the record that
    // describes the bytes at the reserved key, and no rejected byte was
    // published.
    let files = stored_files(&server, &owner, &published.upload_id).await;
    assert_eq!(
        files.len(),
        1,
        "a refused replacement cleared the valid record"
    );
    assert_eq!(files[0]["sha256"], INDEX_HTML_SHA256);
    assert_eq!(files[0]["sizeBytes"], INDEX_HTML.len() as u64);

    // Finalization therefore commits the digest and type of the bytes the
    // download serves, not those of the refused replacement.
    let finalized = server.finalize(&owner, &published.upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
    let download = server.get(&published.file_uri(0), Some(&owner)).await;
    assert_eq!(download.status, StatusCode::OK, "{}", download.text());
    assert_eq!(
        download.body.as_ref(),
        INDEX_HTML,
        "the download served a refused replacement under the old inventory"
    );
    assert_eq!(
        download.required_header("etag"),
        format!("\"{INDEX_HTML_SHA256}\"")
    );
    assert_eq!(download.required_header("content-type"), "text/html");
    assert_eq!(
        download.required_header("content-length"),
        INDEX_HTML.len().to_string()
    );
}

#[tokio::test]
async fn a_failed_replacement_leaves_nothing_to_finalize_until_a_complete_retry() {
    let (server, owner) = owner().await;
    let published = reserve_index(&server, &owner, "failed", INDEX_HTML.len() as u64).await;
    let stored = server
        .put_file(
            &owner,
            &published.upload_id,
            &published.file_ids[0],
            INDEX_HTML,
        )
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());

    // An accepted replacement whose transfer dies: what a dropped connection does
    // to the request stream. The whole document arrives — so the type is approved
    // and the previous record is cleared — and then the stream fails, which is the
    // window in which the old digest must no longer be committable.
    let interrupted = futures_util::stream::iter(vec![
        Ok::<_, std::io::Error>(Bytes::from_static(INDEX_HTML)),
        Err(std::io::Error::other("the client went away")),
    ]);
    let failed = server
        .put(
            &format!(
                "/v1/uploads/{}/files/{}",
                published.upload_id, published.file_ids[0]
            ),
            Some(&owner),
            &[],
            Body::from_stream(interrupted),
        )
        .await;
    assert_eq!(failed.status, StatusCode::BAD_REQUEST, "{}", failed.text());
    assert_eq!(failed.error_code(), "invalid_request");

    assert!(
        stored_files(&server, &owner, &published.upload_id)
            .await
            .is_empty(),
        "a failed replacement kept the replaced record"
    );
    let refused = server.finalize(&owner, &published.upload_id).await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_eq!(refused.error_code(), "invalid_request");
    assert_eq!(
        server
            .get(&published.artifact_uri(), Some(&owner))
            .await
            .status,
        StatusCode::NOT_FOUND,
        "a failed replacement made the artifact readable"
    );

    // A complete retry of the same length records different bytes, and the
    // committed inventory describes exactly the bytes a download serves.
    let retry_bytes = String::from_utf8(INDEX_HTML.to_vec())
        .expect("the fixture is text")
        .replace("fixture", "FIXTURE")
        .into_bytes();
    assert_eq!(retry_bytes.len(), INDEX_HTML.len());
    assert_ne!(retry_bytes, INDEX_HTML);
    let retry = server
        .put_file(
            &owner,
            &published.upload_id,
            &published.file_ids[0],
            &retry_bytes,
        )
        .await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text());
    let retry_digest = retry.json()["sha256"].as_str().unwrap().to_owned();

    let finalized = server.finalize(&owner, &published.upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
    let download = server.get(&published.file_uri(0), Some(&owner)).await;
    assert_eq!(download.status, StatusCode::OK, "{}", download.text());
    assert_eq!(download.body.as_ref(), retry_bytes.as_slice());
    assert_eq!(
        download.required_header("etag"),
        format!("\"{retry_digest}\"")
    );
}

#[tokio::test]
async fn a_cancelled_replacement_publishes_nothing_and_commits_nothing() {
    let (server, owner) = owner().await;
    let published = reserve_index(&server, &owner, "cancelled", INDEX_HTML.len() as u64).await;
    let stored = server
        .put_file(
            &owner,
            &published.upload_id,
            &published.file_ids[0],
            INDEX_HTML,
        )
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());

    // The replacement's body delivers the whole document and then never ends: the
    // handler approves the type, clears the previous record, and suspends inside
    // the object write, which is exactly the state a cancellation interrupts.
    let stalled = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(
        INDEX_HTML,
    ))])
    .chain(futures_util::stream::pending());
    let request = server.build(
        axum::http::Method::PUT,
        &format!(
            "/v1/uploads/{}/files/{}",
            published.upload_id, published.file_ids[0]
        ),
        Some(&owner),
        &[],
        Body::from_stream(stalled),
    );
    let mut replacement = Box::pin(server.router.clone().oneshot(request));
    let mut prepared = false;
    for _ in 0..2_000 {
        assert!(
            futures_util::poll!(replacement.as_mut()).is_pending(),
            "a replacement with a stalled body completed"
        );
        if stored_files(&server, &owner, &published.upload_id)
            .await
            .is_empty()
        {
            prepared = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        prepared,
        "the replacement never cleared the previous record"
    );
    // Cancelling here drops the handler: the transfer never recorded anything, so
    // the reservation stays incomplete.
    drop(replacement);

    assert!(
        stored_files(&server, &owner, &published.upload_id)
            .await
            .is_empty(),
        "a cancelled replacement left the replaced record"
    );
    // Nothing is parked in staging either: the cancelled write owns and removes
    // its staging file.
    let temporary = server.layout().storage_root().join("temporary");
    assert_eq!(
        std::fs::read_dir(&temporary)
            .map(|entries| entries.count())
            .unwrap_or(0),
        0,
        "a cancelled replacement left files in temporary/"
    );
    let refused = server.finalize(&owner, &published.upload_id).await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_eq!(refused.error_code(), "invalid_request");
    assert_eq!(
        server
            .get(&published.artifact_uri(), Some(&owner))
            .await
            .status,
        StatusCode::NOT_FOUND,
        "a cancelled replacement made the artifact readable"
    );

    // The reservation is still usable: a complete retry finalizes and serves.
    let retry = server
        .put_file(
            &owner,
            &published.upload_id,
            &published.file_ids[0],
            INDEX_HTML,
        )
        .await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text());
    let finalized = server.finalize(&owner, &published.upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
    let download = server.get(&published.file_uri(0), Some(&owner)).await;
    assert_eq!(download.body.as_ref(), INDEX_HTML);
}
