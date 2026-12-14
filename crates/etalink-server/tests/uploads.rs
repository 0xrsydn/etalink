//! Upload lifecycle tests: reservation, streaming, finalization, idempotency,
//! limits, expiry, and the transfer deadline.
//!
//! Every failure case asserts both the status and the stable error code, and the
//! ones that could leave state behind assert that no file became readable.

mod support;

use axum::body::Body;
use axum::http::StatusCode;
use bytes::Bytes;
use etalink_core::{Limits, Scope};
use futures_util::{StreamExt, stream};
use support::{
    DATA_JSON, DATA_JSON_SHA256, HELLO_SHA256, INDEX_HTML, INDEX_HTML_SHA256, TestCredential,
    TestServer, manifest, upload_body,
};
use tokio::sync::oneshot;
use tokio::time::{Duration, timeout};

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

/// Limits with small, easy-to-reason-about bounds.
fn tight_limits() -> Limits {
    Limits {
        max_file_bytes: 64,
        max_upload_bytes: 100,
        max_manifest_bytes: 96,
        max_range_bytes: 32,
        max_files: 2,
        max_title_chars: 8,
        ..Limits::conservative_defaults()
    }
}

#[tokio::test]
async fn publish_cycle_commits_one_immutable_version() {
    let (server, owner) = owner().await;
    let body = upload_body(
        &manifest("web", "Physics demo", Some("index.html")),
        &[
            ("index.html", INDEX_HTML.len() as u64),
            ("assets/data.json", DATA_JSON.len() as u64),
        ],
    );
    let created = server.create_upload(&owner, "publish-1", &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created = created.json();
    let upload_id = created["uploadId"].as_str().unwrap().to_owned();
    let artifact_id = created["artifactId"].as_str().unwrap().to_owned();
    let version_id = created["versionId"].as_str().unwrap().to_owned();
    assert!(upload_id.starts_with("upl_"), "{upload_id}");
    assert!(artifact_id.starts_with("art_"), "{artifact_id}");
    assert!(version_id.starts_with("ver_"), "{version_id}");
    assert_eq!(created["state"], "pending");
    assert_eq!(
        created["declaredBytes"],
        (INDEX_HTML.len() + DATA_JSON.len()) as u64
    );
    assert!(created["expiresAt"].as_i64().unwrap() > 0);
    assert_eq!(created["files"][0]["path"], "index.html");
    assert_eq!(created["files"][1]["sizeBytes"], DATA_JSON.len() as u64);
    let file_ids: Vec<String> = created["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["fileId"].as_str().unwrap().to_owned())
        .collect();

    // An unfinalized reservation is invisible: neither the artifact, nor the
    // reserved version, nor its inventory can be read, and no route returns a
    // partially stored file.
    let invisible = server
        .get(&format!("/v1/artifacts/{artifact_id}"), Some(&owner))
        .await;
    assert_eq!(invisible.status, StatusCode::NOT_FOUND);
    let uncommitted_version = server
        .get(
            &format!("/v1/artifacts/{artifact_id}/versions/{version_id}"),
            Some(&owner),
        )
        .await;
    assert_eq!(uncommitted_version.status, StatusCode::NOT_FOUND);
    assert_eq!(uncommitted_version.error_code(), "not_found");
    let uncommitted_download = server
        .get(
            &format!(
                "/v1/artifacts/{artifact_id}/versions/{version_id}/files/{}",
                file_ids[0]
            ),
            Some(&owner),
        )
        .await;
    assert_eq!(uncommitted_download.status, StatusCode::NOT_FOUND);
    assert_eq!(uncommitted_download.error_code(), "not_found");

    let stored = server
        .put_file(&owner, &upload_id, &file_ids[0], INDEX_HTML)
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
    assert_eq!(stored.json()["fileId"], file_ids[0].as_str());
    assert_eq!(stored.json()["path"], "index.html");
    assert_eq!(stored.json()["sizeBytes"], INDEX_HTML.len() as u64);
    assert_eq!(stored.json()["sha256"], INDEX_HTML_SHA256);
    assert!(stored.json()["storedAt"].as_i64().unwrap() > 0);

    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(&owner))
        .await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.json()["reservation"]["state"], "pending");
    assert_eq!(status.json()["storedFiles"].as_array().unwrap().len(), 1);
    assert_eq!(status.json()["storedFiles"][0]["sha256"], INDEX_HTML_SHA256);

    let stored = server
        .put_file(&owner, &upload_id, &file_ids[1], DATA_JSON)
        .await;
    assert_eq!(stored.status, StatusCode::OK);
    assert_eq!(stored.json()["sha256"], DATA_JSON_SHA256);

    let finalized = server.finalize(&owner, &upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
    let finalized = finalized.json();
    assert_eq!(finalized["artifactId"], artifact_id.as_str());
    assert_eq!(finalized["versionId"], version_id.as_str());
    assert_eq!(finalized["accessState"], "private");
    assert_eq!(finalized["state"], "active");
    assert_eq!(finalized["fileCount"], 2);
    assert_eq!(
        finalized["sizeBytes"],
        (INDEX_HTML.len() + DATA_JSON.len()) as u64
    );
    assert!(finalized.get("shareUrl").is_none());

    // Finalization is idempotent by upload id: same version, no second commit.
    let repeated = server.finalize(&owner, &upload_id).await;
    assert_eq!(repeated.status, StatusCode::OK);
    assert_eq!(repeated.json(), finalized);

    let artifact = server
        .get(&format!("/v1/artifacts/{artifact_id}"), Some(&owner))
        .await;
    assert_eq!(artifact.status, StatusCode::OK);
    assert_eq!(artifact.json()["title"], "Physics demo");
    assert_eq!(artifact.json()["kind"], "web");
    assert_eq!(artifact.json()["state"], "active");
    assert_eq!(artifact.json()["accessState"], "private");
    assert_eq!(artifact.json()["versionCount"], 1);

    let versions = server
        .get(
            &format!("/v1/artifacts/{artifact_id}/versions"),
            Some(&owner),
        )
        .await;
    assert_eq!(versions.status, StatusCode::OK);
    assert_eq!(versions.json()["versions"].as_array().unwrap().len(), 1);
    assert_eq!(
        versions.json()["versions"][0]["versionId"],
        version_id.as_str()
    );

    let detail = server
        .get(
            &format!("/v1/artifacts/{artifact_id}/versions/{version_id}"),
            Some(&owner),
        )
        .await;
    assert_eq!(detail.status, StatusCode::OK);
    assert_eq!(detail.json()["kind"], "web");
    assert_eq!(detail.json()["entrypoint"], "index.html");
    assert_eq!(
        detail.json()["inventory"]["entries"][0]["path"],
        "index.html"
    );
    assert_eq!(
        detail.json()["inventory"]["entries"][0]["sha256"],
        INDEX_HTML_SHA256
    );
    // The recorded media types come from the stored bytes: the entrypoint is
    // recognized as HTML, and the JSON asset as JSON.
    assert_eq!(
        detail.json()["inventory"]["entries"][0]["mediaType"],
        "text/html"
    );
    assert_eq!(
        detail.json()["inventory"]["entries"][1]["mediaType"],
        "application/json"
    );
    assert!(
        !detail.text().contains("versions/"),
        "the version detail disclosed storage placement: {}",
        detail.text()
    );

    // A finalized reservation can no longer be written.
    let late = server
        .put_file(&owner, &upload_id, &file_ids[0], INDEX_HTML)
        .await;
    assert_eq!(late.status, StatusCode::CONFLICT);
    assert_eq!(late.error_code(), "conflict");
}

#[tokio::test]
async fn a_resent_file_replaces_the_stored_object_while_pending() {
    let (server, owner) = owner().await;
    let body = upload_body(&manifest("file", "retry", None), &[("a.bin", 11)]);
    let created = server.create_upload(&owner, "retry-1", &body).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let created = created.json();
    let upload_id = created["uploadId"].as_str().unwrap().to_owned();
    let file_id = created["files"][0]["fileId"].as_str().unwrap().to_owned();

    let first = server
        .put_file(&owner, &upload_id, &file_id, b"hello world")
        .await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.json()["sha256"], HELLO_SHA256);

    let second = server
        .put_file(&owner, &upload_id, &file_id, b"HELLO WORLD")
        .await;
    assert_eq!(second.status, StatusCode::OK);
    assert_eq!(second.json()["sizeBytes"], 11);
    assert_ne!(second.json()["sha256"], HELLO_SHA256);

    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(&owner))
        .await;
    assert_eq!(
        status.json()["storedFiles"].as_array().unwrap().len(),
        1,
        "a retried file must replace, not accumulate"
    );
    assert_eq!(
        status.json()["storedFiles"][0]["sha256"],
        second.json()["sha256"]
    );
}

#[tokio::test]
async fn finalize_waits_for_an_in_flight_replacement_and_commits_matching_bytes() {
    let (server, owner) = owner().await;
    let body = upload_body(&manifest("file", "race", None), &[("a.bin", 11)]);
    let created = server.create_upload(&owner, "race-1", &body).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let created = created.json();
    let upload_id = created["uploadId"].as_str().unwrap().to_owned();
    let artifact_id = created["artifactId"].as_str().unwrap().to_owned();
    let version_id = created["versionId"].as_str().unwrap().to_owned();
    let file_id = created["files"][0]["fileId"].as_str().unwrap().to_owned();

    let first = server
        .put_file(&owner, &upload_id, &file_id, b"hello world")
        .await;
    assert_eq!(first.status, StatusCode::OK);

    // Hold a replacement body open after its first chunk. The PUT has already
    // checked that the upload is pending; finalization must not pass that PUT and
    // commit metadata for the old bytes while the replacement later publishes
    // new bytes at the same object key.
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let replacement = stream::once(async move {
        let _ = started_tx.send(());
        Ok::<_, std::io::Error>(Bytes::from_static(b"goodbye "))
    })
    .chain(stream::once(async move {
        release_rx.await.expect("replacement released");
        Ok::<_, std::io::Error>(Bytes::from_static(b"all"))
    }));
    let uri = format!("/v1/uploads/{upload_id}/files/{file_id}");
    let mut put = Box::pin(server.put(&uri, Some(&owner), &[], Body::from_stream(replacement)));
    tokio::select! {
        result = &mut put => panic!("replacement ended before it was released: {}", result.text()),
        result = started_rx => result.expect("replacement body started"),
    }

    let mut finalize = Box::pin(server.finalize(&owner, &upload_id));
    assert!(
        timeout(Duration::from_millis(200), &mut finalize)
            .await
            .is_err(),
        "finalize passed an in-flight replacement"
    );

    release_tx.send(()).expect("release replacement");
    let replaced = put.await;
    assert_eq!(replaced.status, StatusCode::OK, "{}", replaced.text());
    let finalized = finalize.await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());

    let downloaded = server
        .get(
            &format!("/v1/artifacts/{artifact_id}/versions/{version_id}/files/{file_id}"),
            Some(&owner),
        )
        .await;
    assert_eq!(downloaded.status, StatusCode::OK, "{}", downloaded.text());
    assert_eq!(&downloaded.body[..], b"goodbye all");
}

#[tokio::test]
async fn idempotent_replay_returns_the_stored_reservation_and_conflicts_on_reuse() {
    let (server, owner) = owner().await;
    let body = upload_body(&manifest("file", "replay", None), &[("a.txt", 3)]);
    let first = server.create_upload(&owner, "replay-1", &body).await;
    let second = server.create_upload(&owner, "replay-1", &body).await;
    assert_eq!(first.status, StatusCode::CREATED);
    assert_eq!(second.status, StatusCode::CREATED);
    assert_eq!(
        first.json(),
        second.json(),
        "a replay created a second effect"
    );
    let upload_id = first.json()["uploadId"].as_str().unwrap().to_owned();

    let different = upload_body(&manifest("file", "other", None), &[("b.txt", 4)]);
    let conflict = server.create_upload(&owner, "replay-1", &different).await;
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    assert_eq!(conflict.error_code(), "conflict");

    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(&owner))
        .await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.json()["reservation"]["uploadId"], upload_id.as_str());
    assert_eq!(status.json()["reservation"]["files"][0]["path"], "a.txt");
}

#[tokio::test]
async fn the_idempotency_key_is_required_and_syntax_checked() {
    let (server, owner) = owner().await;
    let body = upload_body(&manifest("file", "keys", None), &[("a.txt", 3)]);

    let missing = server
        .post_json("/v1/uploads", Some(&owner), &[], &body)
        .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    assert_eq!(missing.error_code(), "invalid_request");

    let too_long = "a".repeat(129);
    for key in ["", "has space", "with/slash", too_long.as_str()] {
        let response = server.create_upload(&owner, key, &body).await;
        assert_eq!(
            response.status,
            StatusCode::BAD_REQUEST,
            "key {key:?} was accepted"
        );
        assert_eq!(response.error_code(), "invalid_request", "key {key:?}");
    }

    let accepted = server.create_upload(&owner, &"a".repeat(128), &body).await;
    assert_eq!(accepted.status, StatusCode::CREATED);
}

#[tokio::test]
async fn manifest_and_path_failures_use_the_documented_codes() {
    let (server, owner) = owner().await;
    let cases: Vec<(&str, String, StatusCode, &str)> = vec![
        (
            "unknown envelope member",
            format!(
                r#"{{"manifest":{},"files":[{{"path":"a.txt","sizeBytes":1}}],"storageBucket":"x"}}"#,
                manifest("file", "t", None)
            ),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            "declared file carries a digest",
            format!(
                r#"{{"manifest":{},"files":[{{"path":"a.txt","sizeBytes":1,"sha256":"sha256:00"}}]}}"#,
                manifest("file", "t", None)
            ),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            "fractional declared size",
            format!(
                r#"{{"manifest":{},"files":[{{"path":"a.txt","sizeBytes":1.5}}]}}"#,
                manifest("file", "t", None)
            ),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            "negative declared size",
            format!(
                r#"{{"manifest":{},"files":[{{"path":"a.txt","sizeBytes":-1}}]}}"#,
                manifest("file", "t", None)
            ),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            "manifest schema version",
            upload_body(
                r#"{"schemaVersion":2,"title":"t","kind":"file"}"#,
                &[("a.txt", 1)],
            ),
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
        (
            "unknown manifest member",
            upload_body(
                r#"{"schemaVersion":1,"title":"t","kind":"file","storageBucket":"public"}"#,
                &[("a.txt", 1)],
            ),
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
        (
            "unsupported kind",
            upload_body(
                r#"{"schemaVersion":1,"title":"t","kind":"audio"}"#,
                &[("a.txt", 1)],
            ),
            StatusCode::NOT_IMPLEMENTED,
            "unsupported",
        ),
        (
            "kind casing",
            upload_body(
                r#"{"schemaVersion":1,"title":"t","kind":"FILE"}"#,
                &[("a.txt", 1)],
            ),
            StatusCode::NOT_IMPLEMENTED,
            "unsupported",
        ),
        (
            "entrypoint on a file bundle",
            upload_body(
                r#"{"schemaVersion":1,"title":"t","kind":"file","entrypoint":"a.txt"}"#,
                &[("a.txt", 1)],
            ),
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
        (
            "web bundle without an entrypoint",
            upload_body(
                r#"{"schemaVersion":1,"title":"t","kind":"web"}"#,
                &[("a.txt", 1)],
            ),
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
        (
            "entrypoint outside the declared set",
            upload_body(
                r#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"other.html"}"#,
                &[("a.txt", 1)],
            ),
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
        (
            "empty file set",
            upload_body(&manifest("file", "t", None), &[]),
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
        (
            "zero declared size",
            upload_body(&manifest("file", "t", None), &[("a.txt", 0)]),
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
        (
            "duplicate declared path",
            upload_body(&manifest("file", "t", None), &[("a.txt", 1), ("A.TXT", 1)]),
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
        (
            "traversal path",
            upload_body(&manifest("file", "t", None), &[("../etc/passwd", 1)]),
            StatusCode::BAD_REQUEST,
            "invalid_path",
        ),
        (
            "absolute path",
            upload_body(&manifest("file", "t", None), &[("/etc/passwd", 1)]),
            StatusCode::BAD_REQUEST,
            "invalid_path",
        ),
        (
            "reserved first segment",
            upload_body(&manifest("file", "t", None), &[("_activate/index.html", 1)]),
            StatusCode::BAD_REQUEST,
            "invalid_path",
        ),
        (
            "percent escape",
            upload_body(&manifest("file", "t", None), &[("a%2fb.txt", 1)]),
            StatusCode::BAD_REQUEST,
            "invalid_path",
        ),
        (
            "backslash separator",
            upload_body(&manifest("file", "t", None), &[("a\\b.txt", 1)]),
            StatusCode::BAD_REQUEST,
            "invalid_path",
        ),
    ];

    for (index, (label, body, status, code)) in cases.into_iter().enumerate() {
        let key = format!("case-{index}");
        let response = server.create_upload(&owner, &key, &body).await;
        assert_eq!(response.status, status, "{label}: {}", response.text());
        assert_eq!(response.error_code(), code, "{label}: {}", response.text());
    }
}

#[tokio::test]
async fn reservation_rejects_bundles_outside_the_configured_limits() {
    let server = TestServer::with_limits(tight_limits()).await;
    let owner = server.credential("owner-a", &[Scope::Upload]).await;
    let cases: Vec<(&str, String)> = vec![
        (
            "per-file size",
            upload_body(&manifest("file", "t", None), &[("a.txt", 65)]),
        ),
        (
            "total size",
            upload_body(
                &manifest("file", "t", None),
                &[("a.txt", 60), ("b.txt", 60)],
            ),
        ),
        (
            "file count",
            upload_body(
                &manifest("file", "t", None),
                &[("a.txt", 1), ("b.txt", 1), ("c.txt", 1)],
            ),
        ),
        (
            "path bytes",
            upload_body(&manifest("file", "t", None), &[(&"a".repeat(1100), 1)]),
        ),
        (
            "title characters",
            upload_body(&manifest("file", "too long title", None), &[("a.txt", 1)]),
        ),
        (
            "manifest bytes",
            upload_body(
                &format!(
                    r#"{{"schemaVersion":1,{}"title":"t","kind":"file"}}"#,
                    " ".repeat(100)
                ),
                &[("a.txt", 1)],
            ),
        ),
    ];

    for (index, (label, body)) in cases.into_iter().enumerate() {
        let key = format!("limit-{index}");
        let response = server.create_upload(&owner, &key, &body).await;
        assert_eq!(
            response.status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{label}: {}",
            response.text()
        );
        assert_eq!(response.error_code(), "limit_exceeded", "{label}");
    }
}

#[tokio::test]
async fn an_oversized_request_body_is_refused_without_echoing_it() {
    let server = TestServer::with_limits(tight_limits()).await;
    let owner = server.credential("owner-a", &[Scope::Upload]).await;
    let padding = "x".repeat(8 * 1024);
    let body = format!(
        r#"{{"manifest":{},"files":[{{"path":"a.txt","sizeBytes":1}}],"padding":"{padding}"}}"#,
        manifest("file", "t", None)
    );
    let response = server.create_upload(&owner, "oversized", &body).await;
    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(response.error_code(), "limit_exceeded");
    assert!(
        !response.text().contains("padding"),
        "the response echoed the request body: {}",
        response.text()
    );
}

#[tokio::test]
async fn a_transfer_that_does_not_match_the_declaration_leaves_no_file() {
    let (server, owner) = owner().await;
    let body = upload_body(&manifest("file", "sizes", None), &[("a.bin", 8)]);
    let created = server.create_upload(&owner, "sizes-1", &body).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let created = created.json();
    let upload_id = created["uploadId"].as_str().unwrap().to_owned();
    let file_id = created["files"][0]["fileId"].as_str().unwrap().to_owned();
    let uri = format!("/v1/uploads/{upload_id}/files/{file_id}");

    let longer = server
        .put(&uri, Some(&owner), &[], Body::from(vec![b'x'; 10]))
        .await;
    assert_eq!(longer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(longer.error_code(), "limit_exceeded");

    let shorter = server
        .put(&uri, Some(&owner), &[], Body::from(vec![b'x'; 4]))
        .await;
    assert_eq!(shorter.status, StatusCode::BAD_REQUEST);
    assert_eq!(shorter.error_code(), "invalid_request");

    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(&owner))
        .await;
    assert!(
        status.json()["storedFiles"].as_array().unwrap().is_empty(),
        "a failed transfer left a readable file: {}",
        status.text()
    );

    let premature = server.finalize(&owner, &upload_id).await;
    assert_eq!(premature.status, StatusCode::BAD_REQUEST);
    assert_eq!(premature.error_code(), "invalid_request");

    // `Content-Length` is not the limit: a too small one changes nothing, and a
    // too large one is refused before the body is read.
    let lying_small = server
        .put(
            &uri,
            Some(&owner),
            &[("content-length", "4")],
            Body::from(vec![b'y'; 8]),
        )
        .await;
    assert_eq!(lying_small.status, StatusCode::OK, "{}", lying_small.text());
    assert_eq!(lying_small.json()["sizeBytes"], 8);

    let lying_large = server
        .put(
            &uri,
            Some(&owner),
            &[("content-length", "9")],
            Body::from(vec![b'z'; 8]),
        )
        .await;
    assert_eq!(lying_large.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(lying_large.error_code(), "limit_exceeded");

    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(&owner))
        .await;
    assert_eq!(
        status.json()["storedFiles"][0]["sizeBytes"],
        8,
        "the stored file should be the one the counting read accepted: {}",
        status.text()
    );
    assert_eq!(
        status.json()["storedFiles"][0]["sha256"]
            .as_str()
            .unwrap()
            .len(),
        "sha256:".len() + 64
    );
    let finalized = server.finalize(&owner, &upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
}

#[tokio::test]
async fn a_transfer_that_stalls_past_the_upload_deadline_is_rejected() {
    // A real one-second deadline: the transfer path also drives file writes and
    // SQLite, so this test uses wall-clock time rather than a paused clock. The
    // stream-level deadline behaviour is unit-tested in `src/body.rs` with
    // virtual time.
    let limits = Limits {
        max_upload_duration_seconds: 1,
        ..Limits::conservative_defaults()
    };
    let server = TestServer::with_limits(limits).await;
    let owner = server.credential("owner-a", &[Scope::Upload]).await;
    let body = upload_body(&manifest("file", "stall", None), &[("a.bin", 4)]);
    let created = server.create_upload(&owner, "stall-1", &body).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let created = created.json();
    let upload_id = created["uploadId"].as_str().unwrap().to_owned();
    let file_id = created["files"][0]["fileId"].as_str().unwrap().to_owned();
    let uri = format!("/v1/uploads/{upload_id}/files/{file_id}");

    // Two bytes, then nothing: only the deadline can end this transfer.
    let stalled =
        futures_util::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(b"ab"))])
            .chain(futures_util::stream::pending());
    let response = server
        .put(&uri, Some(&owner), &[], Body::from_stream(stalled))
        .await;
    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(response.error_code(), "limit_exceeded");

    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(&owner))
        .await;
    assert!(
        status.json()["storedFiles"].as_array().unwrap().is_empty(),
        "a stalled transfer left a readable file: {}",
        status.text()
    );

    // The reservation is still usable: the failed transfer released its bytes.
    let retried = server.put_file(&owner, &upload_id, &file_id, b"done").await;
    assert_eq!(retried.status, StatusCode::OK, "{}", retried.text());
    assert_eq!(
        server.finalize(&owner, &upload_id).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn an_expired_reservation_cannot_be_written_and_releases_its_quota() {
    let limits = Limits {
        max_concurrent_uploads_per_credential: 1,
        ..Limits::conservative_defaults()
    };
    let server = TestServer::with_limits(limits).await;
    let owner = server.credential("owner-a", &[Scope::Upload]).await;
    let body = upload_body(&manifest("file", "expiring", None), &[("a.txt", 3)]);

    let first = server.create_upload(&owner, "expiring-1", &body).await;
    assert_eq!(first.status, StatusCode::CREATED);
    let upload_id = first.json()["uploadId"].as_str().unwrap().to_owned();
    let file_id = first.json()["files"][0]["fileId"]
        .as_str()
        .unwrap()
        .to_owned();

    let limited = server.create_upload(&owner, "expiring-2", &body).await;
    assert_eq!(limited.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(limited.error_code(), "limit_exceeded");

    // Move past the reservation's expiry.
    server
        .clock
        .advance(limits.upload_expiry_seconds as i64 + 1);

    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(&owner))
        .await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.json()["reservation"]["state"], "expired");

    let written = server.put_file(&owner, &upload_id, &file_id, b"abc").await;
    assert_eq!(written.status, StatusCode::CONFLICT);
    assert_eq!(written.error_code(), "conflict");

    let finalized = server.finalize(&owner, &upload_id).await;
    assert_eq!(finalized.status, StatusCode::CONFLICT);
    assert_eq!(finalized.error_code(), "conflict");

    // The expiry sweep released the credential's only concurrency slot.
    let after = server.create_upload(&owner, "expiring-3", &body).await;
    assert_eq!(after.status, StatusCode::CREATED, "{}", after.text());
}

#[tokio::test]
async fn unknown_and_malformed_upload_identifiers_are_rejected() {
    let (server, owner) = owner().await;
    let unknown = support::UNKNOWN_UPLOAD;

    let status = server
        .get(&format!("/v1/uploads/{unknown}"), Some(&owner))
        .await;
    assert_eq!(status.status, StatusCode::NOT_FOUND);
    assert_eq!(status.error_code(), "not_found");

    let finalized = server.finalize(&owner, unknown).await;
    assert_eq!(finalized.status, StatusCode::NOT_FOUND);

    let malformed = server.get("/v1/uploads/not-an-upload", Some(&owner)).await;
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);
    assert_eq!(malformed.error_code(), "invalid_request");

    // An identifier that is valid but belongs to no reservation in this
    // credential's namespace, used as a file identifier.
    let body = upload_body(&manifest("file", "files", None), &[("a.txt", 1)]);
    let created = server.create_upload(&owner, "files-1", &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let upload_id = created.json()["uploadId"].as_str().unwrap().to_owned();
    let other = support::UNKNOWN_FILE;
    let response = server.put_file(&owner, &upload_id, other, b"a").await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.error_code(), "not_found");

    let response = server.put_file(&owner, &upload_id, "fl_NOTHEX", b"a").await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.error_code(), "invalid_request");
}

#[tokio::test]
async fn finalize_rejects_a_body() {
    let (server, owner) = owner().await;
    let body = upload_body(&manifest("file", "empty", None), &[("a.txt", 1)]);
    let created = server.create_upload(&owner, "empty-1", &body).await;
    let upload_id = created.json()["uploadId"].as_str().unwrap().to_owned();
    let response = server
        .post_json(
            &format!("/v1/uploads/{upload_id}/finalize"),
            Some(&owner),
            &[],
            r#"{"artifact":"unexpected"}"#,
        )
        .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.error_code(), "invalid_request");
}

#[tokio::test]
async fn a_rejected_request_leaves_no_reservation_behind() {
    let limits = Limits {
        max_concurrent_uploads_per_credential: 1,
        ..Limits::conservative_defaults()
    };
    let server = TestServer::with_limits(limits).await;
    let owner = server.credential("owner-a", &[Scope::Upload]).await;

    // A rejected reservation must not consume the credential's only slot.
    let invalid = upload_body(&manifest("file", "t", None), &[("a.txt", 0)]);
    let response = server.create_upload(&owner, "invalid-1", &invalid).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);

    let valid = upload_body(&manifest("file", "t", None), &[("a.txt", 1)]);
    let accepted = server.create_upload(&owner, "valid-1", &valid).await;
    assert_eq!(accepted.status, StatusCode::CREATED, "{}", accepted.text());
}

#[tokio::test]
async fn a_client_that_disconnects_mid_transfer_leaves_no_file() {
    let (server, owner) = owner().await;
    let body = upload_body(&manifest("file", "disconnect", None), &[("a.bin", 8)]);
    let created = server.create_upload(&owner, "disconnect-1", &body).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let created = created.json();
    let upload_id = created["uploadId"].as_str().unwrap().to_owned();
    let file_id = created["files"][0]["fileId"].as_str().unwrap().to_owned();
    let uri = format!("/v1/uploads/{upload_id}/files/{file_id}");

    // The body fails after two bytes, which is what a dropped connection does to
    // the request stream.
    let interrupted = futures_util::stream::iter(vec![
        Ok::<_, std::io::Error>(Bytes::from_static(b"ab")),
        Err(std::io::Error::other("the client went away")),
    ]);
    let response = server
        .put(&uri, Some(&owner), &[], Body::from_stream(interrupted))
        .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.error_code(), "invalid_request");

    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(&owner))
        .await;
    assert!(
        status.json()["storedFiles"].as_array().unwrap().is_empty(),
        "an interrupted transfer left a readable file: {}",
        status.text()
    );
    // The bytes written so far are released, not parked in staging.
    for directory in ["temporary", "multipart"] {
        let path = server.layout().storage_root().join(directory);
        assert_eq!(
            std::fs::read_dir(&path)
                .map(|entries| entries.count())
                .unwrap_or(0),
            0,
            "an interrupted transfer left files in {directory}/"
        );
    }

    // The reservation is still usable.
    let retried = server
        .put_file(&owner, &upload_id, &file_id, b"complete")
        .await;
    assert_eq!(retried.status, StatusCode::OK, "{}", retried.text());
    assert_eq!(
        server.finalize(&owner, &upload_id).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn aborting_an_upload_releases_its_slot_at_once_and_refuses_further_writes() {
    let limits = Limits {
        max_concurrent_uploads_per_credential: 1,
        ..Limits::conservative_defaults()
    };
    let server = TestServer::with_limits(limits).await;
    let owner = server
        .credential("owner-a", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let body = upload_body(
        &manifest("file", "abandoned", None),
        &[("a.txt", 3), ("b.txt", 3)],
    );

    let first = server.create_upload(&owner, "abort-1", &body).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let first = first.json();
    let upload_id = first["uploadId"].as_str().unwrap().to_owned();
    let artifact_id = first["artifactId"].as_str().unwrap().to_owned();
    let file = |index: usize| first["files"][index]["fileId"].as_str().unwrap().to_owned();
    // One file is stored before the abort and one is not.
    let stored = server.put_file(&owner, &upload_id, &file(0), b"abc").await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());

    let limited = server.create_upload(&owner, "abort-2", &body).await;
    assert_eq!(limited.error_code(), "limit_exceeded");

    let uri = format!("/v1/uploads/{upload_id}");
    let aborted = server.delete(&uri, Some(&owner)).await;
    assert_eq!(aborted.status, StatusCode::NO_CONTENT, "{}", aborted.text());
    assert_eq!(aborted.text(), "");

    // The slot is free without waiting for the expiry.
    let after = server.create_upload(&owner, "abort-3", &body).await;
    assert_eq!(after.status, StatusCode::CREATED, "{}", after.text());

    let status = server.get(&uri, Some(&owner)).await;
    assert_eq!(status.json()["reservation"]["state"], "aborted");
    let written = server.put_file(&owner, &upload_id, &file(1), b"abc").await;
    assert_eq!(written.status, StatusCode::CONFLICT);
    assert_eq!(written.error_code(), "conflict");
    let finalized = server.finalize(&owner, &upload_id).await;
    assert_eq!(finalized.status, StatusCode::CONFLICT);
    assert_eq!(finalized.error_code(), "conflict");
    let artifact = server
        .get(&format!("/v1/artifacts/{artifact_id}"), Some(&owner))
        .await;
    assert_eq!(artifact.status, StatusCode::NOT_FOUND);

    // A repeated abort changes nothing and succeeds.
    let again = server.delete(&uri, Some(&owner)).await;
    assert_eq!(again.status, StatusCode::NO_CONTENT);
    let status = server.get(&uri, Some(&owner)).await;
    assert_eq!(status.json()["reservation"]["state"], "aborted");
}

#[tokio::test]
async fn an_abort_is_refused_for_another_caller_and_for_a_committed_upload() {
    let server = TestServer::start().await;
    let owner = server
        .credential("owner-a", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let body = upload_body(&manifest("file", "kept", None), &[("a.txt", 3)]);
    let created = server.create_upload(&owner, "kept-1", &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created = created.json();
    let upload_id = created["uploadId"].as_str().unwrap().to_owned();
    let artifact_id = created["artifactId"].as_str().unwrap().to_owned();
    let file_id = created["files"][0]["fileId"].as_str().unwrap().to_owned();
    let uri = format!("/v1/uploads/{upload_id}");

    let anonymous = server.delete(&uri, None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let reader = server.credential("owner-a", &[Scope::ReadPrivate]).await;
    let unscoped = server.delete(&uri, Some(&reader)).await;
    assert_eq!(unscoped.status, StatusCode::FORBIDDEN);
    // Another credential, in the same namespace or in another, learns nothing.
    for namespace in ["owner-a", "owner-b"] {
        let other = server.credential(namespace, &[Scope::Upload]).await;
        let refused = server.delete(&uri, Some(&other)).await;
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{namespace}");
        assert_eq!(refused.error_code(), "not_found");
    }
    let unknown = server
        .delete(
            &format!("/v1/uploads/{}", support::UNKNOWN_UPLOAD),
            Some(&owner),
        )
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    let malformed = server
        .delete("/v1/uploads/not-an-upload", Some(&owner))
        .await;
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);
    assert_eq!(malformed.error_code(), "invalid_request");

    // None of the refusals changed the reservation: it still finalizes.
    let stored = server.put_file(&owner, &upload_id, &file_id, b"abc").await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
    let finalized = server.finalize(&owner, &upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());

    // A committed version is removed by deleting the artifact, not this way.
    let late = server.delete(&uri, Some(&owner)).await;
    assert_eq!(late.status, StatusCode::CONFLICT);
    assert_eq!(late.error_code(), "conflict");
    let artifact = server
        .get(&format!("/v1/artifacts/{artifact_id}"), Some(&owner))
        .await;
    assert_eq!(artifact.status, StatusCode::OK, "{}", artifact.text());
}
