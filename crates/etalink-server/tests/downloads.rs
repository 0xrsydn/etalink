//! Download tests: response headers, `HEAD`, single bounded ranges, conditional
//! requests, tombstone denial, chunked reads of large files, and cancellation of
//! a storage stream when the client goes away.

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use etalink_core::{Limits, Scope};

use support::{
    HELLO, HELLO_SHA256, Published, TestCredential, TestServer, UNKNOWN_ARTIFACT, UNKNOWN_VERSION,
};

/// A server, its credential, and one published single-file artifact.
async fn published() -> (TestServer, TestCredential, Published) {
    let server = TestServer::start().await;
    let owner = server
        .credential(
            "owner-a",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
        )
        .await;
    let published = server.publish_file(&owner, "payload.bin", HELLO).await;
    (server, owner, published)
}

fn etag() -> String {
    format!("\"{HELLO_SHA256}\"")
}

#[tokio::test]
async fn download_headers_come_from_the_committed_inventory() {
    let (server, owner, published) = published().await;
    let response = server.get(&published.file_uri(0), Some(&owner)).await;

    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body.as_ref(), HELLO);
    assert_eq!(
        response.required_header(header::CONTENT_TYPE.as_str()),
        "application/octet-stream"
    );
    assert_eq!(
        response.required_header(header::CONTENT_LENGTH.as_str()),
        HELLO.len().to_string()
    );
    assert_eq!(
        response.required_header(header::CONTENT_DISPOSITION.as_str()),
        "attachment"
    );
    assert_eq!(response.required_header(header::ETAG.as_str()), etag());
    assert_eq!(
        response.required_header(header::CACHE_CONTROL.as_str()),
        "private, no-store"
    );
    assert_eq!(
        response.required_header(header::X_CONTENT_TYPE_OPTIONS.as_str()),
        "nosniff"
    );
    assert_eq!(
        response.required_header(header::ACCEPT_RANGES.as_str()),
        "bytes"
    );
    assert!(
        !response
            .required_header(header::CONTENT_DISPOSITION.as_str())
            .contains("inline"),
        "a private download must never be inlined"
    );
}

#[tokio::test]
async fn head_answers_from_metadata_without_a_body() {
    let (server, owner, published) = published().await;
    let uri = published.file_uri(0);

    let get = server.get(&uri, Some(&owner)).await;
    let head = server.head(&uri, Some(&owner)).await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(head.body.is_empty(), "HEAD returned a body");
    for name in [
        header::CONTENT_TYPE.as_str(),
        header::CONTENT_LENGTH.as_str(),
        header::CONTENT_DISPOSITION.as_str(),
        header::ETAG.as_str(),
        header::CACHE_CONTROL.as_str(),
        header::X_CONTENT_TYPE_OPTIONS.as_str(),
    ] {
        assert_eq!(
            head.required_header(name),
            get.required_header(name),
            "HEAD and GET disagree on {name}"
        );
    }

    let ranged = server
        .head_with(&uri, Some(&owner), &[("range", "bytes=0-4")])
        .await;
    assert_eq!(ranged.status, StatusCode::PARTIAL_CONTENT);
    assert!(ranged.body.is_empty());
    assert_eq!(
        ranged.required_header(header::CONTENT_RANGE.as_str()),
        format!("bytes 0-4/{}", HELLO.len())
    );
    assert_eq!(ranged.required_header(header::CONTENT_LENGTH.as_str()), "5");
}

#[tokio::test]
async fn a_single_bounded_range_is_answered() {
    let (server, owner, published) = published().await;
    let uri = published.file_uri(0);
    let size = HELLO.len();

    let cases: Vec<(&str, &str, &[u8])> = vec![
        ("bytes=0-4", "0-4", &HELLO[0..5]),
        ("bytes=6-", "6-10", &HELLO[6..11]),
        ("bytes=-5", "6-10", &HELLO[6..11]),
        ("bytes=0-999", "0-10", HELLO),
        ("bytes=10-10", "10-10", &HELLO[10..11]),
    ];
    for (range, expected_range, expected_body) in cases {
        let response = server
            .get_with(&uri, Some(&owner), &[("range", range)])
            .await;
        assert_eq!(
            response.status,
            StatusCode::PARTIAL_CONTENT,
            "{range}: {}",
            response.text()
        );
        assert_eq!(response.body.as_ref(), expected_body, "{range}");
        let expected = format!("bytes {expected_range}/{size}");
        assert_eq!(
            response.required_header(header::CONTENT_RANGE.as_str()),
            expected,
            "{range}"
        );
        assert_eq!(
            response.required_header(header::CONTENT_LENGTH.as_str()),
            expected_body.len().to_string(),
            "{range}"
        );
        assert_eq!(response.required_header(header::ETAG.as_str()), etag());
        assert_eq!(
            response.required_header(header::CACHE_CONTROL.as_str()),
            "private, no-store"
        );
    }
}

#[tokio::test]
async fn malformed_unsatisfiable_and_multi_part_ranges_are_rejected() {
    let (server, owner, published) = published().await;
    let uri = published.file_uri(0);

    for range in [
        "bytes=11-",
        "bytes=99-100",
        "bytes=-0",
        "bytes=0-1,3-4",
        "bytes=abc",
        "items=0-1",
        "bytes=5-4",
        "bytes=",
        "bytes",
    ] {
        let response = server
            .get_with(&uri, Some(&owner), &[("range", range)])
            .await;
        assert!(
            response.status == StatusCode::RANGE_NOT_SATISFIABLE
                || response.status == StatusCode::BAD_REQUEST,
            "{range} answered {}",
            response.status
        );
        assert_eq!(response.error_code(), "invalid_request", "{range}");
    }

    // A syntactically valid but unsatisfiable range is exactly `416`; a malformed
    // one is `400`. The contract pins the code, not one status for both.
    let unsatisfiable = server
        .get_with(&uri, Some(&owner), &[("range", "bytes=11-")])
        .await;
    assert_eq!(unsatisfiable.status, StatusCode::RANGE_NOT_SATISFIABLE);
    let malformed = server
        .get_with(&uri, Some(&owner), &[("range", "bytes=5-4")])
        .await;
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);

    // `If-Range` is refused rather than answered partially.
    let if_range = server
        .get_with(
            &uri,
            Some(&owner),
            &[("range", "bytes=0-4"), ("if-range", &etag())],
        )
        .await;
    assert_eq!(if_range.status, StatusCode::BAD_REQUEST);
    assert_eq!(if_range.error_code(), "invalid_request");

    // A second `Range` header is refused for the same reason.
    let repeated = server
        .get_with(
            &uri,
            Some(&owner),
            &[("range", "bytes=0-4"), ("range", "bytes=6-10")],
        )
        .await;
    assert_eq!(repeated.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_range_above_max_range_bytes_is_refused_but_a_full_download_is_not() {
    let limits = Limits {
        max_range_bytes: 4,
        ..Limits::conservative_defaults()
    };
    let server = TestServer::with_limits(limits).await;
    let owner = server
        .credential("owner-a", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let published = server.publish_file(&owner, "payload.bin", HELLO).await;
    let uri = published.file_uri(0);

    // A range at the bound is served.
    let at_bound = server
        .get_with(&uri, Some(&owner), &[("range", "bytes=0-3")])
        .await;
    assert_eq!(at_bound.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(at_bound.body.as_ref(), &HELLO[0..4]);

    // Anything above it is refused, including a range that covers everything.
    for range in ["bytes=0-4", "bytes=0-", "bytes=-11", "bytes=0-999"] {
        let response = server
            .get_with(&uri, Some(&owner), &[("range", range)])
            .await;
        assert_eq!(
            response.status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{range}: {}",
            response.text()
        );
        assert_eq!(response.error_code(), "limit_exceeded", "{range}");
    }

    // A plain download is not a range request: it streams the whole file in
    // storage calls bounded by `maxRangeBytes`.
    let full = server.get(&uri, Some(&owner)).await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.body.as_ref(), HELLO);
    assert_eq!(
        full.required_header(header::CONTENT_LENGTH.as_str()),
        HELLO.len().to_string()
    );
}

#[tokio::test]
async fn a_file_larger_than_one_storage_range_downloads_completely() {
    let limits = Limits {
        max_range_bytes: 1024,
        max_file_bytes: 1 << 20,
        ..Limits::conservative_defaults()
    };
    let server = TestServer::with_limits(limits).await;
    let owner = server
        .credential("owner-a", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let content: Vec<u8> = (0..3000u32).map(|value| (value % 251) as u8).collect();
    let published = server.publish_file(&owner, "big.bin", &content).await;
    let uri = published.file_uri(0);

    let full = server.get(&uri, Some(&owner)).await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.body.len(), content.len(), "a chunked read truncated");
    assert_eq!(full.body.as_ref(), content.as_slice());

    let ranged = server
        .get_with(&uri, Some(&owner), &[("range", "bytes=1000-1999")])
        .await;
    assert_eq!(ranged.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged.body.as_ref(), &content[1000..2000]);
    assert_eq!(
        ranged.required_header(header::CONTENT_RANGE.as_str()),
        format!("bytes 1000-1999/{}", content.len())
    );
}

#[tokio::test]
async fn conditional_requests_answer_304_and_only_after_authorization() {
    let (server, owner, published) = published().await;
    let uri = published.file_uri(0);

    let not_modified = server
        .get_with(&uri, Some(&owner), &[("if-none-match", &etag())])
        .await;
    assert_eq!(not_modified.status, StatusCode::NOT_MODIFIED);
    assert!(not_modified.body.is_empty(), "a 304 carried a body");
    assert_eq!(not_modified.required_header(header::ETAG.as_str()), etag());
    assert_eq!(
        not_modified.required_header(header::CACHE_CONTROL.as_str()),
        "private, no-store"
    );
    assert!(
        not_modified
            .header(header::CONTENT_LENGTH.as_str())
            .is_none(),
        "a 304 must not claim a representation length: {:?}",
        not_modified.headers
    );

    // `*` matches any existing representation.
    let any = server
        .get_with(&uri, Some(&owner), &[("if-none-match", "*")])
        .await;
    assert_eq!(any.status, StatusCode::NOT_MODIFIED);

    // `If-None-Match` takes precedence over `Range`.
    let precedence = server
        .get_with(
            &uri,
            Some(&owner),
            &[("if-none-match", &etag()), ("range", "bytes=0-4")],
        )
        .await;
    assert_eq!(precedence.status, StatusCode::NOT_MODIFIED);

    // `HEAD` answers 304 too, without a body.
    let head = server
        .head_with(&uri, Some(&owner), &[("if-none-match", &etag())])
        .await;
    assert_eq!(head.status, StatusCode::NOT_MODIFIED);
    assert!(head.body.is_empty());

    // A weak validator and a list are matched, a different tag is not.
    for value in [format!("W/{}", etag()), format!("\"other\", {}", etag())] {
        let response = server
            .get_with(&uri, Some(&owner), &[("if-none-match", &value)])
            .await;
        assert_eq!(response.status, StatusCode::NOT_MODIFIED, "{value}");
    }
    let stale = server
        .get_with(&uri, Some(&owner), &[("if-none-match", "\"sha256:00\"")])
        .await;
    assert_eq!(stale.status, StatusCode::OK);
    assert_eq!(stale.body.as_ref(), HELLO);
}

#[tokio::test]
async fn tombstoned_artifacts_deny_every_read_and_repeat_their_tombstone() {
    let (server, owner, published) = published().await;

    let deleted = server.delete(&published.artifact_uri(), Some(&owner)).await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    assert_eq!(deleted.json()["state"], "tombstoned");
    assert_eq!(deleted.json()["artifactId"], published.artifact_id.as_str());
    let deleted_at = deleted.json()["deletedAt"].as_i64().unwrap();

    for uri in [
        published.artifact_uri(),
        format!("{}/versions", published.artifact_uri()),
        published.version_uri(),
        published.file_uri(0),
    ] {
        let response = server.get(&uri, Some(&owner)).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(response.error_code(), "not_found", "{uri}");
    }
    let head = server.head(&published.file_uri(0), Some(&owner)).await;
    assert_eq!(head.status, StatusCode::NOT_FOUND);
    let unknown = server
        .get(&format!("/v1/artifacts/{UNKNOWN_ARTIFACT}"), Some(&owner))
        .await;
    assert_eq!(
        server
            .get(&published.artifact_uri(), Some(&owner))
            .await
            .body,
        unknown.body,
        "a tombstone was distinguishable from an unknown identifier"
    );

    // Repeating the delete returns the stored tombstone, not a new one.
    let repeated = server.delete(&published.artifact_uri(), Some(&owner)).await;
    assert_eq!(repeated.status, StatusCode::OK);
    assert_eq!(repeated.json()["deletedAt"], deleted_at);
    assert_eq!(repeated.json(), deleted.json());

    // A tombstoned version cannot be downloaded, even with a valid range and
    // conditional header, and even by the credential that deleted it.
    let response = server
        .get_with(
            &published.file_uri(0),
            Some(&owner),
            &[("range", "bytes=0-4"), ("if-none-match", "*")],
        )
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_missing_object_answers_not_found_rather_than_a_truncated_body() {
    let (server, owner, published) = published().await;

    // Remove the committed object behind the API's back: the contract says
    // storage placement is never disclosed, and a read must not answer 200 with a
    // body that stops immediately.
    let key = format!(
        "versions/{}/{}",
        published.version_id, published.file_ids[0]
    );
    let path = server.layout().storage_root().join("objects").join(key);
    std::fs::remove_file(&path).expect("the stored object");

    let response = server.get(&published.file_uri(0), Some(&owner)).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.error_code(), "not_found");
}

/// Counts the open handles that point into the storage root.
///
/// The filesystem adapter holds one open handle per in-flight range read, so this
/// is the observable form of "the storage stream was cancelled". It is the only
/// way to observe cancellation through the public API: a test double that
/// reported its own drops would not exercise the real adapter, and the trait
/// exposes no cancellation callback.
#[cfg(target_os = "linux")]
fn open_storage_handles(root: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        panic!("this test needs /proc/self/fd");
    };
    entries
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target.starts_with(root))
        .count()
}

/// A client that goes away before reading the body must not keep the storage
/// handle (or the work behind it) alive.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_the_response_body_releases_the_storage_handle() {
    let (server, owner, published) = published().await;
    let root = server
        .layout()
        .storage_root()
        .canonicalize()
        .expect("the storage root exists after a publish");
    let baseline = open_storage_handles(&root);

    let request = Request::builder()
        .method(Method::GET)
        .uri(published.file_uri(0))
        .header(header::AUTHORIZATION, owner.authorization())
        .body(Body::empty())
        .unwrap();
    let response = server.send_raw(request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        open_storage_handles(&root),
        baseline + 1,
        "an in-flight download holds no storage handle"
    );

    // The client disconnects: the response body is dropped unread.
    drop(response);
    assert_eq!(
        open_storage_handles(&root),
        baseline,
        "dropping the response body left the storage handle open"
    );

    // Reading a download to the end releases the handle as well.
    let request = Request::builder()
        .method(Method::GET)
        .uri(published.file_uri(0))
        .header(header::AUTHORIZATION, owner.authorization())
        .body(Body::empty())
        .unwrap();
    let response = server.send_raw(request).await;
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .expect("a complete body")
        .to_bytes();
    assert_eq!(bytes.as_ref(), HELLO);
    assert_eq!(open_storage_handles(&root), baseline);
}

#[tokio::test]
async fn a_version_detail_of_an_unknown_version_is_not_found() {
    let (server, owner, published) = published().await;
    let response = server
        .get(
            &format!(
                "/v1/artifacts/{}/versions/{UNKNOWN_VERSION}",
                published.artifact_id
            ),
            Some(&owner),
        )
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.error_code(), "not_found");
}
