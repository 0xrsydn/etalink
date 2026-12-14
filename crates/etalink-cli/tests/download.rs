//! `download` tests against a disposable stub server.
//!
//! The stub serves an inventory and the exact bytes; the tests check the
//! destination rules, the length and digest verification, and that a failed
//! transfer leaves neither a destination file nor a temporary file behind.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{envelope, exit_code, stderr, stdout};
use sha2::{Digest, Sha256};

/// A single-file inventory entry.
fn entry(path: &str, body: &[u8]) -> common::InventoryFile {
    common::InventoryFile::new(
        "fl_00000000000000000000000000000021",
        path,
        body,
        "application/octet-stream",
    )
}

/// Every file in a directory, sorted, as names.
fn names(directory: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .expect("failed to read the directory")
        .map(|entry| {
            entry
                .expect("failed to read a directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn a_single_file_version_is_written_to_the_output_path() {
    let stub = common::Stub::start();
    let body = b"<html>downloaded</html>";
    stub.set_inventory(vec![entry("index.html", body)]);
    let directory = tempfile::tempdir().unwrap();
    let output_path = directory.path().join("saved.html");

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        output_path.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(std::fs::read(&output_path).unwrap(), body);
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["artifactId"], common::ARTIFACT_ID);
    assert_eq!(result["versionId"], common::VERSION_ID);
    assert_eq!(result["fileCount"], 1);
    assert_eq!(result["bytesWritten"], body.len());
    assert_eq!(result["paths"][0], "index.html");
    // No local path in the machine-readable result, and no temporary file left.
    let text = stdout(&output);
    assert!(!text.contains(directory.path().to_str().unwrap()), "{text}");
    assert_eq!(names(directory.path()), ["saved.html"]);
}

#[test]
fn a_multi_file_version_is_written_under_the_output_directory() {
    let stub = common::Stub::start();
    stub.set_inventory(vec![
        common::InventoryFile::new(
            "fl_00000000000000000000000000000031",
            "index.html",
            b"<html>bundle</html>",
            "text/html",
        ),
        common::InventoryFile::new(
            "fl_00000000000000000000000000000032",
            "assets/app.js",
            b"console.log(1)",
            "text/javascript",
        ),
    ]);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("bundle");

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        root.to_str().unwrap(),
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        std::fs::read(root.join("index.html")).unwrap(),
        b"<html>bundle</html>"
    );
    assert_eq!(
        std::fs::read(root.join("assets/app.js")).unwrap(),
        b"console.log(1)"
    );
    assert_eq!(names(&root), ["assets", "index.html"]);
    assert_eq!(names(&root.join("assets")), ["app.js"]);
    assert!(
        stdout(&output).contains("path: assets/app.js"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn a_version_with_more_files_than_the_default_limit_is_downloaded() {
    // A server whose operator raised `maxFiles` can hold such a version. The
    // version detail of this one is larger than an ordinary JSON response
    // may be.
    let segment = "t".repeat(250);
    let stub = common::Stub::start();
    stub.set_inventory(
        (0..1500)
            .map(|index| {
                common::InventoryFile::new(
                    &format!("fl_{index:032x}"),
                    &format!("{segment}/{segment}/{segment}/{index:04}.js"),
                    b"1;\n",
                    "text/plain",
                )
            })
            .collect(),
    );
    let directory = tempfile::tempdir().unwrap();
    let output_path = directory.path().join("site");
    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        output_path.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["fileCount"], 1500);
    let nested = output_path.join(&segment).join(&segment).join(&segment);
    assert_eq!(names(&nested).len(), 1500);
}

#[test]
fn an_existing_destination_is_kept_unless_forced() {
    let stub = common::Stub::start();
    stub.set_inventory(vec![entry("index.html", b"fresh")]);
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("saved.html");
    std::fs::write(&destination, b"existing").unwrap();

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        destination.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_request");
    assert_eq!(std::fs::read(&destination).unwrap(), b"existing");

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        destination.to_str().unwrap(),
        "--force",
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(std::fs::read(&destination).unwrap(), b"fresh");
}

#[test]
fn a_short_response_is_refused_and_leaves_no_file() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "GET" && request.path.contains("/files/") {
            // The inventory claims twelve bytes; the server sends three.
            return common::Reply::bytes(200, "application/octet-stream", b"aaa".to_vec());
        }
        common::default_handler(state, request)
    });
    let stub_inventory = vec![entry("index.html", b"twelve byte!")];
    stub.set_inventory(stub_inventory);
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("saved.html");

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        destination.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "unavailable");
    assert!(
        !destination.exists(),
        "a failed download left a destination file"
    );
    assert!(
        names(directory.path()).is_empty(),
        "a temporary file survived"
    );
}

#[test]
fn a_digest_mismatch_is_refused_and_leaves_no_file() {
    let stub = common::Stub::start();
    let mut file = entry("index.html", b"<html>downloaded</html>");
    file.digest_override = Some(format!("sha256:{}", "0".repeat(64)));
    stub.set_inventory(vec![file]);
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("saved.html");

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        destination.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert!(
        envelope(&output)["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("digest")),
        "{}",
        stderr(&output)
    );
    assert!(!destination.exists());
    assert!(
        names(directory.path()).is_empty(),
        "a temporary file survived"
    );
}

#[test]
fn an_inventory_that_names_one_destination_twice_is_refused() {
    let stub = common::Stub::start();
    // Two entries with distinct file identifiers and one path: without
    // validation the second transfer would replace the first destination.
    stub.set_inventory(vec![
        common::InventoryFile::new(
            "fl_00000000000000000000000000000021",
            "index.html",
            b"first",
            "application/octet-stream",
        ),
        common::InventoryFile::new(
            "fl_00000000000000000000000000000022",
            "index.html",
            b"second",
            "application/octet-stream",
        ),
    ]);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("bundle");

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        root.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_manifest");
    assert!(
        !root.exists(),
        "the output directory was created for a rejected inventory"
    );
    assert_eq!(
        stub.state().count("GET", "/v1/artifacts/"),
        2,
        "only the versions listing and the version detail may be fetched before validation"
    );
}

#[test]
fn bytes_are_streamed_and_verify_against_the_committed_digest() {
    // A larger body exercises more than one chunk and proves the digest check
    // is not a no-op: the committed digest is the real SHA-256 of the bytes.
    let stub = common::Stub::start();
    let body: Vec<u8> = (0..200_000u32).map(|index| (index % 251) as u8).collect();
    stub.set_inventory(vec![entry("payload.bin", &body)]);
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("payload.bin");

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        destination.to_str().unwrap(),
    ])
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let written = std::fs::read(&destination).unwrap();
    assert_eq!(written.len(), body.len());
    assert_eq!(
        common::hex(Sha256::digest(&written)),
        common::hex(Sha256::digest(&body))
    );
}

#[test]
fn an_inventory_path_that_escapes_is_refused_before_any_transfer() {
    let stub = common::Stub::start();
    stub.set_inventory(vec![
        entry("../escape.html", b"nope"),
        entry("index.html", b"<html>ok</html>"),
    ]);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("bundle");

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        root.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_path");
    assert!(
        !root.exists(),
        "the output directory was created for a rejected inventory"
    );
    assert!(
        !directory.path().join("escape.html").exists(),
        "a file escaped the destination root"
    );
    assert_eq!(
        stub.state().count("GET", "/v1/artifacts/"),
        2,
        "only the versions listing and the version detail may be fetched before validation"
    );
}

#[test]
fn a_malformed_artifact_identifier_is_a_local_rejection() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("saved.html");

    for identifier in ["art_0", "art_zzzz", "../etc/passwd", ""] {
        let output = common::Invocation::new(&[
            "download",
            identifier,
            "--output",
            destination.to_str().unwrap(),
            "--json",
        ])
        .run(&stub);
        assert_eq!(exit_code(&output), 4, "{identifier}: {}", stderr(&output));
        assert_eq!(
            envelope(&output)["error"]["code"],
            "invalid_request",
            "{identifier}"
        );
    }
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn a_server_error_envelope_is_forwarded_unchanged() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "GET" && request.path.ends_with("/versions") {
            return common::Reply::failure("not_found", "not found");
        }
        common::default_handler(state, request)
    });
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("saved.html");

    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        destination.to_str().unwrap(),
        "--json",
    ])
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["schemaVersion"], 1);
    assert_eq!(failure["error"]["code"], "not_found");
    assert_eq!(failure["error"]["message"], "not found");
}

/// Runs a download whose file response is held until `during` has run.
///
/// The stub pauses *before* it answers the file request, so the test can change
/// the destination filesystem while the CLI is still awaiting the response. The
/// handshake is bounded, so a request that is never made fails the test instead
/// of hanging it.
fn download_while_paused(
    directory: &Path,
    body: &[u8],
    force: bool,
    during: impl FnOnce(),
) -> std::process::Output {
    let gate = Arc::new(common::Gate::new());
    let handler_gate = Arc::clone(&gate);
    let stub = common::Stub::with_handler(move |state, request| {
        if request.method == "GET" && request.path.contains("/files/") {
            handler_gate.reach();
            handler_gate.wait_for_release(Duration::from_secs(30));
        }
        common::default_handler(state, request)
    });
    stub.set_inventory(vec![entry("index.html", body)]);

    let destination = directory.join("saved.html");
    let mut arguments = vec![
        "download".to_owned(),
        common::ARTIFACT_ID.to_owned(),
        "--output".to_owned(),
        destination.to_str().unwrap().to_owned(),
        "--json".to_owned(),
    ];
    if force {
        arguments.push("--force".to_owned());
    }
    let borrowed: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let invocation = common::Invocation::new(&borrowed);
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| invocation.run(&stub));
        assert!(
            gate.wait_until_reached(Duration::from_secs(20)),
            "the CLI never requested the file"
        );
        during();
        gate.release();
        handle.join().expect("the invocation panicked")
    })
}

#[test]
fn a_destination_created_during_the_transfer_is_preserved_without_force() {
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("saved.html");
    let concurrent = destination.clone();
    let output = download_while_paused(directory.path(), b"<html>fresh</html>", false, move || {
        std::fs::write(&concurrent, b"concurrent bytes").unwrap();
    });

    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_request");
    assert_eq!(std::fs::read(&destination).unwrap(), b"concurrent bytes");
    assert_eq!(names(directory.path()), ["saved.html"]);
}

#[test]
fn force_replaces_a_destination_created_during_the_transfer() {
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("saved.html");
    let concurrent = destination.clone();
    let output = download_while_paused(directory.path(), b"<html>fresh</html>", true, move || {
        std::fs::write(&concurrent, b"concurrent bytes").unwrap();
    });

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(std::fs::read(&destination).unwrap(), b"<html>fresh</html>");
    assert_eq!(names(directory.path()), ["saved.html"]);
}

#[test]
fn a_directory_swapped_for_a_symlink_during_the_transfer_is_refused() {
    let gate = Arc::new(common::Gate::new());
    let handler_gate = Arc::clone(&gate);
    let stub = common::Stub::with_handler(move |state, request| {
        if request.method == "GET" && request.path.contains("/files/") {
            handler_gate.reach();
            handler_gate.wait_for_release(Duration::from_secs(30));
        }
        common::default_handler(state, request)
    });
    // Two entries make the version a bundle written under `--output`, with one
    // file in a subdirectory that the test swaps for a symlink.
    stub.set_inventory(vec![
        common::InventoryFile::new(
            "fl_00000000000000000000000000000021",
            "sub/index.html",
            b"<html>sub</html>",
            "text/html",
        ),
        common::InventoryFile::new(
            "fl_00000000000000000000000000000022",
            "sub/other.html",
            b"<html>other</html>",
            "text/html",
        ),
    ]);

    let directory = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = directory.path().join("bundle");
    std::fs::create_dir_all(root.join("sub")).unwrap();

    let invocation = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        root.to_str().unwrap(),
        "--json",
    ]);
    let output = std::thread::scope(|scope| {
        let handle = scope.spawn(|| invocation.run(&stub));
        assert!(
            gate.wait_until_reached(Duration::from_secs(20)),
            "the CLI never requested the file"
        );
        // Replace the ancestor directory that was checked before the transfer
        // with a symlink to a directory outside the output root.
        std::fs::rename(root.join("sub"), root.join("sub.orig")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("sub")).unwrap();
        gate.release();
        handle.join().expect("the invocation panicked")
    });

    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_path");
    assert!(
        !outside.path().join("index.html").exists(),
        "a file escaped the output root"
    );
    assert!(
        names(outside.path()).is_empty(),
        "the outside directory was written: {:?}",
        names(outside.path())
    );
    assert!(
        !root.join("sub.orig").join("index.html").exists(),
        "the download was published after the directory was swapped"
    );
}

#[test]
fn a_directory_replaced_by_another_ordinary_directory_during_the_transfer_is_refused() {
    let gate = Arc::new(common::Gate::new());
    let handler_gate = Arc::clone(&gate);
    let stub = common::Stub::with_handler(move |state, request| {
        if request.method == "GET" && request.path.contains("/files/") {
            handler_gate.reach();
            handler_gate.wait_for_release(Duration::from_secs(30));
        }
        common::default_handler(state, request)
    });
    // Two entries under `sub/` make the version a bundle written under
    // `--output`, with an existing `bundle/sub` as the destination parent.
    stub.set_inventory(vec![
        common::InventoryFile::new(
            "fl_00000000000000000000000000000021",
            "sub/index.html",
            b"<html>sub</html>",
            "text/html",
        ),
        common::InventoryFile::new(
            "fl_00000000000000000000000000000022",
            "sub/other.html",
            b"<html>other</html>",
            "text/html",
        ),
    ]);

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("bundle");
    std::fs::create_dir_all(root.join("sub")).unwrap();

    let invocation = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        root.to_str().unwrap(),
        "--json",
    ]);
    let output = std::thread::scope(|scope| {
        let handle = scope.spawn(|| invocation.run(&stub));
        assert!(
            gate.wait_until_reached(Duration::from_secs(20)),
            "the CLI never requested the file"
        );
        // Replace the checked ancestor with another *ordinary directory*, not a
        // symlink: the replacement is a valid directory, so a path that only
        // re-resolves the parent chain would silently accept it and write the
        // download there.
        std::fs::rename(root.join("sub"), root.join("sub.original")).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        gate.release();
        handle.join().expect("the invocation panicked")
    });

    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_path");
    assert!(
        stdout(&output).is_empty(),
        "a success report was emitted: {}",
        stdout(&output)
    );
    assert!(
        names(&root.join("sub")).is_empty(),
        "the replacement directory was written: {:?}",
        names(&root.join("sub"))
    );
    assert!(
        names(&root.join("sub.original")).is_empty(),
        "the original directory was written: {:?}",
        names(&root.join("sub.original"))
    );
}

#[test]
fn a_replaced_ancestor_of_a_missing_parent_prefix_is_refused() {
    let gate = Arc::new(common::Gate::new());
    let handler_gate = Arc::clone(&gate);
    let stub = common::Stub::with_handler(move |state, request| {
        if request.method == "GET" && request.path.contains("/files/") {
            handler_gate.reach();
            handler_gate.wait_for_release(Duration::from_secs(30));
        }
        common::default_handler(state, request)
    });
    // Every entry sits under `sub/nested/`, so the deepest ancestor that exists
    // before the response is `sub`: `nested` is a missing prefix that would be
    // created after the transfer starts.
    stub.set_inventory(vec![
        common::InventoryFile::new(
            "fl_00000000000000000000000000000021",
            "sub/nested/index.html",
            b"<html>nested</html>",
            "text/html",
        ),
        common::InventoryFile::new(
            "fl_00000000000000000000000000000022",
            "sub/nested/other.html",
            b"<html>other</html>",
            "text/html",
        ),
    ]);

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("bundle");
    std::fs::create_dir_all(root.join("sub")).unwrap();

    let invocation = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        root.to_str().unwrap(),
        "--json",
    ]);
    let output = std::thread::scope(|scope| {
        let handle = scope.spawn(|| invocation.run(&stub));
        assert!(
            gate.wait_until_reached(Duration::from_secs(20)),
            "the CLI never requested the file"
        );
        // Replace the held ancestor before the missing `nested` prefix is
        // created; the replacement is an ordinary directory, so only the
        // identity comparison can detect it.
        std::fs::rename(root.join("sub"), root.join("sub.original")).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        gate.release();
        handle.join().expect("the invocation panicked")
    });

    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_path");
    assert!(
        !root.join("sub").join("nested").exists(),
        "a missing prefix was created under the replacement directory"
    );
    assert!(
        !root.join("sub.original").join("nested").exists(),
        "a missing prefix was created under the original directory"
    );
    assert!(
        names(&root.join("sub")).is_empty(),
        "the replacement directory was written: {:?}",
        names(&root.join("sub"))
    );
    assert!(
        names(&root.join("sub.original")).is_empty(),
        "the original directory was written: {:?}",
        names(&root.join("sub.original"))
    );
}
