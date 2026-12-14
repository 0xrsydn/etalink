//! Optional view counts: what the public viewer counts, how the private API
//! reports it, and that nothing changes while the feature is off.

mod support;

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderName, Method, StatusCode};

use etalink_core::Scope;
use etalink_server::{UmamiConfig, ViewCountConfig};
use support::{INDEX_HTML, PNG, PUBLIC_BASE, Published, TestCredential, TestServer};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

const FIREFOX: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0";
const SAFARI: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) \
                      AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
const NAVIGATE: [(&str, &str); 2] = [
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-dest", "document"),
];

/// Publishes a page with an image and returns it and its public root path.
async fn public_page(server: &TestServer, credential: &TestCredential) -> (Published, String) {
    let published = server
        .publish(
            credential,
            "web",
            &["index.html", "image.png"],
            &[("index.html", INDEX_HTML), ("image.png", PNG)],
        )
        .await;
    let response = server
        .request(
            Method::POST,
            &format!("/v1/artifacts/{}/publication", published.artifact_id),
            Some(credential),
            &[],
            Body::empty(),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let url = response.json()["url"].as_str().unwrap().to_owned();
    let path = url.strip_prefix(PUBLIC_BASE).unwrap().to_owned();
    (published, path)
}

/// A browser navigation with `agent`, plus `extra` headers.
fn browser<'a>(agent: &'a str, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut headers = vec![("user-agent", agent)];
    headers.extend(NAVIGATE);
    headers.extend_from_slice(extra);
    headers
}

/// `GET` on the public router from the TCP peer `peer`.
async fn get_from(
    server: &TestServer,
    uri: &str,
    headers: &[(&str, &str)],
    peer: &str,
) -> StatusCode {
    let mut request = server.build(Method::GET, uri, None, headers, Body::empty());
    let peer: SocketAddr = peer.parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    server.send_public(request).await.status
}

async fn views(
    server: &TestServer,
    credential: &TestCredential,
    published: &Published,
) -> serde_json::Value {
    let response = server
        .get(
            &format!("/v1/artifacts/{}/views", published.artifact_id),
            Some(credential),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    response.json()
}

fn today(server: &TestServer) -> i64 {
    server.clock.now().div_euclid(86_400) * 86_400
}

#[tokio::test]
async fn opens_of_the_root_count_and_nothing_else_does() {
    let server = TestServer::with_view_counts(None, ViewCountConfig::default()).await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let (published, root) = public_page(&server, &owner).await;
    let private = server
        .publish_file(&owner, "notes.txt", b"private notes\n")
        .await;
    let peer = "127.0.0.1:50000";

    // Counted: two opens by one browser, one by another, a revalidation, and
    // a link preview fetch.
    let first = server.get_public(&root, &browser(FIREFOX, &[])).await;
    assert_eq!(first.status, StatusCode::OK);
    let etag = first.required_header("etag");
    assert_eq!(
        get_from(&server, &root, &browser(FIREFOX, &[]), peer).await,
        StatusCode::OK
    );
    assert_eq!(
        get_from(&server, &root, &browser(SAFARI, &[]), peer).await,
        StatusCode::OK
    );
    assert_eq!(
        get_from(
            &server,
            &root,
            &browser(FIREFOX, &[("if-none-match", &etag)]),
            peer
        )
        .await,
        StatusCode::NOT_MODIFIED
    );
    let unfurl = [(
        "user-agent",
        "facebookexternalhit/1.1 (+http://www.facebook.com/externalhit_uatext.php)",
    )];
    assert_eq!(
        get_from(&server, &root, &unfurl, peer).await,
        StatusCode::OK
    );

    // Not counted.
    let image = format!("{root}image.png");
    assert_eq!(
        get_from(&server, &image, &browser(FIREFOX, &[]), peer).await,
        StatusCode::OK
    );
    let head = server.build(
        Method::HEAD,
        &root,
        None,
        &browser(FIREFOX, &[]),
        Body::empty(),
    );
    assert_eq!(server.send_public(head).await.status, StatusCode::OK);
    assert_eq!(
        get_from(
            &server,
            &root,
            &browser(FIREFOX, &[("range", "bytes=0-3")]),
            peer
        )
        .await,
        StatusCode::PARTIAL_CONTENT
    );
    assert_eq!(
        get_from(
            &server,
            &root,
            &browser(FIREFOX, &[("sec-purpose", "prefetch")]),
            peer
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        get_from(&server, &root, &[("user-agent", "curl/8.9.1")], peer).await,
        StatusCode::OK
    );
    assert_eq!(
        get_from(
            &server,
            &root,
            &[
                ("user-agent", FIREFOX),
                ("sec-fetch-mode", "cors"),
                ("sec-fetch-dest", "empty")
            ],
            peer
        )
        .await,
        StatusCode::OK
    );
    let start = root.find("pub_").unwrap();
    let bare = format!("/p/{}", &root[start..]);
    assert_eq!(
        get_from(&server, &bare, &browser(FIREFOX, &[]), peer).await,
        StatusCode::PERMANENT_REDIRECT
    );
    assert_eq!(
        get_from(
            &server,
            "/p/pub_00000000000000000000000000000000/",
            &browser(FIREFOX, &[]),
            peer
        )
        .await,
        StatusCode::NOT_FOUND
    );

    server.state.flush_view_counts().await;
    let report = views(&server, &owner, &published).await;
    let day = today(&server);
    assert_eq!(report["artifactId"], published.artifact_id.as_str());
    // Firefox (twice, once revalidated) and Safari from the same address: two
    // visitors. The first request has no recorded peer, so Firefox counts
    // once more as a visitor without an address.
    assert_eq!(report["totals"]["views"], 4);
    assert_eq!(report["totals"]["visitors"], 3);
    assert_eq!(report["totals"]["previews"], 1);
    assert_eq!(report["totals"]["lastViewedAt"], server.clock.now());
    assert_eq!(
        report["days"],
        serde_json::json!([{"day": day, "views": 4, "visitors": 3, "previews": 1}])
    );

    // The listing reports the same totals, and zero for the private artifact.
    let listing = server.get("/v1/artifacts", Some(&owner)).await.json();
    let entries = listing["artifacts"].as_array().unwrap();
    let entry = |id: &str| {
        entries
            .iter()
            .find(|entry| entry["artifactId"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(entry(&published.artifact_id)["views"], report["totals"]);
    assert_eq!(
        entry(&private.artifact_id)["views"],
        serde_json::json!({"views": 0, "visitors": 0, "previews": 0})
    );
}

#[tokio::test]
async fn the_address_header_is_read_only_from_a_loopback_peer() {
    let config = ViewCountConfig {
        client_ip_header: Some(HeaderName::from_static("artifact-client-ip")),
        umami: None,
    };
    let server = TestServer::with_view_counts(None, config).await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let (published, root) = public_page(&server, &owner).await;
    let from = |address| {
        browser(FIREFOX, &[])
            .into_iter()
            .chain([("artifact-client-ip", address)])
            .collect::<Vec<_>>()
    };

    // Behind the proxy: two addresses, two visitors; a repeat is not new.
    for address in ["203.0.113.7", "198.51.100.1", "203.0.113.7"] {
        assert_eq!(
            get_from(&server, &root, &from(address), "127.0.0.1:50000").await,
            StatusCode::OK
        );
    }
    // From a non-loopback peer the header is ignored: one visitor.
    for address in ["192.0.2.1", "192.0.2.2"] {
        assert_eq!(
            get_from(&server, &root, &from(address), "100.64.0.9:50000").await,
            StatusCode::OK
        );
    }

    server.state.flush_view_counts().await;
    let report = views(&server, &owner, &published).await;
    assert_eq!(report["totals"]["views"], 5);
    assert_eq!(report["totals"]["visitors"], 3);
}

#[tokio::test]
async fn deleting_the_artifact_ends_its_counts() {
    let server = TestServer::with_view_counts(None, ViewCountConfig::default()).await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let (published, root) = public_page(&server, &owner).await;
    assert_eq!(
        get_from(&server, &root, &browser(FIREFOX, &[]), "127.0.0.1:1").await,
        StatusCode::OK
    );
    server.state.flush_view_counts().await;
    assert_eq!(
        views(&server, &owner, &published).await["totals"]["views"],
        1
    );

    let deleted = server
        .delete(
            &format!("/v1/artifacts/{}", published.artifact_id),
            Some(&owner),
        )
        .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    assert_eq!(
        get_from(&server, &root, &browser(FIREFOX, &[]), "127.0.0.1:1").await,
        StatusCode::NOT_FOUND
    );
    server.state.flush_view_counts().await;
    let response = server
        .get(
            &format!("/v1/artifacts/{}/views", published.artifact_id),
            Some(&owner),
        )
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_views_route_needs_read_private() {
    let server = TestServer::with_view_counts(None, ViewCountConfig::default()).await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let uploader = server.credential("owner", &[Scope::Upload]).await;
    let other = server.credential("other", OWNER_SCOPES).await;
    let (published, _) = public_page(&server, &owner).await;
    let uri = format!("/v1/artifacts/{}/views", published.artifact_id);
    assert_eq!(
        server.get(&uri, None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server.get(&uri, Some(&uploader)).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server.get(&uri, Some(&other)).await.status,
        StatusCode::NOT_FOUND
    );
    let malformed = server.get("/v1/artifacts/art_x/views", Some(&owner)).await;
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn with_counting_off_nothing_is_counted_or_reported() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let (published, root) = public_page(&server, &owner).await;
    assert_eq!(
        get_from(&server, &root, &browser(FIREFOX, &[]), "127.0.0.1:1").await,
        StatusCode::OK
    );

    let listing = server.get("/v1/artifacts", Some(&owner)).await.json();
    assert!(listing["artifacts"][0].get("views").is_none());
    let response = server
        .get(
            &format!("/v1/artifacts/{}/views", published.artifact_id),
            Some(&owner),
        )
        .await;
    assert_eq!(response.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(response.error_code(), "unsupported");
    // Authorization still comes first.
    let anonymous = server
        .get(
            &format!("/v1/artifacts/{}/views", published.artifact_id),
            None,
        )
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

    // The same database opened with counting on shows that nothing was
    // written while it was off.
    let counting =
        TestServer::with_view_counts(Some(server.shared_layout()), ViewCountConfig::default())
            .await;
    let report = views(&counting, &owner, &published).await;
    assert_eq!(report["totals"]["views"], 0);
    assert_eq!(report["days"], serde_json::json!([]));
}

/// A stand-in for Umami's `/api/send`: answers `200` and hands every body to
/// the test.
async fn fake_umami() -> (
    String,
    tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
) {
    use axum::routing::post;
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let app = axum::Router::new().route(
        "/api/send",
        post(move |body: axum::body::Bytes| {
            let sender = sender.clone();
            async move {
                let _ = sender.send(serde_json::from_slice(&body).unwrap());
                "{}"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/api/send"), receiver)
}

#[tokio::test]
async fn counted_views_are_posted_to_umami_without_the_capability() {
    const WEBSITE: &str = "a0f1138c-9673-480d-8f1e-c26ff2dfe4cb";
    let (endpoint, mut received) = fake_umami().await;
    let config = ViewCountConfig {
        client_ip_header: Some(HeaderName::from_static("artifact-client-ip")),
        umami: Some(UmamiConfig::parse(&endpoint, WEBSITE).unwrap()),
    };
    let server = TestServer::with_view_counts(None, config).await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let (published, root) = public_page(&server, &owner).await;
    let publication = root
        .trim_end_matches('/')
        .rsplit('-')
        .next()
        .unwrap()
        .to_owned();
    assert!(publication.starts_with("pub_"), "{root}");

    // Not forwarded: a preview service, a plain client, a file under the root.
    let unfurl = [("user-agent", "facebookexternalhit/1.1")];
    let curl = [("user-agent", "curl/8.9.1")];
    for (uri, headers) in [(root.clone(), &unfurl[..]), (root.clone(), &curl[..])] {
        get_from(&server, &uri, headers, "127.0.0.1:1").await;
    }
    get_from(
        &server,
        &format!("{root}image.png"),
        &browser(FIREFOX, &[]),
        "127.0.0.1:1",
    )
    .await;

    // Forwarded: a browser open from a social post with campaign tags.
    let tagged = format!("{root}?utm_source=threads&fbclid=secret&utm_medium=social");
    let headers = browser(
        SAFARI,
        &[
            ("artifact-client-ip", "203.0.113.7"),
            ("referer", "https://l.threads.com/?u=x"),
            ("accept-language", "id-ID,id;q=0.9"),
        ],
    );
    assert_eq!(
        get_from(&server, &tagged, &headers, "127.0.0.1:50000").await,
        StatusCode::OK
    );

    let event = tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
        .await
        .expect("Umami got the view")
        .unwrap();
    let text = event.to_string();
    assert!(!text.contains(&publication), "{text}");
    assert!(!text.contains("fbclid"), "{text}");
    let payload = &event["payload"];
    assert_eq!(event["type"], "event");
    assert_eq!(payload["website"], WEBSITE);
    assert_eq!(payload["hostname"], "share.example.com");
    assert_eq!(payload["ip"], "203.0.113.7");
    assert_eq!(payload["userAgent"], SAFARI);
    assert_eq!(payload["referrer"], "https://l.threads.com/");
    assert_eq!(payload["language"], "id-ID");
    let url = payload["url"].as_str().unwrap();
    assert!(url.starts_with("/p/"), "{url}");
    assert!(
        url.ends_with("/?utm_source=threads&utm_medium=social"),
        "{url}"
    );
    // A second open goes over the kept-alive connection.
    assert_eq!(
        get_from(&server, &root, &browser(FIREFOX, &[]), "127.0.0.1:50000").await,
        StatusCode::OK
    );
    let second = tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
        .await
        .expect("Umami got the second view")
        .unwrap();
    assert_eq!(second["payload"]["userAgent"], FIREFOX);
    assert!(second["payload"].get("referrer").is_none());
    // Nothing else arrived, and both views are counted as before.
    server.state.flush_view_counts().await;
    assert!(received.try_recv().is_err());
    assert_eq!(
        views(&server, &owner, &published).await["totals"]["views"],
        2
    );
}

#[tokio::test]
async fn an_unreachable_umami_changes_nothing_for_the_viewer() {
    // Nothing listens on this port once the listener is dropped.
    let address = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let config = ViewCountConfig {
        client_ip_header: None,
        umami: Some(
            UmamiConfig::parse(
                &format!("http://{address}/api/send"),
                "a0f1138c-9673-480d-8f1e-c26ff2dfe4cb",
            )
            .unwrap(),
        ),
    };
    let server = TestServer::with_view_counts(None, config).await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let (published, root) = public_page(&server, &owner).await;
    for _ in 0..3 {
        assert_eq!(
            get_from(&server, &root, &browser(FIREFOX, &[]), "127.0.0.1:1").await,
            StatusCode::OK
        );
    }
    server.state.flush_view_counts().await;
    assert_eq!(
        views(&server, &owner, &published).await["totals"]["views"],
        3
    );
}
