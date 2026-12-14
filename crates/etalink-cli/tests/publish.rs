//! `publish` tests against a disposable stub server.
//!
//! The stub implements the documented upload lifecycle and computes its own
//! SHA-256, so these tests exercise the real client behaviour: declared
//! lengths, streamed bodies, digest and length verification, and the refusal
//! paths that must not reach the server at all.

mod common;

use common::{TOKEN, envelope, exit_code, stderr, stdout};
use serde_json::json;
use sha2::{Digest, Sha256};

/// The token the tests use is never valid anywhere, so it can be asserted
/// against without disclosing anything.
fn assert_no_secrets(text: &str) {
    assert!(!text.contains(TOKEN), "a secret leaked: {text}");
    assert!(!text.contains("Bearer"), "{text}");
    assert!(!text.contains("shareUrl"), "{text}");
    assert!(!text.contains("https://"), "{text}");
}

#[test]
fn a_single_file_publishes_privately_and_prints_only_identity() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();

    let output = common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));

    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["artifactId"], common::ARTIFACT_ID);
    assert_eq!(result["versionId"], common::VERSION_ID);
    assert_eq!(result["accessState"], "private");
    assert_eq!(
        result.as_object().map(|map| map.len()),
        Some(3),
        "publish printed more than the identity: {result}"
    );
    assert_no_secrets(&format!("{}{}", stdout(&output), stderr(&output)));

    let state = stub.state();
    let create = state
        .last_exact("POST", "/v1/uploads")
        .expect("no create request")
        .clone();
    let key = create
        .header("idempotency-key")
        .expect("no idempotency key");
    assert!(
        !key.is_empty()
            && key.len() <= 128
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric()
                    || matches!(byte, b'.' | b'_' | b'~' | b'-')),
        "idempotency key is not wire-legal: {key:?}"
    );
    assert_eq!(
        create.header("content-type").as_deref(),
        Some("application/json")
    );
    let body = create.json().expect("create body was not JSON");
    assert_eq!(body["manifest"]["kind"], "web");
    assert_eq!(body["manifest"]["entrypoint"], "index.html");
    assert_eq!(body["manifest"]["title"], "index.html");
    assert_eq!(body["files"][0]["path"], "index.html");
    assert_eq!(body["files"][0]["sizeBytes"], 19);

    let put = state.last("PUT", "/v1/uploads/").expect("no file transfer");
    assert_eq!(put.body, b"<html>report</html>");
    assert_eq!(put.header("content-length").as_deref(), Some("19"));
    assert_eq!(
        put.header("authorization").as_deref(),
        Some(format!("Bearer {TOKEN}").as_str())
    );

    assert_eq!(
        state.count_exact("POST", "/v1/uploads"),
        1,
        "exactly one create"
    );
    assert_eq!(
        state.count("PUT", "/v1/uploads/"),
        1,
        "exactly one file transfer"
    );
    assert_eq!(
        state.count("POST", "/v1/uploads/"),
        1,
        "exactly one finalize"
    );
    for request in &state.requests {
        assert!(
            !request.path.contains("share") && !request.path.contains("publication"),
            "a sharing route was called: {}",
            request.path
        );
    }
}

#[test]
fn a_sharing_flag_leaves_no_side_effect() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--visibility",
        "link",
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 3, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "unsupported");
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn symlink_fifo_and_device_inputs_are_refused_before_any_request() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();

    let target = directory.path().join("real.html");
    std::fs::write(&target, b"<html></html>").unwrap();
    let link = directory.path().join("link.html");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let output = common::Invocation::new(&["publish", link.to_str().unwrap(), "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_path");
    assert!(stderr(&output).contains("symlink"), "{}", stderr(&output));

    for device in ["/dev/null", "/dev/zero"] {
        let output = common::Invocation::new(&["publish", device, "--json"]).run(&stub);
        assert_eq!(exit_code(&output), 4, "{device}: {}", stderr(&output));
        assert_eq!(
            envelope(&output)["error"]["code"],
            "invalid_path",
            "{device}"
        );
        assert!(
            stderr(&output).contains("device"),
            "{device}: {}",
            stderr(&output)
        );
    }

    let fifo = directory.path().join("pipe");
    let created = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if created {
        let output =
            common::Invocation::new(&["publish", fifo.to_str().unwrap(), "--json"]).run(&stub);
        assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
        assert_eq!(envelope(&output)["error"]["code"], "invalid_path");
        assert!(stderr(&output).contains("FIFO"), "{}", stderr(&output));
    } else {
        eprintln!("note: mkfifo is unavailable; the socket and device cases cover special files");
    }

    let listener = std::os::unix::net::UnixListener::bind(directory.path().join("sock")).unwrap();
    let socket = directory.path().join("sock");
    let output =
        common::Invocation::new(&["publish", socket.to_str().unwrap(), "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert!(stderr(&output).contains("socket"), "{}", stderr(&output));
    drop(listener);

    assert_eq!(
        stub.requests().len(),
        0,
        "a rejected input reached the server"
    );
}

#[test]
fn a_directory_needs_the_explicit_flag_and_a_clean_layout() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("index.html"), b"<html></html>").unwrap();

    let output =
        common::Invocation::new(&["publish", directory.path().to_str().unwrap(), "--json"])
            .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_request");
    assert!(
        stderr(&output).contains("--directory"),
        "{}",
        stderr(&output)
    );

    // A repository-looking tree is refused and the markers are named.
    std::fs::create_dir(directory.path().join(".git")).unwrap();
    std::fs::create_dir(directory.path().join("target")).unwrap();
    let output = common::Invocation::new(&[
        "publish",
        directory.path().to_str().unwrap(),
        "--directory",
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let message = stderr(&output);
    assert!(message.contains(".git"), "{message}");
    assert!(message.contains("target"), "{message}");
    assert!(message.contains("--allow-repository-layout"), "{message}");

    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn a_directory_bundle_with_a_manifest_publishes_every_file() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("dist");
    std::fs::create_dir_all(root.join("assets")).unwrap();
    std::fs::write(root.join("index.html"), b"<html>root</html>").unwrap();
    std::fs::write(root.join("assets/app.js"), b"console.log(1)").unwrap();
    std::fs::write(
        root.join("artifact.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "title": "Physics demo",
            "kind": "web",
            "entrypoint": "index.html",
        }))
        .unwrap(),
    )
    .unwrap();

    let output =
        common::Invocation::new(&["publish", root.to_str().unwrap(), "--directory", "--json"])
            .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));

    let state = stub.state();
    let create = state
        .last_exact("POST", "/v1/uploads")
        .expect("no create request");
    let body = create.json().expect("create body was not JSON");
    assert_eq!(body["manifest"]["title"], "Physics demo");
    let paths: Vec<&str> = body["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["assets/app.js", "index.html"]);
    assert_eq!(state.count("PUT", "/v1/uploads/"), 2);
    // artifact.json is the manifest, not a bundle file.
    assert!(
        !paths.contains(&"artifact.json"),
        "the manifest was uploaded as content: {paths:?}"
    );
}

#[test]
fn an_invalid_manifest_is_refused_before_any_request() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();
    let manifest = directory.path().join("artifact.json");
    std::fs::write(
        &manifest,
        br#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html","access":"public"}"#,
    )
    .unwrap();

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--manifest",
        manifest.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_manifest");
    assert_eq!(
        stub.requests().len(),
        0,
        "an invalid manifest reached the server"
    );

    // An entrypoint that is not one of the declared files fails the same way.
    std::fs::write(
        &manifest,
        br#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"other.html"}"#,
    )
    .unwrap();
    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--manifest",
        manifest.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_manifest");
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn a_file_swapped_after_selection_is_refused_and_never_finalized() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    let original = b"<html>original</html>";
    let replacement = b"<html>swapped!</html>";
    assert_eq!(
        original.len(),
        replacement.len(),
        "the substitution must keep the length so that only the content differs"
    );
    std::fs::write(&file, original).unwrap();

    // The stub replaces the selected file with different content of the same
    // length while it answers the create-upload request: the client has
    // validated and hashed the file, and has not yet streamed it.
    let swapped = file.clone();
    let stub = common::Stub::with_handler(move |state, request| {
        if request.method == "POST" && request.path == "/v1/uploads" {
            std::fs::write(&swapped, replacement).expect("the test could not swap the file");
        }
        common::default_handler(state, request)
    });

    let output = common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "invalid_path");
    assert!(
        failure["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("was validated")),
        "{failure}"
    );
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    assert!(
        !stderr(&output).contains("swapped!"),
        "the substituted content was echoed: {}",
        stderr(&output)
    );
    assert_eq!(
        stub.state().count("POST", "/v1/uploads/"),
        0,
        "the upload with substituted content was finalized"
    );
}

#[test]
fn a_server_digest_mismatch_fails_the_publish_and_never_finalizes() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "PUT" && request.path.starts_with("/v1/uploads/") {
            let file_id = request.path.rsplit('/').next().unwrap().to_owned();
            return common::Reply::json(
                200,
                &json!({
                    "fileId": file_id,
                    "path": "index.html",
                    "sizeBytes": request.body.len(),
                    "sha256": format!("sha256:{}", "0".repeat(64)),
                    "storedAt": 1_800_000_050,
                }),
            );
        }
        common::default_handler(state, request)
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();

    let output = common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "unavailable");
    assert!(
        failure["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("digest")),
        "{failure}"
    );
    assert!(stdout(&output).is_empty());
    assert_eq!(
        stub.state().count("POST", "/v1/uploads/"),
        0,
        "the upload was finalized despite a digest mismatch"
    );
    // The failed upload gives its slot back, after the transfer that failed.
    let requests = stub.requests();
    let released: Vec<usize> = requests
        .iter()
        .enumerate()
        .filter(|(_, request)| request.method == "DELETE")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(released, [requests.len() - 1], "{requests:?}");
    let last = &requests[requests.len() - 1];
    assert!(last.path.starts_with("/v1/uploads/upl_"), "{}", last.path);
    assert!(
        !last.path["/v1/uploads/".len()..].contains('/'),
        "{}",
        last.path
    );
}

#[test]
fn a_server_length_mismatch_fails_the_publish_and_never_finalizes() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "PUT" && request.path.starts_with("/v1/uploads/") {
            let file_id = request.path.rsplit('/').next().unwrap().to_owned();
            return common::Reply::json(
                200,
                &json!({
                    "fileId": file_id,
                    "path": "index.html",
                    "sizeBytes": 1,
                    "sha256": format!("sha256:{}", common::hex(Sha256::digest(&request.body))),
                    "storedAt": 1_800_000_050,
                }),
            );
        }
        common::default_handler(state, request)
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();

    let output = common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "unavailable");
    assert_eq!(
        stub.state().count("POST", "/v1/uploads/"),
        0,
        "the upload was finalized despite a length mismatch"
    );
}

#[test]
fn a_hidden_file_inside_a_bundle_is_included_and_warned_about() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("dist");
    std::fs::create_dir_all(root.join("assets")).unwrap();
    std::fs::write(root.join("report.bin"), b"bytes").unwrap();
    std::fs::write(root.join("assets/.env"), b"SECRET=1").unwrap();
    std::fs::write(
        root.join("artifact.json"),
        br#"{"schemaVersion":1,"title":"t","kind":"file"}"#,
    )
    .unwrap();

    let output =
        common::Invocation::new(&["publish", root.to_str().unwrap(), "--directory", "--json"])
            .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let warnings = stderr(&output);
    assert!(warnings.contains("warning"), "{warnings}");
    assert!(warnings.contains("hidden"), "{warnings}");
    assert!(
        warnings.contains("assets/.env"),
        "the warning named no bundle path: {warnings}"
    );
    assert!(
        warnings.contains("do not prove"),
        "the warning claimed more than a name check: {warnings}"
    );
    assert!(!warnings.contains(root.to_str().unwrap()), "{warnings}");

    let state = stub.state();
    let create = state
        .last_exact("POST", "/v1/uploads")
        .expect("no create request");
    let body = create.json().unwrap();
    let paths: Vec<&str> = body["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["assets/.env", "report.bin"]);
}

#[test]
fn an_empty_file_is_refused_before_any_request() {
    // A zero-byte file has no valid declaration: declared sizes are exact and
    // positive, and the client refuses before touching the network.
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("report.html");
    std::fs::write(&file, b"").unwrap();
    let output = common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert!(
        envelope(&output)["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("bytes")),
        "{}",
        stderr(&output)
    );
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn publish_public_uploads_then_prints_the_checked_url() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();

    let output =
        common::Invocation::new(&["publish", file.to_str().unwrap(), "--public", "--json"])
            .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["accessState"], "public");
    assert_eq!(result["url"], common::PUBLIC_URL);
    assert!(!stdout(&output).contains(TOKEN));

    let state = stub.state();
    assert_eq!(state.count("POST", "/v1/uploads/"), 1, "finalize ran once");
    let publish = format!("/v1/artifacts/{}/publication", common::ARTIFACT_ID);
    assert_eq!(state.count_exact("POST", &publish), 1);
}

#[test]
fn a_url_for_another_host_scheme_is_not_printed() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.path.ends_with("/publication") {
            return common::Reply::json(
                200,
                &json!({
                    "artifactId": common::ARTIFACT_ID,
                    "versionId": common::VERSION_ID,
                    "publicationId": common::PUBLICATION_ID,
                    "accessState": "public",
                    "publishedAt": 1_800_000_200,
                    "url": format!("http://evil.example/p/{}/", common::PUBLICATION_ID),
                }),
            );
        }
        common::default_handler(state, request)
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();

    let output =
        common::Invocation::new(&["publish", file.to_str().unwrap(), "--public", "--json"])
            .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "unavailable");
    assert!(!stdout(&output).contains("evil.example"));
    assert!(!stderr(&output).contains("evil.example"));
}

#[test]
fn make_public_and_make_private_act_on_the_newest_version() {
    let stub = common::Stub::start();
    let output =
        common::Invocation::new(&["make-public", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["versionId"], common::VERSION_ID);
    assert_eq!(result["url"], common::PUBLIC_URL);

    let output =
        common::Invocation::new(&["make-private", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["accessState"], "private");
    assert!(result.get("url").is_none());
    let artifact_link = format!("/v1/artifacts/{}/publication", common::ARTIFACT_ID);
    assert_eq!(stub.state().count_exact("POST", &artifact_link), 1);
    assert_eq!(stub.state().count_exact("DELETE", &artifact_link), 1);

    // --version acts on the pinned link of that version only.
    let pinned = format!("/v1/versions/{}/publication", common::VERSION_ID);
    let output = common::Invocation::new(&[
        "make-private",
        common::ARTIFACT_ID,
        "--version",
        common::VERSION_ID,
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stub.state().count_exact("DELETE", &pinned), 1);
}

/// A stub whose committed version is public through the artifact link.
fn public_version_stub() -> common::Stub {
    common::Stub::with_handler(|state, request| {
        let reply = common::default_handler(state, request);
        let is_version_detail = request.method == "GET"
            && request.path.contains("/versions/")
            && !request.path.contains("/files/");
        if !is_version_detail {
            return reply;
        }
        let mut value: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
        value["accessState"] = json!("public");
        common::Reply::json(200, &value)
    })
}

#[test]
fn update_sends_the_target_artifact() {
    let stub = public_version_stub();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v2</html>").unwrap();

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--update",
        common::ARTIFACT_ID,
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let create = stub
        .state()
        .last_exact("POST", "/v1/uploads")
        .unwrap()
        .clone();
    assert_eq!(create.json().unwrap()["artifactId"], common::ARTIFACT_ID);
    // The stub's listing reports this artifact as public, so the update
    // reports the link that already shows it.
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["url"], common::PUBLIC_URL);

    let refused = common::Invocation::new(&["publish", file.to_str().unwrap(), "--update", "nope"])
        .run(&stub);
    assert!(!refused.status.success());
}

#[test]
fn list_prints_artifacts_with_sanitized_titles_and_urls() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["list"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains(common::ARTIFACT_ID), "{text}");
    assert!(text.contains(common::PUBLIC_URL), "{text}");
    assert!(
        !text.contains('\u{1b}'),
        "a control byte reached the terminal: {text:?}"
    );

    let output = common::Invocation::new(&["list", "--json"]).run(&stub);
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(json["artifacts"][0]["url"], common::PUBLIC_URL);
}

#[test]
fn a_directory_without_artifact_json_publishes_as_a_web_bundle() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let site = directory.path().join("demo-site");
    std::fs::create_dir(&site).unwrap();
    std::fs::write(site.join("index.html"), b"<html>hi</html>").unwrap();
    std::fs::write(site.join("app.js"), b"console.log(1)").unwrap();

    let output =
        common::Invocation::new(&["publish", site.to_str().unwrap(), "--directory", "--json"])
            .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let create = stub
        .state()
        .last_exact("POST", "/v1/uploads")
        .unwrap()
        .clone();
    let body = create.json().unwrap();
    assert_eq!(body["manifest"]["kind"], "web");
    assert_eq!(body["manifest"]["entrypoint"], "index.html");
    assert_eq!(body["manifest"]["title"], "demo-site");
}

#[test]
fn list_sends_the_filters() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&[
        "list",
        "--kind",
        "web",
        "--public",
        "--title",
        "BTC chart",
        "--limit",
        "5",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let request = stub.state().last("GET", "/v1/artifacts").unwrap().clone();
    let query = request.query.clone().unwrap_or_default();
    for expected in ["kind=web", "access=public", "q=BTC+chart", "limit=5"] {
        assert!(query.contains(expected), "{query}");
    }

    // Invalid filters fail before any request.
    for bad in [
        vec!["list", "--kind", "program"],
        vec!["list", "--limit", "0"],
        vec!["list", "--public", "--private"],
    ] {
        let before = stub.requests().len();
        let output = common::Invocation::new(&bad).run(&stub);
        assert!(!output.status.success(), "{bad:?}");
        assert_eq!(stub.requests().len(), before, "{bad:?} reached the server");
    }
}

#[test]
fn delete_accepts_several_identifiers_and_checks_them_first() {
    let stub = common::Stub::start();
    let second = "art_00000000000000000000000000000022";
    let output = common::Invocation::new(&[
        "delete",
        common::ARTIFACT_ID,
        second,
        common::ARTIFACT_ID,
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(
        result["deleted"].as_array().unwrap().len(),
        2,
        "repeats are deleted once"
    );
    assert_eq!(stub.state().count("DELETE", "/v1/artifacts/"), 2);

    // A malformed identifier anywhere in the list deletes nothing.
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["delete", common::ARTIFACT_ID, "art_nope"]).run(&stub);
    assert!(!output.status.success());
    assert_eq!(stub.state().count("DELETE", "/v1/artifacts/"), 0);
}

/// A stub that applies `expiresInSeconds` to the default publication reply.
fn expiry_applying_stub() -> common::Stub {
    common::Stub::with_handler(|state, request| {
        let reply = common::default_handler(state, request);
        if !request.path.ends_with("/publication") || request.method != "POST" {
            return reply;
        }
        let mut value: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
        if let Some(seconds) = request
            .json()
            .and_then(|body| body["expiresInSeconds"].as_i64())
        {
            value["expiresAt"] = json!(1_800_000_000 + seconds);
        }
        common::Reply::json(200, &value)
    })
}

#[test]
fn publish_public_sends_the_expiry_and_prints_it() {
    let stub = expiry_applying_stub();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--public",
        "--expires-in",
        "7d",
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["url"], common::PUBLIC_URL);
    assert_eq!(result["expiresAt"], 1_800_604_800);

    let state = stub.state();
    let publish = format!("/v1/artifacts/{}/publication", common::ARTIFACT_ID);
    let sent = state.last_exact("POST", &publish).unwrap();
    assert_eq!(sent.json(), Some(json!({"expiresInSeconds": 604_800})));
    assert_eq!(
        sent.header("content-type").as_deref(),
        Some("application/json")
    );

    let human =
        common::Invocation::new(&["make-public", common::ARTIFACT_ID, "--expires-in", "2h"])
            .run(&stub);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(
        stdout(&human).contains("expiresAt: 2027-01-15T10:00:00Z"),
        "{}",
        stdout(&human)
    );
}

#[test]
fn make_public_without_an_expiry_sends_an_empty_body() {
    let stub = common::Stub::start();
    let output =
        common::Invocation::new(&["make-public", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert!(result.get("expiresAt").is_none());
    let link = format!("/v1/artifacts/{}/publication", common::ARTIFACT_ID);
    assert!(
        stub.state()
            .last_exact("POST", &link)
            .unwrap()
            .body
            .is_empty()
    );
}

#[test]
fn a_server_that_ignores_the_expiry_is_reported_as_a_failure() {
    // The default stub never returns expiresAt.
    let stub = common::Stub::start();
    let output = common::Invocation::new(&[
        "make-public",
        common::ARTIFACT_ID,
        "--expires-in",
        "1h",
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "unavailable");
    assert!(
        stderr(&output).contains("make-private"),
        "{}",
        stderr(&output)
    );
    assert!(!stdout(&output).contains("/p/"));
}

#[test]
fn bad_expiry_flags_are_refused_before_any_request() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();
    let path = file.to_str().unwrap();

    for arguments in [
        vec!["publish", path, "--expires-in", "7d"],
        vec!["publish", path, "--public", "--expires-in", "0d"],
        vec!["publish", path, "--public", "--expires-in", "7"],
        vec!["publish", path, "--public", "--expires-in", "1d12h"],
        vec!["make-public", common::ARTIFACT_ID, "--expires-in", "-1h"],
        vec!["make-private", common::ARTIFACT_ID, "--expires-in", "7d"],
    ] {
        let output = common::Invocation::new(&arguments).run(&stub);
        assert!(!output.status.success(), "{arguments:?}");
    }
    assert!(stub.requests().is_empty(), "{:?}", stub.requests());
}

#[test]
fn an_update_does_not_report_a_link_that_serves_another_version() {
    // The listing names a link (for example a pinned link to an older
    // version), but the committed version itself is private.
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v2</html>").unwrap();

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--update",
        common::ARTIFACT_ID,
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["accessState"], "private");
    assert!(result.get("url").is_none(), "{result}");
}

#[test]
fn a_failed_expiry_on_an_update_reports_the_link_that_already_serves_it() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "POST" && request.path.ends_with("/publication") {
            return common::Reply::envelope(
                413,
                "limit_exceeded",
                "expiresInSeconds exceeds maxPublicationExpirySeconds",
            );
        }
        let reply = common::default_handler(state, request);
        if request.method == "GET"
            && request.path.contains("/versions/")
            && !request.path.contains("/files/")
        {
            let mut value: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
            value["accessState"] = json!("public");
            return common::Reply::json(200, &value);
        }
        reply
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v2</html>").unwrap();

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--update",
        common::ARTIFACT_ID,
        "--public",
        "--expires-in",
        "366d",
    ])
    .run(&stub);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.contains("already serves it"), "{text}");
    assert!(text.contains(common::PUBLIC_URL), "{text}");
    assert!(!text.contains("uploaded privately"), "{text}");
}

#[test]
fn a_failed_check_after_a_failed_update_is_unknown_not_private() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "POST" && request.path.ends_with("/publication") {
            return common::Reply::envelope(413, "limit_exceeded", "expiry too long");
        }
        if request.method == "GET"
            && request.path.contains("/versions/")
            && !request.path.contains("/files/")
        {
            return common::Reply::envelope(403, "forbidden", "read_private required");
        }
        common::default_handler(state, request)
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v2</html>").unwrap();

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--update",
        common::ARTIFACT_ID,
        "--public",
        "--expires-in",
        "366d",
    ])
    .run(&stub);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.contains("could not be checked"), "{text}");
    assert!(!text.contains("uploaded privately"), "{text}");
}

/// The reply of a successful `PUT .../retention` for the stub artifact.
fn scheduled_reply() -> common::Reply {
    common::Reply::json(
        200,
        &json!({"artifactId": common::ARTIFACT_ID, "deleteAfter": 1_800_003_600}),
    )
}

#[test]
fn an_update_schedules_its_deletion_before_uploading() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "PUT" && request.path.ends_with("/retention") {
            return scheduled_reply();
        }
        common::default_handler(state, request)
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v2</html>").unwrap();

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--update",
        common::ARTIFACT_ID,
        "--delete-after",
        "1h",
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["deleteAfter"], 1_800_003_600);

    let requests = stub.requests();
    let position = |method: &str, suffix: &str| {
        requests
            .iter()
            .position(|request| request.method == method && request.path.ends_with(suffix))
            .unwrap_or_else(|| panic!("no {method} {suffix}"))
    };
    let scheduled = position("PUT", "/retention");
    assert!(scheduled < position("POST", "/v1/uploads"));
    assert_eq!(
        requests[scheduled].json(),
        Some(json!({"deleteInSeconds": 3_600}))
    );
}

#[test]
fn a_new_artifact_schedules_its_deletion_after_commit_and_before_any_link() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "PUT" && request.path.ends_with("/retention") {
            return scheduled_reply();
        }
        let reply = common::default_handler(state, request);
        if request.method == "POST" && request.path.ends_with("/publication") {
            // --temporary asks for an expiry; a correct server reports it.
            let mut value: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
            value["expiresAt"] = json!(1_800_003_600);
            return common::Reply::json(200, &value);
        }
        reply
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--temporary",
        "1h",
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = stub.requests();
    let position = |method: &str, suffix: &str| {
        requests
            .iter()
            .position(|request| request.method == method && request.path.ends_with(suffix))
            .unwrap_or_else(|| panic!("no {method} {suffix}"))
    };
    let scheduled = position("PUT", "/retention");
    assert!(position("POST", "/finalize") < scheduled);
    assert!(scheduled < position("POST", "/publication"));
}

/// An artifact the stub never creates: the live artifact of a trial.
const LIVE_ARTIFACT_ID: &str = "art_00000000000000000000000000000099";

/// A stub that schedules deletions and reports a requested link expiry.
fn trial_stub() -> common::Stub {
    common::Stub::with_handler(|state, request| {
        if request.method == "PUT" && request.path.ends_with("/retention") {
            return scheduled_reply();
        }
        let reply = common::default_handler(state, request);
        if request.method == "POST" && request.path.ends_with("/publication") {
            let mut value: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
            value["expiresAt"] = json!(1_800_003_600);
            return common::Reply::json(200, &value);
        }
        reply
    })
}

#[test]
fn a_trial_publishes_a_separate_temporary_copy_and_never_names_the_live_artifact() {
    let stub = trial_stub();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v2</html>").unwrap();

    // The real command, with --trial added: the flags of the real publish are
    // accepted and not applied.
    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--public",
        "--update",
        LIVE_ARTIFACT_ID,
        "--expires-in",
        "30d",
        "--delete-after",
        "60d",
        "--trial",
        "1h",
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["trial"], true);
    assert_eq!(result["trialOf"], LIVE_ARTIFACT_ID);
    assert_eq!(result["artifactId"], common::ARTIFACT_ID);
    assert_eq!(result["accessState"], "public");
    assert_eq!(result["url"], common::PUBLIC_URL);
    assert_eq!(result["expiresAt"], 1_800_003_600);
    assert_eq!(result["deleteAfter"], 1_800_003_600);
    let notes = stderr(&output);
    assert!(
        notes.contains("--update, --expires-in, --delete-after were not applied"),
        "{notes}"
    );

    let requests = stub.requests();
    for request in &requests {
        let body = request
            .json()
            .map(|body| body.to_string())
            .unwrap_or_default();
        assert!(
            !request.path.contains(LIVE_ARTIFACT_ID) && !body.contains(LIVE_ARTIFACT_ID),
            "{} {} names the live artifact",
            request.method,
            request.path
        );
    }
    let position = |method: &str, suffix: &str| {
        requests
            .iter()
            .position(|request| request.method == method && request.path.ends_with(suffix))
            .unwrap_or_else(|| panic!("no {method} {suffix}"))
    };
    // As for --temporary: scheduled after the commit and before the link.
    let scheduled = position("PUT", "/retention");
    assert!(position("POST", "/finalize") < scheduled);
    assert!(scheduled < position("POST", "/publication"));
    assert_eq!(
        requests[scheduled].json(),
        Some(json!({"deleteInSeconds": 3_600}))
    );
    assert_eq!(
        requests[position("POST", "/publication")].json(),
        Some(json!({"expiresInSeconds": 3_600}))
    );
    let create = requests[position("POST", "/v1/uploads")].json().unwrap();
    assert!(create.get("artifactId").is_none(), "{create}");
}

#[test]
fn a_trial_without_other_flags_is_public_and_says_how_to_go_live() {
    let stub = trial_stub();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v1</html>").unwrap();
    let output =
        common::Invocation::new(&["publish", file.to_str().unwrap(), "--trial", "1h"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("accessState: public"), "{text}");
    assert!(
        text.contains("trial: a separate copy. To go live, run the command again without --trial"),
        "{text}"
    );
    assert!(
        !stderr(&output).contains("not applied"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_trial_accepts_an_expiry_without_public_and_reports_no_trial_of() {
    let stub = trial_stub();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v1</html>").unwrap();
    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--expires-in",
        "7d",
        "--trial",
        "1h",
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["trial"], true);
    assert!(result.get("trialOf").is_none(), "{result}");
    assert_eq!(result["expiresAt"], 1_800_003_600);
    assert!(
        stderr(&output).contains("--expires-in was not applied"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_trial_note_about_unused_flags_waits_for_the_local_checks() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing.html");
    let output = common::Invocation::new(&[
        "publish",
        missing.to_str().unwrap(),
        "--update",
        LIVE_ARTIFACT_ID,
        "--trial",
        "1h",
    ])
    .run(&stub);
    assert_ne!(exit_code(&output), 0);
    assert!(
        !stderr(&output).contains("not applied"),
        "{}",
        stderr(&output)
    );
    assert!(stub.requests().is_empty());
}

#[test]
fn a_trial_refuses_flags_it_cannot_combine_with_and_a_bad_update_identifier() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v1</html>").unwrap();
    let path = file.to_str().unwrap();
    for extra in [
        &["--temporary", "1h"][..],
        &["--share"],
        // A trial copy is always public: a stated visibility repeats or
        // contradicts it.
        &["--visibility", "private"],
        &["--visibility", "public"],
        &["--visibility", "link"],
    ] {
        let mut args = vec!["publish", path, "--trial", "1h", "--json"];
        args.extend_from_slice(extra);
        let output = common::Invocation::new(&args).run(&stub);
        assert_eq!(exit_code(&output), 2, "{extra:?}: {}", stderr(&output));
    }
    // The identifier is still checked, so a typo is not hidden by the trial.
    let output = common::Invocation::new(&[
        "publish", path, "--trial", "1h", "--update", "art_typo", "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let output = common::Invocation::new(&["publish", path, "--trial", "0h", "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 2, "{}", stderr(&output));
    assert!(stub.requests().is_empty());
}

#[test]
fn a_failed_schedule_request_reports_the_schedule_actually_in_force() {
    // The server applied the schedule, but the client saw an error.
    for (artifact_reply, expected) in [
        (
            Some(json!({
                "artifactId": common::ARTIFACT_ID, "title": "t", "kind": "web",
                "state": "active", "accessState": "private",
                "createdAt": 1_800_000_000, "versionCount": 1,
                "deleteAfter": 1_800_003_600
            })),
            "its deletion is scheduled for 2027-01-15T09:00:00Z",
        ),
        (
            None,
            "whether its deletion is scheduled could not be checked",
        ),
    ] {
        let stub = common::Stub::with_handler(move |state, request| {
            if request.method == "PUT" && request.path.ends_with("/retention") {
                return common::Reply::envelope(503, "unavailable", "lost");
            }
            if request.method == "GET"
                && request.path == format!("/v1/artifacts/{}", common::ARTIFACT_ID)
            {
                return match &artifact_reply {
                    Some(value) => common::Reply::json(200, value),
                    None => common::Reply::envelope(503, "unavailable", "down"),
                };
            }
            common::default_handler(state, request)
        });
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("index.html");
        std::fs::write(&file, b"<html>report</html>").unwrap();
        let output =
            common::Invocation::new(&["publish", file.to_str().unwrap(), "--delete-after", "1h"])
                .run(&stub);
        assert!(!output.status.success());
        let text = stderr(&output);
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains("is not scheduled"), "{text}");
        assert_eq!(stub.state().count("POST", "/v1/artifacts/"), 0, "no link");
    }
}

#[test]
fn an_update_that_cannot_read_the_schedule_reports_it_as_unknown() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "GET"
            && request.path == format!("/v1/artifacts/{}", common::ARTIFACT_ID)
        {
            return common::Reply::envelope(403, "forbidden", "read_private required");
        }
        common::default_handler(state, request)
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>v2</html>").unwrap();
    let args = [
        "publish",
        file.to_str().unwrap(),
        "--update",
        common::ARTIFACT_ID,
    ];

    let mut json_args = args.to_vec();
    json_args.push("--json");
    let output = common::Invocation::new(&json_args).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["deleteAfterUnknown"], true, "{result}");
    assert!(result.get("deleteAfter").is_none(), "{result}");

    let human = common::Invocation::new(&args).run(&stub);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(
        stdout(&human).contains("deleteAfter: unknown"),
        "{}",
        stdout(&human)
    );
}

// ---- link previews: --description, --preview-image, previewImageUrl ----

/// The PNG signature followed by filler.
fn png_bytes(extra: usize) -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.resize(8 + extra, 0);
    bytes
}

/// A directory with `index.html` and a preview image candidate `card.png`.
fn preview_directory(card: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("dist");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("index.html"), b"<html>p</html>").unwrap();
    std::fs::write(root.join("card.png"), card).unwrap();
    (directory, root)
}

fn publish_dir(
    root: &std::path::Path,
    extra: &[&str],
    stub: &common::Stub,
) -> std::process::Output {
    let mut args = vec!["publish", root.to_str().unwrap(), "--directory", "--json"];
    args.extend_from_slice(extra);
    common::Invocation::new(&args).run(stub)
}

/// The error envelope, which is the last stderr line; notes may precede it.
fn last_envelope(output: &std::process::Output) -> serde_json::Value {
    let text = stderr(output);
    let line = text.lines().last().unwrap_or_default();
    serde_json::from_str(line).unwrap_or_else(|_| panic!("no envelope in: {text}"))
}

fn assert_local_refusal(output: &std::process::Output, code: &str, stub: &common::Stub) {
    assert_eq!(exit_code(output), 4, "{}", stderr(output));
    assert_eq!(
        last_envelope(output)["error"]["code"],
        code,
        "{}",
        stderr(output)
    );
    assert_eq!(
        stub.requests().len(),
        0,
        "a refused publish reached the server"
    );
}

#[test]
fn description_and_preview_image_reach_the_manifest() {
    let stub = common::Stub::start();
    let (_directory, root) = preview_directory(&png_bytes(16));
    let output = publish_dir(
        &root,
        &[
            "--description",
            "A short summary",
            "--preview-image",
            "card.png",
        ],
        &stub,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let state = stub.state();
    let body = state
        .last_exact("POST", "/v1/uploads")
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(body["manifest"]["description"], "A short summary");
    assert_eq!(body["manifest"]["previewImage"], "card.png");
    assert!(!stderr(&output).contains("1 MiB"), "{}", stderr(&output));
}

#[test]
fn a_manifest_without_the_new_flags_omits_the_new_members() {
    let stub = common::Stub::start();
    let (_directory, root) = preview_directory(&png_bytes(16));
    let output = publish_dir(&root, &[], &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let body = stub
        .state()
        .last_exact("POST", "/v1/uploads")
        .unwrap()
        .json()
        .unwrap();
    assert!(body["manifest"].get("description").is_none());
    assert!(body["manifest"].get("previewImage").is_none());
}

#[test]
fn a_single_png_can_be_its_own_preview_image() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("pic.png");
    std::fs::write(&file, png_bytes(16)).unwrap();
    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--preview-image",
        "pic.png",
        "--description",
        "d",
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let body = stub
        .state()
        .last_exact("POST", "/v1/uploads")
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(body["manifest"]["previewImage"], "pic.png");
}

#[test]
fn bad_descriptions_fail_locally_like_bad_titles() {
    let long = "x".repeat(301);
    for description in ["", "line\nbreak", "tab\there", "bell\u{7}", long.as_str()] {
        let stub = common::Stub::start();
        let (_directory, root) = preview_directory(&png_bytes(16));
        let output = publish_dir(&root, &["--description", description], &stub);
        let expected = if description.len() == 301 {
            "limit_exceeded"
        } else {
            "invalid_manifest"
        };
        assert_local_refusal(&output, expected, &stub);
        assert!(
            !stderr(&output).contains("xxxxxxxx"),
            "the value was echoed: {}",
            stderr(&output)
        );
    }
    // The equivalent bad titles use the same codes and exit status.
    for (title, expected) in [
        ("", "invalid_manifest"),
        (&"x".repeat(301)[..], "limit_exceeded"),
    ] {
        let stub = common::Stub::start();
        let (_directory, root) = preview_directory(&png_bytes(16));
        let output = publish_dir(&root, &["--title", title], &stub);
        assert_local_refusal(&output, expected, &stub);
    }
    // 300 characters is accepted.
    let stub = common::Stub::start();
    let (_directory, root) = preview_directory(&png_bytes(16));
    let output = publish_dir(&root, &["--description", &"x".repeat(300)], &stub);
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn bad_preview_image_paths_fail_locally() {
    for (path, code) in [
        ("missing.png", "invalid_manifest"),
        ("../card.png", "invalid_path"),
        ("/card.png", "invalid_path"),
        ("a//card.png", "invalid_path"),
        ("./card.png", "invalid_path"),
        ("CARD.PNG", "invalid_manifest"),
    ] {
        let stub = common::Stub::start();
        let (_directory, root) = preview_directory(&png_bytes(16));
        let output = publish_dir(&root, &["--preview-image", path], &stub);
        assert_eq!(exit_code(&output), 4, "{path}: {}", stderr(&output));
        assert_eq!(
            envelope(&output)["error"]["code"],
            code,
            "{path}: {}",
            stderr(&output)
        );
        assert_eq!(stub.requests().len(), 0, "{path}");
    }
}

#[test]
fn a_preview_image_is_refused_for_a_file_artifact() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("data.bin");
    std::fs::write(&file, png_bytes(16)).unwrap();
    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--preview-image",
        "data.bin",
        "--json",
    ])
    .run(&stub);
    assert_local_refusal(&output, "invalid_manifest", &stub);

    // A directory with no index.html is kind file as well.
    let (_directory, root) = preview_directory(&png_bytes(16));
    std::fs::remove_file(root.join("index.html")).unwrap();
    let output = publish_dir(&root, &["--preview-image", "card.png"], &stub);
    assert_local_refusal(&output, "invalid_manifest", &stub);
}

#[test]
fn a_preview_image_that_is_not_png_or_jpeg_fails_locally() {
    let cases: [(&str, &[u8]); 5] = [
        ("gif", b"GIF89a\x01\x00\x01\x00"),
        ("svg", b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
        ("html", b"<html><body>x</body></html>"),
        ("two", &[0xFF, 0xD8]),
        ("short png", &[0x89, b'P', b'N', b'G']),
    ];
    for (name, bytes) in cases {
        let stub = common::Stub::start();
        let (_directory, root) = preview_directory(bytes);
        let output = publish_dir(&root, &["--preview-image", "card.png"], &stub);
        assert_local_refusal(&output, "invalid_manifest", &stub);
        assert!(!stderr(&output).contains(root.to_str().unwrap()), "{name}");
    }
    // An empty file is refused at selection, before the signature check.
    let stub = common::Stub::start();
    let (_directory, root) = preview_directory(b"");
    let output = publish_dir(&root, &["--preview-image", "card.png"], &stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn a_symlinked_preview_image_is_refused_by_selection() {
    let stub = common::Stub::start();
    let (directory, root) = preview_directory(&png_bytes(16));
    std::fs::remove_file(root.join("card.png")).unwrap();
    let outside = directory.path().join("outside.png");
    std::fs::write(&outside, png_bytes(16)).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("card.png")).unwrap();
    let output = publish_dir(&root, &["--preview-image", "card.png"], &stub);
    assert_local_refusal(&output, "invalid_path", &stub);
}

#[test]
fn png_and_jpeg_signatures_pass() {
    for bytes in [png_bytes(16), vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J']] {
        let stub = common::Stub::start();
        let (_directory, root) = preview_directory(&bytes);
        let output = publish_dir(&root, &["--preview-image", "card.png"], &stub);
        assert!(output.status.success(), "{}", stderr(&output));
    }
}

#[test]
fn a_preview_image_over_one_mebibyte_publishes_with_a_note() {
    let stub = common::Stub::start();
    let (_directory, root) = preview_directory(&png_bytes(1024 * 1024));
    let output = publish_dir(&root, &["--preview-image", "card.png"], &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("1 MiB"), "{}", stderr(&output));
    assert!(!stderr(&output).contains(root.to_str().unwrap()));
    // Exactly 1 MiB earns no note.
    let stub = common::Stub::start();
    let (_directory, root) = preview_directory(&png_bytes(1024 * 1024 - 8));
    let output = publish_dir(&root, &["--preview-image", "card.png"], &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!stderr(&output).contains("1 MiB"), "{}", stderr(&output));
}

#[test]
fn the_new_flags_conflict_with_a_supplied_manifest_like_title() {
    let document = br#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html"}"#;
    for flag in [
        ["--title", "x"],
        ["--description", "x"],
        ["--preview-image", "card.png"],
    ] {
        // artifact.json in the root.
        let stub = common::Stub::start();
        let (_directory, root) = preview_directory(&png_bytes(16));
        std::fs::write(root.join("artifact.json"), document).unwrap();
        let output = publish_dir(&root, &flag, &stub);
        assert_local_refusal(&output, "invalid_request", &stub);
        assert!(!stderr(&output).contains("card.png"), "{}", stderr(&output));

        // --manifest.
        let stub = common::Stub::start();
        let (directory, root) = preview_directory(&png_bytes(16));
        let manifest = directory.path().join("m.json");
        std::fs::write(&manifest, document).unwrap();
        let mut extra = vec!["--manifest", manifest.to_str().unwrap()];
        extra.extend_from_slice(&flag);
        let output = publish_dir(&root, &extra, &stub);
        assert_local_refusal(&output, "invalid_request", &stub);
    }
}

#[test]
fn a_supplied_manifest_naming_a_preview_image_gets_the_signature_check() {
    let manifest = |image: &str| {
        format!(
            r#"{{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html","description":"d","previewImage":"{image}"}}"#
        )
    };
    // Good image.
    let stub = common::Stub::start();
    let (_directory, root) = preview_directory(&png_bytes(16));
    std::fs::write(root.join("artifact.json"), manifest("card.png")).unwrap();
    let output = publish_dir(&root, &[], &stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let body = stub
        .state()
        .last_exact("POST", "/v1/uploads")
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(body["manifest"]["previewImage"], "card.png");
    assert_eq!(body["manifest"]["description"], "d");

    // GIF content named by artifact.json.
    let stub = common::Stub::start();
    let (_directory, root) = preview_directory(b"GIF89a\x01\x00");
    std::fs::write(root.join("artifact.json"), manifest("card.png")).unwrap();
    let output = publish_dir(&root, &[], &stub);
    assert_local_refusal(&output, "invalid_manifest", &stub);

    // Same through --manifest, with a path outside the selection.
    let stub = common::Stub::start();
    let (directory, root) = preview_directory(&png_bytes(16));
    let path = directory.path().join("m.json");
    std::fs::write(&path, manifest("nope.png")).unwrap();
    let output = publish_dir(&root, &["--manifest", path.to_str().unwrap()], &stub);
    assert_local_refusal(&output, "invalid_manifest", &stub);
}

#[test]
fn help_lists_both_flags_and_usage_errors_do_not_echo_their_values() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["publish", "--help"]).run(&stub);
    assert!(output.status.success());
    let help = stdout(&output);
    assert!(help.contains("--description"), "{help}");
    assert!(help.contains("--preview-image"), "{help}");

    let output = common::Invocation::new(&[
        "publish",
        "x",
        "--description",
        "secret-description-value",
        "--preview-image",
        "secret/path-value.png",
        "--bogus",
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 2);
    let text = stderr(&output);
    assert!(!text.contains("secret"), "{text}");
    // A missing value is a usage error that does not echo the other value.
    let output = common::Invocation::new(&[
        "publish",
        "x",
        "--description",
        "secret-description-value",
        "--preview-image",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 2);
    assert!(!stderr(&output).contains("secret"), "{}", stderr(&output));
    assert_eq!(stub.requests().len(), 0);
}

/// A stub whose publication replies carry `previewImageUrl` (or none).
fn preview_url_stub(preview: Option<&'static str>) -> common::Stub {
    common::Stub::with_handler(move |state, request| {
        let reply = common::default_handler(state, request);
        if request.method == "POST" && request.path.ends_with("/publication") {
            let mut value: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
            if let Some(url) = preview {
                value["previewImageUrl"] = json!(url);
            }
            return common::Reply::json(200, &value);
        }
        reply
    })
}

const GOOD_PREVIEW_URL: &str =
    "https://share.example.com/og/pub_00000000000000000000000000000014.png";

#[test]
fn preview_image_url_is_reported_by_publish_and_make_public() {
    let stub = preview_url_stub(Some(GOOD_PREVIEW_URL));
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>r</html>").unwrap();
    let path = file.to_str().unwrap();

    let output = common::Invocation::new(&["publish", path, "--public", "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["previewImageUrl"], GOOD_PREVIEW_URL);
    assert_eq!(result["url"], common::PUBLIC_URL);

    let output = common::Invocation::new(&["publish", path, "--public"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains(&format!("previewImageUrl: {GOOD_PREVIEW_URL}")),
        "{}",
        stdout(&output)
    );

    let output =
        common::Invocation::new(&["make-public", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["previewImageUrl"], GOOD_PREVIEW_URL);
    let output = common::Invocation::new(&["make-public", common::ARTIFACT_ID]).run(&stub);
    assert!(
        stdout(&output).contains("previewImageUrl: "),
        "{}",
        stdout(&output)
    );
    // Pinned link.
    let output = common::Invocation::new(&[
        "make-public",
        common::ARTIFACT_ID,
        "--version",
        common::VERSION_ID,
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["previewImageUrl"], GOOD_PREVIEW_URL);
}

#[test]
fn a_bad_preview_image_url_is_omitted_with_a_note_and_the_command_succeeds() {
    for bad in [
        "http://example.com/x.png",
        "https://user@host.example.com/x.png",
        "javascript:alert(1)",
        "not a url",
    ] {
        let stub = preview_url_stub(Some(bad));
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("index.html");
        std::fs::write(&file, b"<html>r</html>").unwrap();
        for args in [
            vec!["publish", file.to_str().unwrap(), "--public", "--json"],
            vec!["make-public", common::ARTIFACT_ID, "--json"],
        ] {
            let output = common::Invocation::new(&args).run(&stub);
            assert!(output.status.success(), "{bad}: {}", stderr(&output));
            let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
            assert!(result.get("previewImageUrl").is_none(), "{bad}: {result}");
            assert_eq!(result["url"], common::PUBLIC_URL);
            let notes = stderr(&output);
            assert!(notes.contains("previewImageUrl"), "{bad}: {notes}");
            assert!(!notes.contains(bad), "{bad}: {notes}");
            assert!(!notes.contains("alert"), "{bad}: {notes}");
            assert!(!stdout(&output).contains(bad), "{bad}");
        }
    }
}

#[test]
fn an_old_server_response_without_the_field_still_parses() {
    let stub = preview_url_stub(None);
    let output =
        common::Invocation::new(&["make-public", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert!(result.get("previewImageUrl").is_none());
    assert!(
        !stderr(&output).contains("previewImageUrl"),
        "{}",
        stderr(&output)
    );
    let output = common::Invocation::new(&["make-public", common::ARTIFACT_ID]).run(&stub);
    assert!(!stdout(&output).contains("previewImageUrl"));
}

/// A `file` bundle of `count` small files with distinct content, in a
/// directory of its own. Bundle paths sort in declaration order.
fn many_files(count: usize) -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("bundle");
    std::fs::create_dir_all(&root).unwrap();
    for index in 0..count {
        std::fs::write(
            root.join(format!("part-{index:03}.txt")),
            format!("content of part {index}\n"),
        )
        .unwrap();
    }
    (directory, root)
}

/// The file identifier the stub assigns to the declared file at `index`.
fn stub_file_id(index: usize) -> String {
    format!("fl_{:032x}", index + 1)
}

/// Asserts that every one of `count` files was sent exactly once with its own
/// bytes, and that finalization came after the last transfer.
fn assert_each_file_sent_once_then_finalized(state: &common::StubState, count: usize) {
    let transfers: Vec<(usize, &common::Recorded)> = state
        .requests
        .iter()
        .enumerate()
        .filter(|(_, request)| request.method == "PUT")
        .collect();
    assert_eq!(
        transfers.len(),
        count,
        "a file was sent twice or not at all"
    );
    for index in 0..count {
        let path = format!(
            "/v1/uploads/{}/files/{}",
            common::UPLOAD_ID,
            stub_file_id(index)
        );
        assert_eq!(state.count_exact("PUT", &path), 1, "{path}");
        assert_eq!(
            state.last_exact("PUT", &path).unwrap().body,
            format!("content of part {index}\n").as_bytes(),
            "{path} carried another file's bytes"
        );
    }
    let finalize = format!("/v1/uploads/{}/finalize", common::UPLOAD_ID);
    assert_eq!(state.count_exact("POST", &finalize), 1);
    let finalized_at = state
        .requests
        .iter()
        .position(|request| request.method == "POST" && request.path == finalize)
        .unwrap();
    let last_transfer = transfers.last().unwrap().0;
    assert!(
        finalized_at > last_transfer,
        "finalize was sent before every transfer was answered"
    );
}

#[test]
fn files_are_sent_concurrently_each_once_and_finalized_after_the_last() {
    // The delay holds each transfer open long enough for the next ones to
    // start, so overlap is observed rather than assumed.
    let stub = common::Stub::with_transfer_delay(
        std::time::Duration::from_millis(100),
        common::default_handler,
    );
    let (_directory, root) = many_files(20);
    let output = common::Invocation::new(&[
        "publish",
        root.to_str().unwrap(),
        "--directory",
        "--kind",
        "file",
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let state = stub.state();
    assert_each_file_sent_once_then_finalized(&state, 20);
    assert!(
        state.max_transfers_in_flight > 1,
        "the default sent one file at a time"
    );
    assert!(
        state.max_transfers_in_flight <= 8,
        "more transfers than the default were in flight: {}",
        state.max_transfers_in_flight
    );

    // The flag lowers the bound.
    let stub = common::Stub::with_transfer_delay(
        std::time::Duration::from_millis(50),
        common::default_handler,
    );
    let output = common::Invocation::new(&[
        "publish",
        root.to_str().unwrap(),
        "--directory",
        "--kind",
        "file",
        "--transfers",
        "3",
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let state = stub.state();
    assert_each_file_sent_once_then_finalized(&state, 20);
    assert!(
        (2..=3).contains(&state.max_transfers_in_flight),
        "--transfers 3 allowed {} transfers at once",
        state.max_transfers_in_flight
    );
}

#[test]
fn one_transfer_at_a_time_sends_the_files_in_declaration_order() {
    let (_directory, root) = many_files(6);
    for (flag, variable) in [(Some("1"), None), (None, Some("1"))] {
        let stub = common::Stub::with_transfer_delay(
            std::time::Duration::from_millis(20),
            common::default_handler,
        );
        let mut args = vec![
            "publish",
            root.to_str().unwrap(),
            "--directory",
            "--kind",
            "file",
            "--json",
        ];
        if let Some(value) = flag {
            args.extend(["--transfers", value]);
        }
        let mut invocation = common::Invocation::new(&args);
        if let Some(value) = variable {
            invocation = invocation.env("ETALINK_TRANSFERS", value);
        }
        let output = invocation.run(&stub);
        assert!(output.status.success(), "{}", stderr(&output));
        let state = stub.state();
        assert_each_file_sent_once_then_finalized(&state, 6);
        assert_eq!(state.max_transfers_in_flight, 1, "{flag:?} {variable:?}");
        let order: Vec<String> = state
            .requests
            .iter()
            .filter(|request| request.method == "PUT")
            .map(|request| request.path.rsplit('/').next().unwrap().to_owned())
            .collect();
        let declared: Vec<String> = (0..6).map(stub_file_id).collect();
        assert_eq!(order, declared, "{flag:?} {variable:?}");
    }
}

#[test]
fn one_failed_transfer_among_concurrent_ones_means_no_finalize() {
    let (_directory, root) = many_files(20);
    let failing = format!(
        "/v1/uploads/{}/files/{}",
        common::UPLOAD_ID,
        stub_file_id(4)
    );
    let refused = failing.clone();
    let stub = common::Stub::with_transfer_delay(
        std::time::Duration::from_millis(20),
        move |state, request| {
            if request.method == "PUT" && request.path == refused {
                return common::Reply::failure("unavailable", "storage is unavailable");
            }
            common::default_handler(state, request)
        },
    );
    let output = common::Invocation::new(&[
        "publish",
        root.to_str().unwrap(),
        "--directory",
        "--kind",
        "file",
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "unavailable");
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    let state = stub.state();
    assert_eq!(
        state.count("POST", "/v1/uploads/"),
        0,
        "the upload was finalized after a failed transfer"
    );
    // No automatic retry, and no file sent twice.
    assert_eq!(state.count_exact("PUT", &failing), 1);
    for index in 0..20 {
        let path = format!(
            "/v1/uploads/{}/files/{}",
            common::UPLOAD_ID,
            stub_file_id(index)
        );
        assert!(
            state.count_exact("PUT", &path) <= 1,
            "{path} was sent twice"
        );
    }

    // A local failure in one transfer stops the publish the same way: the
    // stored digest disagrees with the bytes sent for one file.
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "PUT" && request.path.ends_with(&stub_file_id(7)) {
            return common::Reply::json(
                200,
                &json!({
                    "fileId": stub_file_id(7),
                    "path": "part-007.txt",
                    "sizeBytes": request.body.len(),
                    "sha256": format!("sha256:{}", "0".repeat(64)),
                    "storedAt": 1_800_000_050,
                }),
            );
        }
        common::default_handler(state, request)
    });
    let output = common::Invocation::new(&[
        "publish",
        root.to_str().unwrap(),
        "--directory",
        "--kind",
        "file",
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "unavailable");
    assert_eq!(stub.state().count("POST", "/v1/uploads/"), 0);
}

#[test]
fn an_unusable_transfer_count_is_a_usage_error_before_any_request() {
    let stub = common::Stub::start();
    let (_directory, root) = many_files(2);
    let base = ["publish", root.to_str().unwrap(), "--directory", "--json"];
    for value in ["0", "17", "-1", "eight", ""] {
        let mut args = base.to_vec();
        args.extend(["--transfers", value]);
        let output = common::Invocation::new(&args).run(&stub);
        assert_eq!(exit_code(&output), 2, "{value:?}: {}", stderr(&output));
        let output = common::Invocation::new(&base)
            .env("ETALINK_TRANSFERS", value)
            .run(&stub);
        assert_eq!(exit_code(&output), 2, "{value:?}: {}", stderr(&output));
        assert!(
            !stderr(&output).contains("eight"),
            "the usage error echoed the value: {}",
            stderr(&output)
        );
    }
    assert!(
        stub.requests().is_empty(),
        "a usage error reached the server"
    );
}

/// A stub whose first file transfer is refused, and that answers the request
/// that abandons an upload with `release`.
fn refusing_stub(release: common::Reply) -> common::Stub {
    common::Stub::with_handler(move |state, request| {
        if request.method == "PUT" {
            return common::Reply::failure("unavailable", "storage is unavailable");
        }
        if request.method == "DELETE" && request.path.starts_with("/v1/uploads/") {
            return release.clone();
        }
        common::default_handler(state, request)
    })
}

#[test]
fn a_failed_upload_is_released_and_the_first_failure_is_what_is_reported() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();
    // A server that releases it, an older server without the request, one
    // that refuses it, and one that fails: the outcome is the same.
    for release in [
        common::Reply::bytes(204, "text/plain", Vec::new()),
        common::Reply::bytes(405, "text/plain", Vec::new()),
        common::Reply::failure(
            "conflict",
            "a committed version exists for this reservation",
        ),
        common::Reply::failure("internal", "internal error"),
    ] {
        let status = release.status;
        let stub = refusing_stub(release);
        let output =
            common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"]).run(&stub);
        assert_eq!(exit_code(&output), 4, "{status}: {}", stderr(&output));
        let failure = envelope(&output);
        assert_eq!(failure["error"]["code"], "unavailable", "{status}");
        assert_eq!(
            failure["error"]["message"], "storage is unavailable",
            "{status}"
        );
        assert!(stdout(&output).is_empty(), "{status}");
        let state = stub.state();
        assert_eq!(state.count("DELETE", "/v1/uploads/"), 1, "{status}");
        assert_eq!(
            state.count("POST", "/v1/uploads/"),
            0,
            "{status}: finalized"
        );
    }
}

#[test]
fn a_publish_that_succeeds_or_fails_before_its_reservation_releases_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();

    let stub = common::Stub::start();
    let output = common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stub.state().count("DELETE", "/"), 0);

    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "POST" && request.path == "/v1/uploads" {
            return common::Reply::failure("limit_exceeded", "too many concurrent uploads");
        }
        common::default_handler(state, request)
    });
    let output = common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "limit_exceeded");
    assert_eq!(stub.state().count("DELETE", "/"), 0);
}

/// Sends `signal` to a running CLI and returns its output.
fn signalled(child: std::process::Child, signal: &str) -> std::process::Output {
    let status = std::process::Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(child.id().to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} failed");
    child.wait_with_output().expect("wait for etalink")
}

#[test]
fn a_signal_during_the_upload_releases_the_reservation_and_stops_the_command() {
    for (signal, code) in [("TERM", 143), ("INT", 130)] {
        // Every transfer stays open far longer than the test waits, so the
        // signal always arrives while files are in flight.
        let stub = common::Stub::with_transfer_delay(
            std::time::Duration::from_secs(30),
            common::default_handler,
        );
        let (_directory, root) = many_files(4);
        let child = common::Invocation::new(&[
            "publish",
            root.to_str().unwrap(),
            "--directory",
            "--kind",
            "file",
            "--json",
        ])
        .spawn(&stub);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while stub.state().transfers_in_flight == 0 {
            assert!(std::time::Instant::now() < deadline, "no transfer started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let output = signalled(child, signal);
        assert_eq!(exit_code(&output), code, "{signal}: {}", stderr(&output));
        assert!(stdout(&output).is_empty(), "{signal}");
        assert_eq!(
            stderr(&output).trim_end(),
            "etalink: interrupted; nothing was published, and the unfinished upload was released",
            "{signal}"
        );
        let state = stub.state();
        assert_eq!(state.count("DELETE", "/v1/uploads/"), 1, "{signal}");
        assert_eq!(
            state.count("POST", "/v1/uploads/"),
            0,
            "{signal}: finalized"
        );
    }
}

#[test]
fn a_signal_before_the_reservation_is_answered_still_releases_it() {
    // The first reservation request is answered far too late; the stub has
    // made the reservation by then, as a server whose answer was lost has.
    let seen = std::sync::atomic::AtomicUsize::new(0);
    let stub = common::Stub::with_handler(move |state, request| {
        let reply = common::default_handler(state, request);
        if request.method == "POST"
            && request.path == "/v1/uploads"
            && seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        {
            return reply.after(std::time::Duration::from_secs(30));
        }
        reply
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();
    let child =
        common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"]).spawn(&stub);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while stub.state().count_exact("POST", "/v1/uploads") == 0 {
        assert!(std::time::Instant::now() < deadline, "nothing was reserved");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let output = signalled(child, "TERM");
    assert_eq!(exit_code(&output), 143, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("the unfinished upload was released"),
        "{}",
        stderr(&output)
    );
    // The same key asked for the reservation again, to learn its identifier.
    let requests = stub.requests();
    let keys: Vec<Option<String>> = requests
        .iter()
        .filter(|request| request.method == "POST" && request.path == "/v1/uploads")
        .map(|request| request.header("idempotency-key"))
        .collect();
    assert_eq!(keys.len(), 2, "{requests:?}");
    assert!(keys[0].is_some() && keys[0] == keys[1], "{keys:?}");
    let state = stub.state();
    assert_eq!(state.count("DELETE", "/v1/uploads/"), 1);
    assert_eq!(state.count("PUT", "/v1/uploads/"), 0);
}

#[test]
fn a_signal_after_the_upload_still_stops_the_command() {
    // The link request never answers in time, so the command is waiting on it
    // when the signal arrives. The version is committed; nothing is released.
    let stub = common::Stub::with_handler(|state, request| {
        let reply = common::default_handler(state, request);
        if request.method == "POST" && request.path.ends_with("/publication") {
            return reply.after(std::time::Duration::from_secs(30));
        }
        reply
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html>report</html>").unwrap();
    let child = common::Invocation::new(&["publish", file.to_str().unwrap(), "--public", "--json"])
        .spawn(&stub);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while stub.state().count("POST", "/v1/artifacts/") == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "no link was requested"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let output = signalled(child, "TERM");
    assert_eq!(exit_code(&output), 143, "{}", stderr(&output));
    assert_eq!(stub.state().count("DELETE", "/v1/uploads/"), 0);
}
