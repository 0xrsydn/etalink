//! Scheduled deletion through the private API and the public viewer, with the
//! store clock moved by hand so every boundary is exact.

mod support;

use axum::body::Body;
use axum::http::{Method, StatusCode};

use etalink_core::{MAX_DELETE_IN_SECONDS, Scope};
use support::{
    DATA_JSON, INDEX_HTML, PNG, PUBLIC_BASE, Published, TestCredential, TestResponse, TestServer,
};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

fn retention_uri(published: &Published) -> String {
    format!("/v1/artifacts/{}/retention", published.artifact_id)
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

async fn schedule(
    server: &TestServer,
    credential: Option<&TestCredential>,
    uri: &str,
    body: &str,
) -> TestResponse {
    server
        .request(
            Method::PUT,
            uri,
            credential,
            &[("content-type", "application/json")],
            Body::from(body.to_owned()),
        )
        .await
}

/// A public link without an expiry, as a path on the public listener.
async fn permanent_link(
    server: &TestServer,
    credential: &TestCredential,
    published: &Published,
) -> String {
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
    assert!(response.json().get("expiresAt").is_none());
    response.json()["url"]
        .as_str()
        .unwrap()
        .strip_prefix(PUBLIC_BASE)
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_scheduled_deletion_ends_every_read_on_its_second() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let path = permanent_link(&server, &owner, &published).await;
    let start = server.clock.now();

    let scheduled = schedule(
        &server,
        Some(&owner),
        &retention_uri(&published),
        r#"{"deleteInSeconds":60}"#,
    )
    .await;
    assert_eq!(scheduled.status, StatusCode::OK, "{}", scheduled.text());
    assert_eq!(scheduled.json()["deleteAfter"], start + 60);
    assert_eq!(
        scheduled.json()["artifactId"],
        published.artifact_id.as_str()
    );
    let detail = server.get(&published.artifact_uri(), Some(&owner)).await;
    assert_eq!(detail.json()["deleteAfter"], start + 60);
    let listing = server.get("/v1/artifacts", Some(&owner)).await.json();
    assert_eq!(listing["artifacts"][0]["deleteAfter"], start + 60);

    server.clock.advance(59);
    assert_eq!(server.get_public(&path, &[]).await.status, StatusCode::OK);
    assert_eq!(
        server
            .get(&published.version_uri(), Some(&owner))
            .await
            .status,
        StatusCode::OK
    );

    // From the scheduled second on, the artifact is deleted for every caller,
    // although no tombstone has been recorded yet. The link has no expiry of
    // its own, so the 404 comes from the deletion alone.
    server.clock.advance(1);
    for uri in [
        path.clone(),
        format!("{path}data.json"),
        format!("{path}img/logo.png"),
    ] {
        let response = server.get_public(&uri, &[]).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(response.text(), "Not found", "{uri}");
    }
    for uri in [
        published.artifact_uri(),
        published.version_uri(),
        format!("{}/versions", published.artifact_uri()),
        published.file_uri(0),
    ] {
        let response = server.get(&uri, Some(&owner)).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
    }
    let listing = server.get("/v1/artifacts", Some(&owner)).await.json();
    assert_eq!(listing["artifacts"], serde_json::json!([]), "{listing}");

    // Nothing can be added to, published from, or rescheduled on it.
    let republish = server
        .request(
            Method::POST,
            &format!("/v1/versions/{}/publication", published.version_id),
            Some(&owner),
            &[],
            Body::empty(),
        )
        .await;
    assert_eq!(republish.status, StatusCode::NOT_FOUND);
    let update = format!(
        r#"{{"artifactId":"{}","manifest":{},"files":[{{"path":"index.html","sizeBytes":4}}]}}"#,
        published.artifact_id,
        support::manifest("web", "fixture", Some("index.html"))
    );
    assert_eq!(
        server
            .create_upload(&owner, "late-update", &update)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    for response in [
        schedule(
            &server,
            Some(&owner),
            &retention_uri(&published),
            r#"{"deleteInSeconds":3600}"#,
        )
        .await,
        server
            .delete(&retention_uri(&published), Some(&owner))
            .await,
    ] {
        assert_eq!(
            response.status,
            StatusCode::NOT_FOUND,
            "{}",
            response.text()
        );
    }

    // An explicit delete still succeeds and records the tombstone.
    let deleted = server.delete(&published.artifact_uri(), Some(&owner)).await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
}

#[tokio::test]
async fn a_schedule_can_be_replaced_or_cancelled_before_it_passes() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let uri = retention_uri(&published);
    let start = server.clock.now();

    schedule(&server, Some(&owner), &uri, r#"{"deleteInSeconds":10}"#).await;
    let later = schedule(&server, Some(&owner), &uri, r#"{"deleteInSeconds":100}"#).await;
    assert_eq!(later.json()["deleteAfter"], start + 100);
    server.clock.advance(20);
    assert_eq!(
        server
            .get(&published.artifact_uri(), Some(&owner))
            .await
            .status,
        StatusCode::OK,
        "the replaced, earlier schedule no longer applies"
    );

    for _ in 0..2 {
        let cleared = server.delete(&uri, Some(&owner)).await;
        assert_eq!(cleared.status, StatusCode::OK, "{}", cleared.text());
        assert!(cleared.json().get("deleteAfter").is_none());
    }
    server.clock.advance(1_000);
    let detail = server.get(&published.artifact_uri(), Some(&owner)).await;
    assert_eq!(detail.status, StatusCode::OK);
    assert!(detail.json().get("deleteAfter").is_none());
}

#[tokio::test]
async fn retention_requests_are_authorized_and_validated() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let publisher = server
        .credential(
            "owner",
            &[Scope::Upload, Scope::ReadPrivate, Scope::PublishPublic],
        )
        .await;
    let stranger = server.credential("stranger", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let uri = retention_uri(&published);
    let valid = r#"{"deleteInSeconds":60}"#;

    // Authentication and the scope come before the body is read.
    for (credential, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(&publisher), StatusCode::FORBIDDEN),
    ] {
        let put = schedule(&server, credential, &uri, "not json").await;
        assert_eq!(put.status, status);
        let delete = server.delete(&uri, credential).await;
        assert_eq!(delete.status, status);
    }
    // Another namespace cannot tell the artifact exists. (A malformed body is
    // refused before the store is asked, identically for every identifier.)
    let foreign = schedule(&server, Some(&stranger), &uri, valid).await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    assert_eq!(
        server.delete(&uri, Some(&stranger)).await.status,
        StatusCode::NOT_FOUND
    );
    let unknown = schedule(
        &server,
        Some(&owner),
        "/v1/artifacts/art_00000000000000000000000000000001/retention",
        valid,
    )
    .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    for (body, status) in [
        ("".to_owned(), StatusCode::BAD_REQUEST),
        ("{}".to_owned(), StatusCode::BAD_REQUEST),
        ("[]".to_owned(), StatusCode::BAD_REQUEST),
        ("not json".to_owned(), StatusCode::BAD_REQUEST),
        (
            r#"{"deleteInSeconds":null}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"deleteInSeconds":0}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"deleteInSeconds":-1}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"deleteInSeconds":1.5}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"deleteInSeconds":"7d"}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"deleteInSeconds":60,"keep":true}"#.to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (r#"{"deleteAfter":1}"#.to_owned(), StatusCode::BAD_REQUEST),
        (
            format!(r#"{{"deleteInSeconds":{}}}"#, MAX_DELETE_IN_SECONDS + 1),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            format!(r#"{{"deleteInSeconds":60{}}}"#, " ".repeat(2_000)),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let response = schedule(&server, Some(&owner), &uri, &body).await;
        assert_eq!(response.status, status, "{body:?}: {}", response.text());
    }
    let at_the_bound = schedule(
        &server,
        Some(&owner),
        &uri,
        &format!(r#"{{"deleteInSeconds":{MAX_DELETE_IN_SECONDS}}}"#),
    )
    .await;
    assert_eq!(
        at_the_bound.status,
        StatusCode::OK,
        "{}",
        at_the_bound.text()
    );
    let cleared = server.delete(&uri, Some(&owner)).await;
    assert_eq!(cleared.status, StatusCode::OK);

    // Cancelling takes no body.
    let with_body = server
        .request(
            Method::DELETE,
            &uri,
            Some(&owner),
            &[("content-type", "application/json")],
            Body::from("{}"),
        )
        .await;
    assert_eq!(with_body.status, StatusCode::BAD_REQUEST);

    // None of the refused requests left a schedule behind.
    let detail = server.get(&published.artifact_uri(), Some(&owner)).await;
    assert!(
        detail.json().get("deleteAfter").is_none(),
        "{}",
        detail.text()
    );
}

#[tokio::test]
async fn an_update_in_flight_cannot_commit_after_the_deletion() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let published = web_bundle(&server, &owner).await;
    let body = format!(
        r#"{{"artifactId":"{}","manifest":{},"files":[{{"path":"index.html","sizeBytes":16}}]}}"#,
        published.artifact_id,
        support::manifest("web", "fixture", Some("index.html"))
    );
    let created = server.create_upload(&owner, "update", &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let json = created.json();
    let upload_id = json["uploadId"].as_str().unwrap().to_owned();
    let file_id = json["files"][0]["fileId"].as_str().unwrap().to_owned();
    let stored = server
        .put_file(&owner, &upload_id, &file_id, b"<html>two</html>")
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());

    schedule(
        &server,
        Some(&owner),
        &retention_uri(&published),
        r#"{"deleteInSeconds":5}"#,
    )
    .await;
    server.clock.advance(5);
    let finalized = server.finalize(&owner, &upload_id).await;
    assert_eq!(
        finalized.status,
        StatusCode::CONFLICT,
        "{}",
        finalized.text()
    );
    assert_eq!(finalized.error_code(), "conflict");
}
