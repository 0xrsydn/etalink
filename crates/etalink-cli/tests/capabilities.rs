//! `capabilities`, the profile negotiation before `publish` reserves anything,
//! and the local `check` command, against the disposable stub.
//!
//! The default stub answers an unknown route with `404 not_found`, which is
//! exactly how a server that predates `GET /v1/capabilities` answers it.

mod common;

use std::path::Path;

use common::{Recorded, Reply, StubState, TOKEN, exit_code, stderr, stdout};
use serde_json::{Value, json};

/// The error envelope: the last stderr line, after any notes.
fn envelope(output: &std::process::Output) -> Value {
    let text = stderr(output);
    let last = text.lines().last().unwrap_or_default();
    serde_json::from_str(last).unwrap_or_else(|_| panic!("no envelope: {text}"))
}

fn capabilities(profiles: Value) -> Value {
    json!({
        "schemaVersion": 1,
        "build": {"name": "etalink-server", "version": "0.1.0", "revision": "d27e00a6\u{1b}[31m"},
        "wireSchemaVersions": [1],
        "manifestSchemaVersions": [1],
        "presentationProfiles": profiles,
        "publicViewer": true,
        "limits": {
            "maxUploadBytes": 1_073_741_824u64, "maxFileBytes": 1_073_741_824u64, "maxFiles": 512,
            "maxPathBytes": 1024, "maxManifestBytes": 65536, "maxRangeBytes": 16_777_216,
            "maxUploadDurationSeconds": 1800,
            "aFutureLimit": 7
        },
        "aFutureMember": true
    })
}

fn data_viewer_profile() -> Value {
    json!([{
        "name": "data-viewer-v1",
        "kinds": ["web"],
        "dataMediaTypes": ["application/vnd.apache.parquet"]
    }])
}

/// A stub that reports `profiles` and otherwise behaves like the default.
fn reporting(profiles: Value) -> common::Stub {
    reporting_with(capabilities(profiles))
}

/// A stub that answers the capability route with `report`.
fn reporting_with(report: Value) -> common::Stub {
    common::Stub::with_handler(move |state: &mut StubState, request: &Recorded| {
        if request.method == "GET" && request.path == "/v1/capabilities" {
            return Reply::json(200, &report);
        }
        common::default_handler(state, request)
    })
}

/// A synthetic Parquet container that passes the bounded checks.
fn parquet() -> Vec<u8> {
    let mut bytes = b"PAR1".to_vec();
    bytes.extend((0u8..200).collect::<Vec<_>>());
    bytes.extend_from_slice(b"footer-metadata");
    bytes.extend_from_slice(&15u32.to_le_bytes());
    bytes.extend_from_slice(b"PAR1");
    bytes
}

/// A data-viewer bundle directory.
fn viewer_bundle(root: &Path, manifest_profile: Option<&str>, page: &str) {
    let mut manifest = json!({
        "schemaVersion": 1, "title": "Law catalog", "kind": "web", "entrypoint": "index.html"
    });
    if let Some(profile) = manifest_profile {
        manifest["presentationProfile"] = json!(profile);
    }
    std::fs::write(root.join("artifact.json"), manifest.to_string()).unwrap();
    std::fs::write(root.join("index.html"), page).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::write(root.join("data/laws.parquet"), parquet()).unwrap();
    std::fs::write(root.join("app.js"), "console.log('viewer');\n").unwrap();
}

const PAGE: &str = "<!doctype html><html><head><script src=\"app.js\"></script></head>\
                    <body></body></html>\n";

fn publish_args(root: &Path) -> Vec<String> {
    vec![
        "publish".to_owned(),
        root.to_str().unwrap().to_owned(),
        "--directory".to_owned(),
        "--json".to_owned(),
    ]
}

fn run(args: &[String], stub: &common::Stub) -> std::process::Output {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    common::Invocation::new(&args).run(stub)
}

#[test]
fn capabilities_prints_the_report_and_sanitizes_server_text() {
    let stub = reporting(data_viewer_profile());
    let output = common::Invocation::new(&["capabilities", "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["presentationProfiles"][0]["name"], "data-viewer-v1");
    assert_eq!(report["limits"]["maxRangeBytes"], 16_777_216);

    let human = common::Invocation::new(&["capabilities"]).run(&stub);
    assert!(human.status.success());
    let text = stdout(&human);
    assert!(
        text.contains("presentation profile: data-viewer-v1"),
        "{text}"
    );
    assert!(
        !text.contains('\u{1b}'),
        "a control byte reached the terminal: {text:?}"
    );
    assert!(!format!("{text}{}", stderr(&human)).contains(TOKEN));
    let request = stub
        .state()
        .last_exact("GET", "/v1/capabilities")
        .cloned()
        .unwrap();
    assert_eq!(
        request.header("authorization").unwrap(),
        format!("Bearer {TOKEN}")
    );
}

#[test]
fn capabilities_of_an_older_server_is_unsupported() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["capabilities", "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 3);
    assert_eq!(envelope(&output)["error"]["code"], "unsupported");
}

#[test]
fn a_profile_against_an_older_server_stops_before_the_reservation() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);
    let mut args = publish_args(directory.path());
    // An update with a deletion schedule would otherwise change the artifact
    // before the upload; the negotiation must come first.
    args.extend(["--update", common::ARTIFACT_ID, "--delete-after", "7d"].map(str::to_owned));
    let output = run(&args, &stub);
    assert_eq!(exit_code(&output), 3, "{}", stderr(&output));
    let error = envelope(&output);
    assert_eq!(error["error"]["code"], "unsupported");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("predates presentation profiles")
    );
    let requests = stub.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| format!("{} {}", request.method, request.path))
            .collect::<Vec<_>>(),
        ["GET /v1/capabilities"],
        "nothing may happen before the negotiation"
    );
}

#[test]
fn a_profile_the_server_does_not_enable_stops_before_the_reservation() {
    let stub = reporting(json!([]));
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);
    let output = run(&publish_args(directory.path()), &stub);
    assert_eq!(exit_code(&output), 3, "{}", stderr(&output));
    assert!(
        envelope(&output)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does not enable presentationProfile \"data-viewer-v1\"")
    );
    assert_eq!(stub.state().count("POST", "/v1/uploads"), 0);
}

#[test]
fn an_offered_profile_is_sent_in_the_manifest() {
    let stub = reporting(data_viewer_profile());
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);
    let output = run(&publish_args(directory.path()), &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let state = stub.state();
    let create = state.last_exact("POST", "/v1/uploads").unwrap();
    assert_eq!(
        create.json().unwrap()["manifest"]["presentationProfile"],
        "data-viewer-v1"
    );
}

#[test]
fn a_legacy_manifest_never_asks_for_capabilities() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("index.html"), PAGE).unwrap();
    std::fs::write(directory.path().join("app.js"), "1;\n").unwrap();
    let output = run(&publish_args(directory.path()), &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stub.state().count("GET", "/v1/capabilities"), 0);
    let create = stub
        .state()
        .last_exact("POST", "/v1/uploads")
        .cloned()
        .unwrap();
    assert!(
        create.json().unwrap()["manifest"]
            .get("presentationProfile")
            .is_none()
    );
}

/// A bundle directory with `count` files: `index.html` and small scripts.
fn many_files(root: &Path, count: usize) {
    std::fs::write(
        root.join("index.html"),
        "<!doctype html><title>Many</title>\n",
    )
    .unwrap();
    for index in 1..count {
        std::fs::write(root.join(format!("part-{index:04}.js")), "1;\n").unwrap();
    }
}

/// A capability report with `maxFiles` set to `max_files`.
fn reporting_max_files(max_files: u32) -> common::Stub {
    let mut report = capabilities(json!([]));
    report["limits"]["maxFiles"] = json!(max_files);
    reporting_with(report)
}

#[test]
fn more_files_than_the_default_are_published_when_the_server_allows_them() {
    // Exactly the server's limit.
    let stub = reporting_max_files(513);
    let directory = tempfile::tempdir().unwrap();
    many_files(directory.path(), 513);
    let output = run(&publish_args(directory.path()), &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let state = stub.state();
    assert_eq!(state.count("GET", "/v1/capabilities"), 1);
    let create = state.last_exact("POST", "/v1/uploads").unwrap();
    assert_eq!(
        create.json().unwrap()["files"].as_array().unwrap().len(),
        513
    );
}

#[test]
fn more_files_than_the_server_allows_stop_before_the_reservation() {
    let directory = tempfile::tempdir().unwrap();
    many_files(directory.path(), 513);
    // A server that kept the default, one that allows fewer than the bundle
    // has, and one that predates the capability route.
    for (stub, limit) in [
        (reporting_max_files(512), "512"),
        (reporting_max_files(100), "100"),
        (common::Stub::start(), "512"),
    ] {
        let mut args = publish_args(directory.path());
        // The comparison must come before an update's deletion schedule.
        args.extend(["--update", common::ARTIFACT_ID, "--delete-after", "7d"].map(str::to_owned));
        let output = run(&args, &stub);
        assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
        let error = envelope(&output);
        assert_eq!(error["error"]["code"], "limit_exceeded");
        let message = error["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("513 files") && message.contains(&format!("at most {limit}")),
            "{message}"
        );
        assert_eq!(
            stub.requests()
                .iter()
                .map(|request| format!("{} {}", request.method, request.path))
                .collect::<Vec<_>>(),
            ["GET /v1/capabilities"],
            "nothing may happen before the comparison"
        );
    }
}

#[test]
fn a_reservation_larger_than_an_ordinary_response_is_accepted() {
    // 1500 files under a path of about 760 bytes: the reservation the server
    // answers with lists every path and passes one mebibyte.
    let segment = "n".repeat(250);
    let stub = reporting_max_files(65_536);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(
        root.join("index.html"),
        "<!doctype html><title>Many</title>\n",
    )
    .unwrap();
    let nested = root.join(&segment).join(&segment).join(&segment);
    std::fs::create_dir_all(&nested).unwrap();
    for index in 1..1500 {
        std::fs::write(nested.join(format!("{index:04}.js")), "1;\n").unwrap();
    }
    let output = run(&publish_args(root), &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let state = stub.state();
    let create = state.last_exact("POST", "/v1/uploads").unwrap();
    let declared = create.json().unwrap()["files"].as_array().unwrap().len();
    assert_eq!(declared, 1500);
    assert!(declared * 3 * segment.len() > 1 << 20);
}

#[test]
fn more_files_than_the_client_accepts_are_refused_before_any_request() {
    let stub = reporting_max_files(65_536);
    let directory = tempfile::tempdir().unwrap();
    many_files(directory.path(), 8193);
    let output = run(&publish_args(directory.path()), &stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let error = envelope(&output);
    assert_eq!(error["error"]["code"], "limit_exceeded");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("more than 8192 files"),
        "{error}"
    );
    assert!(stub.requests().is_empty());
}

#[test]
fn the_default_file_count_never_asks_for_capabilities() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    many_files(directory.path(), 512);
    let output = run(&publish_args(directory.path()), &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stub.state().count("GET", "/v1/capabilities"), 0);
}

#[test]
fn check_reports_a_file_count_above_the_default() {
    let directory = tempfile::tempdir().unwrap();
    many_files(directory.path(), 513);

    // Locally the server's limit is unknown: a note, not a problem.
    let none = common::Stub::start();
    let output = check(directory.path(), &[], &none);
    assert!(output.status.success(), "{}", stderr(&output));
    let local = report(&output);
    assert_eq!(local["fileCount"], 513);
    assert!(
        local["notes"]
            .to_string()
            .contains("default maxFiles (512)"),
        "{local}"
    );
    assert!(none.requests().is_empty());

    let raised = reporting_max_files(600);
    let output = check(directory.path(), &["--server"], &raised);
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(!report(&output)["notes"].to_string().contains("maxFiles"));

    for stub in [reporting_max_files(512), common::Stub::start()] {
        let output = check(directory.path(), &["--server"], &stub);
        assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
        assert!(
            report(&output)["problems"]
                .to_string()
                .contains("513 files"),
            "{}",
            stdout(&output)
        );
    }
}

#[test]
fn an_unknown_profile_in_the_manifest_is_refused_locally() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v9"), PAGE);
    let output = run(&publish_args(directory.path()), &stub);
    assert_eq!(exit_code(&output), 3);
    assert_eq!(envelope(&output)["error"]["code"], "unsupported");
    assert!(stub.requests().is_empty());
}

// ----------------------------------------------------------------------------
// check
// ----------------------------------------------------------------------------

fn check(root: &Path, extra: &[&str], stub: &common::Stub) -> std::process::Output {
    let mut args = vec!["check", root.to_str().unwrap(), "--directory", "--json"];
    args.extend_from_slice(extra);
    common::Invocation::new(&args).run(stub)
}

fn report(output: &std::process::Output) -> Value {
    serde_json::from_str(stdout(output).lines().next().unwrap()).unwrap()
}

#[test]
fn a_good_data_viewer_bundle_passes_without_any_request() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);
    let output = check(directory.path(), &[], &stub);
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let report = report(&output);
    assert_eq!(report["ok"], true);
    assert_eq!(report["fileCount"], 3);
    assert_eq!(report["presentationProfile"]["name"], "data-viewer-v1");
    assert_eq!(
        report["presentationProfile"]["dataMediaTypes"],
        json!(["application/vnd.apache.parquet"])
    );
    let types: Vec<(&str, &str)> = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| {
            (
                file["path"].as_str().unwrap(),
                file["mediaType"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(types.contains(&("data/laws.parquet", "application/vnd.apache.parquet")));
    assert!(
        report["notes"][0]
            .as_str()
            .unwrap()
            .contains("cannot discover URLs that scripts compute at run time")
    );
    assert!(stub.requests().is_empty(), "a local check made a request");
}

#[test]
fn check_accepts_an_svg_image_and_refuses_other_xml() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(
        root.join("index.html"),
        "<!doctype html><html><body><img src=\"img/logo.svg\"></body></html>\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("img")).unwrap();
    std::fs::write(
        root.join("img/logo.svg"),
        "<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\"><title>t</title></svg>\n",
    )
    .unwrap();
    let output = check(root, &[], &stub);
    assert!(output.status.success(), "{}", stdout(&output));
    let files = report(&output)["files"].clone();
    let logo = files
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["path"] == "img/logo.svg")
        .unwrap();
    assert_eq!(logo["mediaType"], "image/svg+xml");
    assert_eq!(logo["accepted"], true);

    assert!(!report(&output)["notes"].to_string().contains("logo.svg"));

    // A leading comment that pushes the root past the inspected head: the file
    // is accepted as a page, and the report says it will not draw as an image.
    std::fs::write(
        root.join("img/late.svg"),
        format!(
            "<!--{}--><svg xmlns=\"http://www.w3.org/2000/svg\"/>\n",
            "x".repeat(5000)
        ),
    )
    .unwrap();
    let output = check(root, &[], &stub);
    assert!(output.status.success(), "{}", stdout(&output));
    let notes = report(&output)["notes"].to_string();
    assert!(
        notes.contains("img/late.svg") && notes.contains("not served as an image"),
        "{notes}"
    );
    std::fs::remove_file(root.join("img/late.svg")).unwrap();

    // An SVG image is not a page, and XML that is not SVG is no web asset.
    std::fs::write(root.join("feed.xml"), "<?xml version=\"1.0\"?><feed/>\n").unwrap();
    let output = check(root, &[], &stub);
    assert_eq!(exit_code(&output), 4);
    assert!(
        report(&output)["problems"].to_string().contains("feed.xml"),
        "{}",
        stdout(&output)
    );
    std::fs::remove_file(root.join("feed.xml")).unwrap();
    std::fs::rename(root.join("img/logo.svg"), root.join("index.html")).unwrap();
    let output = check(root, &[], &stub);
    assert_eq!(exit_code(&output), 4);
    assert!(
        report(&output)["problems"]
            .to_string()
            .contains("entrypoint"),
        "{}",
        stdout(&output)
    );
    assert!(stub.requests().is_empty());
}

#[test]
fn problems_are_reported_and_fail_the_command() {
    let stub = common::Stub::start();
    // Parquet without the profile, a missing script, an escaping reference.
    let directory = tempfile::tempdir().unwrap();
    let page = "<!doctype html><html><head>\
                <script src=\"missing.js\"></script><link href=\"../outside.css\" rel=stylesheet>\
                <script src=\"https://cdn.example.com/x.js\"></script>\
                <script src=\"app.js\"></script></head></html>\n";
    viewer_bundle(directory.path(), None, page);
    let output = check(directory.path(), &[], &stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_request");
    let report = report(&output);
    assert_eq!(report["ok"], false);
    let problems: Vec<&str> = report["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|problem| problem.as_str().unwrap())
        .collect();
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("data/laws.parquet")
                && problem.contains("only with presentationProfile \"data-viewer-v1\"")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("missing.js")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("leaves the bundle")),
        "{problems:?}"
    );
    // A resource on another host is blocked by the page's policy.
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("cdn.example.com") && problem.contains("another host")),
        "{problems:?}"
    );
    assert!(stub.requests().is_empty());
}

#[test]
fn parquet_container_failures_are_reported() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);
    let mut broken = parquet();
    let end = broken.len();
    broken[end - 1] = b'X';
    std::fs::write(directory.path().join("data/laws.parquet"), &broken).unwrap();
    let mut encrypted = parquet();
    encrypted[..4].copy_from_slice(b"PARE");
    std::fs::write(directory.path().join("data/secret.parquet"), &encrypted).unwrap();
    let output = check(directory.path(), &[], &stub);
    assert_eq!(exit_code(&output), 4);
    let problems = report(&output)["problems"].to_string();
    assert!(
        problems.contains("does not end with the PAR1 magic"),
        "{problems}"
    );
    assert!(problems.contains("encrypted-footer Parquet"), "{problems}");
}

#[test]
fn check_with_server_compares_the_profile_and_limits() {
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);

    let older = common::Stub::start();
    let output = check(directory.path(), &["--server"], &older);
    assert_eq!(exit_code(&output), 4);
    let report_older = report(&output);
    assert_eq!(report_older["server"]["reportsCapabilities"], false);
    assert!(
        report_older["problems"]
            .to_string()
            .contains("predates capability reports")
    );

    let without = reporting(json!([]));
    let output = check(directory.path(), &["--server"], &without);
    assert_eq!(exit_code(&output), 4);
    assert_eq!(report(&output)["server"]["profileOffered"], false);

    let offering = reporting(data_viewer_profile());
    let output = check(directory.path(), &["--server"], &offering);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(report(&output)["server"]["profileOffered"], true);
    // Only the capability report was requested; nothing was reserved.
    assert_eq!(offering.requests().len(), 1);
}

#[test]
fn a_local_check_needs_no_credential_or_valid_endpoint() {
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);
    let stub = common::Stub::start();
    let output =
        common::Invocation::new(&["check", directory.path().to_str().unwrap(), "--directory"])
            .without_token()
            .env("ETALINK_ENDPOINT", "http://example.com")
            .endpoint_from_environment()
            .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("ok: no problems found"));
}

#[test]
fn a_failed_negotiation_never_uploads_or_prints_the_credential() {
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);
    let mut future = capabilities(data_viewer_profile());
    future["schemaVersion"] = json!(2);
    // (what, reply, expected envelope code). None of them may read as an
    // older server (`unsupported`, exit 3).
    let replies: Vec<(&str, Reply, &str)> = vec![
        (
            "401",
            Reply::envelope(401, "unauthorized", "no"),
            "unauthorized",
        ),
        ("403", Reply::envelope(403, "forbidden", "no"), "forbidden"),
        ("500", Reply::envelope(500, "internal", "boom"), "internal"),
        (
            "500 not_found",
            Reply::envelope(500, "not_found", "odd"),
            "not_found",
        ),
        (
            "410 not_found",
            Reply::envelope(410, "not_found", "odd"),
            "not_found",
        ),
        (
            "plain 503",
            Reply::bytes(503, "text/plain", b"busy".to_vec()),
            "unavailable",
        ),
        (
            "plain 404",
            Reply::bytes(404, "text/html", b"<h1>nope</h1>".to_vec()),
            "unavailable",
        ),
        (
            "malformed",
            Reply::bytes(200, "application/json", b"{\"schema".to_vec()),
            "unavailable",
        ),
        ("schemaVersion 2", Reply::json(200, &future), "unavailable"),
    ];
    for (what, reply, code) in replies {
        let stub = common::Stub::with_handler(move |state: &mut StubState, request: &Recorded| {
            if request.method == "GET" && request.path == "/v1/capabilities" {
                return reply.clone();
            }
            common::default_handler(state, request)
        });
        let output = run(&publish_args(directory.path()), &stub);
        assert_ne!(exit_code(&output), 0, "{what}: {}", stderr(&output));
        assert_ne!(exit_code(&output), 3, "{what} read as an older server");
        assert_eq!(
            envelope(&output)["error"]["code"],
            code,
            "{what}: {}",
            stderr(&output)
        );
        assert!(
            stub.requests()
                .iter()
                .all(|request| request.method == "GET" && request.path == "/v1/capabilities"),
            "{what}: a request followed the failed negotiation"
        );
        let text = format!("{}{}", stdout(&output), stderr(&output));
        assert!(!text.contains(TOKEN), "{what}: {text}");
    }
    // A server that accepts and closes every connection without answering.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            drop(connection);
        }
    });
    let stub = common::Stub::start();
    let output = common::Invocation::new(
        &publish_args(directory.path())
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    )
    .env("ETALINK_ENDPOINT", &format!("http://127.0.0.1:{closed}"))
    .endpoint_from_environment()
    .run(&stub);
    assert_ne!(exit_code(&output), 0, "{}", stderr(&output));
    assert!(stub.requests().is_empty());
    assert!(!format!("{}{}", stdout(&output), stderr(&output)).contains(TOKEN));
    assert_eq!(envelope(&output)["error"]["code"], "unavailable");
}

#[test]
fn an_echoed_credential_is_redacted_from_the_capability_report() {
    let mut echoed = capabilities(json!([{
        "name": format!("x{TOKEN}"),
        "kinds": [TOKEN],
        "dataMediaTypes": [format!("application/{TOKEN}")]
    }]));
    echoed["build"]["name"] = json!(TOKEN);
    echoed["build"]["version"] = json!(format!("1.{TOKEN}"));
    echoed["build"]["revision"] = json!(format!("abc{TOKEN}"));
    let stub = reporting_with(echoed);
    for args in [&["capabilities", "--json"][..], &["capabilities"][..]] {
        let output = common::Invocation::new(args).run(&stub);
        assert!(output.status.success(), "{}", stderr(&output));
        let text = format!("{}{}", stdout(&output), stderr(&output));
        assert!(!text.contains(TOKEN), "{args:?}: {text}");
        assert!(text.contains("[redacted]"), "{args:?}: {text}");
    }
}

#[test]
fn an_unknown_future_profile_does_not_hide_a_known_one() {
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);
    let mut profiles = data_viewer_profile();
    profiles.as_array_mut().unwrap().insert(
        0,
        json!({"name": "data-viewer-v9", "kinds": ["hologram"], "dataMediaTypes": []}),
    );
    let stub = reporting(profiles);
    let output = check(directory.path(), &["--server"], &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(report(&output)["server"]["profileOffered"], true);
}

#[test]
fn check_with_server_compares_path_and_manifest_limits() {
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(directory.path(), Some("data-viewer-v1"), PAGE);
    let mut small = capabilities(data_viewer_profile());
    small["limits"]["maxPathBytes"] = json!(12);
    small["limits"]["maxManifestBytes"] = json!(20);
    let stub = reporting_with(small);
    let output = check(directory.path(), &["--server"], &stub);
    assert_eq!(exit_code(&output), 4);
    let problems = report(&output)["problems"].to_string();
    assert!(
        problems
            .contains("data/laws.parquet: the path has 17 bytes; the server's maxPathBytes is 12"),
        "{problems}"
    );
    assert!(problems.contains("maxManifestBytes is 20"), "{problems}");
    assert!(!problems.contains("app.js: the path"), "{problems}");
}

#[test]
fn import_map_targets_are_sanitized_and_scopes_checked() {
    let directory = tempfile::tempdir().unwrap();
    let page = "<!doctype html><script type=importmap>\
                {\"imports\":{\"x\":\"./x\\u001b[2J\\u001b[H.mjs\"},\
                \"scopes\":{\"./vendor/\":{\"dep\":\"./scoped-missing.mjs\"}}}</script>\
                <img alt=\"a > b\" src=\"quoted-missing.png\">\
                <!-- <script src=\"commented.js\"></script> -->\
                <script src=\"app.js\"></script>\n";
    viewer_bundle(directory.path(), Some("data-viewer-v1"), page);
    let stub = common::Stub::start();
    let output =
        common::Invocation::new(&["check", directory.path().to_str().unwrap(), "--directory"])
            .run(&stub);
    assert_eq!(exit_code(&output), 4);
    let text = stdout(&output);
    assert!(
        !text.contains('\u{1b}'),
        "a control byte reached the terminal: {text:?}"
    );
    assert!(
        text.contains("x?[2J?[H.mjs"),
        "the hostile target was dropped: {text}"
    );
    assert!(text.contains("scoped-missing.mjs"), "{text}");
    assert!(text.contains("quoted-missing.png"), "{text}");
    assert!(!text.contains("commented.js"), "{text}");
}

#[test]
fn a_nested_entrypoint_resolves_against_the_version_root() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(
        root.join("artifact.json"),
        json!({"schemaVersion": 1, "title": "Nested", "kind": "web",
               "entrypoint": "pages/start.html"})
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(root.join("pages")).unwrap();
    std::fs::write(
        root.join("pages/start.html"),
        "<script src=\"app.js\"></script>\n",
    )
    .unwrap();
    std::fs::write(root.join("pages/app.js"), "1;\n").unwrap();
    std::fs::write(
        root.join("pages/other.html"),
        "<script src=\"app.js\"></script>\n",
    )
    .unwrap();
    let stub = common::Stub::start();
    let output = check(root, &[], &stub);
    assert_eq!(exit_code(&output), 4, "{}", stdout(&output));
    let problems = report(&output)["problems"].to_string();
    assert!(
        problems.contains("pages/start.html")
            && problems.contains("where the version root serves the page"),
        "{problems}"
    );
    assert!(!problems.contains("own URL"), "{problems}");
    // A page that is not the root keeps its own directory as its base.
    assert!(!problems.contains("pages/other.html"), "{problems}");

    // Both locations are checked: a script found only at the root fails at the
    // page's own URL.
    std::fs::remove_file(root.join("pages/app.js")).unwrap();
    std::fs::write(root.join("app.js"), "1;\n").unwrap();
    std::fs::remove_file(root.join("pages/other.html")).unwrap();
    let output = check(root, &[], &stub);
    assert_eq!(exit_code(&output), 4, "{}", stdout(&output));
    let problems = report(&output)["problems"].to_string();
    assert!(
        problems.contains("where the page's own URL serves it"),
        "{problems}"
    );
    assert!(!problems.contains("version root serves"), "{problems}");
}

#[test]
fn prefix_mappings_and_pare_text_are_accepted() {
    let directory = tempfile::tempdir().unwrap();
    let page = "<!doctype html><script type=importmap>\
                {\"imports\":{\"pkg/\":\"./vendor/\",\"none/\":\"./absent/\"}}</script>\
                <script src=\"app.js\"></script>\n";
    viewer_bundle(directory.path(), Some("data-viewer-v1"), page);
    std::fs::create_dir_all(directory.path().join("vendor")).unwrap();
    std::fs::write(
        directory.path().join("vendor/module.mjs"),
        "export default 1;\n",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("notes.txt"),
        "PARENT DIRECTORY listing\n",
    )
    .unwrap();
    let stub = common::Stub::start();
    let output = check(directory.path(), &[], &stub);
    let problems = report(&output)["problems"].to_string();
    assert!(!problems.contains("vendor"), "{problems}");
    assert!(!problems.contains("PARE"), "{problems}");
    assert!(
        problems.contains("the directory \\\"absent/\\\""),
        "{problems}"
    );
}

#[test]
fn a_bundle_full_of_problems_lists_a_bounded_number() {
    let directory = tempfile::tempdir().unwrap();
    let page = format!(
        "<!doctype html>{}<script src=\"app.js\"></script>\n",
        (0..5000)
            .map(|index| format!("<img src=\"missing-{index}.png\">"))
            .collect::<String>()
    );
    viewer_bundle(directory.path(), Some("data-viewer-v1"), &page);
    let stub = common::Stub::start();
    let output = check(directory.path(), &[], &stub);
    assert_eq!(exit_code(&output), 4);
    let problems = report(&output)["problems"].as_array().unwrap().clone();
    assert_eq!(problems.len(), 201, "{problems:?}");
    assert_eq!(problems[200], "4800 more problem(s) were not listed");
    assert!(
        envelope(&output)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("found 5000 problem(s)")
    );
}

#[test]
fn a_failed_server_comparison_still_prints_the_local_findings() {
    let directory = tempfile::tempdir().unwrap();
    viewer_bundle(
        directory.path(),
        Some("data-viewer-v1"),
        "<!doctype html><img src=\"local-missing.png\"><script src=\"app.js\"></script>\n",
    );
    let stub = common::Stub::with_handler(|state: &mut StubState, request: &Recorded| {
        if request.path == "/v1/capabilities" {
            return Reply::envelope(401, "unauthorized", "no");
        }
        common::default_handler(state, request)
    });
    let output = check(directory.path(), &["--server"], &stub);
    assert_ne!(exit_code(&output), 0);
    let printed = report(&output);
    assert_eq!(printed["ok"], false);
    assert!(
        printed["problems"]
            .to_string()
            .contains("local-missing.png"),
        "{printed}"
    );
    assert_eq!(envelope(&output)["error"]["code"], "unauthorized");
    let human = common::Invocation::new(&[
        "check",
        directory.path().to_str().unwrap(),
        "--directory",
        "--server",
    ])
    .run(&stub);
    assert!(
        stdout(&human).contains("the comparison with the server failed"),
        "{}",
        stdout(&human)
    );
}

#[test]
fn every_server_string_in_the_capability_report_is_sanitized() {
    let mut hostile = capabilities(json!([
        {"name": "data-viewer-v1", "kinds": ["web"], "dataMediaTypes": ["application/vnd.apache.parquet"]},
        {"name": "x\u{1b}]0;title\u{7}", "kinds": ["k\u{1b}[2J"], "dataMediaTypes": ["t/\u{1b}[H"]}
    ]));
    hostile["build"]["name"] = json!("n\u{1b}[31m");
    hostile["build"]["version"] = json!("v\u{9b}2J");
    let stub = reporting_with(hostile);
    let output = common::Invocation::new(&["capabilities"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        !text.contains('\u{1b}') && !text.contains('\u{9b}') && !text.contains('\u{7}'),
        "a control byte reached the terminal: {text:?}"
    );
    for kept in ["x?]0;title?", "k?[2J", "n?[31m"] {
        assert!(text.contains(kept), "{kept} was dropped: {text}");
    }
}

#[test]
fn server_problems_are_listed_after_many_local_ones() {
    let directory = tempfile::tempdir().unwrap();
    let page = format!(
        "<!doctype html>{}<script src=\"app.js\"></script>\n",
        (0..300)
            .map(|index| format!("<img src=\"missing-{index}.png\">"))
            .collect::<String>()
    );
    viewer_bundle(directory.path(), Some("data-viewer-v1"), &page);
    let stub = reporting(json!([]));
    let output = check(directory.path(), &["--server"], &stub);
    assert_eq!(exit_code(&output), 4);
    let problems = report(&output)["problems"].to_string();
    assert!(
        problems.contains("does not enable presentationProfile"),
        "the server's problem was crowded out: {problems}"
    );
    assert!(
        problems.contains("100 more problem(s) were not listed"),
        "{problems}"
    );
}

// ----------------------------------------------------------------------------
// publish --mode
// ----------------------------------------------------------------------------

fn direct_profile() -> Value {
    json!([{"name": "direct-v1", "kinds": ["web"], "dataMediaTypes": []}])
}

/// A directory with a page and a script, and no `artifact.json`.
fn plain_site(root: &Path) {
    std::fs::write(root.join("index.html"), PAGE).unwrap();
    std::fs::write(root.join("app.js"), "localStorage.setItem('k', 'v');\n").unwrap();
}

fn sent_profile(stub: &common::Stub) -> Option<Value> {
    let state = stub.state();
    let create = state.last_exact("POST", "/v1/uploads")?;
    Some(create.json().unwrap()["manifest"]["presentationProfile"].clone())
}

#[test]
fn mode_direct_requests_the_profile_in_a_generated_manifest() {
    let directory = tempfile::tempdir().unwrap();
    plain_site(directory.path());

    // The flag, on a server that offers the profile.
    let stub = reporting(direct_profile());
    let mut args = publish_args(directory.path());
    args.extend(["--mode", "direct"].map(str::to_owned));
    let output = run(&args, &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(sent_profile(&stub), Some(json!("direct-v1")));

    // The variable is the default; the flag wins over it.
    let stub = reporting(direct_profile());
    let args = publish_args(directory.path());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = common::Invocation::new(&args)
        .env("ETALINK_MODE", "direct")
        .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(sent_profile(&stub), Some(json!("direct-v1")));

    let stub = reporting(direct_profile());
    let mut with_flag = args.clone();
    with_flag.extend(["--mode", "sandboxed"]);
    let output = common::Invocation::new(&with_flag)
        .env("ETALINK_MODE", "direct")
        .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(sent_profile(&stub), Some(Value::Null));

    // Neither: the default profile, and no capability request is needed.
    let stub = reporting(direct_profile());
    let output = common::Invocation::new(&args).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(sent_profile(&stub), Some(Value::Null));
    assert_eq!(stub.state().count("GET", "/v1/capabilities"), 0);
}

#[test]
fn mode_direct_stops_before_the_reservation_on_a_server_without_it() {
    let directory = tempfile::tempdir().unwrap();
    plain_site(directory.path());
    let mut args = publish_args(directory.path());
    args.extend(["--mode", "direct"].map(str::to_owned));
    for stub in [
        reporting(json!([])),
        reporting(data_viewer_profile()),
        common::Stub::start(),
    ] {
        let output = run(&args, &stub);
        assert_eq!(exit_code(&output), 3, "{}", stderr(&output));
        assert_eq!(envelope(&output)["error"]["code"], "unsupported");
        assert_eq!(stub.state().count("POST", "/v1/uploads"), 0);
    }
}

#[test]
fn an_unknown_mode_and_a_mode_next_to_a_manifest_are_refused() {
    let stub = reporting(direct_profile());
    let directory = tempfile::tempdir().unwrap();
    plain_site(directory.path());
    let base = publish_args(directory.path());
    let base: Vec<&str> = base.iter().map(String::as_str).collect();

    for mode in ["Direct", "direct-v1", "data-viewer-v1", "framed", ""] {
        let mut args = base.clone();
        args.extend(["--mode", mode]);
        let output = common::Invocation::new(&args).run(&stub);
        assert_eq!(exit_code(&output), 4, "{mode:?}: {}", stderr(&output));
        assert!(
            envelope(&output)["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--mode must be"),
            "{mode:?}"
        );
    }
    // A typo in the variable is refused too, not read as the default.
    let output = common::Invocation::new(&base)
        .env("ETALINK_MODE", "dirct")
        .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert!(
        envelope(&output)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ETALINK_MODE must be")
    );
    // A file that is not a web artifact cannot be direct.
    let file = directory.path().join("app.js");
    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--kind",
        "file",
        "--mode",
        "direct",
        "--json",
    ])
    .run(&stub);
    assert_ne!(exit_code(&output), 0, "{}", stderr(&output));
    assert_eq!(stub.state().count("POST", "/v1/uploads"), 0);

    // A supplied manifest decides for itself: the flag is refused, and the
    // variable does not change it.
    let supplied = tempfile::tempdir().unwrap();
    viewer_bundle(supplied.path(), None, PAGE);
    std::fs::remove_file(supplied.path().join("data/laws.parquet")).unwrap();
    let args = publish_args(supplied.path());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut with_flag = args.clone();
    with_flag.extend(["--mode", "direct"]);
    let output = common::Invocation::new(&with_flag).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(stub.state().count("POST", "/v1/uploads"), 0);
    let output = common::Invocation::new(&args)
        .env("ETALINK_MODE", "direct")
        .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(sent_profile(&stub), Some(Value::Null));
}

#[test]
fn check_names_the_served_type_of_a_script_that_holds_markup() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(
        root.join("index.html"),
        "<!doctype html><html><body><script src=\"app.js\"></script></body></html>\n",
    )
    .unwrap();
    // Markup in a string and a comment does not make a script a page.
    std::fs::write(
        root.join("app.js"),
        "// renders <div> rows\nconst row = `<tr><td>${1}</td></tr>`;\n",
    )
    .unwrap();
    let output = check(root, &[], &stub);
    assert!(output.status.success(), "{}", stdout(&output));
    let files = report(&output)["files"].clone();
    let file = |path: &str| {
        files
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == path)
            .unwrap()
            .clone()
    };
    let script = file("app.js");
    assert_eq!(script["mediaType"], "text/plain");
    assert_eq!(script["servedMediaType"], "text/javascript");
    assert_eq!(script["accepted"], true);
    // Served as recorded: no second type.
    assert!(file("index.html").get("servedMediaType").is_none());

    let human =
        common::Invocation::new(&["check", root.to_str().unwrap(), "--directory"]).run(&stub);
    assert!(human.status.success(), "{}", stdout(&human));
    assert!(
        stdout(&human).contains("app.js text/plain (served as text/javascript)"),
        "{}",
        stdout(&human)
    );
}

#[test]
fn check_scans_a_page_larger_than_one_mebibyte_to_its_end() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    // A page with an inlined bundle of about 2 MiB, and a reference after it.
    let page = format!(
        "<!doctype html><html><body><script>/*{}*/</script>\
         <img src=\"img/missing.png\"></body></html>\n",
        "x".repeat(2 * 1024 * 1024)
    );
    std::fs::write(root.join("index.html"), page).unwrap();
    let output = check(root, &[], &stub);
    assert!(!output.status.success(), "{}", stdout(&output));
    let report = report(&output);
    assert!(
        report["problems"].to_string().contains("img/missing.png"),
        "{report}"
    );
    assert!(
        !report["notes"].to_string().contains("were scanned"),
        "{report}"
    );
}
