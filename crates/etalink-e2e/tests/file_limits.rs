//! A server whose operator raised `maxFiles` above the default: the client
//! reads the limit from `GET /v1/capabilities` instead of refusing the bundle
//! locally, and a server that kept the default still refuses it before any
//! reservation. The download of such a version is covered against the stub
//! (`etalink-cli` `tests/download.rs`): a real transfer of 513 files in each
//! direction would double the time this suite takes.

use etalink_e2e::{OWNER, Options, Stack};
use serde_json::json;

/// One more than the default `maxFiles`.
const FILES: usize = 513;

fn raised() -> Stack {
    Stack::start_with(&Options {
        limits: Some(json!({
            "maxUploadBytes": 1_u64 << 30,
            "maxFileBytes": 1_u64 << 30,
            "maxFiles": 600,
            "maxPathBytes": 1_024,
            "maxManifestBytes": 64 << 10,
            "maxTitleChars": 200,
            "maxEntrypointBytes": 512,
            "uploadExpirySeconds": 3_600,
            "maxUploadDurationSeconds": 1_800,
            "maxConcurrentUploadsPerCredential": 4,
            "maxRangeBytes": 16 << 20,
            "maxPublicationExpirySeconds": 31_536_000,
            "requestHeadTimeoutSeconds": 30,
            "transferIdleTimeoutSeconds": 60,
        })),
        ..Options::default()
    })
}

fn bundle(stack: &mut Stack, count: usize) -> std::path::PathBuf {
    let names: Vec<String> = (1..count)
        .map(|index| format!("thumbs/{index:04}.js"))
        .collect();
    let mut files: Vec<(&str, &[u8])> =
        vec![("index.html", b"<!doctype html><title>Many</title>\n")];
    files.extend(names.iter().map(|name| (name.as_str(), b"1;\n".as_slice())));
    stack.bundle(&files)
}

#[test]
fn a_raised_file_limit_is_published_and_served() {
    let mut stack = raised();
    let directory = bundle(&mut stack, FILES);
    let path = directory.to_str().expect("path");

    let checked = stack.cli(OWNER, &["check", path, "--directory", "--server"]);
    assert_eq!(checked.ok().json()["fileCount"], FILES);

    let published = stack
        .cli(OWNER, &["publish", path, "--directory", "--public"])
        .ok()
        .json();
    let url = published["url"].as_str().expect("url").to_owned();
    let root = stack.url_path(&url);
    assert_eq!(stack.public_get(&root).status, 200);
    let last = format!("{root}thumbs/{:04}.js", FILES - 1);
    assert_eq!(stack.public_get(&last).status, 200);
}

#[test]
fn the_default_file_limit_still_refuses_and_commits_nothing() {
    let mut stack = Stack::start();
    let directory = bundle(&mut stack, FILES);
    let path = directory.to_str().expect("path");
    let error = stack
        .cli(OWNER, &["publish", path, "--directory", "--public"])
        .failed(4, "limit_exceeded");
    assert!(
        error["error"]["message"]
            .as_str()
            .expect("message")
            .contains("at most 512"),
        "{error}"
    );
    let listing = stack.cli(OWNER, &["list"]).ok().json();
    assert_eq!(listing["artifacts"].as_array().map(Vec::len), Some(0));
}

#[test]
fn a_limits_table_in_the_configuration_raises_one_limit_and_keeps_the_others() {
    // Only `max_files` is set; every other limit keeps its built-in default.
    let mut stack = Stack::start_with(&Options {
        limits_table: Some("max_files = 600".to_owned()),
        ..Options::default()
    });
    let report = stack.cli(OWNER, &["capabilities"]).ok().json();
    assert_eq!(report["limits"]["maxFiles"], 600, "{report}");
    assert_eq!(report["limits"]["maxPathBytes"], 1_024, "{report}");
    assert_eq!(report["limits"]["maxUploadBytes"], 1_u64 << 30, "{report}");

    // The client reads the raised limit, as with a limits file.
    let directory = bundle(&mut stack, FILES);
    let checked = stack.cli(
        OWNER,
        &[
            "check",
            directory.to_str().expect("path"),
            "--directory",
            "--server",
        ],
    );
    assert_eq!(checked.ok().json()["fileCount"], FILES);
}
