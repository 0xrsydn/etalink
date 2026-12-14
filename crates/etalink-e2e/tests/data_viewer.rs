//! The `data-viewer-v1` Presentation Profile through the real `etalink-server`
//! and `etalink` binaries over loopback: configuration, capability reports,
//! negotiation before upload, Parquet recognition, version routes, ranges,
//! the preflight, the update race, restart with the profile disabled, and log
//! hygiene.
//!
//! The Parquet files are synthetic containers; the browser suite
//! (`tests/browser`) queries a real file with DuckDB-WASM.

use std::time::Duration;

use etalink_e2e::{OTHER, OWNER, Options, Stack, UPLOAD_ONLY, http, run_server_with_profiles};
use serde_json::{Value, json};

const PARQUET_TYPE: &str = "application/vnd.apache.parquet";
const PAGE: &[u8] = b"<!doctype html><title>Viewer</title><script src=\"app.js\"></script>";
const SCRIPT: &[u8] = b"document.body.dataset.ran = '1';\n";

fn enabled() -> Stack {
    Stack::start_with(&Options {
        presentation_profiles: vec!["data-viewer-v1".to_owned()],
        ..Options::default()
    })
}

/// A synthetic Parquet container with `rows` binary bytes and a 64-byte footer.
fn parquet(rows: usize, seed: u8) -> Vec<u8> {
    let mut bytes = b"PAR1".to_vec();
    bytes.extend((0..rows).map(|index| (index as u8).wrapping_mul(31).wrapping_add(seed)));
    bytes.extend(std::iter::repeat_n(0x15, 64));
    bytes.extend_from_slice(&64u32.to_le_bytes());
    bytes.extend_from_slice(b"PAR1");
    bytes
}

fn manifest(profile: Option<&str>) -> Vec<u8> {
    let mut manifest = json!({
        "schemaVersion": 1, "title": "Law catalog", "kind": "web", "entrypoint": "index.html"
    });
    if let Some(profile) = profile {
        manifest["presentationProfile"] = json!(profile);
    }
    manifest.to_string().into_bytes()
}

/// Publishes a data-viewer bundle with the CLI and returns its JSON result.
fn publish(stack: &mut Stack, data: &[u8], extra: &[&str]) -> etalink_e2e::Run {
    let manifest = manifest(Some("data-viewer-v1"));
    let bundle = stack.bundle(&[
        ("artifact.json", &manifest),
        ("index.html", PAGE),
        ("app.js", SCRIPT),
        ("data/laws.parquet", data),
    ]);
    let mut args = vec!["publish", bundle.to_str().unwrap(), "--directory"];
    args.extend_from_slice(extra);
    stack.cli(OWNER, &args)
}

fn listing(stack: &Stack) -> Vec<Value> {
    stack.cli(OWNER, &["list"]).json()["artifacts"]
        .as_array()
        .unwrap()
        .clone()
}

fn assert_uniform_404(response: &http::Response, what: &str) {
    assert_eq!(response.status, 404, "{what}");
    // Every caller sends GET or OPTIONS, so the body is always the same text.
    assert_eq!(response.text(), "Not found", "{what}");
    for header in ["etag", "content-range", "location"] {
        assert!(response.header(header).is_none(), "{what}: {header}");
    }
}

#[test]
fn capabilities_are_reported_to_any_credential_and_name_no_secret() {
    let stack = enabled();
    let report = stack.cli(UPLOAD_ONLY, &["capabilities"]).json();
    assert_eq!(report["build"]["name"], "etalink-server");
    assert_eq!(report["presentationProfiles"][0]["name"], "data-viewer-v1");
    assert_eq!(
        report["presentationProfiles"][0]["dataMediaTypes"],
        json!([PARQUET_TYPE])
    );
    let text = report.to_string();
    for secret in [stack.secret(UPLOAD_ONLY), stack.secret(OWNER), "owner"] {
        assert!(!text.contains(secret), "{text}");
    }
    assert!(!text.contains(stack.data_dir().to_str().unwrap()));
    let anonymous = stack.private_request(None, "GET", "/v1/capabilities", &[], b"");
    assert_eq!(anonymous.status, 401);
    let health = stack.private_request(None, "GET", "/healthz", &[], b"");
    assert_eq!(health.text(), r#"{"schemaVersion":1,"status":"ok"}"#);
}

#[test]
fn without_the_profile_the_cli_stops_before_anything_is_reserved() {
    // One open reservation per credential: a refusal that reserved anything
    // would make the legacy upload at the end fail.
    let mut stack = Stack::start_with(&Options {
        limits: Some(json!({
            "maxUploadBytes": 1_u64 << 30,
            "maxFileBytes": 1_u64 << 30,
            "maxFiles": 512,
            "maxPathBytes": 1_024,
            "maxManifestBytes": 64 << 10,
            "maxTitleChars": 200,
            "maxEntrypointBytes": 512,
            "uploadExpirySeconds": 3_600,
            "maxUploadDurationSeconds": 1_800,
            "maxConcurrentUploadsPerCredential": 1,
            "maxRangeBytes": 16 << 20,
            "maxPublicationExpirySeconds": 31_536_000,
            "requestHeadTimeoutSeconds": 30,
            "transferIdleTimeoutSeconds": 30,
        })),
        ..Options::default()
    });
    let report = stack.cli(OWNER, &["capabilities"]).json();
    assert_eq!(report["presentationProfiles"], json!([]));
    let failed = publish(&mut stack, &parquet(100, 1), &["--public"]);
    let envelope = failed.failed(3, "unsupported");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does not enable presentationProfile")
    );
    assert!(listing(&stack).is_empty());
    // The server refuses the same request on its own (raw HTTP, no CLI).
    let body = json!({
        "manifest": serde_json::from_slice::<Value>(&manifest(Some("data-viewer-v1"))).unwrap(),
        "files": [{"path": "index.html", "sizeBytes": PAGE.len()}]
    });
    let raw = stack.private_request(
        Some(OWNER),
        "POST",
        "/v1/uploads",
        &[
            ("Idempotency-Key", "raw-1"),
            ("Content-Type", "application/json"),
        ],
        body.to_string().as_bytes(),
    );
    assert_eq!(raw.status, 501, "{}", raw.text());
    assert!(listing(&stack).is_empty());
    // The slot is free and `raw-1` names no record: the same key reserves a
    // legacy upload.
    let legacy = json!({
        "manifest": serde_json::from_slice::<Value>(&manifest(None)).unwrap(),
        "files": [{"path": "index.html", "sizeBytes": PAGE.len()}]
    });
    let accepted = stack.private_request(
        Some(OWNER),
        "POST",
        "/v1/uploads",
        &[
            ("Idempotency-Key", "raw-1"),
            ("Content-Type", "application/json"),
        ],
        legacy.to_string().as_bytes(),
    );
    assert_eq!(accepted.status, 201, "{}", accepted.text());
}

#[test]
fn unknown_profiles_in_the_configuration_stop_startup() {
    for (value, ok) in [
        ("\"data-viewer-v1\"", true),
        ("\"data-viewer-v2\"", false),
        ("\"data-viewer-v1\", \"data-viewer-v1\"", false),
    ] {
        // A refused configuration exits at once; the long wait only bounds a
        // slow host. A good one is still running after three seconds.
        let wait = Duration::from_secs(if ok { 3 } else { 60 });
        let run = run_server_with_profiles(&[value], wait);
        match (run, ok) {
            // Still running after the wait: it started.
            (None, true) => {}
            (Some(run), false) => {
                assert_ne!(run.code, 0, "{value}");
                assert!(
                    run.stderr.contains("presentation_profiles"),
                    "{}",
                    run.stderr
                );
            }
            (outcome, _) => panic!("{value}: unexpected {outcome:?}"),
        }
    }
}

#[test]
fn a_data_viewer_bundle_is_served_from_its_version_route() {
    let mut stack = enabled();
    let data = parquet(5000, 7);
    let result = publish(&mut stack, &data, &["--public"]).json();
    let path = stack.url_path(result["url"].as_str().unwrap());
    let version_id = result["versionId"].as_str().unwrap();
    let route = format!("{path}_v/{version_id}/");

    let inspect = stack
        .cli(OWNER, &["inspect", result["artifactId"].as_str().unwrap()])
        .json();
    assert_eq!(inspect["artifactId"], result["artifactId"]);

    let root = stack.public_get(&path);
    assert_eq!(root.status, 307);
    assert_eq!(root.header("location"), Some(route.as_str()));
    assert_eq!(root.header("cache-control"), Some("no-store"));

    let page = stack.public_get(&route);
    assert_eq!(page.status, 200);
    assert_eq!(page.body, PAGE);
    let policy = page.header("content-security-policy").unwrap();
    let scope = format!("{}{route}", stack.public_base());
    assert_eq!(
        policy,
        format!(
            "sandbox allow-scripts allow-downloads; default-src 'none'; \
             script-src {scope} 'unsafe-inline' 'wasm-unsafe-eval'; \
             style-src {scope} 'unsafe-inline' blob: data:; img-src {scope} blob: data:; \
             media-src {scope} blob: data:; font-src {scope} data:; \
             connect-src {scope} blob: data:; worker-src blob:; frame-src 'none'; \
             object-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'"
        )
    );
    assert!(
        policy.starts_with("sandbox allow-scripts allow-downloads;"),
        "{policy}"
    );
    assert!(policy.contains(&format!(
        "script-src {scope} 'unsafe-inline' 'wasm-unsafe-eval';"
    )));
    assert!(policy.contains("worker-src blob:;"), "{policy}");
    assert!(!policy.contains("allow-same-origin"), "{policy}");

    let script = stack.public_get(&format!("{route}app.js"));
    assert_eq!(
        script.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );

    let file = format!("{route}data/laws.parquet");
    let footer = stack.public_request("GET", &file, &[("Range", "bytes=-8")]);
    assert_eq!(footer.status, 206);
    assert_eq!(footer.body, &data[data.len() - 8..]);
    assert_eq!(footer.header("content-type"), Some(PARQUET_TYPE));
    assert_eq!(
        footer.header("access-control-expose-headers"),
        Some("Accept-Ranges, Content-Range, Content-Length, ETag")
    );
    let middle = stack.public_request("GET", &file, &[("Range", "bytes=100-199")]);
    assert_eq!(middle.body, &data[100..200]);
    let head = stack.public_request("HEAD", &file, &[]);
    assert_eq!(head.status, 200);
    assert_eq!(
        head.header("content-length"),
        Some(data.len().to_string().as_str())
    );
    assert!(head.body.is_empty());
    let etag = footer.header("etag").unwrap().to_owned();
    let unchanged = stack.public_request("GET", &file, &[("If-None-Match", &etag)]);
    assert_eq!(unchanged.status, 304);
    assert!(unchanged.body.is_empty());
    let preflight = stack.public_request(
        "OPTIONS",
        &file,
        &[
            ("Origin", "null"),
            ("Access-Control-Request-Method", "GET"),
            ("Access-Control-Request-Headers", "range"),
        ],
    );
    assert_eq!(preflight.status, 204);
    assert_eq!(
        preflight.header("access-control-allow-headers"),
        Some("range")
    );
    let refused = stack.public_request(
        "OPTIONS",
        &file,
        &[("Access-Control-Request-Method", "DELETE")],
    );
    assert_uniform_404(&refused, "preflight for DELETE");
}

#[test]
fn an_update_closes_the_old_version_route_and_never_serves_new_bytes() {
    let mut stack = enabled();
    let version_a = parquet(3000, 1);
    let a = publish(&mut stack, &version_a, &["--public"]).json();
    let path = stack.url_path(a["url"].as_str().unwrap());
    let file_a = format!(
        "{path}_v/{}/data/laws.parquet",
        a["versionId"].as_str().unwrap()
    );
    let first = stack.public_request("GET", &file_a, &[("Range", "bytes=0-1023")]);
    assert_eq!(first.status, 206);
    assert_eq!(first.body, &version_a[..1024]);

    let version_b = parquet(3000, 2);
    let b = publish(
        &mut stack,
        &version_b,
        &["--update", a["artifactId"].as_str().unwrap()],
    )
    .json();
    // The remaining chunk of A: denied, never B's bytes.
    let rest = stack.public_request("GET", &file_a, &[("Range", "bytes=1024-2047")]);
    assert_uniform_404(&rest, "A after B");
    let reload = stack.public_get(&path);
    let route_b = format!("{path}_v/{}/", b["versionId"].as_str().unwrap());
    assert_eq!(reload.header("location"), Some(route_b.as_str()));
    let file_b = stack.public_request(
        "GET",
        &format!("{route_b}data/laws.parquet"),
        &[("Range", "bytes=1024-2047")],
    );
    assert_eq!(file_b.body, &version_b[1024..2048]);
}

#[test]
fn bad_containers_fail_the_publish_and_nothing_becomes_readable() {
    let mut stack = enabled();
    let mut wrong_trailer = parquet(500, 3);
    let end = wrong_trailer.len();
    wrong_trailer[end - 4..].copy_from_slice(b"PAR2");
    // The CLI's own check does not run in publish, so the server decides.
    publish(&mut stack, &wrong_trailer, &["--public"]).failed(4, "invalid_request");
    let mut encrypted = parquet(500, 3);
    encrypted[..4].copy_from_slice(b"PARE");
    encrypted[end - 4..].copy_from_slice(b"PARE");
    publish(&mut stack, &encrypted, &["--public"]).failed(3, "unsupported");
    assert!(
        listing(&stack).is_empty(),
        "a failed upload must stay invisible"
    );

    // `check` reports both locally, without a request.
    let manifest = manifest(Some("data-viewer-v1"));
    let bundle = stack.bundle(&[
        ("artifact.json", &manifest),
        ("index.html", PAGE),
        ("app.js", SCRIPT),
        ("data/laws.parquet", &wrong_trailer),
    ]);
    let checked = stack.cli(OWNER, &["check", bundle.to_str().unwrap(), "--directory"]);
    checked.failed(4, "invalid_request");
    assert!(
        checked.stdout.contains("does not end with the PAR1 magic"),
        "{}",
        checked.stdout
    );
}

#[test]
fn a_profile_disabled_by_a_restart_fails_closed_and_returns_when_enabled() {
    let mut stack = enabled();
    let result = publish(&mut stack, &parquet(400, 5), &["--public"]).json();
    let path = stack.url_path(result["url"].as_str().unwrap());
    let route = format!("{path}_v/{}/", result["versionId"].as_str().unwrap());
    assert_eq!(stack.public_get(&route).status, 200);

    stack.restart_with_profiles(&[]);
    for target in [
        path.clone(),
        route.clone(),
        format!("{route}data/laws.parquet"),
    ] {
        let response = stack.public_get(&target);
        assert_eq!(response.status, 503, "{target}");
        assert_eq!(response.text(), "Unavailable");
    }
    let report = stack.cli(OWNER, &["capabilities"]).json();
    assert_eq!(report["presentationProfiles"], json!([]));

    stack.restart_with_profiles(&["data-viewer-v1"]);
    assert_eq!(stack.public_get(&route).status, 200);
}

#[test]
fn a_foreign_version_never_opens_under_another_link() {
    let mut stack = enabled();
    let mine = publish(&mut stack, &parquet(400, 6), &["--public"]).json();
    let manifest = manifest(Some("data-viewer-v1"));
    let bundle = stack.bundle(&[
        ("artifact.json", &manifest),
        ("index.html", PAGE),
        ("app.js", SCRIPT),
        ("data/laws.parquet", &parquet(400, 9)),
    ]);
    let theirs = stack
        .cli(
            OTHER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--public",
            ],
        )
        .json();
    let my_path = stack.url_path(mine["url"].as_str().unwrap());
    let their_version = theirs["versionId"].as_str().unwrap();
    for headers in [
        vec![],
        vec![("Range", "bytes=-8")],
        vec![("If-None-Match", "*")],
    ] {
        let response = stack.public_request(
            "GET",
            &format!("{my_path}_v/{their_version}/data/laws.parquet"),
            &headers,
        );
        assert_uniform_404(&response, &format!("{headers:?}"));
    }
}

#[test]
fn logs_carry_no_publication_or_version_route() {
    // Debug, so the rejection of the refused credential is logged too.
    let mut stack = Stack::start_with(&Options {
        presentation_profiles: vec!["data-viewer-v1".to_owned()],
        log_filter: Some("debug".to_owned()),
        ..Options::default()
    });
    let result = publish(&mut stack, &parquet(400, 8), &["--public"]).json();
    let path = stack.url_path(result["url"].as_str().unwrap());
    let route = format!("{path}_v/{}/", result["versionId"].as_str().unwrap());
    let version_id = result["versionId"].as_str().unwrap();
    stack.public_get(&route);
    stack.public_get(&format!("{route}missing"));
    // A refused credential, so an error path is logged as well.
    let bogus = "art_sk_bogus0000000000000000000000000000000000";
    let refused = stack.cli_with_token(bogus, &["inspect", result["artifactId"].as_str().unwrap()]);
    assert_ne!(refused.code, 0);
    let log = stack.server_log();
    assert!(
        log.contains("listener started"),
        "no log was recorded: {log}"
    );
    assert!(
        log.contains("request rejected") && log.contains("401"),
        "the refusal was not logged: {log}"
    );
    let publication = path.rsplit("pub_").next().unwrap().trim_end_matches('/');
    assert!(!log.contains(publication), "the log names a publication");
    let version = version_id.trim_start_matches("ver_");
    assert!(!log.contains(version), "the log names a version");
    assert!(!log.contains(stack.secret(OWNER)), "the log holds a secret");
    assert!(!log.contains(bogus), "the log holds a refused secret");
}
