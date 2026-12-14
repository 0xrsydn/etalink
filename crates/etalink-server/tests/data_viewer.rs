//! The `data-viewer-v1` Presentation Profile through the real routers, the
//! real SQLite store, and the filesystem object store: capability reports,
//! admission, Parquet recognition on upload, the version routes, range CORS,
//! and authorization of every request shape on the new routes.
//!
//! The Parquet files here are synthetic containers (magic, binary body, footer
//! length, magic): the server checks only those bytes and never decodes a
//! column. A real reader runs in the browser suite (`tests/browser`).

mod support;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use http_body_util::BodyExt;

use etalink_core::{Limits, PresentationProfile, Scope};
use support::{
    INDEX_HTML, PUBLIC_BASE, Published, TestCredential, TestResponse, TestServer, json_text,
};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

const PARQUET_TYPE: &str = "application/vnd.apache.parquet";
const PROFILE: &[PresentationProfile] = &[PresentationProfile::DataViewerV1];

/// A synthetic Parquet container: the magic, `columns` binary bytes, a footer
/// of `footer` bytes, its little-endian length, and the magic.
fn parquet(columns: usize, footer: usize) -> Vec<u8> {
    let mut bytes = b"PAR1".to_vec();
    bytes.extend((0..columns).map(|index| (index % 251) as u8));
    bytes.extend((0..footer).map(|index| (index % 7) as u8 + 0x10));
    bytes.extend_from_slice(&u32::try_from(footer).unwrap().to_le_bytes());
    bytes.extend_from_slice(b"PAR1");
    bytes
}

/// The whole data-viewer policy for a page or file under `scope`.
fn data_viewer_policy(scope: &str) -> String {
    format!(
        "sandbox allow-scripts allow-downloads; default-src 'none'; \
         script-src {scope} 'unsafe-inline' 'wasm-unsafe-eval'; \
         style-src {scope} 'unsafe-inline' blob: data:; img-src {scope} blob: data:; \
         media-src {scope} blob: data:; font-src {scope} data:; \
         connect-src {scope} blob: data:; worker-src blob:; frame-src 'none'; \
         object-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'"
    )
}

/// The headers every public file response carries, whatever the profile.
fn assert_public_headers(response: &TestResponse, what: &str) {
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("cache-control", "no-cache"),
        ("referrer-policy", "no-referrer"),
        ("x-robots-tag", "noindex, nofollow, noarchive"),
        ("access-control-allow-origin", "*"),
        ("cross-origin-resource-policy", "cross-origin"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=(), usb=(), serial=(), \
             payment=(), display-capture=()",
        ),
    ] {
        assert_eq!(response.required_header(name), value, "{what}: {name}");
    }
}

/// The whole default policy, unchanged by the profile.
fn default_policy(scope: &str) -> String {
    format!(
        "sandbox allow-scripts allow-downloads; default-src 'none'; \
         script-src {scope} 'unsafe-inline' 'unsafe-eval' blob: data:; \
         style-src {scope} 'unsafe-inline' blob: data:; img-src {scope} blob: data:; \
         media-src {scope} blob: data:; font-src {scope} data:; \
         connect-src {scope} blob: data:; worker-src 'none'; frame-src 'none'; \
         object-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'"
    )
}

fn data_viewer_manifest(title: &str) -> String {
    format!(
        r#"{{"schemaVersion":1,"title":{},"kind":"web","entrypoint":"index.html","presentationProfile":"data-viewer-v1"}}"#,
        json_text(title)
    )
}

async fn enabled() -> (TestServer, TestCredential) {
    enabled_with(Limits::conservative_defaults()).await
}

async fn enabled_with(limits: Limits) -> (TestServer, TestCredential) {
    let server = TestServer::with_profiles(None, limits, None, PROFILE).await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    (server, owner)
}

/// Commits a data-viewer bundle: `index.html` and `data/laws.parquet`.
async fn publish_viewer(
    server: &TestServer,
    owner: &TestCredential,
    artifact_id: Option<&str>,
    data: &[u8],
) -> Published {
    server
        .publish_manifest(
            owner,
            &data_viewer_manifest("Law catalog"),
            artifact_id,
            &[("index.html", INDEX_HTML), ("data/laws.parquet", data)],
        )
        .await
}

/// Creates a publication and returns its public path (`/p/…/`).
async fn make_public(server: &TestServer, owner: &TestCredential, route: &str) -> String {
    let response = server
        .request(Method::POST, route, Some(owner), &[], Body::empty())
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    response.json()["url"]
        .as_str()
        .unwrap()
        .strip_prefix(PUBLIC_BASE)
        .unwrap()
        .to_owned()
}

async fn artifact_link(
    server: &TestServer,
    owner: &TestCredential,
    published: &Published,
) -> String {
    make_public(
        server,
        owner,
        &format!("/v1/artifacts/{}/publication", published.artifact_id),
    )
    .await
}

async fn version_link(
    server: &TestServer,
    owner: &TestCredential,
    published: &Published,
) -> String {
    make_public(
        server,
        owner,
        &format!("/v1/versions/{}/publication", published.version_id),
    )
    .await
}

fn version_route(link: &str, version_id: &str) -> String {
    format!("{link}_v/{version_id}/")
}

async fn public(
    server: &TestServer,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> TestResponse {
    let request = server.build(method, uri, None, headers, Body::empty());
    server.send_public(request).await
}

fn assert_uniform_404(response: &TestResponse, what: &str) {
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{what}");
    // Every answer carries the same text; a `HEAD` answer is checked with
    // `assert_uniform_head_404`.
    assert_eq!(response.text(), "Not found", "{what}");
    assert_uniform_404_headers(response, what);
}

/// The uniform 404 of a `HEAD`: no body, otherwise the same answer.
fn assert_uniform_head_404(response: &TestResponse, what: &str) {
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{what}");
    assert!(response.body.is_empty(), "{what}");
    assert_uniform_404_headers(response, what);
}

fn assert_uniform_404_headers(response: &TestResponse, what: &str) {
    for header in [
        "etag",
        "content-range",
        "location",
        "access-control-allow-methods",
    ] {
        assert!(response.header(header).is_none(), "{what}: {header}");
    }
}

// ----------------------------------------------------------------------------
// Capabilities
// ----------------------------------------------------------------------------

#[tokio::test]
async fn capabilities_need_a_credential_and_disclose_no_secret() {
    let (server, _) = enabled().await;
    let missing = server.get("/v1/capabilities", None).await;
    assert_eq!(missing.status, StatusCode::UNAUTHORIZED);
    assert_eq!(missing.error_code(), "unauthorized");
    let bogus = server
        .get_with(
            "/v1/capabilities",
            None,
            &[("authorization", "Bearer not-a-real-secret")],
        )
        .await;
    assert_eq!(bogus.status, StatusCode::UNAUTHORIZED);

    // Any valid credential reads it, with no scope requirement.
    let upload_only = server.credential("owner-a", &[Scope::Upload]).await;
    let report = server.get("/v1/capabilities", Some(&upload_only)).await;
    assert_eq!(report.status, StatusCode::OK, "{}", report.text());
    assert_eq!(report.required_header("cache-control"), "private, no-store");
    let json = report.json();
    let mut keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "build",
            "limits",
            "manifestSchemaVersions",
            "presentationProfiles",
            "publicViewer",
            "schemaVersion",
            "wireSchemaVersions"
        ]
    );
    assert_eq!(json["build"]["name"], "etalink-server");
    assert_eq!(json["build"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(json["wireSchemaVersions"], serde_json::json!([1]));
    assert_eq!(json["manifestSchemaVersions"], serde_json::json!([1]));
    assert_eq!(json["publicViewer"], true);
    assert_eq!(
        json["presentationProfiles"],
        serde_json::json!([{
            "name": "data-viewer-v1",
            "kinds": ["web"],
            "dataMediaTypes": [PARQUET_TYPE]
        }])
    );
    assert_eq!(json["limits"]["maxRangeBytes"], 16 * 1024 * 1024);

    // Nothing about the caller, the namespace, or the host.
    let text = report.text();
    let root = server.layout().root().to_string_lossy().into_owned();
    for secret in [
        upload_only.secret.as_str(),
        "owner-a",
        root.as_str(),
        "sqlite",
        "storage",
    ] {
        assert!(
            !text.contains(secret),
            "the report disclosed {secret:?}: {text}"
        );
    }
}

#[tokio::test]
async fn a_server_without_enabled_profiles_reports_none() {
    let server = TestServer::start().await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let json = server.get("/v1/capabilities", Some(&owner)).await.json();
    assert_eq!(json["presentationProfiles"], serde_json::json!([]));
    let private_only = TestServer::without_public_listener().await;
    let owner = private_only.credential("owner-a", OWNER_SCOPES).await;
    let json = private_only
        .get("/v1/capabilities", Some(&owner))
        .await
        .json();
    assert_eq!(json["publicViewer"], false);
}

#[tokio::test]
async fn healthz_keeps_its_narrow_contract() {
    let (server, _) = enabled().await;
    let health = server.get("/healthz", None).await;
    assert_eq!(health.text(), r#"{"schemaVersion":1,"status":"ok"}"#);
}

// ----------------------------------------------------------------------------
// Admission
// ----------------------------------------------------------------------------

#[tokio::test]
async fn a_disabled_profile_is_refused_before_anything_is_reserved() {
    // One open reservation per credential: a refusal that reserved anything
    // would make the legacy request below fail.
    let limits = Limits {
        max_concurrent_uploads_per_credential: 1,
        ..Limits::conservative_defaults()
    };
    let server = TestServer::with_profiles(None, limits, None, &[]).await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let body = support::upload_body(
        &data_viewer_manifest("t"),
        &[("index.html", 10), ("data/x.parquet", 64)],
    );
    for key in ["k1", "k2"] {
        let refused = server.create_upload(&owner, key, &body).await;
        assert_eq!(refused.status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(refused.error_code(), "unsupported");
        assert!(refused.error_message().contains("data-viewer-v1"));
    }
    // No reservation (the slot is free), no artifact, no idempotency record
    // (`k1` is accepted for another body).
    let listing = server.get("/v1/artifacts", Some(&owner)).await.json();
    assert_eq!(listing["artifacts"], serde_json::json!([]));
    let legacy = support::upload_body(
        &support::manifest("web", "t", Some("index.html")),
        &[("index.html", 10)],
    );
    let accepted = server.create_upload(&owner, "k1", &legacy).await;
    assert_eq!(accepted.status, StatusCode::CREATED, "{}", accepted.text());
}

#[tokio::test]
async fn unknown_profiles_and_other_kinds_are_refused_with_documented_codes() {
    let (server, owner) = enabled().await;
    for (manifest, status, code) in [
        (
            r#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html","presentationProfile":"data-viewer-v2"}"#,
            StatusCode::NOT_IMPLEMENTED,
            "unsupported",
        ),
        (
            r#"{"schemaVersion":1,"title":"t","kind":"media","entrypoint":"index.html","presentationProfile":"data-viewer-v1"}"#,
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
        (
            r#"{"schemaVersion":1,"title":"t","kind":"file","presentationProfile":"data-viewer-v1"}"#,
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
        ),
    ] {
        let body = support::upload_body(manifest, &[("index.html", 10)]);
        let response = server.create_upload(&owner, "k", &body).await;
        assert_eq!(response.status, status, "{manifest}: {}", response.text());
        assert_eq!(response.error_code(), code, "{manifest}");
    }
}

// ----------------------------------------------------------------------------
// Parquet recognition
// ----------------------------------------------------------------------------

/// Reserves a data-viewer upload of `index.html` and `data/x.parquet`, stores
/// the page, and returns the reservation JSON and the result of storing `data`.
async fn store_data(
    server: &TestServer,
    owner: &TestCredential,
    key: &str,
    manifest: &str,
    data: &[u8],
) -> (serde_json::Value, TestResponse) {
    let body = support::upload_body(
        manifest,
        &[
            ("index.html", INDEX_HTML.len() as u64),
            ("data/x.parquet", data.len() as u64),
        ],
    );
    let created = server.create_upload(owner, key, &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let reservation = created.json();
    let upload_id = reservation["uploadId"].as_str().unwrap();
    let page = server
        .put_file(
            owner,
            upload_id,
            reservation["files"][0]["fileId"].as_str().unwrap(),
            INDEX_HTML,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let stored = server
        .put_file(
            owner,
            upload_id,
            reservation["files"][1]["fileId"].as_str().unwrap(),
            data,
        )
        .await;
    (reservation, stored)
}

/// Asserts that the data file left nothing behind: the upload lists only the
/// page, and finalize refuses the reservation.
async fn assert_nothing_recorded(
    server: &TestServer,
    owner: &TestCredential,
    reservation: &serde_json::Value,
) {
    let upload_id = reservation["uploadId"].as_str().unwrap();
    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(owner))
        .await
        .json();
    let stored: Vec<&str> = status["storedFiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(stored, ["index.html"]);
    let finalized = server.finalize(owner, upload_id).await;
    assert_eq!(
        finalized.status,
        StatusCode::BAD_REQUEST,
        "{}",
        finalized.text()
    );
}

#[tokio::test]
async fn a_valid_container_is_committed_as_parquet() {
    let (server, owner) = enabled().await;
    let data = parquet(5000, 300);
    let published = publish_viewer(&server, &owner, None, &data).await;
    let detail = server
        .get(&published.version_uri(), Some(&owner))
        .await
        .json();
    assert_eq!(detail["presentationProfile"], "data-viewer-v1");
    assert_eq!(detail["inventory"]["entries"][1]["mediaType"], PARQUET_TYPE);
    // The private download is unchanged: an attachment with the recorded type.
    let download = server.get(&published.file_uri(1), Some(&owner)).await;
    assert_eq!(download.required_header("content-type"), PARQUET_TYPE);
    assert_eq!(
        download.required_header("content-disposition"),
        "attachment"
    );
    assert_eq!(download.body.as_ref(), data.as_slice());
}

#[tokio::test]
async fn containers_that_fail_the_footer_checks_leave_nothing_readable() {
    let (server, owner) = enabled().await;
    let mut wrong_trailer = parquet(100, 20);
    let end = wrong_trailer.len();
    wrong_trailer[end - 1] = b'2';
    let mut too_long_footer = parquet(100, 20);
    too_long_footer[end - 8..end - 4].copy_from_slice(&200u32.to_le_bytes());
    let mut empty_footer = parquet(100, 20);
    empty_footer[end - 8..end - 4].copy_from_slice(&0u32.to_le_bytes());
    let short = b"PAR1\x00\x01PAR1".to_vec();
    for (index, (name, data)) in [
        ("trailer magic", wrong_trailer),
        ("footer longer than the file", too_long_footer),
        ("empty footer", empty_footer),
        ("shorter than the minimum", short),
    ]
    .into_iter()
    .enumerate()
    {
        let (reservation, stored) = store_data(
            &server,
            &owner,
            &format!("bad-{index}"),
            &data_viewer_manifest("t"),
            &data,
        )
        .await;
        assert_eq!(
            stored.status,
            StatusCode::BAD_REQUEST,
            "{name}: {}",
            stored.text()
        );
        assert_eq!(stored.error_code(), "invalid_request", "{name}");
        assert!(stored.error_message().contains("Parquet"), "{name}");
        assert_nothing_recorded(&server, &owner, &reservation).await;
    }
}

#[tokio::test]
async fn an_encrypted_footer_container_is_unsupported() {
    let (server, owner) = enabled().await;
    let mut header = parquet(100, 20);
    header[..4].copy_from_slice(b"PARE");
    let end = header.len();
    header[end - 4..].copy_from_slice(b"PARE");
    let mut trailer_only = parquet(100, 20);
    trailer_only[end - 4..].copy_from_slice(b"PARE");
    for (index, data) in [header, trailer_only].into_iter().enumerate() {
        let (reservation, stored) = store_data(
            &server,
            &owner,
            &format!("pare-{index}"),
            &data_viewer_manifest("t"),
            &data,
        )
        .await;
        assert_eq!(
            stored.status,
            StatusCode::NOT_IMPLEMENTED,
            "{}",
            stored.text()
        );
        assert_eq!(stored.error_code(), "unsupported");
        assert!(stored.error_message().contains("encrypted-footer Parquet"));
        assert_nothing_recorded(&server, &owner, &reservation).await;
    }
}

#[tokio::test]
async fn parquet_outside_the_profile_keeps_the_previous_rules() {
    let (server, owner) = enabled().await;
    // A default-profile web bundle refuses it.
    let (reservation, stored) = store_data(
        &server,
        &owner,
        "web",
        &support::manifest("web", "t", Some("index.html")),
        &parquet(100, 20),
    )
    .await;
    assert_eq!(stored.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(stored.error_code(), "unsupported");
    assert_nothing_recorded(&server, &owner, &reservation).await;

    // A `file` artifact stores any bytes as opaque, without a footer check.
    let mut broken = parquet(100, 20);
    let end = broken.len();
    broken[end - 1] = b'X';
    let published = server.publish_file(&owner, "data.parquet", &broken).await;
    let detail = server
        .get(&published.version_uri(), Some(&owner))
        .await
        .json();
    assert_eq!(
        detail["inventory"]["entries"][0]["mediaType"],
        "application/octet-stream"
    );
}

#[tokio::test]
async fn a_parquet_name_grants_nothing() {
    let (server, owner) = enabled().await;
    // Text named `.parquet` is text; JSON named `.parquet` is JSON.
    for (key, data, expected) in [
        ("text", &b"PAR1 is how the notes begin\n"[..], "text/plain"),
        ("json", &b"{\"rows\":[1,2,3]}"[..], "application/json"),
    ] {
        let (reservation, stored) =
            store_data(&server, &owner, key, &data_viewer_manifest("t"), data).await;
        assert_eq!(stored.status, StatusCode::OK, "{key}: {}", stored.text());
        let upload_id = reservation["uploadId"].as_str().unwrap();
        server.finalize(&owner, upload_id).await;
        let detail = server
            .get(
                &format!(
                    "/v1/artifacts/{}/versions/{}",
                    reservation["artifactId"].as_str().unwrap(),
                    reservation["versionId"].as_str().unwrap()
                ),
                Some(&owner),
            )
            .await
            .json();
        assert_eq!(
            detail["inventory"]["entries"][1]["mediaType"], expected,
            "{key}"
        );
    }
    // Uninterpretable binary named `.parquet` is refused like any opaque file.
    let (reservation, stored) = store_data(
        &server,
        &owner,
        "binary",
        &data_viewer_manifest("t"),
        b"\x00\x01\x02\x03binary",
    )
    .await;
    assert_eq!(stored.status, StatusCode::NOT_IMPLEMENTED);
    assert_nothing_recorded(&server, &owner, &reservation).await;
}

#[tokio::test]
async fn an_oversized_parquet_file_is_refused_with_limit_exceeded() {
    let limits = Limits {
        max_file_bytes: 4096,
        max_range_bytes: 4096,
        ..Limits::conservative_defaults()
    };
    let (server, owner) = enabled_with(limits).await;
    let body = support::upload_body(
        &data_viewer_manifest("t"),
        &[("index.html", 10), ("data/x.parquet", 8192)],
    );
    let refused = server.create_upload(&owner, "big", &body).await;
    assert_eq!(refused.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(refused.error_code(), "limit_exceeded");
}

// ----------------------------------------------------------------------------
// Public delivery
// ----------------------------------------------------------------------------

#[tokio::test]
async fn stable_paths_redirect_to_the_version_route_temporarily() {
    let (server, owner) = enabled().await;
    let published = publish_viewer(&server, &owner, None, &parquet(500, 40)).await;
    let link = artifact_link(&server, &owner, &published).await;
    let route = version_route(&link, &published.version_id);
    for (method, path, location) in [
        (Method::GET, link.clone(), route.clone()),
        (Method::HEAD, link.clone(), route.clone()),
        (
            Method::GET,
            format!("{link}data/laws.parquet?x=1"),
            format!("{route}data/laws.parquet?x=1"),
        ),
    ] {
        let response = public(&server, method.clone(), &path, &[]).await;
        assert_eq!(
            response.status,
            StatusCode::TEMPORARY_REDIRECT,
            "{method} {path}"
        );
        assert_eq!(response.required_header("location"), location);
        assert_eq!(response.required_header("cache-control"), "no-store");
        assert_eq!(response.required_header("access-control-allow-origin"), "*");
        assert!(response.body.is_empty());
    }
    // An unknown stable path is still the uniform 404, not a redirect.
    assert_uniform_404(
        &public(&server, Method::GET, &format!("{link}missing.parquet"), &[]).await,
        "unknown stable path",
    );
}

#[tokio::test]
async fn the_version_route_serves_under_the_data_viewer_policy() {
    let (server, owner) = enabled().await;
    let published = publish_viewer(&server, &owner, None, &parquet(500, 40)).await;
    let link = artifact_link(&server, &owner, &published).await;
    let route = version_route(&link, &published.version_id);
    let page = public(&server, Method::GET, &route, &[]).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    assert_eq!(page.body.as_ref(), INDEX_HTML);
    let policy = page.required_header("content-security-policy");
    let scope = format!("{PUBLIC_BASE}{route}");
    assert_eq!(policy, data_viewer_policy(&scope));
    assert!(
        policy.starts_with("sandbox allow-scripts allow-downloads;"),
        "{policy}"
    );
    assert!(!policy.contains("allow-same-origin"), "{policy}");
    assert!(
        policy.contains(&format!(
            "script-src {scope} 'unsafe-inline' 'wasm-unsafe-eval';"
        )),
        "{policy}"
    );
    assert!(
        policy.contains(&format!("connect-src {scope} blob: data:;")),
        "{policy}"
    );
    assert!(policy.contains("worker-src blob:;"), "{policy}");
    let directives: Vec<&str> = policy.split(';').map(str::trim).collect();
    assert!(
        !directives
            .iter()
            .any(|directive| directive.split(' ').any(|token| token == "'unsafe-eval'")),
        "{policy}"
    );
    assert!(!policy.contains('*'), "{policy}");
    assert_eq!(
        page.required_header("access-control-expose-headers"),
        "Accept-Ranges, Content-Range, Content-Length, ETag"
    );
    assert_public_headers(&page, "page");
    // No cross-origin isolation, so no SharedArrayBuffer.
    assert!(page.header("cross-origin-embedder-policy").is_none());
    assert!(page.header("cross-origin-opener-policy").is_none());

    let data = public(
        &server,
        Method::GET,
        &format!("{route}data/laws.parquet"),
        &[],
    )
    .await;
    assert_eq!(data.status, StatusCode::OK);
    assert_eq!(data.required_header("content-type"), PARQUET_TYPE);
    assert_eq!(
        data.required_header("content-security-policy"),
        data_viewer_policy(&scope)
    );
    assert_public_headers(&data, "data file");
    assert_eq!(data.required_header("content-disposition"), "inline");
    assert_eq!(data.required_header("accept-ranges"), "bytes");
}

#[tokio::test]
async fn ranges_conditionals_and_heads_keep_their_semantics_on_the_version_route() {
    let limits = Limits {
        max_range_bytes: 1024,
        ..Limits::conservative_defaults()
    };
    let (server, owner) = enabled_with(limits).await;
    let data = parquet(3000, 64);
    let size = data.len();
    let published = publish_viewer(&server, &owner, None, &data).await;
    let link = artifact_link(&server, &owner, &published).await;
    let file = format!(
        "{}data/laws.parquet",
        version_route(&link, &published.version_id)
    );

    // Footer read: the last eight bytes, the way a reader starts.
    let footer = public(&server, Method::GET, &file, &[("range", "bytes=-8")]).await;
    assert_eq!(footer.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        footer.required_header("content-range"),
        format!("bytes {}-{}/{size}", size - 8, size - 1)
    );
    assert_eq!(footer.body.as_ref(), &data[size - 8..]);
    // Inclusive boundaries.
    for (range, start, end) in [
        ("bytes=0-0", 0, 0),
        ("bytes=0-3", 0, 3),
        (&format!("bytes={}-", size - 1) as &str, size - 1, size - 1),
        (&format!("bytes=100-{}", size + 50), 100, size - 1),
    ] {
        let response = public(&server, Method::GET, &file, &[("range", range)]).await;
        if end - start + 1 > 1024 {
            assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE, "{range}");
            continue;
        }
        assert_eq!(response.status, StatusCode::PARTIAL_CONTENT, "{range}");
        assert_eq!(response.body.as_ref(), &data[start..=end], "{range}");
    }
    // Unsatisfiable, malformed, multiple, and oversized ranges.
    for (range, status) in [
        (format!("bytes={size}-"), StatusCode::RANGE_NOT_SATISFIABLE),
        ("bytes=-0".to_owned(), StatusCode::RANGE_NOT_SATISFIABLE),
        ("bytes=9-2".to_owned(), StatusCode::BAD_REQUEST),
        ("bytes=0-1,4-5".to_owned(), StatusCode::BAD_REQUEST),
        ("items=0-1".to_owned(), StatusCode::BAD_REQUEST),
        ("bytes=0-2000".to_owned(), StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let response = public(&server, Method::GET, &file, &[("range", &range)]).await;
        assert_eq!(response.status, status, "{range}");
        assert!(response.header("content-range").is_none(), "{range}");
    }
    // A HEAD streams nothing, so on the data-viewer route it may describe a
    // range above the bound (the reader opens files that way); a GET may not.
    let head_all = public(&server, Method::HEAD, &file, &[("range", "bytes=0-")]).await;
    assert_eq!(head_all.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(head_all.required_header("content-length"), size.to_string());
    assert_eq!(
        head_all.required_header("content-range"),
        format!("bytes 0-{}/{size}", size - 1)
    );
    assert!(head_all.body.is_empty());
    let get_all = public(&server, Method::GET, &file, &[("range", "bytes=0-")]).await;
    assert_eq!(get_all.status, StatusCode::PAYLOAD_TOO_LARGE);
    let head_unsatisfiable = public(
        &server,
        Method::HEAD,
        &file,
        &[("range", &format!("bytes={size}-"))],
    )
    .await;
    assert_eq!(head_unsatisfiable.status, StatusCode::RANGE_NOT_SATISFIABLE);
    // The default profile keeps the bound for HEAD as well.
    let big_page = [INDEX_HTML, &vec![b' '; 2048]].concat();
    let plain_site = server
        .publish(&owner, "web", &["index.html"], &[("index.html", &big_page)])
        .await;
    let plain_link = artifact_link(&server, &owner, &plain_site).await;
    let plain_head = public(
        &server,
        Method::HEAD,
        &format!("{plain_link}index.html"),
        &[("range", "bytes=0-")],
    )
    .await;
    assert_eq!(plain_head.status, StatusCode::PAYLOAD_TOO_LARGE);
    // A full read is not bounded by the range limit.
    let full = public(&server, Method::GET, &file, &[]).await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.body.as_ref(), data.as_slice());
    // HEAD answers the headers only.
    let head = public(&server, Method::HEAD, &file, &[]).await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.required_header("content-length"), size.to_string());
    assert!(head.body.is_empty());
    // Conditional.
    let etag = full.required_header("etag");
    let unchanged = public(&server, Method::GET, &file, &[("if-none-match", &etag)]).await;
    assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
    assert!(unchanged.body.is_empty());
    assert!(unchanged.header("access-control-expose-headers").is_some());
}

#[tokio::test]
async fn if_range_is_evaluated_on_public_routes_and_refused_by_the_private_route() {
    let (server, owner) = enabled().await;
    let data = parquet(3000, 64);
    let published = publish_viewer(&server, &owner, None, &data).await;
    let link = artifact_link(&server, &owner, &published).await;
    let file = format!(
        "{}data/laws.parquet",
        version_route(&link, &published.version_id)
    );
    let etag = public(&server, Method::HEAD, &file, &[])
        .await
        .required_header("etag");

    // A matching strong tag honors the range: the reader's request.
    let matched = public(
        &server,
        Method::GET,
        &file,
        &[("range", "bytes=10-19"), ("if-range", &etag)],
    )
    .await;
    assert_eq!(matched.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(matched.body.as_ref(), &data[10..20]);
    // Anything else ignores Range and sends the whole file.
    let weak = format!("W/{etag}");
    let other = format!("\"sha256:{}\"", "0".repeat(64));
    for validator in [
        weak.as_str(),
        other.as_str(),
        "Sat, 17 Oct 2026 12:00:00 GMT",
        "garbage",
    ] {
        let response = public(
            &server,
            Method::GET,
            &file,
            &[("range", "bytes=10-19"), ("if-range", validator)],
        )
        .await;
        assert_eq!(response.status, StatusCode::OK, "{validator}");
        assert!(response.header("content-range").is_none(), "{validator}");
        assert_eq!(response.body.as_ref(), data.as_slice(), "{validator}");
    }
    // Without Range, If-Range changes nothing.
    let plain = public(&server, Method::GET, &file, &[("if-range", &etag)]).await;
    assert_eq!(plain.status, StatusCode::OK);
    // A matched If-Range still meets the range rules.
    let unsatisfiable = public(
        &server,
        Method::GET,
        &file,
        &[
            ("range", &format!("bytes={}-", data.len())),
            ("if-range", &etag),
        ],
    )
    .await;
    assert_eq!(unsatisfiable.status, StatusCode::RANGE_NOT_SATISFIABLE);
    let duplicate = server.build(
        Method::GET,
        &file,
        None,
        &[("range", "bytes=0-1")],
        Body::empty(),
    );
    let mut duplicate = duplicate;
    for value in [etag.as_str(), etag.as_str()] {
        duplicate
            .headers_mut()
            .append("if-range", value.parse().unwrap());
    }
    assert_eq!(
        server.send_public(duplicate).await.status,
        StatusCode::BAD_REQUEST
    );

    // A default-profile publication evaluates it too, so a range reader such
    // as a PMTiles map works without the data-viewer profile.
    let plain_site = server
        .publish(
            &owner,
            "web",
            &["index.html"],
            &[("index.html", INDEX_HTML)],
        )
        .await;
    let plain_link = artifact_link(&server, &owner, &plain_site).await;
    let plain_file = format!("{plain_link}index.html");
    let plain_etag = public(&server, Method::HEAD, &plain_file, &[])
        .await
        .required_header("etag");
    let honored = public(
        &server,
        Method::GET,
        &plain_file,
        &[("range", "bytes=0-3"), ("if-range", &plain_etag)],
    )
    .await;
    assert_eq!(honored.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(honored.body.as_ref(), &INDEX_HTML[..4]);
    let stale = public(
        &server,
        Method::GET,
        &plain_file,
        &[("range", "bytes=0-3"), ("if-range", "\"sha256:00\"")],
    )
    .await;
    assert_eq!(stale.status, StatusCode::OK);
    assert_eq!(stale.body.as_ref(), INDEX_HTML);
    // The private download keeps refusing it too.
    let private = server
        .get_with(
            &published.file_uri(1),
            Some(&owner),
            &[("range", "bytes=0-3"), ("if-range", &etag)],
        )
        .await;
    assert_eq!(private.status, StatusCode::BAD_REQUEST);

    // After an update, the old route is the uniform 404 even with If-Range.
    publish_viewer(
        &server,
        &owner,
        Some(&published.artifact_id),
        &parquet(10, 8),
    )
    .await;
    let stale = public(
        &server,
        Method::GET,
        &file,
        &[("range", "bytes=10-19"), ("if-range", &etag)],
    )
    .await;
    assert_uniform_404(&stale, "If-Range on a stale version");
}

#[tokio::test]
async fn a_dropped_response_leaves_the_server_serving_the_next_request() {
    // No limit counts open streams, so this shows only that dropping a body
    // mid-transfer neither fails nor wedges the next read of the same file.
    let (server, owner) = enabled().await;
    let data = parquet(2 * 1024 * 1024, 64);
    let published = publish_viewer(&server, &owner, None, &data).await;
    let link = artifact_link(&server, &owner, &published).await;
    let file = format!(
        "{}data/laws.parquet",
        version_route(&link, &published.version_id)
    );
    let request = server.build(Method::GET, &file, None, &[], Body::empty());
    let response = server.send_public_raw(request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = body.frame().await.unwrap().unwrap();
    assert!(first.is_data());
    drop(body);
    let again = public(&server, Method::GET, &file, &[("range", "bytes=-8")]).await;
    assert_eq!(again.status, StatusCode::PARTIAL_CONTENT);
}

#[tokio::test]
async fn the_preflight_is_narrow_and_authorized() {
    let (server, owner) = enabled().await;
    let published = publish_viewer(&server, &owner, None, &parquet(500, 40)).await;
    let link = artifact_link(&server, &owner, &published).await;
    let route = version_route(&link, &published.version_id);
    let file = format!("{route}data/laws.parquet");
    let allowed = public(
        &server,
        Method::OPTIONS,
        &file,
        &[
            ("origin", "null"),
            ("access-control-request-method", "GET"),
            ("access-control-request-headers", "range"),
        ],
    )
    .await;
    assert_eq!(allowed.status, StatusCode::NO_CONTENT);
    assert_eq!(allowed.required_header("access-control-allow-origin"), "*");
    assert_eq!(
        allowed.required_header("access-control-allow-methods"),
        "GET, HEAD"
    );
    assert_eq!(
        allowed.required_header("access-control-allow-headers"),
        "range"
    );
    assert_eq!(allowed.required_header("access-control-max-age"), "600");
    assert!(allowed.header("access-control-allow-credentials").is_none());
    assert!(allowed.body.is_empty());
    for headers in [
        vec![("access-control-request-method", "HEAD")],
        vec![
            ("access-control-request-method", "GET"),
            ("access-control-request-headers", "Range"),
        ],
    ] {
        let response = public(&server, Method::OPTIONS, &file, &headers).await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{headers:?}");
    }

    for (what, uri, headers) in [
        (
            "POST",
            file.clone(),
            vec![("access-control-request-method", "POST")],
        ),
        ("no method", file.clone(), vec![]),
        (
            "another header",
            file.clone(),
            vec![
                ("access-control-request-method", "GET"),
                ("access-control-request-headers", "range, x-token"),
            ],
        ),
        (
            "authorization",
            file.clone(),
            vec![
                ("access-control-request-method", "GET"),
                ("access-control-request-headers", "authorization"),
            ],
        ),
        (
            "unknown file",
            format!("{route}nothing.parquet"),
            vec![("access-control-request-method", "GET")],
        ),
        (
            "other version",
            format!(
                "{}data/laws.parquet",
                version_route(&link, support::UNKNOWN_VERSION)
            ),
            vec![("access-control-request-method", "GET")],
        ),
    ] {
        let response = public(&server, Method::OPTIONS, &uri, &headers).await;
        assert_uniform_404(&response, what);
    }
    // Other methods on the version route are the uniform 404.
    for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
        assert_uniform_404(
            &public(&server, method.clone(), &file, &[]).await,
            method.as_str(),
        );
    }
    // The private listener has no CORS at all.
    let private = server
        .request(
            Method::OPTIONS,
            "/v1/artifacts",
            None,
            &[("origin", "null"), ("access-control-request-method", "GET")],
            Body::empty(),
        )
        .await;
    assert!(private.header("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn after_an_update_the_old_version_route_is_denied_and_never_serves_new_bytes() {
    let (server, owner) = enabled().await;
    let version_a = parquet(800, 32);
    let a = publish_viewer(&server, &owner, None, &version_a).await;
    let link = artifact_link(&server, &owner, &a).await;
    let file_a = format!("{}data/laws.parquet", version_route(&link, &a.version_id));
    let before = public(&server, Method::GET, &file_a, &[("range", "bytes=0-99")]).await;
    assert_eq!(before.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(before.body.as_ref(), &version_a[..100]);
    let etag_a = before.required_header("etag");

    // Version B is committed; the artifact link now serves it.
    let version_b = parquet(900, 48);
    let b = publish_viewer(&server, &owner, Some(&a.artifact_id), &version_b).await;
    for (method, headers) in [
        (Method::GET, vec![]),
        (Method::GET, vec![("range", "bytes=100-199")]),
        (Method::GET, vec![("range", "bytes=-8")]),
        (Method::GET, vec![("if-none-match", etag_a.as_str())]),
        (Method::HEAD, vec![]),
        (
            Method::OPTIONS,
            vec![("access-control-request-method", "GET")],
        ),
    ] {
        let response = public(&server, method.clone(), &file_a, &headers).await;
        if method == Method::HEAD {
            assert_uniform_head_404(&response, &format!("{method} {headers:?}"));
        } else {
            assert_uniform_404(&response, &format!("{method} {headers:?}"));
        }
    }
    assert_uniform_404(
        &public(
            &server,
            Method::GET,
            &version_route(&link, &a.version_id),
            &[],
        )
        .await,
        "old page",
    );
    // A reload of the stable URL moves to B.
    let reload = public(&server, Method::GET, &link, &[]).await;
    assert_eq!(
        reload.required_header("location"),
        version_route(&link, &b.version_id)
    );
    let file_b = format!("{}data/laws.parquet", version_route(&link, &b.version_id));
    let after = public(&server, Method::GET, &file_b, &[]).await;
    assert_eq!(after.body.as_ref(), version_b.as_slice());
}

#[tokio::test]
async fn a_pinned_link_keeps_its_version_and_refuses_every_other() {
    let (server, owner) = enabled().await;
    let a = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let pinned = version_link(&server, &owner, &a).await;
    let b = publish_viewer(&server, &owner, Some(&a.artifact_id), &parquet(500, 16)).await;
    let route_a = version_route(&pinned, &a.version_id);
    assert_eq!(
        public(&server, Method::GET, &route_a, &[]).await.status,
        StatusCode::OK
    );
    assert_eq!(
        public(&server, Method::GET, &pinned, &[])
            .await
            .required_header("location"),
        route_a
    );
    // B is the newest version but not what this link authorizes.
    assert_uniform_404(
        &public(
            &server,
            Method::GET,
            &version_route(&pinned, &b.version_id),
            &[],
        )
        .await,
        "newer version under a pinned link",
    );
}

#[tokio::test]
async fn guessed_foreign_and_malformed_versions_are_the_uniform_404() {
    let (server, owner) = enabled().await;
    let other = server.credential("owner-b", OWNER_SCOPES).await;
    let mine = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let theirs = publish_viewer(&server, &other, None, &parquet(400, 16)).await;
    let link = artifact_link(&server, &owner, &mine).await;
    let their_link = artifact_link(&server, &other, &theirs).await;
    let etag = public(
        &server,
        Method::GET,
        &format!(
            "{}data/laws.parquet",
            version_route(&link, &mine.version_id)
        ),
        &[],
    )
    .await
    .required_header("etag");
    let upper = mine.version_id.to_uppercase().replace("VER_", "ver_");
    let encoded = mine.version_id.replacen('v', "%76", 1);
    for (what, uri) in [
        (
            "foreign version under my link",
            version_route(&link, &theirs.version_id),
        ),
        (
            "my version under a foreign link",
            version_route(&their_link, &mine.version_id),
        ),
        (
            "unknown version",
            version_route(&link, support::UNKNOWN_VERSION),
        ),
        ("uppercase", version_route(&link, &upper)),
        ("percent-encoded", version_route(&link, &encoded)),
        ("artifact id", version_route(&link, &mine.artifact_id)),
        ("no version", format!("{link}_v/")),
        ("missing slash", format!("{link}_v/{}", mine.version_id)),
        (
            "traversal",
            format!("{}../index.html", version_route(&link, &mine.version_id)),
        ),
        (
            "encoded segment",
            format!("{link}%5Fv/{}/", mine.version_id),
        ),
    ] {
        for headers in [
            vec![],
            vec![("if-none-match", etag.as_str())],
            vec![("range", "bytes=-8")],
        ] {
            let response = public(&server, Method::GET, &uri, &headers).await;
            assert_uniform_404(&response, &format!("{what} {headers:?}"));
        }
    }
}

/// Every request shape on the page and the data file of a closed route is the
/// uniform 404. `etags` are the page's and the file's, read while open.
async fn assert_route_closed(server: &TestServer, route: &str, etags: &[String; 2], what: &str) {
    for (uri, etag) in [route.to_owned(), format!("{route}data/laws.parquet")]
        .into_iter()
        .zip(etags.iter().map(String::as_str))
    {
        for (method, headers) in [
            (Method::GET, vec![]),
            (Method::GET, vec![("range", "bytes=-8")]),
            (Method::GET, vec![("if-none-match", etag)]),
            (
                Method::GET,
                vec![("range", "bytes=0-3"), ("if-range", etag)],
            ),
            (Method::HEAD, vec![]),
            (Method::HEAD, vec![("range", "bytes=0-")]),
            (
                Method::OPTIONS,
                vec![
                    ("origin", "null"),
                    ("access-control-request-method", "GET"),
                    ("access-control-request-headers", "range"),
                ],
            ),
        ] {
            let response = public(server, method.clone(), &uri, &headers).await;
            let label = format!("{what}: {method} {uri} {headers:?}");
            if method == Method::HEAD {
                assert_uniform_head_404(&response, &label);
            } else {
                assert_uniform_404(&response, &label);
            }
        }
    }
}

/// The page's and the data file's entity tags, read while the route is open,
/// each shown to produce a `304` then.
async fn data_etag(server: &TestServer, route: &str) -> [String; 2] {
    let mut etags = Vec::new();
    for uri in [route.to_owned(), format!("{route}data/laws.parquet")] {
        let open = public(server, Method::HEAD, &uri, &[]).await;
        assert_eq!(open.status, StatusCode::OK, "{uri}");
        let etag = open.required_header("etag");
        let unchanged = public(server, Method::GET, &uri, &[("if-none-match", &etag)]).await;
        assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED, "{uri}");
        etags.push(etag);
    }
    etags.try_into().unwrap()
}

#[tokio::test]
async fn withdrawal_expiry_and_deletion_close_the_version_route() {
    let (server, owner) = enabled().await;
    // Withdrawal.
    let a = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let link = artifact_link(&server, &owner, &a).await;
    let route = version_route(&link, &a.version_id);
    let etag = data_etag(&server, &route).await;
    let withdrawn = server
        .request(
            Method::DELETE,
            &format!("/v1/artifacts/{}/publication", a.artifact_id),
            Some(&owner),
            &[],
            Body::empty(),
        )
        .await;
    assert_eq!(withdrawn.status, StatusCode::NO_CONTENT);
    assert_route_closed(&server, &route, &etag, "withdrawn").await;

    // Expiry: open one second before the end, closed at it.
    let b = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let response = server
        .post_json(
            &format!("/v1/versions/{}/publication", b.version_id),
            Some(&owner),
            &[],
            r#"{"expiresInSeconds":60}"#,
        )
        .await;
    let link = response.json()["url"]
        .as_str()
        .unwrap()
        .strip_prefix(PUBLIC_BASE)
        .unwrap()
        .to_owned();
    let route = version_route(&link, &b.version_id);
    let etag = data_etag(&server, &route).await;
    server.clock.advance(59);
    assert_eq!(
        public(
            &server,
            Method::GET,
            &format!("{route}data/laws.parquet"),
            &[]
        )
        .await
        .status,
        StatusCode::OK
    );
    server.clock.advance(1);
    assert_route_closed(&server, &route, &etag, "expired").await;

    // Deletion.
    let c = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let link = artifact_link(&server, &owner, &c).await;
    let route = version_route(&link, &c.version_id);
    let etag = data_etag(&server, &route).await;
    let deleted = server.delete(&c.artifact_uri(), Some(&owner)).await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert_route_closed(&server, &route, &etag, "deleted").await;
}

async fn store_file(
    server: &TestServer,
    owner: &TestCredential,
    reservation: &serde_json::Value,
    index: usize,
    content: &[u8],
) {
    let stored = server
        .put_file(
            owner,
            reservation["uploadId"].as_str().unwrap(),
            reservation["files"][index]["fileId"].as_str().unwrap(),
            content,
        )
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
}

#[tokio::test]
async fn an_unfinished_update_is_never_served_on_its_version_route() {
    let (server, owner) = enabled().await;
    let a = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let link = artifact_link(&server, &owner, &a).await;
    let etag = data_etag(&server, &version_route(&link, &a.version_id)).await;

    // An update of the public artifact, reserved and fully stored but not
    // finalized: its version id is known to the uploader.
    let data = parquet(400, 16);
    let body = support::upload_body(
        &data_viewer_manifest("Law catalog"),
        &[
            ("index.html", INDEX_HTML.len() as u64),
            ("data/laws.parquet", data.len() as u64),
        ],
    );
    let body = format!(
        r#"{{"artifactId":{},{}"#,
        json_text(&a.artifact_id),
        &body[1..]
    );
    let created = server.create_upload(&owner, "pending-b", &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let reservation = created.json();
    let upload_id = reservation["uploadId"].as_str().unwrap();
    let route = version_route(&link, reservation["versionId"].as_str().unwrap());

    // Reserved, page stored, and a finalize that fails for the missing file.
    store_file(&server, &owner, &reservation, 0, INDEX_HTML).await;
    assert_route_closed(&server, &route, &etag, "partly stored").await;
    let refused = server.finalize(&owner, upload_id).await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_route_closed(&server, &route, &etag, "after a failed finalize").await;

    // Every file stored, still not finalized.
    store_file(&server, &owner, &reservation, 1, &data).await;
    assert_route_closed(&server, &route, &etag, "stored, not finalized").await;
    // The artifact link still serves the committed version.
    let current = public(&server, Method::GET, &link, &[]).await;
    assert_eq!(current.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        current.required_header("location"),
        version_route(&link, &a.version_id)
    );
}

#[tokio::test]
async fn a_non_canonical_segment_redirects_inside_the_same_version_route() {
    let (server, owner) = enabled().await;
    let a = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let link = artifact_link(&server, &owner, &a).await;
    let publication = link
        .trim_matches('/')
        .rsplit('-')
        .next()
        .unwrap()
        .to_owned();
    let bare = format!("/p/{publication}/_v/{}/data/laws.parquet", a.version_id);
    let response = public(&server, Method::GET, &bare, &[]).await;
    assert_eq!(response.status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        response.required_header("location"),
        format!("{}data/laws.parquet", version_route(&link, &a.version_id))
    );
}

#[tokio::test]
async fn default_profile_publications_are_unchanged() {
    let (server, owner) = enabled().await;
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html"],
            &[("index.html", INDEX_HTML)],
        )
        .await;
    let link = artifact_link(&server, &owner, &published).await;
    let page = public(&server, Method::GET, &link, &[]).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        page.required_header("content-security-policy"),
        default_policy(&format!("{PUBLIC_BASE}{link}"))
    );
    // Range headers are exposed on every public profile but `direct-v1`.
    assert_eq!(
        page.required_header("access-control-expose-headers"),
        "Accept-Ranges, Content-Range, Content-Length, ETag"
    );
    // Its failures carry the two CORS headers every public failure has.
    let missing = public(&server, Method::GET, &format!("{link}missing.txt"), &[]).await;
    assert_uniform_404(&missing, "default-profile miss");
    assert_eq!(missing.required_header("access-control-allow-origin"), "*");
    assert_eq!(
        missing.required_header("cross-origin-resource-policy"),
        "cross-origin"
    );
    // No version route for a default-profile version.
    assert_uniform_404(
        &public(
            &server,
            Method::GET,
            &version_route(&link, &published.version_id),
            &[],
        )
        .await,
        "version route of a default version",
    );
}

#[tokio::test]
async fn a_profile_disabled_after_publication_fails_closed_on_every_path() {
    let (server, owner) = enabled().await;
    let published = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let link = artifact_link(&server, &owner, &published).await;
    let route = version_route(&link, &published.version_id);

    // The same data, served by a server whose configuration no longer enables
    // the profile.
    let restarted = TestServer::with_profiles(
        Some(server.shared_layout()),
        Limits::conservative_defaults(),
        Some(etalink_server::card::CardStyle::default()),
        &[],
    )
    .await;
    let publication = link
        .trim_matches('/')
        .rsplit('-')
        .next()
        .unwrap()
        .to_owned();
    for (method, uri) in [
        // The preview card discloses the title and description.
        (Method::GET, format!("/og/{publication}.png")),
        (Method::HEAD, format!("/og/{publication}.png")),
        // A redirect is answered only for a version that is served.
        (Method::GET, format!("/p/{publication}")),
        (Method::GET, format!("/p/{publication}/")),
        (Method::GET, format!("/p/{publication}/data/laws.parquet")),
        (Method::GET, link.clone()),
        (Method::GET, format!("{link}data/laws.parquet")),
        (Method::GET, route.clone()),
        (Method::GET, format!("{route}data/laws.parquet")),
        (Method::HEAD, format!("{route}data/laws.parquet")),
        (Method::OPTIONS, format!("{route}data/laws.parquet")),
    ] {
        let response = public(
            &restarted,
            method.clone(),
            &uri,
            &[("access-control-request-method", "GET")],
        )
        .await;
        assert_eq!(
            response.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {uri}"
        );
        if method != Method::HEAD {
            assert_eq!(response.text(), "Unavailable");
        }
        assert!(
            response
                .header("content-security-policy")
                .unwrap()
                .starts_with("sandbox")
        );
        assert!(response.header("etag").is_none());
    }
    // Nothing new may be uploaded under it either.
    let body = support::upload_body(&data_viewer_manifest("t"), &[("index.html", 10)]);
    let refused = restarted.create_upload(&owner, "after", &body).await;
    assert_eq!(refused.error_code(), "unsupported");
}

#[tokio::test]
async fn the_link_preview_stub_still_answers_crawlers_at_the_root() {
    let server = TestServer::with_profiles(
        None,
        Limits::conservative_defaults(),
        Some(etalink_server::card::CardStyle::default()),
        PROFILE,
    )
    .await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let published = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let link = artifact_link(&server, &owner, &published).await;
    let crawler = public(
        &server,
        Method::GET,
        &link,
        &[("user-agent", "Slackbot-LinkExpanding 1.0")],
    )
    .await;
    assert_eq!(crawler.status, StatusCode::OK);
    assert!(crawler.text().contains("og:title"));
    let browser = public(
        &server,
        Method::GET,
        &link,
        &[
            ("user-agent", "Mozilla/5.0"),
            ("sec-fetch-mode", "navigate"),
        ],
    )
    .await;
    assert_eq!(browser.status, StatusCode::TEMPORARY_REDIRECT);
    assert!(browser.required_header("vary").contains("User-Agent"));
}

#[tokio::test]
async fn a_path_that_does_not_decode_is_the_uniform_404() {
    let (server, owner) = enabled().await;
    let published = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let link = artifact_link(&server, &owner, &published).await;
    let route = version_route(&link, &published.version_id);
    let foreign = format!("/p/x-pub_{}/", "a".repeat(32));
    for uri in [
        format!("{route}%FF"),
        format!("{route}data/%C3%28.parquet"),
        format!("{link}%FF"),
        format!("{foreign}%FF"),
        format!("{foreign}_v/{}/%FF", published.version_id),
    ] {
        let response = public(&server, Method::GET, &uri, &[]).await;
        assert_uniform_404(&response, &uri);
        assert!(
            response
                .header("content-security-policy")
                .is_some_and(|policy| policy.starts_with("sandbox")),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn a_non_ascii_if_range_is_a_validator_that_does_not_match() {
    let (server, owner) = enabled().await;
    let data = parquet(400, 16);
    let published = publish_viewer(&server, &owner, None, &data).await;
    let link = artifact_link(&server, &owner, &published).await;
    let file = format!(
        "{}data/laws.parquet",
        version_route(&link, &published.version_id)
    );
    let etag = public(&server, Method::HEAD, &file, &[])
        .await
        .required_header("etag");
    // Opaque bytes, and the correct tag wrapped in U+00A0 (not HTTP whitespace).
    let mut wrapped = b"\xc2\xa0".to_vec();
    wrapped.extend_from_slice(etag.as_bytes());
    wrapped.extend_from_slice(b"\xc2\xa0");
    for value in [b"\"\x80\"".to_vec(), wrapped] {
        let mut request = server.build(
            Method::GET,
            &file,
            None,
            &[("range", "bytes=0-1")],
            Body::empty(),
        );
        request.headers_mut().insert(
            "if-range",
            axum::http::HeaderValue::from_bytes(&value).unwrap(),
        );
        let response = server.send_public(request).await;
        assert_eq!(response.status, StatusCode::OK, "{value:?}");
        assert!(response.header("content-range").is_none());
        assert_eq!(response.body.as_ref(), data.as_slice());
    }
    // HTTP whitespace around the correct tag is trimmed: the range is honored.
    let padded = format!(" \t{etag}\t ");
    let response = public(
        &server,
        Method::GET,
        &file,
        &[("range", "bytes=0-1"), ("if-range", &padded)],
    )
    .await;
    assert_eq!(response.status, StatusCode::PARTIAL_CONTENT);
}

#[tokio::test]
async fn other_methods_are_the_uniform_404_before_a_canonical_redirect() {
    let (server, owner) = enabled().await;
    let a = publish_viewer(&server, &owner, None, &parquet(400, 16)).await;
    let link = artifact_link(&server, &owner, &a).await;
    let publication = link
        .trim_matches('/')
        .rsplit('-')
        .next()
        .unwrap()
        .to_owned();
    let bare = format!("/p/{publication}/_v/{}/", a.version_id);
    for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
        let response = public(&server, method.clone(), &bare, &[]).await;
        assert_uniform_404(&response, method.as_str());
    }
    let get = public(&server, Method::GET, &bare, &[]).await;
    assert_eq!(get.status, StatusCode::PERMANENT_REDIRECT);
}
