//! The private listener refuses, before routing, authentication, or reading
//! the body, and with the same empty `403` everywhere, requests a browser
//! marked as its own (an `Origin` or a `Sec-Fetch-Site` header) and requests
//! whose `Host` is not an allowed authority. Requests without the marks and
//! with an allowed `Host`, the CLI's among them, are unchanged.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode};

use etalink_core::{Limits, Scope};
use support::{TestResponse, TestServer};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

/// Header sets a browser sends. Any value counts, `none` and `null` included.
const MARKED: &[&[(&str, &str)]] = &[
    &[("origin", "https://evil.example")],
    &[("origin", "null")],
    &[("origin", "")],
    &[("origin", "not a url")],
    &[("sec-fetch-site", "cross-site")],
    &[("sec-fetch-site", "same-site")],
    &[("sec-fetch-site", "same-origin")],
    &[("sec-fetch-site", "none")],
    &[("origin", "null"), ("sec-fetch-site", "cross-site")],
    &[("origin", "null"), ("origin", "null")],
    &[("Origin", "null")],
    &[("SEC-FETCH-SITE", "cross-site")],
    &[("sec-fetch-site", "")],
    &[("sec-fetch-site", "anything-at-all")],
    &[("sec-fetch-site", "none"), ("sec-fetch-site", "cross-site")],
    &[
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-site", "same-origin"),
    ],
    &[
        ("origin", "https://a.example"),
        ("origin", "https://b.example"),
    ],
];

fn assert_refused(response: &TestResponse, what: &str) {
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{what}");
    assert!(response.body.is_empty(), "{what}: {:?}", response.text());
    assert_eq!(
        response.required_header("cache-control"),
        "private, no-store",
        "{what}"
    );
    assert_eq!(
        response.required_header("x-content-type-options"),
        "nosniff",
        "{what}"
    );
    for absent in [
        "www-authenticate",
        "allow",
        "access-control-allow-origin",
        "content-type",
        "etag",
        "location",
    ] {
        assert!(response.header(absent).is_none(), "{what}: {absent}");
    }
}

#[tokio::test]
async fn every_marked_request_is_the_same_empty_403() {
    let server = TestServer::start().await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let published = server
        .publish_file(&owner, "notes.txt", b"synthetic notes")
        .await;
    let file = published.file_uri(0);
    // Every route shape: health, a scoped read, a mutation, a file download,
    // an unknown path, a wrong method, HEAD, and a preflight.
    let requests: Vec<(Method, String, bool)> = vec![
        (Method::GET, "/healthz".to_owned(), false),
        (Method::HEAD, "/healthz".to_owned(), false),
        (Method::GET, "/v1/capabilities".to_owned(), true),
        (Method::GET, "/v1/artifacts".to_owned(), true),
        (Method::GET, "/v1/artifacts".to_owned(), false),
        (Method::POST, "/v1/artifacts".to_owned(), true),
        (Method::GET, file.clone(), true),
        (Method::DELETE, published.artifact_uri(), true),
        (Method::GET, "/no/such/route".to_owned(), true),
        (Method::OPTIONS, "/v1/uploads".to_owned(), false),
    ];
    for headers in MARKED {
        for (method, uri, with_credential) in &requests {
            let credential = with_credential.then_some(&owner);
            let response = server
                .request(method.clone(), uri, credential, headers, Body::empty())
                .await;
            assert_refused(&response, &format!("{method} {uri} {headers:?}"));
        }
    }
    // Nothing was deleted: the same requests without the headers still work.
    let download = server.get(&file, Some(&owner)).await;
    assert_eq!(download.status, StatusCode::OK);
    assert_eq!(download.body.as_ref(), b"synthetic notes");
}

#[tokio::test]
async fn a_refused_request_reserves_nothing_and_never_reads_its_body() {
    let limits = Limits {
        max_concurrent_uploads_per_credential: 1,
        ..Limits::conservative_defaults()
    };
    let server = TestServer::with_limits(limits).await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let body = support::upload_body(&support::manifest_for("file", &["a.txt"]), &[("a.txt", 3)]);

    let polled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&polled);
    let stream = futures_util::stream::poll_fn(move |_| {
        flag.store(true, Ordering::SeqCst);
        std::task::Poll::Ready(Some(Ok::<Bytes, std::io::Error>(Bytes::from(body.clone()))))
    });
    let refused = server
        .request(
            Method::POST,
            "/v1/uploads",
            Some(&owner),
            &[("origin", "null"), ("idempotency-key", "k1")],
            Body::from_stream(stream),
        )
        .await;
    assert_refused(&refused, "upload");
    assert!(!polled.load(Ordering::SeqCst), "the body was read");

    // The one upload slot is still free, and the key is unused.
    let body = support::upload_body(&support::manifest_for("file", &["a.txt"]), &[("a.txt", 3)]);
    let created = server.create_upload(&owner, "k1", &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
}

#[tokio::test]
async fn requests_without_the_marks_are_unchanged() {
    let server = TestServer::start().await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    // Other Fetch Metadata and Referer alone are not marks: some non-browser
    // clients send them.
    for headers in [
        &[][..],
        &[("sec-fetch-mode", "cors")][..],
        &[("sec-fetch-dest", "empty")][..],
        &[("sec-fetch-user", "?1")][..],
        &[("referer", "https://example.com/")][..],
        &[("user-agent", "etalink-cli/0.1.0")][..],
    ] {
        let health = server
            .request(Method::GET, "/healthz", None, headers, Body::empty())
            .await;
        assert_eq!(health.status, StatusCode::OK, "{headers:?}");
        let listed = server
            .request(
                Method::GET,
                "/v1/artifacts",
                Some(&owner),
                headers,
                Body::empty(),
            )
            .await;
        assert_eq!(listed.status, StatusCode::OK, "{headers:?}");
        let anonymous = server
            .request(Method::GET, "/v1/artifacts", None, headers, Body::empty())
            .await;
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "{headers:?}");
        assert_eq!(anonymous.error_code(), "unauthorized", "{headers:?}");
    }
}

#[tokio::test]
async fn the_public_listener_still_answers_browsers() {
    let server = TestServer::start().await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html"],
            &[("index.html", support::INDEX_HTML)],
        )
        .await;
    let link = server
        .request(
            Method::POST,
            &format!("/v1/artifacts/{}/publication", published.artifact_id),
            Some(&owner),
            &[],
            Body::empty(),
        )
        .await
        .json()["url"]
        .as_str()
        .unwrap()
        .strip_prefix(support::PUBLIC_BASE)
        .unwrap()
        .to_owned();
    let page = server
        .get_public(
            &link,
            &[("origin", "null"), ("sec-fetch-site", "cross-site")],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    assert_eq!(page.body.as_ref(), support::INDEX_HTML);
}

#[tokio::test]
async fn a_refusal_touches_neither_authentication_nor_storage() {
    use tower::ServiceExt;
    // Ports that fail every call: a refused request must not reach them.
    let state = etalink_server::AppState::new(
        Arc::new(etalink_db::UnimplementedMetadataStore::new()),
        Arc::new(etalink_store::UnimplementedObjectStore::new()),
        Limits::conservative_defaults(),
    )
    .unwrap()
    .with_allowed_authorities(vec![
        etalink_server::Authority::parse_configured(support::PRIVATE_AUTHORITY).unwrap(),
    ]);
    let app = etalink_server::app(state);
    let send = |marked: bool| {
        let mut builder = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/v1/artifacts")
            .header("host", support::PRIVATE_AUTHORITY)
            .header("authorization", format!("Bearer {}", "a".repeat(43)));
        if marked {
            builder = builder.header("origin", "null");
        }
        app.clone().oneshot(builder.body(Body::empty()).unwrap())
    };
    // Control: without the mark, authentication reaches the failing store.
    let control = send(false).await.unwrap();
    assert_ne!(control.status(), StatusCode::FORBIDDEN);
    assert_ne!(control.status(), StatusCode::OK);
    // With it, the guard answers before any port is called.
    let refused = send(true).await.unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
}

/// `Host` values the harness router (allowed: `127.0.0.1:8787`) refuses: a
/// rebinding name, another port, a name for the same address, and malformed
/// or ambiguous forms that must not be normalized into the allowed one.
const FOREIGN_HOSTS: &[&[&str]] = &[
    &["evil.example:8787"],
    &["evil.example"],
    &["127.0.0.1"],
    &["127.0.0.1:80"],
    &["127.0.0.1:8788"],
    &["localhost:8787"],
    &["127.0.0.1.:8787"],
    &["127.0.0.1:8787."],
    &["127.0.0.1:08787"],
    &["127.0.0.1:8787:8787"],
    &["127.1:8787"],
    &["0x7f.0.0.1:8787"],
    &["2130706433:8787"],
    &["[::ffff:127.0.0.1]:8787"],
    &["[127.0.0.1]:8787"],
    &["user@127.0.0.1:8787"],
    &["127.0.0.1:8787/"],
    &["127.0.0.1 :8787"],
    &["*:8787"],
    &[""],
    &["127.0.0.1:8787", "127.0.0.1:8787"],
    &["127.0.0.1:8787", "evil.example:8787"],
    &["evil.example:8787", "127.0.0.1:8787"],
];

#[tokio::test]
async fn every_foreign_host_is_the_same_empty_403() {
    let server = TestServer::start().await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    let published = server
        .publish_file(&owner, "notes.txt", b"synthetic notes")
        .await;
    let file = published.file_uri(0);
    let requests: Vec<(Method, String, bool)> = vec![
        (Method::GET, "/healthz".to_owned(), false),
        (Method::GET, "/v1/capabilities".to_owned(), true),
        (Method::GET, "/v1/artifacts".to_owned(), true),
        (Method::GET, "/v1/artifacts".to_owned(), false),
        (Method::GET, file.clone(), true),
        (Method::DELETE, published.artifact_uri(), true),
        (Method::GET, "/no/such/route".to_owned(), true),
    ];
    for hosts in FOREIGN_HOSTS {
        for (method, uri, with_credential) in &requests {
            let mut request = server.build(
                method.clone(),
                uri,
                with_credential.then_some(&owner),
                &[],
                Body::empty(),
            );
            request.headers_mut().remove("host");
            for host in *hosts {
                request
                    .headers_mut()
                    .append("host", axum::http::HeaderValue::from_str(host).unwrap());
            }
            let response = server.send(request).await;
            assert_refused(&response, &format!("{method} {uri} Host {hosts:?}"));
        }
    }
    // A Host that is not text.
    let mut request = server.build(Method::GET, "/healthz", None, &[], Body::empty());
    request.headers_mut().insert(
        "host",
        axum::http::HeaderValue::from_bytes(b"127.0.0.1\xff:8787").unwrap(),
    );
    assert_refused(&server.send(request).await, "non-UTF-8 Host");
    // Nothing was deleted, and the allowed Host still works.
    let download = server.get(&file, Some(&owner)).await;
    assert_eq!(download.status, StatusCode::OK);
    assert_eq!(download.body.as_ref(), b"synthetic notes");
}

#[tokio::test]
async fn a_request_without_a_host_is_refused() {
    use tower::ServiceExt;
    let server = TestServer::start().await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    // Past the harness, which would add the default Host.
    for credential in [None, Some(&owner)] {
        let mut request =
            server.build(Method::GET, "/v1/artifacts", credential, &[], Body::empty());
        request.headers_mut().remove("host");
        let response = server.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn an_absolute_target_must_name_the_host() {
    let server = TestServer::start().await;
    let owner = server.credential("owner-a", OWNER_SCOPES).await;
    for target in [
        "http://evil.example:8787/v1/artifacts",
        "http://127.0.0.1:8788/v1/artifacts",
        "http://127.0.0.1/v1/artifacts",
        "http://user@127.0.0.1:8787/v1/artifacts",
    ] {
        let response = server.get(target, Some(&owner)).await;
        assert_refused(&response, target);
    }
    // The same target as the Host is a request like any other.
    let listed = server
        .get("http://127.0.0.1:8787/v1/artifacts", Some(&owner))
        .await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.text());
}

#[tokio::test]
async fn configured_names_are_answered_in_any_case() {
    use tower::ServiceExt;
    let state = etalink_server::AppState::new(
        Arc::new(etalink_db::UnimplementedMetadataStore::new()),
        Arc::new(etalink_store::UnimplementedObjectStore::new()),
        Limits::conservative_defaults(),
    )
    .unwrap()
    .with_allowed_authorities(
        ["100.64.0.1:8787", "node.tail1234.ts.net:8787"]
            .iter()
            .map(|text| etalink_server::Authority::parse_configured(text).unwrap())
            .collect(),
    );
    let app = etalink_server::app(state);
    let health = |host: &'static str| {
        let request = axum::http::Request::builder()
            .uri("/healthz")
            .header("host", host)
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(request)
    };
    for allowed in [
        "100.64.0.1:8787",
        "node.tail1234.ts.net:8787",
        "NODE.Tail1234.TS.NET:8787",
    ] {
        let response = health(allowed).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{allowed}");
    }
    for refused in [
        "node.tail1234.ts.net",
        "node.tail1234.ts.net.:8787",
        "other.tail1234.ts.net:8787",
        "tail1234.ts.net:8787",
        "100.64.0.1",
        "127.0.0.1:8787",
    ] {
        let response = health(refused).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{refused}");
    }
}

#[tokio::test]
async fn a_state_without_authorities_answers_nothing() {
    use tower::ServiceExt;
    let state = etalink_server::AppState::new(
        Arc::new(etalink_db::UnimplementedMetadataStore::new()),
        Arc::new(etalink_store::UnimplementedObjectStore::new()),
        Limits::conservative_defaults(),
    )
    .unwrap();
    let request = axum::http::Request::builder()
        .uri("/healthz")
        .header("host", support::PRIVATE_AUTHORITY)
        .body(Body::empty())
        .unwrap();
    let response = etalink_server::app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}
