//! The private HTTP API as the real server speaks it over TCP, with raw
//! requests: wire field names, error envelopes, headers, and the upload
//! protocol itself. The CLI hides all of this from the other e2e tests.

use etalink_e2e::{OTHER, OWNER, Options, Stack, http};
use serde_json::{Value, json};

const PAGE: &[u8] = b"<!doctype html><title>wire</title><p>wire</p>";

fn json_of(response: &http::Response) -> Value {
    assert_eq!(
        response.header("content-type"),
        Some("application/json"),
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    serde_json::from_slice(&response.body).expect("JSON body")
}

fn assert_envelope(response: &http::Response, status: u16, code: &str) {
    assert_eq!(response.status, status, "{}", response.text());
    let body = json_of(response);
    assert_eq!(body["schemaVersion"], 1);
    assert_eq!(body["error"]["code"], code, "{body}");
    assert!(body["error"]["message"].is_string());
    assert_eq!(
        body.as_object().map(|object| object.len()),
        Some(2),
        "an envelope carries only schemaVersion and error: {body}"
    );
    assert_eq!(response.header("cache-control"), Some("private, no-store"));
    assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
    // Only a 401 offers a challenge.
    assert_eq!(
        response.header("www-authenticate").is_some(),
        status == 401,
        "{status}"
    );
}

#[test]
fn health_is_liveness_only_and_errors_use_one_envelope() {
    let stack = Stack::start();
    let private = stack.private_addr();

    let health = http::get(private, "/healthz");
    assert_eq!(health.status, 200);
    assert_eq!(health.body, br#"{"schemaVersion":1,"status":"ok"}"#);

    let unauthorized = http::get(private, "/v1/artifacts");
    assert_envelope(&unauthorized, 401, "unauthorized");
    assert_eq!(unauthorized.header("www-authenticate"), Some("Bearer"));
    for header in ["authorization", "set-cookie"] {
        assert!(unauthorized.header(header).is_none());
    }
    let unknown_route = stack.private_request(Some(OWNER), "GET", "/v1/nothing-here", &[], b"");
    assert_envelope(&unknown_route, 404, "not_found");
    let foreign = stack.private_request(
        Some(OWNER),
        "GET",
        "/v1/artifacts/art_00000000000000000000000000000000",
        &[],
        b"",
    );
    assert_envelope(&foreign, 404, "not_found");
    let malformed = stack.private_request(Some(OWNER), "GET", "/v1/artifacts/not-an-id", &[], b"");
    assert_eq!(malformed.status, 400, "{}", malformed.text());
    assert_eq!(json_of(&malformed)["error"]["code"], "invalid_request");
    // Share grants are not part of this build: an explicit 501, no URL.
    let share = stack.private_request(
        Some(OWNER),
        "POST",
        "/v1/artifacts/art_00000000000000000000000000000000/shares",
        &[],
        b"{}",
    );
    assert!(matches!(share.status, 501 | 404), "{}", share.status);
    assert!(!share.text().contains("http"), "{}", share.text());
}

#[test]
fn the_upload_protocol_over_raw_http() {
    let stack = Stack::start();
    let create = |key: &str, body: &Value| {
        stack.private_request(
            Some(OWNER),
            "POST",
            "/v1/uploads",
            &[
                ("Content-Type", "application/json"),
                ("Idempotency-Key", key),
            ],
            body.to_string().as_bytes(),
        )
    };
    let request = json!({
        "manifest": {"schemaVersion": 1, "title": "Wire", "kind": "web", "entrypoint": "index.html"},
        "files": [{"path": "index.html", "sizeBytes": PAGE.len()}]
    });

    let reservation = create("wire-1", &request);
    assert_eq!(reservation.status, 201, "{}", reservation.text());
    let reservation = json_of(&reservation);
    assert_eq!(reservation["state"], "pending");
    assert_eq!(reservation["declaredBytes"], PAGE.len());
    let upload_id = reservation["uploadId"].as_str().unwrap();
    let artifact_id = reservation["artifactId"].as_str().unwrap();
    let file_id = reservation["files"][0]["fileId"].as_str().unwrap();
    assert_eq!(reservation["files"][0]["path"], "index.html");

    // Replaying the key returns the same reservation; other input conflicts.
    assert_eq!(json_of(&create("wire-1", &request)), reservation);
    let other = json!({
        "manifest": {"schemaVersion": 1, "title": "Other", "kind": "file"},
        "files": [{"path": "a.bin", "sizeBytes": 1}]
    });
    assert_envelope(&create("wire-1", &other), 409, "conflict");
    // The key is required and syntax checked; unknown fields are refused.
    let missing = stack.private_request(
        Some(OWNER),
        "POST",
        "/v1/uploads",
        &[("Content-Type", "application/json")],
        request.to_string().as_bytes(),
    );
    assert_envelope(&missing, 400, "invalid_request");
    let mut extra = request.clone();
    extra["storageBucket"] = json!("public");
    assert_envelope(&create("wire-2", &extra), 400, "invalid_request");

    // Nothing is readable before finalize.
    let artifact_path = format!("/v1/artifacts/{artifact_id}");
    assert_envelope(
        &stack.private_request(Some(OWNER), "GET", &artifact_path, &[], b""),
        404,
        "not_found",
    );
    let status = stack.private_request(
        Some(OWNER),
        "GET",
        &format!("/v1/uploads/{upload_id}"),
        &[],
        b"",
    );
    let status = json_of(&status);
    assert_eq!(status["reservation"]["state"], "pending", "{status}");
    assert_eq!(status["storedFiles"], json!([]));
    // Another namespace cannot see or write the upload.
    let put_path = format!("/v1/uploads/{upload_id}/files/{file_id}");
    assert_envelope(
        &stack.private_request(Some(OTHER), "PUT", &put_path, &[], PAGE),
        404,
        "not_found",
    );
    assert_envelope(
        &stack.private_request(None, "PUT", &put_path, &[], PAGE),
        401,
        "unauthorized",
    );

    // A short body is refused and leaves the upload unfinalizable.
    let short = stack.private_request(Some(OWNER), "PUT", &put_path, &[], &PAGE[..5]);
    assert!(short.status >= 400, "{}", short.status);
    let finalize_path = format!("/v1/uploads/{upload_id}/finalize");
    let early = stack.private_request(Some(OWNER), "POST", &finalize_path, &[], b"");
    assert!(early.status >= 400, "{}", early.status);
    assert_envelope(
        &stack.private_request(Some(OWNER), "GET", &artifact_path, &[], b""),
        404,
        "not_found",
    );

    // The exact bytes finalize, and finalize is idempotent.
    let put = stack.private_request(Some(OWNER), "PUT", &put_path, &[], PAGE);
    assert_eq!(put.status, 200, "{}", put.text());
    let finalized = stack.private_request(Some(OWNER), "POST", &finalize_path, &[], b"");
    assert_eq!(finalized.status, 200, "{}", finalized.text());
    let finalized = json_of(&finalized);
    assert_eq!(finalized["artifactId"], artifact_id);
    assert_eq!(finalized["accessState"], "private");
    assert_eq!(finalized["fileCount"], 1);
    assert!(finalized.get("shareUrl").is_none(), "{finalized}");
    let again = json_of(&stack.private_request(Some(OWNER), "POST", &finalize_path, &[], b""));
    assert_eq!(again["versionId"], finalized["versionId"]);

    // Reads: wire field names, inventory, and no public URL.
    let detail = json_of(&stack.private_request(Some(OWNER), "GET", &artifact_path, &[], b""));
    assert_eq!(detail["artifactId"], artifact_id);
    assert_eq!(detail["title"], "Wire");
    assert_eq!(detail["kind"], "web");
    assert_eq!(detail["state"], "active");
    assert_eq!(detail["accessState"], "private");
    assert_eq!(detail["versionCount"], 1);
    assert!(
        detail.get("url").is_none() && detail.get("shareUrl").is_none(),
        "{detail}"
    );
    let version_id = finalized["versionId"].as_str().unwrap();
    let version = json_of(&stack.private_request(
        Some(OWNER),
        "GET",
        &format!("{artifact_path}/versions/{version_id}"),
        &[],
        b"",
    ));
    assert_eq!(version["entrypoint"], "index.html");
    let entry = &version["inventory"]["entries"][0];
    assert_eq!(entry["path"], "index.html");
    assert_eq!(entry["sizeBytes"], PAGE.len());
    assert_eq!(entry["mediaType"], "text/html");
    assert_eq!(entry["fileId"], file_id);
    let digest = entry["sha256"].as_str().unwrap();
    assert!(
        digest.starts_with("sha256:") && digest.len() == 71,
        "{digest}"
    );

    // Downloads: restricted headers, ranges, validators, HEAD.
    let file_path = format!("{artifact_path}/versions/{version_id}/files/{file_id}");
    let file = stack.private_request(Some(OWNER), "GET", &file_path, &[], b"");
    assert_eq!(file.status, 200);
    assert_eq!(file.body, PAGE);
    assert_eq!(file.header("cache-control"), Some("private, no-store"));
    assert_eq!(file.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(file.header("content-type"), Some("text/html"));
    assert_eq!(file.header("etag"), Some(format!("\"{digest}\"").as_str()));
    assert!(file.header("access-control-allow-origin").is_none());
    let range = stack.private_request(
        Some(OWNER),
        "GET",
        &file_path,
        &[("Range", "bytes=2-5")],
        b"",
    );
    assert_eq!((range.status, range.body.as_slice()), (206, &PAGE[2..6]));
    let unsatisfiable = stack.private_request(
        Some(OWNER),
        "GET",
        &file_path,
        &[("Range", "bytes=9999-")],
        b"",
    );
    assert_eq!(unsatisfiable.status, 416);
    let etag = file.header("etag").unwrap().to_owned();
    let cached = stack.private_request(
        Some(OWNER),
        "GET",
        &file_path,
        &[("If-None-Match", &etag)],
        b"",
    );
    assert_eq!(cached.status, 304);
    // A 304 and a HEAD come only after authorization.
    for method in ["GET", "HEAD"] {
        let denied = stack.private_request(
            Some(OTHER),
            method,
            &file_path,
            &[("If-None-Match", &etag)],
            b"",
        );
        assert_eq!(denied.status, 404, "{method}");
        assert!(
            denied.header("etag").is_none()
                && denied
                    .header("content-length")
                    .is_none_or(|v| v != PAGE.len().to_string()),
            "{method}"
        );
        let anonymous =
            stack.private_request(None, method, &file_path, &[("If-None-Match", &etag)], b"");
        assert_eq!(anonymous.status, 401, "{method}");
    }
    let head = stack.private_request(Some(OWNER), "HEAD", &file_path, &[], b"");
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(
        head.header("content-length"),
        Some(PAGE.len().to_string().as_str())
    );

    // Deleting tombstones: the same 404 as an unknown identifier, repeated 200.
    let deleted = stack.private_request(Some(OWNER), "DELETE", &artifact_path, &[], b"");
    assert_eq!(deleted.status, 200);
    assert_eq!(json_of(&deleted)["state"], "tombstoned");
    let unknown = stack.private_request(
        Some(OWNER),
        "GET",
        "/v1/artifacts/art_00000000000000000000000000000000",
        &[],
        b"",
    );
    let tombstoned = stack.private_request(Some(OWNER), "GET", &artifact_path, &[], b"");
    assert_eq!(tombstoned.status, 404);
    assert_eq!(tombstoned.body, unknown.body);
    assert_eq!(
        stack
            .private_request(Some(OWNER), "GET", &file_path, &[], b"")
            .status,
        404
    );
    assert_eq!(
        stack
            .private_request(Some(OWNER), "DELETE", &artifact_path, &[], b"")
            .status,
        200
    );
}

#[test]
fn a_file_artifact_has_no_entrypoint_and_is_listed_with_its_public_state() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("data.bin", b"\x00\x01payload")]);
    let file = bundle.join("data.bin");
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                file.to_str().unwrap(),
                "--kind",
                "file",
                "--public",
                "--title",
                "Data",
            ],
        )
        .json();
    let id = published["artifactId"].as_str().unwrap();
    let version = published["versionId"].as_str().unwrap();
    let detail = json_of(&stack.private_request(
        Some(OWNER),
        "GET",
        &format!("/v1/artifacts/{id}/versions/{version}"),
        &[],
        b"",
    ));
    assert!(detail.get("entrypoint").is_none(), "{detail}");
    assert_eq!(detail["accessState"], "public");
    assert_eq!(
        detail["inventory"]["entries"][0]["mediaType"],
        "application/octet-stream"
    );
    let listing = json_of(&stack.private_request(Some(OWNER), "GET", "/v1/artifacts", &[], b""));
    let entry = &listing["artifacts"][0];
    assert_eq!(entry["accessState"], "public");
    assert!(
        entry["url"]
            .as_str()
            .unwrap()
            .starts_with(&stack.public_base())
    );
}

#[test]
fn the_private_listener_refuses_browser_marked_requests() {
    let stack = Stack::start();
    // The real binary over TCP: health, an authenticated read, and an unknown
    // route, each with a browser's marks, are the same empty 403.
    for headers in [
        &[("Origin", "null")][..],
        &[("Sec-Fetch-Site", "cross-site")][..],
    ] {
        for (credential, target) in [
            (None, "/healthz"),
            (Some(OWNER), "/v1/artifacts"),
            (Some(OWNER), "/v1/nothing-here"),
        ] {
            let response = stack.private_request(credential, "GET", target, headers, b"");
            assert_eq!(response.status, 403, "{target} {headers:?}");
            assert!(response.body.is_empty(), "{target} {headers:?}");
            assert!(response.header("www-authenticate").is_none());
        }
    }
    // The CLI sends neither mark.
    let listed = stack.cli(OWNER, &["list"]);
    assert_eq!(listed.code, 0, "{}", listed.stderr);
}

#[test]
fn the_private_listener_answers_only_its_allowed_authorities() {
    let stack = Stack::start_with(&Options {
        allowed_authorities: vec!["node.tail1234.ts.net:8787".to_owned()],
        ..Options::default()
    });
    let address = stack.private_addr();
    let port = address.port();
    let authorization = format!("Bearer {}", stack.secret(OWNER));
    let send = |hosts: &[&str], target: &str| {
        http::send_with_hosts(
            address,
            hosts,
            "GET",
            target,
            &[("Authorization", &authorization)],
            b"",
        )
    };
    // The bound address and the configured name, in any case.
    let bound = address.to_string();
    for host in [
        bound.as_str(),
        "node.tail1234.ts.net:8787",
        "NODE.tail1234.ts.net:8787",
    ] {
        let response = send(&[host], "/v1/artifacts");
        assert_eq!(response.status, 200, "{host}: {}", response.text());
    }
    // A rebinding name, another name for the same address, a missing or
    // repeated Host, and an absolute target naming another host.
    let localhost = format!("localhost:{port}");
    let rebound = format!("evil.example:{port}");
    let refused: [(&[&str], String); 6] = [
        (&[rebound.as_str()], "/v1/artifacts".to_owned()),
        (&[localhost.as_str()], "/v1/artifacts".to_owned()),
        (&["node.tail1234.ts.net"], "/healthz".to_owned()),
        (&[], "/healthz".to_owned()),
        (&[bound.as_str(), bound.as_str()], "/healthz".to_owned()),
        (&[bound.as_str()], format!("http://{rebound}/v1/artifacts")),
    ];
    for (hosts, target) in &refused {
        let response = send(hosts, target);
        assert_eq!(response.status, 403, "{hosts:?} {target}");
        assert!(response.body.is_empty(), "{hosts:?} {target}");
        assert!(response.header("www-authenticate").is_none());
    }
    // The public listener does not apply the list.
    let public = http::send_with_hosts(
        stack.public_addr(),
        &[rebound.as_str()],
        "GET",
        "/healthz",
        &[],
        b"",
    );
    assert_eq!(public.status, 200);
    // The CLI names the bound address.
    let listed = stack.cli(OWNER, &["list"]);
    assert_eq!(listed.code, 0, "{}", listed.stderr);
}
