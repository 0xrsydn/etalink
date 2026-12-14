//! Publication routes and the public read-only viewer.

mod support;

use axum::body::Body;
use axum::http::{Method, StatusCode};

use etalink_core::Scope;
use support::{
    DATA_JSON, INDEX_HTML, PNG, PUBLIC_BASE, Published, TestCredential, TestServer,
    UNKNOWN_VERSION, WASM,
};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

fn publication_uri(published: &Published) -> String {
    format!("/v1/versions/{}/publication", published.version_id)
}

/// Publishes the version and returns the public path, for example
/// `/p/fixture-pub_…/`.
async fn make_public(
    server: &TestServer,
    credential: &TestCredential,
    published: &Published,
) -> String {
    let response = server
        .request(
            Method::POST,
            &publication_uri(published),
            Some(credential),
            &[],
            Body::empty(),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let json = response.json();
    assert_eq!(json["accessState"], "public");
    assert_eq!(json["versionId"], published.version_id.as_str());
    let url = json["url"].as_str().unwrap().to_owned();
    let path = url
        .strip_prefix(PUBLIC_BASE)
        .expect("the URL uses the configured origin")
        .to_owned();
    assert_eq!(
        path,
        format!("/p/fixture-{}/", json["publicationId"].as_str().unwrap())
    );
    path
}

/// The `pub_…` identifier inside a public path.
fn publication_id(path: &str) -> String {
    let start = path.find("pub_").expect("the path names a publication");
    path[start..].trim_end_matches('/').to_owned()
}

/// Commits a one-page web artifact titled `title`, as a new artifact or as a
/// new version of `artifact_id`, and returns its artifact identifier.
async fn upload_titled(
    server: &TestServer,
    credential: &TestCredential,
    key: &str,
    title: &str,
    artifact_id: Option<&str>,
    page: &[u8],
) -> String {
    let artifact = artifact_id
        .map(|id| format!(r#""artifactId":"{id}","#))
        .unwrap_or_default();
    let body = format!(
        r#"{{{artifact}"manifest":{},"files":[{{"path":"index.html","sizeBytes":{}}}]}}"#,
        support::manifest("web", title, Some("index.html")),
        page.len()
    );
    let created = server.create_upload(credential, key, &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let json = created.json();
    let upload_id = json["uploadId"].as_str().unwrap().to_owned();
    let file_id = json["files"][0]["fileId"].as_str().unwrap().to_owned();
    let stored = server
        .put_file(credential, &upload_id, &file_id, page)
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
    assert_eq!(
        server.finalize(credential, &upload_id).await.status,
        StatusCode::OK
    );
    json["artifactId"].as_str().unwrap().to_owned()
}

/// Creates or returns the artifact link and returns its public path.
async fn artifact_link(
    server: &TestServer,
    credential: &TestCredential,
    artifact_id: &str,
) -> String {
    let link = server
        .request(
            Method::POST,
            &format!("/v1/artifacts/{artifact_id}/publication"),
            Some(credential),
            &[],
            Body::empty(),
        )
        .await;
    assert_eq!(link.status, StatusCode::OK, "{}", link.text());
    link.json()["url"]
        .as_str()
        .unwrap()
        .strip_prefix(PUBLIC_BASE)
        .unwrap()
        .to_owned()
}

/// Asserts a uniform `404` that does not point anywhere.
async fn assert_not_found(server: &TestServer, uri: &str) {
    let response = server.get_public(uri, &[]).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
    assert_eq!(response.text(), "Not found", "{uri}");
    assert!(response.header("location").is_none(), "{uri}");
}

async fn web_bundle(server: &TestServer, credential: &TestCredential) -> Published {
    server
        .publish(
            credential,
            "web",
            &["index.html", "data.json", "img/logo.png"],
            &[
                ("index.html", INDEX_HTML),
                ("data.json", DATA_JSON),
                ("img/logo.png", PNG),
            ],
        )
        .await
}

#[tokio::test]
async fn a_published_page_is_served_inside_the_sandbox() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let path = make_public(&server, &owner, &published).await;

    let root = server.get_public(&path, &[]).await;
    assert_eq!(root.status, StatusCode::OK);
    assert_eq!(root.body.as_ref(), INDEX_HTML);
    assert_eq!(
        root.required_header("content-type"),
        "text/html; charset=utf-8"
    );
    assert_eq!(root.required_header("content-disposition"), "inline");
    let policy = root.required_header("content-security-policy");
    assert!(policy.starts_with("sandbox allow-scripts allow-downloads;"));
    assert!(!policy.contains("allow-same-origin"));
    assert!(policy.contains(&format!("connect-src {PUBLIC_BASE}{path} ")));
    assert_eq!(root.required_header("x-content-type-options"), "nosniff");
    assert_eq!(root.required_header("referrer-policy"), "no-referrer");
    assert_eq!(root.required_header("cache-control"), "no-cache");
    assert_eq!(root.required_header("access-control-allow-origin"), "*");
    assert!(root.header("set-cookie").is_none());

    let image = server.get_public(&format!("{path}img/logo.png"), &[]).await;
    assert_eq!(image.status, StatusCode::OK);
    assert_eq!(image.body.as_ref(), PNG);
    assert_eq!(image.required_header("content-type"), "image/png");
    assert!(image.header("content-security-policy").is_some());

    // Without the trailing slash, the root redirects so relative links work.
    let bare = server.get_public(path.trim_end_matches('/'), &[]).await;
    assert_eq!(bare.status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(bare.required_header("location"), path);
}

#[tokio::test]
async fn a_published_svg_image_is_served_with_a_policy_that_runs_nothing() {
    const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\">\
        <script>fetch('/v1/artifacts')</script><rect width=\"1\" height=\"1\"/></svg>";
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html", "img/chart.svg"],
            &[("index.html", INDEX_HTML), ("img/chart.svg", SVG)],
        )
        .await;
    let path = make_public(&server, &owner, &published).await;
    let uri = format!("{path}img/chart.svg");

    let image = server.get_public(&uri, &[]).await;
    assert_eq!(image.status, StatusCode::OK);
    assert_eq!(image.body.as_ref(), SVG);
    let etag = image.required_header("etag").to_owned();
    let head = server
        .send_public(server.build(Method::HEAD, &uri, None, &[], Body::empty()))
        .await;
    assert_eq!(head.status, StatusCode::OK);
    let unchanged = server.get_public(&uri, &[("if-none-match", &etag)]).await;
    assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
    let range = server.get_public(&uri, &[("range", "bytes=0-3")]).await;
    assert_eq!(range.status, StatusCode::PARTIAL_CONTENT);

    // Opened directly the file is a document: every answer for it carries the
    // policy that runs no script and names no network source.
    for response in [&image, &head, &unchanged, &range] {
        let policy = response.required_header("content-security-policy");
        assert!(
            policy.starts_with("sandbox; default-src 'none';"),
            "{policy}"
        );
        for absent in ["allow-", "script-src", "connect-src", PUBLIC_BASE, "*"] {
            assert!(!policy.contains(absent), "{absent} in {policy}");
        }
        assert_eq!(
            response.required_header("x-content-type-options"),
            "nosniff"
        );
        // A page of the publication still reads it as an image.
        assert_eq!(response.required_header("access-control-allow-origin"), "*");
    }
    for response in [&image, &head, &range] {
        assert_eq!(response.required_header("content-type"), "image/svg+xml");
        assert_eq!(response.required_header("content-disposition"), "inline");
    }

    // The page beside it keeps the page policy.
    let root = server.get_public(&path, &[]).await;
    assert!(
        root.required_header("content-security-policy")
            .starts_with("sandbox allow-scripts allow-downloads;")
    );
}

#[tokio::test]
async fn a_published_model_is_a_download_its_page_can_fetch() {
    const ONNX: &[u8] = b"\x08\x08\x12\x07pytorch\x1a\x062.14.1:\x00\x00";
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html", "models/voice.onnx"],
            &[("index.html", INDEX_HTML), ("models/voice.onnx", ONNX)],
        )
        .await;
    let path = make_public(&server, &owner, &published).await;

    let model = server
        .get_public(&format!("{path}models/voice.onnx"), &[])
        .await;
    assert_eq!(model.status, StatusCode::OK);
    assert_eq!(model.body.as_ref(), ONNX);
    assert_eq!(model.required_header("content-type"), "application/x-onnx");
    assert_eq!(
        model.required_header("content-disposition"),
        "attachment; filename*=UTF-8''voice.onnx"
    );
    assert_eq!(model.required_header("x-content-type-options"), "nosniff");
    // The page reads it like any other file of its publication.
    assert_eq!(model.required_header("access-control-allow-origin"), "*");
    let policy = model.required_header("content-security-policy");
    assert!(policy.starts_with("sandbox allow-scripts allow-downloads;"));
}

#[tokio::test]
async fn a_published_webassembly_module_is_served_for_streaming_compilation() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html", "pkg/game.wasm"],
            &[("index.html", INDEX_HTML), ("pkg/game.wasm", WASM)],
        )
        .await;
    let path = make_public(&server, &owner, &published).await;

    // `WebAssembly.instantiateStreaming` requires exactly `application/wasm`,
    // with no parameters, on a response the opaque-origin page may read.
    let module = server
        .get_public(&format!("{path}pkg/game.wasm"), &[])
        .await;
    assert_eq!(module.status, StatusCode::OK);
    assert_eq!(module.body.as_ref(), WASM);
    assert_eq!(module.required_header("content-type"), "application/wasm");
    assert_eq!(module.required_header("content-disposition"), "inline");
    assert_eq!(module.required_header("x-content-type-options"), "nosniff");
    assert_eq!(module.required_header("access-control-allow-origin"), "*");

    // The policy that lets the page compile the module is unchanged: script
    // evaluation and same-publication fetches only, and still no workers.
    let policy = module.required_header("content-security-policy");
    assert!(policy.starts_with("sandbox allow-scripts allow-downloads;"));
    assert!(!policy.contains("allow-same-origin"));
    assert!(policy.contains("'unsafe-eval'"));
    assert!(policy.contains(&format!("connect-src {PUBLIC_BASE}{path} ")));
    assert!(policy.contains("worker-src 'none'"));
}

#[tokio::test]
async fn the_public_health_route_answers_get_and_head_and_404_otherwise() {
    let server = TestServer::start().await;
    for method in [Method::GET, Method::HEAD] {
        let request = server.build(method.clone(), "/healthz", None, &[], Body::empty());
        let response = server.send_public(request).await;
        assert_eq!(response.status, StatusCode::OK, "{method}");
    }
    let ok = server.get_public("/healthz", &[]).await;
    assert_eq!(ok.text(), "ok");
    // Caddy forwards OPTIONS since the range preflight; every other method is
    // the uniform 404, as on every other public route, with no `Allow`.
    for method in [
        Method::OPTIONS,
        Method::POST,
        Method::PUT,
        Method::DELETE,
        Method::PATCH,
    ] {
        let request = server.build(
            method.clone(),
            "/healthz",
            None,
            &[("access-control-request-method", "GET")],
            Body::empty(),
        );
        let response = server.send_public(request).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{method}");
        assert_eq!(response.text(), "Not found", "{method}");
        assert!(response.header("allow").is_none(), "{method}");
    }
}

#[tokio::test]
async fn a_published_tile_archive_is_read_by_range_from_its_page() {
    // A PMTiles v3 head, then tile bytes.
    let mut tiles = b"PMTiles\x03\x7f\x00\x00\x00\x00\x00\x00\x00".to_vec();
    tiles.extend((0..200u8).collect::<Vec<_>>());
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html", "map/world.pmtiles"],
            &[("index.html", INDEX_HTML), ("map/world.pmtiles", &tiles)],
        )
        .await;
    let path = make_public(&server, &owner, &published).await;
    let file = format!("{path}map/world.pmtiles");
    let send = |method: Method, uri: String, headers: Vec<(&'static str, String)>| {
        let server = &server;
        async move {
            let headers: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            let request = server.build(method, &uri, None, &headers, Body::empty());
            server.send_public(request).await
        }
    };

    // The opaque-origin page asks first, because `Range` on its fetch is a
    // cross-origin request header.
    let preflight = send(
        Method::OPTIONS,
        file.clone(),
        vec![
            ("origin", "null".to_owned()),
            ("access-control-request-method", "GET".to_owned()),
            ("access-control-request-headers", "range".to_owned()),
        ],
    )
    .await;
    assert_eq!(preflight.status, StatusCode::NO_CONTENT);
    assert_eq!(
        preflight.required_header("access-control-allow-origin"),
        "*"
    );
    assert_eq!(
        preflight.required_header("access-control-allow-methods"),
        "GET, HEAD"
    );
    assert_eq!(
        preflight.required_header("access-control-allow-headers"),
        "range"
    );
    assert!(
        preflight
            .header("access-control-allow-credentials")
            .is_none()
    );
    assert!(preflight.body.is_empty());

    // The header, then a later read that Chromium's cache sends with If-Range.
    let head = send(
        Method::GET,
        file.clone(),
        vec![("range", "bytes=0-15".to_owned())],
    )
    .await;
    assert_eq!(head.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(head.body.as_ref(), &tiles[..16]);
    assert_eq!(
        head.required_header("content-type"),
        "application/vnd.pmtiles"
    );
    assert_eq!(
        head.required_header("content-disposition"),
        "attachment; filename*=UTF-8''world.pmtiles"
    );
    assert_eq!(
        head.required_header("access-control-expose-headers"),
        "Accept-Ranges, Content-Range, Content-Length, ETag"
    );
    let etag = head.required_header("etag");
    let next = send(
        Method::GET,
        file.clone(),
        vec![
            ("range", "bytes=100-119".to_owned()),
            ("if-range", etag.clone()),
        ],
    )
    .await;
    assert_eq!(next.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(next.body.as_ref(), &tiles[100..120]);
    // Another validator means the file changed: the whole file, not a range.
    let changed = send(
        Method::GET,
        file.clone(),
        vec![
            ("range", "bytes=100-119".to_owned()),
            ("if-range", "\"sha256:00\"".to_owned()),
        ],
    )
    .await;
    assert_eq!(changed.status, StatusCode::OK);
    assert_eq!(changed.body.as_ref(), tiles.as_slice());

    // The preflight is narrow and authorized like a GET.
    let id = publication_id(&path);
    for (what, uri, headers) in [
        (
            "POST",
            file.clone(),
            vec![("access-control-request-method", "POST".to_owned())],
        ),
        ("no method", file.clone(), vec![]),
        (
            "another header",
            file.clone(),
            vec![
                ("access-control-request-method", "GET".to_owned()),
                (
                    "access-control-request-headers",
                    "range, x-token".to_owned(),
                ),
            ],
        ),
        (
            "unknown file",
            format!("{path}map/missing.pmtiles"),
            vec![("access-control-request-method", "GET".to_owned())],
        ),
        (
            "unknown publication",
            "/p/pub_00000000000000000000000000000000/map/world.pmtiles".to_owned(),
            vec![("access-control-request-method", "GET".to_owned())],
        ),
        (
            "bare segment",
            format!("/p/{id}"),
            vec![("access-control-request-method", "GET".to_owned())],
        ),
    ] {
        let response = send(Method::OPTIONS, uri, headers).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{what}");
        assert_eq!(response.text(), "Not found", "{what}");
    }
    // Other methods are the uniform 404, never a 405 with an `Allow` header.
    for uri in [file.clone(), path.clone(), format!("/p/{id}")] {
        for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
            let response = send(method.clone(), uri.clone(), vec![]).await;
            assert_eq!(response.status, StatusCode::NOT_FOUND, "{method} {uri}");
            assert_eq!(response.text(), "Not found", "{method} {uri}");
            assert!(response.header("allow").is_none(), "{method} {uri}");
        }
    }
}

#[tokio::test]
async fn range_and_conditional_requests_work_on_public_files() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let path = make_public(&server, &owner, &published).await;
    let uri = format!("{path}data.json");

    let partial = server.get_public(&uri, &[("range", "bytes=0-3")]).await;
    assert_eq!(partial.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(partial.body.as_ref(), &DATA_JSON[..4]);

    let full = server.get_public(&uri, &[]).await;
    let etag = full.required_header("etag");
    let cached = server.get_public(&uri, &[("if-none-match", &etag)]).await;
    assert_eq!(cached.status, StatusCode::NOT_MODIFIED);
    assert!(cached.header("content-security-policy").is_some());
}

#[tokio::test]
async fn unknown_paths_and_identifiers_are_uniform_not_found() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let path = make_public(&server, &owner, &published).await;

    for uri in [
        format!("{path}missing.html"),
        format!("{path}../data.json"),
        format!("{path}IMG/logo.png"),
        "/p/pub_00000000000000000000000000000000/".to_owned(),
        "/p/not-an-id/".to_owned(),
        "/p/".to_owned(),
        "/".to_owned(),
        "/v1/artifacts".to_owned(),
    ] {
        let response = server.get_public(&uri, &[]).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(response.text(), "Not found", "{uri}");
    }
}

#[tokio::test]
async fn other_spellings_of_a_publication_redirect_to_its_canonical_path() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let path = make_public(&server, &owner, &published).await;
    let id = publication_id(&path);

    for (uri, location) in [
        (format!("/p/{id}/"), path.clone()),
        (format!("/p/{id}"), path.clone()),
        (format!("/p/fixture-{id}"), path.clone()),
        (format!("/p/old-title-{id}/"), path.clone()),
        (
            format!("/p/old-title-{id}/img/logo.png?v=2"),
            format!("{path}img/logo.png?v=2"),
        ),
        // The rest of the path is copied as sent, never decoded.
        (
            format!("/p/{id}/img/logo%2Epng"),
            format!("{path}img/logo%2Epng"),
        ),
    ] {
        for method in [Method::GET, Method::HEAD] {
            let request = server.build(method.clone(), &uri, None, &[], Body::empty());
            let response = server.send_public(request).await;
            assert_eq!(
                response.status,
                StatusCode::PERMANENT_REDIRECT,
                "{method} {uri}"
            );
            assert_eq!(response.required_header("location"), location, "{uri}");
            assert_eq!(response.required_header("referrer-policy"), "no-referrer");
            // A sandboxed page has an opaque origin; the browser checks CORS on
            // the redirect hop too.
            assert_eq!(
                response.required_header("access-control-allow-origin"),
                "*",
                "{uri}"
            );
            assert_eq!(
                response.required_header("cross-origin-resource-policy"),
                "cross-origin",
                "{uri}"
            );
        }
    }
    let followed = server
        .get_public(&format!("{path}img/logo.png?v=2"), &[])
        .await;
    assert_eq!(followed.status, StatusCode::OK);
    assert_eq!(followed.body.as_ref(), PNG);
}

#[tokio::test]
async fn malformed_slugs_and_unknown_identifiers_do_not_redirect() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let path = make_public(&server, &owner, &published).await;
    let id = publication_id(&path);
    let unknown = "pub_00000000000000000000000000000000";

    for uri in [
        format!("/p/Fixture-{id}/"),
        format!("/p/fix%74ure-{id}/"),
        format!("/p/%70{}/", &id[1..]),
        format!("/p/-{id}/"),
        format!("/p/a--b-{id}/"),
        format!("/p/a.b-{id}/"),
        format!("/p/a_b-{id}/"),
        format!("/p/fixture{id}/"),
        format!("/p/{id}-fixture/"),
        format!("/p/{}-{id}/", "x".repeat(61)),
        format!("/p/fixture-{unknown}/"),
        format!("/p/fixture-{unknown}"),
        format!("/p/{unknown}"),
    ] {
        assert_not_found(&server, &uri).await;
    }
}

#[tokio::test]
async fn a_retitled_artifact_link_keeps_its_url() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let artifact_id = upload_titled(
        &server,
        &owner,
        "first",
        "Quarterly report",
        None,
        b"<html>one</html>",
    )
    .await;
    let path = artifact_link(&server, &owner, &artifact_id).await;
    let id = publication_id(&path);
    assert_eq!(path, format!("/p/quarterly-report-{id}/"));
    assert_eq!(
        server.get_public(&path, &[]).await.body.as_ref(),
        b"<html>one</html>"
    );

    upload_titled(
        &server,
        &owner,
        "second",
        "Quarterly report (final)",
        Some(&artifact_id),
        b"<html>two</html>",
    )
    .await;
    // The same URL serves the new version: no redirect, so a page left open
    // keeps loading its files (and module-relative files) under its prefix.
    let page = server.get_public(&path, &[]).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.body.as_ref(), b"<html>two</html>");
    assert!(
        page.required_header("content-security-policy")
            .contains(&format!("connect-src {PUBLIC_BASE}{path} "))
    );
    let file = server.get_public(&format!("{path}index.html"), &[]).await;
    assert_eq!(file.status, StatusCode::OK);
    // A slug of the newer title is just another spelling.
    let newer = server
        .get_public(&format!("/p/quarterly-report-final-{id}/"), &[])
        .await;
    assert_eq!(newer.status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(newer.required_header("location"), path);

    // The API keeps reporting the original URL.
    assert_eq!(artifact_link(&server, &owner, &artifact_id).await, path);
    let listing = server.get("/v1/artifacts", Some(&owner)).await;
    assert_eq!(
        listing.json()["artifacts"][0]["url"],
        format!("{PUBLIC_BASE}{path}")
    );
}

#[tokio::test]
async fn a_title_without_ascii_letters_uses_the_bare_identifier() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let artifact_id =
        upload_titled(&server, &owner, "plain", "日本語", None, b"<html>jp</html>").await;
    let path = artifact_link(&server, &owner, &artifact_id).await;
    let id = publication_id(&path);
    assert_eq!(path, format!("/p/{id}/"));
    let page = server.get_public(&path, &[]).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.body.as_ref(), b"<html>jp</html>");

    let slugged = server.get_public(&format!("/p/anything-{id}/"), &[]).await;
    assert_eq!(slugged.status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(slugged.required_header("location"), path);
}

#[tokio::test]
async fn the_private_api_is_not_reachable_through_the_public_router() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    make_public(&server, &owner, &published).await;

    let request = server.build(
        Method::GET,
        &published.file_uri(0),
        Some(&owner),
        &[],
        Body::empty(),
    );
    let response = server.send_public(request).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let upload = server.build(
        Method::POST,
        "/v1/uploads",
        Some(&owner),
        &[],
        Body::empty(),
    );
    assert_eq!(
        server.send_public(upload).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn withdrawal_and_deletion_stop_the_link_on_the_next_request() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let path = make_public(&server, &owner, &published).await;

    let withdrawn = server
        .delete(&publication_uri(&published), Some(&owner))
        .await;
    assert_eq!(withdrawn.status, StatusCode::NO_CONTENT);
    let id = publication_id(&path);
    for uri in [
        path.clone(),
        format!("/p/{id}/"),
        format!("/p/{id}"),
        format!("/p/old-title-{id}/"),
    ] {
        assert_not_found(&server, &uri).await;
    }
    let version = server.get(&published.version_uri(), Some(&owner)).await;
    assert_eq!(version.json()["accessState"], "private");

    let again = make_public(&server, &owner, &published).await;
    assert_ne!(again, path, "republishing must mint a new URL");
    assert_eq!(server.get_public(&again, &[]).await.status, StatusCode::OK);

    let deleted = server.delete(&published.artifact_uri(), Some(&owner)).await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert_eq!(
        server.get_public(&again, &[]).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn publishing_requires_the_scope_and_the_owning_namespace() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let uploader = server
        .credential("owner", &[Scope::Upload, Scope::ReadPrivate])
        .await;
    let stranger = server.credential("stranger", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;

    for (credential, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(&uploader), StatusCode::FORBIDDEN),
        (Some(&stranger), StatusCode::NOT_FOUND),
    ] {
        for method in [Method::POST, Method::DELETE] {
            let response = server
                .request(
                    method.clone(),
                    &publication_uri(&published),
                    credential,
                    &[],
                    Body::empty(),
                )
                .await;
            assert_eq!(response.status, status, "{method}");
            assert!(!response.text().contains("/p/"), "{method}");
        }
    }
    let unknown = server
        .request(
            Method::POST,
            &format!("/v1/versions/{UNKNOWN_VERSION}/publication"),
            Some(&owner),
            &[],
            Body::empty(),
        )
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn publishing_is_refused_without_a_public_listener() {
    let server = TestServer::without_public_listener().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let response = server
        .request(
            Method::POST,
            &publication_uri(&published),
            Some(&owner),
            &[],
            Body::empty(),
        )
        .await;
    assert_eq!(response.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(response.error_code(), "unsupported");
    let version = server.get(&published.version_uri(), Some(&owner)).await;
    assert_eq!(version.json()["accessState"], "private");
}

#[tokio::test]
async fn a_file_artifact_is_an_attachment() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = server
        .publish_file(&owner, "report-final.bin", b"\x00\x01binary")
        .await;
    let path = make_public(&server, &owner, &published).await;

    let response = server.get_public(&path, &[]).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.required_header("content-type"),
        "application/octet-stream"
    );
    assert_eq!(
        response.required_header("content-disposition"),
        "attachment; filename*=UTF-8''report-final.bin"
    );
}

#[tokio::test]
async fn a_bundle_without_entrypoint_or_index_gets_a_listing() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = server
        .publish(
            &owner,
            "file",
            &["a.bin", "docs/b.bin"],
            &[("a.bin", b"\x00a"), ("docs/b.bin", b"\x00b")],
        )
        .await;
    let path = make_public(&server, &owner, &published).await;

    let listing = server.get_public(&path, &[]).await;
    assert_eq!(listing.status, StatusCode::OK);
    let text = listing.text();
    assert!(text.contains("href=\"./a.bin\""), "{text}");
    assert!(text.contains("href=\"./docs/b.bin\""), "{text}");
    assert!(listing.header("content-security-policy").is_some());

    let file = server.get_public(&format!("{path}docs/b.bin"), &[]).await;
    assert_eq!(file.status, StatusCode::OK);
    assert_eq!(file.body.as_ref(), b"\x00b");
}

#[tokio::test]
async fn the_listing_carries_public_urls() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let private = web_bundle(&server, &owner).await;
    let public = web_bundle(&server, &owner).await;
    let path = make_public(&server, &owner, &public).await;

    let listing = server.get("/v1/artifacts", Some(&owner)).await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.text());
    let json = listing.json();
    let entries = json["artifacts"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let find = |id: &str| {
        entries
            .iter()
            .find(|entry| entry["artifactId"] == id)
            .unwrap()
    };
    assert_eq!(
        find(&public.artifact_id)["url"],
        format!("{PUBLIC_BASE}{path}")
    );
    assert_eq!(find(&public.artifact_id)["accessState"], "public");
    assert!(find(&private.artifact_id).get("url").is_none());

    assert_eq!(
        server.get("/v1/artifacts", None).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn an_artifact_link_keeps_its_url_across_updates() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let first = server
        .publish(
            &owner,
            "web",
            &["index.html"],
            &[("index.html", b"<html>one</html>")],
        )
        .await;
    let link = server
        .request(
            Method::POST,
            &format!("/v1/artifacts/{}/publication", first.artifact_id),
            Some(&owner),
            &[],
            Body::empty(),
        )
        .await;
    assert_eq!(link.status, StatusCode::OK, "{}", link.text());
    assert_eq!(link.json()["followsLatest"], true);
    let path = link.json()["url"]
        .as_str()
        .unwrap()
        .strip_prefix(PUBLIC_BASE)
        .unwrap()
        .to_owned();
    assert_eq!(
        server.get_public(&path, &[]).await.body.as_ref(),
        b"<html>one</html>"
    );

    // Upload a second version into the same artifact.
    let body = format!(
        r#"{{"artifactId":"{}","manifest":{},"files":[{{"path":"index.html","sizeBytes":16}}]}}"#,
        first.artifact_id,
        support::manifest("web", "fixture", Some("index.html"))
    );
    let created = server.create_upload(&owner, "second", &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let json = created.json();
    assert_eq!(json["artifactId"], first.artifact_id.as_str());
    let upload_id = json["uploadId"].as_str().unwrap().to_owned();
    let file_id = json["files"][0]["fileId"].as_str().unwrap().to_owned();
    let stored = server
        .put_file(&owner, &upload_id, &file_id, b"<html>two</html>")
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
    assert_eq!(
        server.finalize(&owner, &upload_id).await.status,
        StatusCode::OK
    );

    let page = server.get_public(&path, &[]).await;
    assert_eq!(
        page.body.as_ref(),
        b"<html>two</html>",
        "the same URL serves the new version"
    );

    // Withdrawing the artifact stops the link.
    let withdrawn = server
        .delete(
            &format!("/v1/artifacts/{}/publication", first.artifact_id),
            Some(&owner),
        )
        .await;
    assert_eq!(withdrawn.status, StatusCode::NO_CONTENT);
    assert_eq!(
        server.get_public(&path, &[]).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_listing_accepts_filters_and_refuses_unknown_ones() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let page = web_bundle(&server, &owner).await;
    let file = server.publish_file(&owner, "data.bin", b"\x00data").await;
    make_public(&server, &owner, &page).await;

    let ids = |uri: &str| {
        let server = &server;
        let owner = &owner;
        let uri = uri.to_owned();
        async move {
            let response = server.get(&uri, Some(owner)).await;
            assert_eq!(
                response.status,
                StatusCode::OK,
                "{uri}: {}",
                response.text()
            );
            response.json()["artifacts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["artifactId"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        ids("/v1/artifacts?kind=file").await,
        vec![file.artifact_id.clone()]
    );
    assert_eq!(
        ids("/v1/artifacts?access=public").await,
        vec![page.artifact_id.clone()]
    );
    assert_eq!(
        ids("/v1/artifacts?access=private&kind=web").await,
        Vec::<String>::new()
    );
    assert_eq!(ids("/v1/artifacts?q=FIXT&limit=1").await.len(), 1);
    assert_eq!(
        ids("/v1/artifacts?q=no%20such%20title").await,
        Vec::<String>::new()
    );

    for bad in [
        "/v1/artifacts?colour=red",
        "/v1/artifacts?kind=program",
        "/v1/artifacts?limit=0",
        "/v1/artifacts?limit=lots",
        "/v1/artifacts?access=everyone",
    ] {
        let response = server.get(bad, Some(&owner)).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    // Authorization comes before parsing.
    assert_eq!(
        server.get("/v1/artifacts?colour=red", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server
            .get("/v1/artifacts?access=link", Some(&owner))
            .await
            .status,
        StatusCode::NOT_IMPLEMENTED
    );
}

/// Sends a publication request with a JSON body.
async fn publish_with(
    server: &TestServer,
    credential: Option<&TestCredential>,
    uri: &str,
    body: &str,
) -> support::TestResponse {
    server
        .request(
            Method::POST,
            uri,
            credential,
            &[("content-type", "application/json")],
            Body::from(body.to_owned()),
        )
        .await
}

#[tokio::test]
async fn an_expiring_link_is_served_until_its_expiry_and_then_is_uniform_not_found() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let start = server.clock.now();
    let response = publish_with(
        &server,
        Some(&owner),
        &publication_uri(&published),
        r#"{"expiresInSeconds":60}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let json = response.json();
    assert_eq!(json["expiresAt"], start + 60);
    let path = json["url"]
        .as_str()
        .unwrap()
        .strip_prefix(PUBLIC_BASE)
        .unwrap()
        .to_owned();
    let id = publication_id(&path);

    let page = server.get_public(&path, &[]).await;
    assert_eq!(page.status, StatusCode::OK);
    let etag = page.required_header("etag");
    let listing = server.get("/v1/artifacts", Some(&owner)).await.json();
    assert_eq!(listing["artifacts"][0]["expiresAt"], start + 60);

    server.clock.advance(60);
    for uri in [
        path.clone(),
        format!("{path}data.json"),
        format!("/p/{id}/"),
        format!("/p/old-title-{id}/"),
        format!("/p/{id}"),
    ] {
        assert_not_found(&server, &uri).await;
    }
    for headers in [
        &[("if-none-match", etag.as_str())][..],
        &[("range", "bytes=0-3")][..],
    ] {
        let response = server
            .get_public(&format!("{path}data.json"), headers)
            .await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{headers:?}");
    }
    let request = server.build(Method::HEAD, &path, None, &[], Body::empty());
    assert_eq!(
        server.send_public(request).await.status,
        StatusCode::NOT_FOUND
    );

    let version = server.get(&published.version_uri(), Some(&owner)).await;
    assert_eq!(version.json()["accessState"], "private");
    let listing = server.get("/v1/artifacts", Some(&owner)).await.json();
    assert_eq!(listing["artifacts"][0]["accessState"], "private");
    assert!(listing["artifacts"][0].get("url").is_none());
    assert!(listing["artifacts"][0].get("expiresAt").is_none());

    // Publishing again mints a new URL.
    let again = make_public(&server, &owner, &published).await;
    assert_ne!(publication_id(&again), id);
    assert_eq!(server.get_public(&again, &[]).await.status, StatusCode::OK);
}

#[tokio::test]
async fn publishing_again_keeps_the_url_and_replaces_only_a_requested_expiry() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let artifact_id =
        upload_titled(&server, &owner, "one", "Report", None, b"<html>one</html>").await;
    let uri = format!("/v1/artifacts/{artifact_id}/publication");
    let start = server.clock.now();

    let first = publish_with(&server, Some(&owner), &uri, r#"{"expiresInSeconds":60}"#)
        .await
        .json();
    assert_eq!(first["expiresAt"], start + 60);

    // An empty request keeps the expiry.
    let kept = server
        .request(Method::POST, &uri, Some(&owner), &[], Body::empty())
        .await
        .json();
    assert_eq!(kept["url"], first["url"]);
    assert_eq!(kept["expiresAt"], start + 60);

    // A new expiry extends the same link.
    let extended = publish_with(&server, Some(&owner), &uri, r#"{"expiresInSeconds":3600}"#)
        .await
        .json();
    assert_eq!(extended["url"], first["url"]);
    assert_eq!(extended["expiresAt"], start + 3600);
    server.clock.advance(120);
    let path = first["url"]
        .as_str()
        .unwrap()
        .strip_prefix(PUBLIC_BASE)
        .unwrap()
        .to_owned();
    assert_eq!(server.get_public(&path, &[]).await.status, StatusCode::OK);
}

#[tokio::test]
async fn invalid_publication_requests_are_refused_and_create_nothing() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let uri = publication_uri(&published);
    let longest = etalink_core::Limits::conservative_defaults().max_publication_expiry_seconds;

    for (body, status) in [
        (
            r#"{"expiresInSeconds":0}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"expiresInSeconds":null}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"expiresInSeconds":-1}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"expiresInSeconds":1.5}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"expiresInSeconds":"7d"}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (r#"{"expiresAt":1}"#.to_owned(), StatusCode::BAD_REQUEST),
        ("[]".to_owned(), StatusCode::BAD_REQUEST),
        ("not json".to_owned(), StatusCode::BAD_REQUEST),
        (
            format!(r#"{{"expiresInSeconds":{}}}"#, longest + 1),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            format!(r#"{{"expiresInSeconds":60{}}}"#, " ".repeat(2_000)),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let response = publish_with(&server, Some(&owner), &uri, &body).await;
        assert_eq!(response.status, status, "{body}: {}", response.text());
        assert!(!response.text().contains("/p/"), "{body}");
    }
    // Authorization comes before the body is read.
    let anonymous = publish_with(&server, None, &uri, "not json").await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

    let version = server.get(&published.version_uri(), Some(&owner)).await;
    assert_eq!(version.json()["accessState"], "private");
}
