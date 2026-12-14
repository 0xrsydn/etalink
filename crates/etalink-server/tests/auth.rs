//! Authorization tests for every private route.
//!
//! What is exercised here: a credential must be presented on every private route
//! (including `HEAD`, range, and conditional requests), it must carry the route's
//! scope, and a resource that belongs to another namespace must be
//! indistinguishable from one that does not exist. Errors must never echo a
//! credential.

mod support;

use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use etalink_core::{CredentialId, Scope};
use support::{
    HELLO, Published, TestCredential, TestServer, UNKNOWN_ARTIFACT, UNKNOWN_FILE, UNKNOWN_UPLOAD,
    UNKNOWN_VERSION, manifest, upload_body,
};

/// One private route and the scope it requires.
struct Route {
    name: &'static str,
    method: Method,
    uri: String,
    /// Value for the `Idempotency-Key` header, when the route requires one.
    idempotency_key: Option<String>,
    /// Raw request body; `http::Body` is not `Clone`, and every route here is
    /// sent more than once.
    body: Vec<u8>,
    scope: Scope,
}

/// A published artifact plus an open reservation, so every route has a resource
/// that exists.
struct Fixture {
    server: TestServer,
    reader: TestCredential,
    published: Published,
    open_upload: String,
    open_file: String,
    open_bytes: usize,
}

impl Fixture {
    async fn new() -> Self {
        let server = TestServer::start().await;
        let reader = server
            .credential(
                "owner-a",
                &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
            )
            .await;
        let published = server.publish_file(&reader, "payload.bin", HELLO).await;

        let body = upload_body(&manifest("file", "open", None), &[("a.txt", 5)]);
        let created = server.create_upload(&reader, "open-1", &body).await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
        let json = created.json();
        Self {
            server,
            reader,
            published,
            open_upload: json["uploadId"].as_str().unwrap().to_owned(),
            open_file: json["files"][0]["fileId"].as_str().unwrap().to_owned(),
            open_bytes: 5,
        }
    }

    /// Every private route of the contract, with a resource that exists.
    fn routes(&self) -> Vec<Route> {
        let artifact = self.published.artifact_uri();
        let file = self.published.file_uri(0);
        let upload = &self.open_upload;
        vec![
            Route {
                name: "create upload",
                method: Method::POST,
                uri: "/v1/uploads".to_owned(),
                idempotency_key: Some("route-probe".to_owned()),
                body: upload_body(&manifest("file", "probe", None), &[("a.txt", 1)]).into_bytes(),
                scope: Scope::Upload,
            },
            Route {
                name: "upload status",
                method: Method::GET,
                uri: format!("/v1/uploads/{upload}"),
                idempotency_key: None,
                body: Vec::new(),
                scope: Scope::Upload,
            },
            Route {
                name: "upload file",
                method: Method::PUT,
                uri: format!("/v1/uploads/{upload}/files/{}", self.open_file),
                idempotency_key: None,
                body: vec![b'x'; self.open_bytes],
                scope: Scope::Upload,
            },
            Route {
                name: "finalize upload",
                method: Method::POST,
                uri: format!("/v1/uploads/{upload}/finalize"),
                idempotency_key: None,
                body: Vec::new(),
                scope: Scope::Upload,
            },
            Route {
                name: "inspect artifact",
                method: Method::GET,
                uri: artifact.clone(),
                idempotency_key: None,
                body: Vec::new(),
                scope: Scope::ReadPrivate,
            },
            Route {
                name: "list versions",
                method: Method::GET,
                uri: format!("{artifact}/versions"),
                idempotency_key: None,
                body: Vec::new(),
                scope: Scope::ReadPrivate,
            },
            Route {
                name: "version detail",
                method: Method::GET,
                uri: self.published.version_uri(),
                idempotency_key: None,
                body: Vec::new(),
                scope: Scope::ReadPrivate,
            },
            Route {
                name: "download",
                method: Method::GET,
                uri: file.clone(),
                idempotency_key: None,
                body: Vec::new(),
                scope: Scope::ReadPrivate,
            },
            Route {
                name: "download head",
                method: Method::HEAD,
                uri: file,
                idempotency_key: None,
                body: Vec::new(),
                scope: Scope::ReadPrivate,
            },
            Route {
                name: "delete artifact",
                method: Method::DELETE,
                uri: artifact,
                idempotency_key: None,
                body: Vec::new(),
                scope: Scope::Delete,
            },
        ]
    }

    async fn send(
        &self,
        route: &Route,
        credential: Option<&TestCredential>,
    ) -> support::TestResponse {
        let extra: Vec<(&str, &str)> = route
            .idempotency_key
            .as_deref()
            .map(|key| vec![("idempotency-key", key)])
            .unwrap_or_default();
        self.server
            .request(
                route.method.clone(),
                &route.uri,
                credential,
                &extra,
                Body::from(route.body.clone()),
            )
            .await
    }
}

#[tokio::test]
async fn every_private_route_requires_a_credential() {
    let fixture = Fixture::new().await;
    let mut bodies = Vec::new();
    for route in fixture.routes() {
        let response = fixture.send(&route, None).await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "{} answered {} without a credential",
            route.name,
            response.status
        );
        assert_eq!(
            response.required_header(header::WWW_AUTHENTICATE.as_str()),
            "Bearer",
            "{} did not advertise the bearer challenge",
            route.name
        );
        if route.method == Method::HEAD {
            // A `HEAD` response never carries a body; the challenge header is
            // all a client can observe.
            assert!(response.body.is_empty(), "HEAD returned a body");
            continue;
        }
        assert_eq!(response.error_code(), "unauthorized", "{}", route.name);
        bodies.push(response.body.clone());
    }
    let first = bodies.first().expect("at least one route").clone();
    for (index, body) in bodies.iter().enumerate() {
        assert_eq!(
            body, &first,
            "route {index} disclosed something about its resource"
        );
    }
}

#[tokio::test]
async fn malformed_authorization_headers_are_rejected_like_unknown_credentials() {
    let fixture = Fixture::new().await;
    let uri = fixture.published.artifact_uri();
    let long_secret = format!("Bearer {}", "x".repeat(600));

    let mut bodies = Vec::new();
    for value in [
        "",
        "Bearer",
        "Bearer ",
        "Bearer  two-spaces",
        "Basic c2VjcmV0",
        "unknown-secret-value",
        "bearer",
    ] {
        let response = fixture
            .server
            .request(
                Method::GET,
                &uri,
                None,
                &[(header::AUTHORIZATION.as_str(), value)],
                Body::empty(),
            )
            .await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED, "{value:?}");
        assert_eq!(response.error_code(), "unauthorized", "{value:?}");
        assert!(
            !response.text().contains("secret"),
            "{value:?} was echoed: {}",
            response.text()
        );
        bodies.push(response.body);
    }

    // A registered-but-unknown secret and an over-long secret take the same path.
    let unknown = TestCredential {
        id: CredentialId::generate().unwrap(),
        namespace: etalink_core::Namespace::parse("owner-a").unwrap(),
        scopes: vec![Scope::ReadPrivate],
        secret: "never-registered-secret".to_owned(),
    };
    let response = fixture.server.get(&uri, Some(&unknown)).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    bodies.push(response.body);

    let response = fixture
        .server
        .request(
            Method::GET,
            &uri,
            None,
            &[(header::AUTHORIZATION.as_str(), &long_secret)],
            Body::empty(),
        )
        .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    bodies.push(response.body);

    let first = bodies.first().unwrap().clone();
    for body in &bodies {
        assert_eq!(body, &first, "an authentication failure differed");
    }
}

#[tokio::test]
async fn expired_and_revoked_credentials_are_indistinguishable_from_unknown_ones() {
    let fixture = Fixture::new().await;
    let uri = fixture.published.artifact_uri();

    let unknown = TestCredential {
        id: CredentialId::generate().unwrap(),
        namespace: etalink_core::Namespace::parse("owner-a").unwrap(),
        scopes: vec![Scope::ReadPrivate],
        secret: "never-registered-secret".to_owned(),
    };
    let expired = fixture
        .server
        .credential_expiring("owner-a", &[Scope::ReadPrivate], Some(30))
        .await;
    let revoked = fixture
        .server
        .credential("owner-a", &[Scope::ReadPrivate])
        .await;
    fixture.server.revoke(&revoked).await;
    // Move past the expiry of `expired`.
    fixture.server.clock.advance(60);

    let mut bodies = Vec::new();
    for (label, credential) in [
        ("unknown", &unknown),
        ("expired", &expired),
        ("revoked", &revoked),
    ] {
        let response = fixture.server.get(&uri, Some(credential)).await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED, "{label}");
        assert_eq!(response.error_code(), "unauthorized", "{label}");
        bodies.push(response.body);
    }
    let first = bodies.first().unwrap().clone();
    for body in &bodies {
        assert_eq!(body, &first, "credential states were distinguishable");
    }

    // The credential that is still valid can read the artifact.
    let response = fixture.server.get(&uri, Some(&fixture.reader)).await;
    assert_eq!(response.status, StatusCode::OK);
}

#[tokio::test]
async fn every_private_route_requires_its_scope() {
    let fixture = Fixture::new().await;
    let scoped = [
        (
            fixture.server.credential("owner-a", &[Scope::Upload]).await,
            "upload-only",
        ),
        (
            fixture
                .server
                .credential("owner-a", &[Scope::ReadPrivate])
                .await,
            "read-only",
        ),
        (
            fixture.server.credential("owner-a", &[Scope::Delete]).await,
            "delete-only",
        ),
    ];

    for route in fixture.routes() {
        for (credential, label) in &scoped {
            let response = fixture.send(&route, Some(credential)).await;
            if credential.has_scope(route.scope) {
                assert_ne!(
                    response.status,
                    StatusCode::FORBIDDEN,
                    "{} rejected a {label} credential that holds {}",
                    route.name,
                    route.scope
                );
                assert_ne!(
                    response.status,
                    StatusCode::UNAUTHORIZED,
                    "{} rejected a valid {label} credential",
                    route.name
                );
            } else {
                assert_eq!(
                    response.status,
                    StatusCode::FORBIDDEN,
                    "{} allowed a {label} credential without {}: {}",
                    route.name,
                    route.scope,
                    response.text()
                );
                if route.method == Method::HEAD {
                    assert!(response.body.is_empty(), "HEAD returned a body");
                    continue;
                }
                assert_eq!(response.error_code(), "forbidden", "{}", route.name);
                assert!(
                    !response.text().contains(&credential.secret),
                    "{} echoed the credential",
                    route.name
                );
            }
        }
    }
}

#[tokio::test]
async fn a_foreign_namespace_identifier_is_not_found_on_every_route() {
    let fixture = Fixture::new().await;
    let foreign = fixture
        .server
        .credential(
            "owner-b",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
        )
        .await;

    let routes = vec![
        ("inspect", Method::GET, fixture.published.artifact_uri()),
        (
            "list versions",
            Method::GET,
            format!("{}/versions", fixture.published.artifact_uri()),
        ),
        (
            "version detail",
            Method::GET,
            fixture.published.version_uri(),
        ),
        ("download", Method::GET, fixture.published.file_uri(0)),
        ("download head", Method::HEAD, fixture.published.file_uri(0)),
        ("delete", Method::DELETE, fixture.published.artifact_uri()),
        (
            "upload status",
            Method::GET,
            format!("/v1/uploads/{}", fixture.open_upload),
        ),
        (
            "finalize",
            Method::POST,
            format!("/v1/uploads/{}/finalize", fixture.open_upload),
        ),
    ];
    for (name, method, uri) in routes {
        let response = fixture
            .server
            .request(method.clone(), &uri, Some(&foreign), &[], Body::empty())
            .await;
        assert_eq!(
            response.status,
            StatusCode::NOT_FOUND,
            "{name} answered {} for a foreign resource: {}",
            response.status,
            response.text()
        );
        if method == Method::HEAD {
            // A `HEAD` response carries no body, so the status is everything a
            // caller can observe.
            assert!(response.body.is_empty(), "{name} returned a body");
            continue;
        }
        assert_eq!(response.error_code(), "not_found", "{name}");
    }

    // A cross-namespace `PUT` must not store anything either.
    let response = fixture
        .server
        .put(
            &format!(
                "/v1/uploads/{}/files/{}",
                fixture.open_upload, fixture.open_file
            ),
            Some(&foreign),
            &[],
            Body::from(vec![b'x'; fixture.open_bytes]),
        )
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    // The owner's artifact is untouched by those attempts.
    let response = fixture
        .server
        .get(&fixture.published.artifact_uri(), Some(&fixture.reader))
        .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = fixture
        .server
        .get(
            &format!("/v1/uploads/{}", fixture.open_upload),
            Some(&fixture.reader),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json()["reservation"]["state"], "pending");
}

#[tokio::test]
async fn a_foreign_unknown_and_tombstoned_artifact_are_indistinguishable() {
    let fixture = Fixture::new().await;
    let foreign = fixture
        .server
        .credential("owner-b", &[Scope::ReadPrivate])
        .await;

    // A tombstoned artifact in the owner's own namespace.
    let doomed = fixture
        .server
        .publish_file(&fixture.reader, "doomed.bin", HELLO)
        .await;
    let deleted = fixture
        .server
        .delete(&doomed.artifact_uri(), Some(&fixture.reader))
        .await;
    assert_eq!(deleted.status, StatusCode::OK);

    let foreign_view = fixture
        .server
        .get(&fixture.published.artifact_uri(), Some(&foreign))
        .await;
    let unknown_view = fixture
        .server
        .get(
            &format!("/v1/artifacts/{UNKNOWN_ARTIFACT}"),
            Some(&fixture.reader),
        )
        .await;
    let tombstoned_view = fixture
        .server
        .get(&doomed.artifact_uri(), Some(&fixture.reader))
        .await;

    for (label, response) in [
        ("foreign", &foreign_view),
        ("unknown", &unknown_view),
        ("tombstoned", &tombstoned_view),
    ] {
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{label}");
        assert_eq!(response.error_code(), "not_found", "{label}");
    }
    assert_eq!(
        foreign_view.body, unknown_view.body,
        "a foreign namespace was distinguishable from an unknown identifier"
    );
    assert_eq!(
        unknown_view.body, tombstoned_view.body,
        "a tombstoned artifact was distinguishable from an unknown identifier"
    );
}

#[tokio::test]
async fn head_range_and_conditional_requests_are_authorized_first() {
    let fixture = Fixture::new().await;
    let file = fixture.published.file_uri(0);
    let etag = format!("\"{}\"", support::HELLO_SHA256);

    // No credential.
    for (label, extra) in [
        ("head", vec![]),
        ("range", vec![("range", "bytes=0-1")]),
        ("if-none-match", vec![("if-none-match", etag.as_str())]),
        ("if-range", vec![("if-range", etag.as_str())]),
    ] {
        for method in [Method::GET, Method::HEAD] {
            let response = fixture
                .server
                .request(method.clone(), &file, None, &extra, Body::empty())
                .await;
            assert_eq!(
                response.status,
                StatusCode::UNAUTHORIZED,
                "{label} {method} answered {} without a credential",
                response.status
            );
            assert_ne!(
                response.status,
                StatusCode::NOT_MODIFIED,
                "{label} {method} answered 304 before authorization"
            );
        }
    }

    // A foreign credential must not learn anything either, not even a 304.
    let foreign = fixture
        .server
        .credential("owner-b", &[Scope::ReadPrivate])
        .await;
    let response = fixture
        .server
        .get_with(
            &file,
            Some(&foreign),
            &[("if-none-match", etag.as_str()), ("range", "bytes=0-1")],
        )
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.error_code(), "not_found");

    // The owner's conditional request does produce a 304.
    let response = fixture
        .server
        .get_with(
            &file,
            Some(&fixture.reader),
            &[("if-none-match", etag.as_str())],
        )
        .await;
    assert_eq!(response.status, StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn malformed_identifiers_are_rejected_before_any_read() {
    let fixture = Fixture::new().await;
    let cases = [
        format!("/v1/artifacts/{UNKNOWN_UPLOAD}"),
        format!("/v1/artifacts/{}", UNKNOWN_ARTIFACT.to_uppercase()),
        "/v1/artifacts/not-an-identifier".to_owned(),
        format!("/v1/artifacts/{UNKNOWN_ARTIFACT}/versions/{}", "ver_short"),
        format!(
            "/v1/artifacts/{UNKNOWN_ARTIFACT}/versions/{UNKNOWN_VERSION}/files/{}",
            UNKNOWN_ARTIFACT
        ),
    ];
    for uri in cases {
        let response = fixture.server.get(&uri, Some(&fixture.reader)).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(response.error_code(), "invalid_request", "{uri}");
    }
    let response = fixture
        .server
        .get(
            &format!("/v1/uploads/{UNKNOWN_FILE}"),
            Some(&fixture.reader),
        )
        .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn revoking_a_credential_stops_the_next_request() {
    let fixture = Fixture::new().await;
    let uri = fixture.published.artifact_uri();
    let temporary = fixture
        .server
        .credential("owner-a", &[Scope::ReadPrivate])
        .await;
    assert_eq!(
        fixture.server.get(&uri, Some(&temporary)).await.status,
        StatusCode::OK
    );
    fixture.server.revoke(&temporary).await;
    let response = fixture.server.get(&uri, Some(&temporary)).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "a revocation was not re-read on the next request"
    );
}
