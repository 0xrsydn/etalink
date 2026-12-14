//! Contract-level tests: liveness, the explicitly unsupported share routes, unknown
//! routes, method mismatches, and the fail-closed behaviour of unimplemented
//! adapters.
//!
//! Authorization and lifecycle behaviour live in `auth.rs`, `uploads.rs`, and
//! `downloads.rs`.

mod support;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use etalink_core::Limits;
use etalink_db::UnimplementedMetadataStore;
use etalink_server::{AppState, app};
use etalink_store::UnimplementedObjectStore;
use support::{TestServer, UNKNOWN_SHARE, UNKNOWN_VERSION};
use tower::ServiceExt;

#[tokio::test]
async fn health_is_liveness_only() {
    let server = TestServer::start().await;
    let response = server.get("/healthz", None).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.json(),
        serde_json::json!({"schemaVersion": 1, "status": "ok"}),
        "the liveness probe discloses more than liveness"
    );
}

#[tokio::test]
async fn unsupported_routes_answer_501_without_a_url() {
    let server = TestServer::start().await;
    let credential = server
        .credential("owner-a", &[etalink_core::Scope::Upload])
        .await;
    let routes = [
        (
            Method::POST,
            format!("/v1/versions/{UNKNOWN_VERSION}/shares"),
        ),
        (Method::DELETE, format!("/v1/shares/{UNKNOWN_SHARE}")),
    ];
    for (method, uri) in routes {
        for credential in [None, Some(&credential)] {
            let response = server
                .request(method.clone(), &uri, credential, &[], Body::empty())
                .await;
            assert_eq!(
                response.status,
                StatusCode::NOT_IMPLEMENTED,
                "{method} {uri} did not fail closed"
            );
            assert_eq!(response.error_code(), "unsupported");
            assert!(
                response.error_message().contains("not implemented"),
                "{method} {uri}: {}",
                response.error_message()
            );
            let body = response.text().to_lowercase();
            // The message names the unimplemented feature, which is exactly what
            // the contract's table calls it; what must never appear is a
            // capability: no URL, no ticket, no token.
            for forbidden in [
                "url",
                "http://",
                "https://",
                "token",
                "ticket",
                "activation",
            ] {
                assert!(
                    !body.contains(forbidden),
                    "{method} {uri} returned {forbidden:?}: {body}"
                );
            }
        }
    }
}

#[tokio::test]
async fn unknown_routes_are_not_found_envelopes() {
    let server = TestServer::start().await;
    for uri in ["/v1/unknown", "/", "/v1/artifacts/", "/healthz/extra"] {
        let response = server.get(uri, None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(response.error_code(), "not_found", "{uri}");
        assert_eq!(response.json()["schemaVersion"], 1, "{uri}");
    }
}

#[tokio::test]
async fn wrong_methods_are_rejected_by_the_router() {
    let server = TestServer::start().await;
    let response = server
        .request(Method::PATCH, "/v1/uploads", None, &[], Body::empty())
        .await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn an_unimplemented_adapter_never_fabricates_a_success() {
    // With adapters that implement nothing, every private route must still fail
    // closed: `501 unsupported`, never a placeholder artifact or a fake URL.
    let state = AppState::new(
        Arc::new(UnimplementedMetadataStore::new()),
        Arc::new(UnimplementedObjectStore::new()),
        Limits::conservative_defaults(),
    )
    .expect("valid application state")
    .with_allowed_authorities(vec![
        etalink_server::Authority::parse_configured(support::PRIVATE_AUTHORITY).unwrap(),
    ]);
    let router: Router = app(state);

    let requests = [
        (
            Method::POST,
            "/v1/uploads",
            r#"{"manifest":{"schemaVersion":1,"title":"t","kind":"file"},"files":[{"path":"a.txt","sizeBytes":1}]}"#,
        ),
        (
            Method::GET,
            "/v1/artifacts/art_00000000000000000000000000000001",
            "",
        ),
    ];
    for (method, uri, body) in requests {
        let request = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("host", support::PRIVATE_AUTHORITY)
            .header("authorization", "Bearer test-secret-value")
            .header("idempotency-key", "probe")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_IMPLEMENTED,
            "{method} {uri} did not fail closed"
        );
    }
}
