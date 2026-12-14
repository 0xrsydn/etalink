//! The `direct-v1` Presentation Profile through the real routers, the real
//! SQLite store, and the filesystem object store: admission, the redirect
//! from the share origin, the site origin and its policy, and the separation
//! of the two by the `Host` header.
//!
//! What a browser does with these responses (storage, workers, isolation
//! between two sites) is checked in the browser suite.

mod support;

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};

use etalink_core::{PresentationProfile, Scope};
use etalink_server::ViewCountConfig;
use etalink_server::card::CardStyle;
use support::{
    INDEX_HTML, PNG, PUBLIC_BASE, Published, TestCredential, TestResponse, TestServer, json_text,
};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

const DIRECT: &[PresentationProfile] = &[PresentationProfile::DirectV1];
const BOTH: &[PresentationProfile] = &[
    PresentationProfile::DataViewerV1,
    PresentationProfile::DirectV1,
];

const SHARE_HOST: &str = "share.example.com";
const SITE_DOMAIN: &str = "example.page";

const APP_JS: &[u8] = b"localStorage.setItem('k', 'v');\n";
const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>1</script></svg>\n";

const FIREFOX: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0";
const NAVIGATE: [(&str, &str); 3] = [
    ("user-agent", FIREFOX),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-dest", "document"),
];

fn manifest(title: &str, profile: Option<&str>) -> String {
    let profile = profile
        .map(|name| format!(r#","presentationProfile":{}"#, json_text(name)))
        .unwrap_or_default();
    format!(
        r#"{{"schemaVersion":1,"title":{},"kind":"web","entrypoint":"index.html"{profile}}}"#,
        json_text(title)
    )
}

/// The whole direct policy of the site `origin`.
fn direct_policy(origin: &str) -> String {
    format!(
        "default-src 'none'; \
         script-src {origin} 'unsafe-inline' 'unsafe-eval' blob: data:; \
         style-src {origin} 'unsafe-inline' blob: data:; img-src {origin} blob: data:; \
         media-src {origin} blob: data:; font-src {origin} data:; \
         connect-src {origin} blob: data:; worker-src {origin} blob:; \
         manifest-src {origin}; frame-src 'none'; object-src 'none'; \
         form-action {origin}; base-uri 'none'; frame-ancestors 'none'"
    )
}

async fn enabled() -> (TestServer, TestCredential) {
    let server = TestServer::with_site_base(None, None, BOTH, None).await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    (server, owner)
}

/// Commits a bundle of four files under `profile`.
async fn publish_site(
    server: &TestServer,
    owner: &TestCredential,
    title: &str,
    profile: Option<&str>,
    artifact_id: Option<&str>,
) -> Published {
    server
        .publish_manifest(
            owner,
            &manifest(title, profile),
            artifact_id,
            &[
                ("index.html", INDEX_HTML),
                ("assets/app.js", APP_JS),
                ("image.png", PNG),
                ("icon.svg", SVG),
            ],
        )
        .await
}

/// A public link: its path on the share origin and its site host.
struct Link {
    path: String,
    host: String,
    origin: String,
}

async fn artifact_link(server: &TestServer, owner: &TestCredential, published: &Published) -> Link {
    let response = server
        .request(
            Method::POST,
            &format!("/v1/artifacts/{}/publication", published.artifact_id),
            Some(owner),
            &[],
            Body::empty(),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let path = response.json()["url"]
        .as_str()
        .unwrap()
        .strip_prefix(PUBLIC_BASE)
        .unwrap()
        .to_owned();
    let label = path
        .trim_end_matches('/')
        .rsplit_once("pub_")
        .expect("a publication identifier")
        .1
        .to_owned();
    assert_eq!(label.len(), 32, "{path}");
    let host = format!("{label}.{SITE_DOMAIN}");
    Link {
        path,
        origin: format!("https://{host}"),
        host,
    }
}

/// One request to the public listener for `host`.
async fn on(
    server: &TestServer,
    host: &str,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> TestResponse {
    let mut all = vec![("host", host)];
    all.extend_from_slice(headers);
    let request = server.build(method, uri, None, &all, Body::empty());
    server.send_public(request).await
}

async fn get(server: &TestServer, host: &str, uri: &str) -> TestResponse {
    on(server, host, Method::GET, uri, &[]).await
}

fn assert_uniform_404(response: &TestResponse, what: &str) {
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{what}");
    assert_eq!(response.text(), "Not found", "{what}");
    assert_eq!(
        response.required_header("content-security-policy"),
        "sandbox; default-src 'none'",
        "{what}"
    );
    for absent in ["etag", "location", "content-range", "set-cookie"] {
        assert!(response.header(absent).is_none(), "{what}: {absent}");
    }
}

/// A response that carries no byte and no validator of a file.
fn assert_no_file(response: &TestResponse, what: &str) {
    assert!(response.header("etag").is_none(), "{what}: etag");
    for content in [INDEX_HTML, APP_JS, PNG, SVG] {
        assert_ne!(response.body.as_ref(), content, "{what}");
    }
}

// ----------------------------------------------------------------------------
// Capabilities and admission
// ----------------------------------------------------------------------------

#[tokio::test]
async fn an_enabled_server_reports_the_profile() {
    let (server, owner) = enabled().await;
    let report = server.get("/v1/capabilities", Some(&owner)).await.json();
    let direct = report["presentationProfiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|profile| profile["name"] == "direct-v1")
        .expect("direct-v1 is reported");
    assert_eq!(direct["kinds"], serde_json::json!(["web"]));
    assert_eq!(direct["dataMediaTypes"], serde_json::json!([]));
}

#[tokio::test]
async fn a_disabled_profile_is_refused_before_anything_is_reserved() {
    // A site base alone enables nothing.
    for server in [
        TestServer::start().await,
        TestServer::with_site_base(None, None, &[], None).await,
        TestServer::with_site_base(None, None, &[PresentationProfile::DataViewerV1], None).await,
    ] {
        let owner = server.credential("owner-a", OWNER_SCOPES).await;
        let body = support::upload_body(
            &manifest("Site", Some("direct-v1")),
            &[("index.html", INDEX_HTML.len() as u64)],
        );
        let refused = server.create_upload(&owner, "key-1", &body).await;
        assert_eq!(
            refused.status,
            StatusCode::NOT_IMPLEMENTED,
            "{}",
            refused.text()
        );
        assert_eq!(refused.error_code(), "unsupported");
        assert!(
            refused.error_message().contains("direct-v1"),
            "{}",
            refused.error_message()
        );
        let listed = server.get("/v1/artifacts", Some(&owner)).await.json();
        assert_eq!(listed["artifacts"], serde_json::json!([]));
    }
}

#[tokio::test]
async fn only_a_web_bundle_may_request_the_profile() {
    let (server, owner) = enabled().await;
    for kind in ["file", "media"] {
        let entrypoint = if kind == "media" {
            r#","entrypoint":"image.png""#
        } else {
            ""
        };
        let document = format!(
            r#"{{"schemaVersion":1,"title":"x","kind":"{kind}"{entrypoint},"presentationProfile":"direct-v1"}}"#
        );
        let body = support::upload_body(&document, &[("image.png", PNG.len() as u64)]);
        let refused = server.create_upload(&owner, kind, &body).await;
        assert_ne!(
            refused.status,
            StatusCode::CREATED,
            "{kind}: {}",
            refused.text()
        );
        assert_eq!(refused.error_code(), "invalid_manifest", "{kind}");
    }
    // Parquet data stays a data-viewer type.
    let body = support::upload_body(
        &manifest("Site", Some("direct-v1")),
        &[("index.html", INDEX_HTML.len() as u64), ("d.parquet", 16)],
    );
    let created = server.create_upload(&owner, "parquet", &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let json = created.json();
    let upload_id = json["uploadId"].as_str().unwrap();
    let file_id = json["files"][1]["fileId"].as_str().unwrap();
    let stored = server
        .put_file(
            &owner,
            upload_id,
            file_id,
            b"PAR1\x01\x02\x03\x04\x04\x00\x00\x00PAR1",
        )
        .await;
    assert_eq!(
        stored.status,
        StatusCode::NOT_IMPLEMENTED,
        "{}",
        stored.text()
    );
    assert_eq!(stored.error_code(), "unsupported");
}

// ----------------------------------------------------------------------------
// The share origin
// ----------------------------------------------------------------------------

#[tokio::test]
async fn the_share_origin_redirects_every_stable_path_and_serves_no_byte() {
    let (server, owner) = enabled().await;
    let published = publish_site(&server, &owner, "My site", Some("direct-v1"), None).await;
    let link = artifact_link(&server, &owner, &published).await;
    assert!(link.path.starts_with("/p/my-site-pub_"), "{}", link.path);

    for (suffix, target) in [
        ("", "/"),
        ("assets/app.js", "/assets/app.js"),
        ("image.png", "/image.png"),
        ("icon.svg", "/icon.svg"),
        ("?utm=1&x=%2F", "/?utm=1&x=%2F"),
        ("assets/app.js?v=1", "/assets/app.js?v=1"),
    ] {
        for method in [Method::GET, Method::HEAD] {
            let uri = format!("{}{suffix}", link.path);
            let response = on(&server, SHARE_HOST, method, &uri, &NAVIGATE).await;
            assert_eq!(response.status, StatusCode::TEMPORARY_REDIRECT, "{uri}");
            assert_eq!(
                response.required_header("location"),
                format!("{}{target}", link.origin),
                "{uri}"
            );
            assert_eq!(response.required_header("cache-control"), "no-store");
            assert!(response.body.is_empty(), "{uri}");
            assert_no_file(&response, &uri);
            assert!(response.header("content-security-policy").is_none());
        }
    }

    // A path the version does not hold is the uniform 404 here too.
    let missing = get(&server, SHARE_HOST, &format!("{}missing.txt", link.path)).await;
    assert_uniform_404(&missing, "a missing path on the share origin");

    // A conditional or range request is redirected too, never answered.
    let conditional = on(
        &server,
        SHARE_HOST,
        Method::GET,
        &link.path,
        &[("if-none-match", "*"), ("range", "bytes=0-1")],
    )
    .await;
    assert_eq!(conditional.status, StatusCode::TEMPORARY_REDIRECT);

    // Another slug and the bare identifier reach the canonical segment first.
    let id = link
        .path
        .trim_end_matches('/')
        .rsplit_once("pub_")
        .unwrap()
        .1;
    for other in [format!("/p/pub_{id}/x.js"), format!("/p/old-pub_{id}/x.js")] {
        let response = get(&server, SHARE_HOST, &other).await;
        assert_eq!(response.status, StatusCode::PERMANENT_REDIRECT, "{other}");
        assert_eq!(
            response.required_header("location"),
            format!("{}x.js", link.path)
        );
    }

    // A direct version has no version route.
    for uri in [
        format!("{}_v/{}/", link.path, published.version_id),
        format!("{}_v/{}/index.html", link.path, published.version_id),
    ] {
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            let response = on(&server, SHARE_HOST, method, &uri, &[]).await;
            assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
            assert_no_file(&response, &uri);
        }
    }
}

// ----------------------------------------------------------------------------
// The site origin
// ----------------------------------------------------------------------------

#[tokio::test]
async fn the_site_origin_serves_the_files_under_the_direct_policy() {
    let (server, owner) = enabled().await;
    let published = publish_site(&server, &owner, "My site", Some("direct-v1"), None).await;
    let link = artifact_link(&server, &owner, &published).await;

    for (uri, content, content_type) in [
        ("/", INDEX_HTML, "text/html; charset=utf-8"),
        ("/index.html", INDEX_HTML, "text/html; charset=utf-8"),
        ("/assets/app.js", APP_JS, "text/javascript; charset=utf-8"),
        ("/image.png", PNG, "image/png"),
        ("/?utm=1", INDEX_HTML, "text/html; charset=utf-8"),
    ] {
        let response = get(&server, &link.host, uri).await;
        assert_eq!(response.status, StatusCode::OK, "{uri}");
        assert_eq!(response.body.as_ref(), content, "{uri}");
        assert_eq!(response.required_header("content-type"), content_type);
        let policy = response.required_header("content-security-policy");
        assert_eq!(policy, direct_policy(&link.origin), "{uri}");
        assert!(!policy.contains("sandbox"), "{policy}");
        for (name, value) in [
            ("x-content-type-options", "nosniff"),
            ("cache-control", "no-cache"),
            ("referrer-policy", "no-referrer"),
            ("x-robots-tag", "noindex, nofollow, noarchive"),
            ("cross-origin-resource-policy", "same-origin"),
            ("cross-origin-opener-policy", "same-origin"),
            ("cross-origin-embedder-policy", "require-corp"),
            (
                "permissions-policy",
                "camera=(), microphone=(), geolocation=(), usb=(), serial=(), \
                 payment=(), display-capture=()",
            ),
        ] {
            assert_eq!(response.required_header(name), value, "{uri}: {name}");
        }
        // No other origin is granted a read.
        for absent in [
            "access-control-allow-origin",
            "access-control-expose-headers",
            "set-cookie",
        ] {
            assert!(response.header(absent).is_none(), "{uri}: {absent}");
        }
    }

    // An SVG file opened as a document keeps its own, stricter policy.
    let svg = get(&server, &link.host, "/icon.svg").await;
    assert_eq!(svg.status, StatusCode::OK);
    let policy = svg.required_header("content-security-policy");
    assert!(
        policy.starts_with("sandbox; default-src 'none'"),
        "{policy}"
    );
    assert!(!policy.contains("script-src"), "{policy}");

    // HEAD, a range, a revalidation, and If-Range.
    let head = on(&server, &link.host, Method::HEAD, "/assets/app.js", &[]).await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(head.body.is_empty());
    let etag = head.required_header("etag");
    let range = on(
        &server,
        &link.host,
        Method::GET,
        "/assets/app.js",
        &[("range", "bytes=0-11"), ("if-range", &etag)],
    )
    .await;
    assert_eq!(range.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(range.body.as_ref(), &APP_JS[..12]);
    let fresh = on(
        &server,
        &link.host,
        Method::GET,
        "/assets/app.js",
        &[("if-none-match", &etag)],
    )
    .await;
    assert_eq!(fresh.status, StatusCode::NOT_MODIFIED);
    assert_eq!(
        fresh.required_header("content-security-policy"),
        direct_policy(&link.origin)
    );

    // Unknown paths, undecodable paths, and other methods.
    for uri in ["/missing.js", "/assets/", "/assets", "/%FF", "/index.html/"] {
        assert_uniform_404(&get(&server, &link.host, uri).await, uri);
    }
    for method in [
        Method::POST,
        Method::PUT,
        Method::DELETE,
        Method::OPTIONS,
        Method::PATCH,
    ] {
        for uri in ["/", "/assets/app.js"] {
            let response = on(&server, &link.host, method.clone(), uri, &[]).await;
            assert_uniform_404(&response, &format!("{method} {uri}"));
            assert!(response.header("allow").is_none());
            assert!(response.header("access-control-allow-methods").is_none());
        }
    }
}

#[tokio::test]
async fn a_site_host_has_none_of_the_share_routes() {
    let (server, owner) = enabled().await;
    let site = publish_site(&server, &owner, "Site", Some("direct-v1"), None).await;
    let site = artifact_link(&server, &owner, &site).await;
    let other = publish_site(&server, &owner, "Other site", Some("direct-v1"), None).await;
    let other = artifact_link(&server, &owner, &other).await;
    let plain = publish_site(&server, &owner, "Plain", None, None).await;
    let plain = artifact_link(&server, &owner, &plain).await;

    // On the share origin these all answer.
    assert_eq!(
        get(&server, SHARE_HOST, "/healthz").await.status,
        StatusCode::OK
    );
    assert_eq!(
        get(&server, SHARE_HOST, &plain.path).await.status,
        StatusCode::OK
    );

    // On a site host they are file paths that do not exist: no redirect, no
    // sandboxed page of another publication, no probe.
    let id = |link: &Link| link.host[..32].to_owned();
    for uri in [
        "/healthz".to_owned(),
        plain.path.clone(),
        format!("{}index.html", plain.path),
        other.path.clone(),
        site.path.clone(),
        format!("/p/pub_{}/", id(&plain)),
        format!("/p/pub_{}", id(&site)),
        format!("/og/pub_{}.png", id(&site)),
        format!("/og/pub_{}.png", id(&plain)),
        "/v1/capabilities".to_owned(),
    ] {
        for host in [site.host.as_str(), SITE_DOMAIN, "www.example.page"] {
            let response = get(&server, host, &uri).await;
            assert_uniform_404(&response, &format!("{host}{uri}"));
            assert_no_file(&response, &uri);
        }
    }

    // One site never answers for another.
    let own = get(&server, &site.host, "/assets/app.js").await;
    assert_eq!(own.status, StatusCode::OK);
    assert_ne!(site.host, other.host);
    assert_eq!(
        own.required_header("content-security-policy"),
        direct_policy(&site.origin)
    );
    assert!(!direct_policy(&site.origin).contains(&other.host));
}

#[tokio::test]
async fn only_a_direct_version_has_a_site_origin() {
    let (server, owner) = enabled().await;
    let plain = publish_site(&server, &owner, "Plain", None, None).await;
    let plain = artifact_link(&server, &owner, &plain).await;
    let viewer = publish_site(&server, &owner, "Viewer", Some("data-viewer-v1"), None).await;
    let viewer = artifact_link(&server, &owner, &viewer).await;

    for link in [&plain, &viewer] {
        for uri in ["/", "/index.html", "/assets/app.js", "/image.png"] {
            for method in [Method::GET, Method::HEAD] {
                let response = on(&server, &link.host, method, uri, &NAVIGATE).await;
                assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
                assert_no_file(&response, uri);
            }
        }
    }

    // The share origin serves the default profile as before, sandboxed.
    let page = get(&server, SHARE_HOST, &plain.path).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.required_header("content-security-policy")
            .starts_with("sandbox allow-scripts allow-downloads;")
    );
    assert_eq!(page.required_header("access-control-allow-origin"), "*");
    assert!(page.header("cross-origin-opener-policy").is_none());
    // And the data viewer from its version route.
    let moved = get(&server, SHARE_HOST, &viewer.path).await;
    assert_eq!(moved.status, StatusCode::TEMPORARY_REDIRECT);
    assert!(moved.required_header("location").starts_with("/p/"));
}

#[tokio::test]
async fn hosts_that_name_no_publication_are_the_uniform_404() {
    let (server, owner) = enabled().await;
    let published = publish_site(&server, &owner, "Site", Some("direct-v1"), None).await;
    let link = artifact_link(&server, &owner, &published).await;
    let label = &link.host[..32];

    for host in [
        SITE_DOMAIN.to_owned(),
        format!("{}.{SITE_DOMAIN}", "0".repeat(32)),
        format!("{}.{SITE_DOMAIN}", label.to_ascii_uppercase()),
        format!("{label}.EXAMPLE.page"),
        format!("{label}.{SITE_DOMAIN}."),
        format!("{label}.{SITE_DOMAIN}:443"),
        format!("{label}.{SITE_DOMAIN}:8788"),
        format!("pub_{label}.{SITE_DOMAIN}"),
        format!("site-{label}.{SITE_DOMAIN}"),
        format!("a.{label}.{SITE_DOMAIN}"),
        format!("{label}.a.{SITE_DOMAIN}"),
        format!("{}.{SITE_DOMAIN}", &label[..31]),
    ] {
        for uri in ["/", "/index.html", &link.path] {
            let response = get(&server, &host, uri).await;
            assert_uniform_404(&response, &format!("{host}{uri}"));
            assert_no_file(&response, &host);
        }
    }

    // Two Host headers: neither router is chosen by guessing.
    for (first, second) in [
        (SHARE_HOST, link.host.as_str()),
        (link.host.as_str(), SHARE_HOST),
    ] {
        for uri in ["/", link.path.as_str(), "/healthz"] {
            let request = Request::builder()
                .method(Method::GET)
                .uri(uri)
                .header(header::HOST, first)
                .header(header::HOST, second)
                .body(Body::empty())
                .unwrap();
            let response = server.send_public(request).await;
            assert_uniform_404(&response, &format!("{first}+{second}{uri}"));
        }
    }

    // A host outside the site domain is the share origin, whatever it is.
    for host in [
        "127.0.0.1:8788",
        "example.page.evil.test",
        "notexample.page",
    ] {
        assert_eq!(get(&server, host, "/healthz").await.status, StatusCode::OK);
        let response = get(&server, host, "/").await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{host}");
        assert_no_file(&response, host);
    }
    let mut no_host = Request::builder()
        .method(Method::GET)
        .uri(&link.path)
        .body(Body::empty())
        .unwrap();
    no_host.headers_mut().remove(header::HOST);
    let response = server.send_public(no_host).await;
    assert_eq!(response.status, StatusCode::TEMPORARY_REDIRECT);
    let opaque = Request::builder()
        .method(Method::GET)
        .uri("/")
        .header(
            header::HOST,
            HeaderValue::from_bytes(b"\xff.example.page").unwrap(),
        )
        .body(Body::empty())
        .unwrap();
    let response = server.send_public(opaque).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_no_file(&response, "opaque host");
}

// ----------------------------------------------------------------------------
// Lifecycle
// ----------------------------------------------------------------------------

#[tokio::test]
async fn withdrawal_and_deletion_close_the_site_on_the_next_request() {
    let (server, owner) = enabled().await;
    let published = publish_site(&server, &owner, "Site", Some("direct-v1"), None).await;
    let link = artifact_link(&server, &owner, &published).await;
    let head = get(&server, &link.host, "/assets/app.js").await;
    let etag = head.required_header("etag");

    let withdrawn = server
        .delete(
            &format!("/v1/artifacts/{}/publication", published.artifact_id),
            Some(&owner),
        )
        .await;
    assert_eq!(withdrawn.status, StatusCode::NO_CONTENT);
    for uri in ["/", "/assets/app.js"] {
        // A validator the browser still holds earns no 304.
        let response = on(
            &server,
            &link.host,
            Method::GET,
            uri,
            &[("if-none-match", &etag)],
        )
        .await;
        assert_uniform_404(&response, uri);
    }
    assert_eq!(
        get(&server, SHARE_HOST, &link.path).await.status,
        StatusCode::NOT_FOUND
    );

    // A new link is a new origin.
    let again = artifact_link(&server, &owner, &published).await;
    assert_ne!(again.host, link.host);
    assert_eq!(get(&server, &again.host, "/").await.status, StatusCode::OK);
    assert_uniform_404(&get(&server, &link.host, "/").await, "the old host");

    let deleted = server.delete(&published.artifact_uri(), Some(&owner)).await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert_uniform_404(&get(&server, &again.host, "/").await, "after deletion");
}

#[tokio::test]
async fn an_update_to_another_profile_moves_the_link_between_origins() {
    let (server, owner) = enabled().await;
    let first = publish_site(&server, &owner, "Site", None, None).await;
    let link = artifact_link(&server, &owner, &first).await;
    assert_eq!(
        get(&server, SHARE_HOST, &link.path).await.status,
        StatusCode::OK
    );
    assert_uniform_404(&get(&server, &link.host, "/").await, "default version");

    // The next version is direct: the same link now leads to the site origin.
    publish_site(
        &server,
        &owner,
        "Site",
        Some("direct-v1"),
        Some(&first.artifact_id),
    )
    .await;
    let moved = get(&server, SHARE_HOST, &link.path).await;
    assert_eq!(moved.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        moved.required_header("location"),
        format!("{}/", link.origin)
    );
    assert_eq!(get(&server, &link.host, "/").await.status, StatusCode::OK);

    // And back: the site origin closes, the share origin serves sandboxed.
    publish_site(&server, &owner, "Site", None, Some(&first.artifact_id)).await;
    assert_uniform_404(&get(&server, &link.host, "/").await, "default again");
    let page = get(&server, SHARE_HOST, &link.path).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.required_header("content-security-policy")
            .starts_with("sandbox ")
    );
}

#[tokio::test]
async fn a_profile_disabled_after_publication_fails_closed_on_both_origins() {
    let (server, owner) = enabled().await;
    let published = publish_site(&server, &owner, "Site", Some("direct-v1"), None).await;
    let link = artifact_link(&server, &owner, &published).await;
    let layout = server.shared_layout();
    drop(server);

    // The same data, with the site base kept and the profile off.
    let server = TestServer::with_site_base(Some(layout), None, &[], None).await;
    for (host, uri) in [
        (link.host.as_str(), "/"),
        (link.host.as_str(), "/assets/app.js"),
        (SHARE_HOST, link.path.as_str()),
    ] {
        let response = get(&server, host, uri).await;
        assert_eq!(
            response.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{host}{uri}"
        );
        assert_eq!(response.text(), "Unavailable");
        assert_no_file(&response, uri);
        assert!(response.header("location").is_none());
    }
    let layout = server.shared_layout();
    drop(server);

    // Without a site base the host is not a site at all, and the share
    // origin still refuses to serve the version under another policy.
    let server = TestServer::with_profiles(
        Some(layout),
        etalink_core::Limits::conservative_defaults(),
        None,
        DIRECT,
    )
    .await;
    for (host, uri) in [(link.host.as_str(), "/"), (SHARE_HOST, "/")] {
        let response = get(&server, host, uri).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{host}{uri}");
    }
    let response = get(&server, SHARE_HOST, &link.path).await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_no_file(&response, "share origin without a site base");
}

// ----------------------------------------------------------------------------
// Link previews and view counts
// ----------------------------------------------------------------------------

#[tokio::test]
async fn a_crawler_gets_the_preview_stub_and_a_person_the_redirect() {
    let server = TestServer::with_site_base(None, Some(CardStyle::default()), DIRECT, None).await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let published = publish_site(&server, &owner, "My site", Some("direct-v1"), None).await;
    let link = artifact_link(&server, &owner, &published).await;

    let stub = on(
        &server,
        SHARE_HOST,
        Method::GET,
        &link.path,
        &[("user-agent", "Slackbot-LinkExpanding 1.0")],
    )
    .await;
    assert_eq!(stub.status, StatusCode::OK);
    let page = stub.text();
    assert!(page.contains("og:title"), "{page}");
    // The stub names the share URL as the page, and links to the site.
    assert!(
        page.contains(&format!("{PUBLIC_BASE}{}", link.path)),
        "{page}"
    );
    assert!(
        page.contains(&format!("{}/index.html", link.origin)),
        "{page}"
    );
    assert!(
        !page.contains("fixture"),
        "the stub carries no file content"
    );

    let person = on(&server, SHARE_HOST, Method::GET, &link.path, &NAVIGATE).await;
    assert_eq!(person.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(person.required_header("vary"), stub.required_header("vary"));

    // The card stays on the share origin.
    let id = &link.host[..32];
    let card = get(&server, SHARE_HOST, &format!("/og/pub_{id}.png")).await;
    assert_eq!(card.status, StatusCode::OK);
    // The site origin serves the page itself to every client.
    let direct = on(
        &server,
        &link.host,
        Method::GET,
        "/",
        &[("user-agent", "Slackbot-LinkExpanding 1.0")],
    )
    .await;
    assert_eq!(direct.body.as_ref(), INDEX_HTML);
}

#[tokio::test]
async fn an_open_is_counted_once_where_the_page_is_served() {
    let server =
        TestServer::with_site_base(None, None, DIRECT, Some(&ViewCountConfig::default())).await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let published = publish_site(&server, &owner, "Site", Some("direct-v1"), None).await;
    let link = artifact_link(&server, &owner, &published).await;
    let peer: SocketAddr = "127.0.0.1:50000".parse().unwrap();

    let send = async |host: &str, uri: &str| {
        let mut headers = vec![("host", host)];
        headers.extend(NAVIGATE);
        let mut request = server.build(Method::GET, uri, None, &headers, Body::empty());
        request.extensions_mut().insert(ConnectInfo(peer));
        server.send_public(request).await.status
    };
    // The share link, then the page it leads to: one open.
    assert_eq!(
        send(SHARE_HOST, &link.path).await,
        StatusCode::TEMPORARY_REDIRECT
    );
    assert_eq!(send(&link.host, "/").await, StatusCode::OK);
    // Files and a host that names nothing count nothing.
    assert_eq!(send(&link.host, "/assets/app.js").await, StatusCode::OK);
    assert_eq!(send(SITE_DOMAIN, "/").await, StatusCode::NOT_FOUND);
    server.state.flush_view_counts().await;

    let views = server
        .get(
            &format!("/v1/artifacts/{}/views", published.artifact_id),
            Some(&owner),
        )
        .await;
    assert_eq!(views.status, StatusCode::OK, "{}", views.text());
    assert_eq!(views.json()["totals"]["views"], 1, "{}", views.text());
}

#[tokio::test]
async fn site_origin_errors_carry_same_origin_corp_and_no_acao() {
    let server = TestServer::with_site_base(None, None, DIRECT, None).await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let published = publish_site(&server, &owner, "Site", Some("direct-v1"), None).await;
    let link = artifact_link(&server, &owner, &published).await;

    for (host, path) in [
        (SITE_DOMAIN, "/"),
        (link.host.as_str(), "/missing.js"),
        (link.host.as_str(), "/%FF"),
    ] {
        let response = get(&server, host, path).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{host}{path}");
        assert_eq!(
            response.header("access-control-allow-origin"),
            None,
            "site-origin 404 must not expose ACAO: {host}{path}"
        );
        assert_eq!(
            response.required_header("cross-origin-resource-policy"),
            "same-origin",
            "site-origin 404 must carry same-origin CORP: {host}{path}"
        );
    }
}
