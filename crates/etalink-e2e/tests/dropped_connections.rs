//! Clients that disconnect part-way: a crashed publisher, a lost network.
//!
//! The server drops a request's task when its client goes away, wherever the
//! task happens to wait. Each test here disconnects many times at varied
//! moments and then requires what a well-behaved client relies on: the server
//! still accepts writes, nothing half-uploaded is readable, and it logged no
//! error of its own.

use std::time::Duration;

use etalink_e2e::http::Abandoned;
use etalink_e2e::{OWNER, Options, Stack};
use serde_json::{Value, json};

const PAGE: &[u8] = b"<!doctype html><title>drop</title><p>drop</p>";
const SCRIPT: &[u8] = b"document.title = 'dropped';\n";

/// The widest allowance of concurrent uploads. A client that crashes or loses
/// its connection cannot abort its upload, so each one a test abandons stays
/// pending and counts against the allowance; the round counts below keep the
/// total under it. `interrupted_publish.rs` covers the client that can.
fn stack() -> Stack {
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
            "maxConcurrentUploadsPerCredential": 64,
            "maxRangeBytes": 16 << 20,
            "maxPublicationExpirySeconds": 31_536_000,
            "requestHeadTimeoutSeconds": 30,
            "transferIdleTimeoutSeconds": 60,
        })),
        ..Options::default()
    })
}

fn listing(stack: &Stack) -> Vec<Value> {
    stack.cli(OWNER, &["list"]).ok().json()["artifacts"]
        .as_array()
        .expect("artifacts")
        .clone()
}

/// A reservation for a two-file web bundle: `(upload id, file ids)`.
fn reserve(stack: &Stack, key: &str) -> (String, Vec<String>) {
    let body = reservation_body();
    let created = stack.private_request(
        Some(OWNER),
        "POST",
        "/v1/uploads",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", key),
        ],
        body.as_bytes(),
    );
    assert_eq!(created.status, 201, "{}", created.text());
    let created: Value = serde_json::from_str(created.text()).expect("reservation");
    let files = created["files"]
        .as_array()
        .expect("files")
        .iter()
        .map(|file| file["fileId"].as_str().expect("file id").to_owned())
        .collect();
    (
        created["uploadId"].as_str().expect("upload id").to_owned(),
        files,
    )
}

fn reservation_body() -> String {
    json!({
        "manifest": {"schemaVersion": 1, "title": "Dropped", "kind": "web", "entrypoint": "index.html"},
        "files": [
            {"path": "index.html", "sizeBytes": PAGE.len()},
            {"path": "app.js", "sizeBytes": SCRIPT.len()},
        ]
    })
    .to_string()
}

/// What the server must still do after any number of dropped requests.
fn assert_the_server_still_works(stack: &mut Stack, complete_files: u64) {
    // A publish takes every write path: reserve, store, finalize, publish.
    let bundle = stack.bundle(&[("index.html", PAGE), ("app.js", SCRIPT)]);
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().expect("path"),
                "--directory",
                "--public",
            ],
        )
        .ok()
        .json();
    let url = published["url"].as_str().expect("url").to_owned();
    assert_eq!(stack.public_get(&stack.url_path(&url)).status, 200);

    // A dropped request either took full effect or none: every artifact that
    // is listed downloads whole, with the bytes that were sent.
    for (index, artifact) in listing(stack).iter().enumerate() {
        let id = artifact["artifactId"].as_str().expect("artifact id");
        let output = stack.scratch(&format!("download-{index}"));
        let downloaded = stack
            .cli(
                OWNER,
                &["download", id, "--output", output.to_str().expect("path")],
            )
            .ok()
            .json();
        let count = downloaded["fileCount"].as_u64().expect("file count");
        assert!(
            count == complete_files || count == 2,
            "a listed artifact is incomplete: {downloaded}"
        );
        assert_eq!(
            std::fs::read(output.join("index.html")).expect("page"),
            PAGE
        );
    }

    let log = stack.server_log();
    for line in log.lines() {
        assert!(
            !line.contains("ERROR") && !line.contains("request failed"),
            "the server logged a failure of its own: {line}"
        );
    }
}

#[test]
fn requests_dropped_at_every_stage_leave_the_server_working() {
    let mut stack = stack();
    let json_headers = |key: &str| {
        vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Idempotency-Key".to_owned(), key.to_owned()),
        ]
    };
    for round in 0..30_u64 {
        // The disconnect lands from at once to a few milliseconds after the
        // last byte, across the time the server spends on the request.
        let linger = Duration::from_micros((round % 12) * 250);
        let (upload, files) = reserve(&stack, &format!("drop-{round}"));
        let file = |index: usize| format!("/v1/uploads/{upload}/files/{}", files[index]);

        if round % 3 == 0 {
            // A reservation whose answer nobody reads.
            let headers = json_headers(&format!("drop-unread-{round}"));
            let headers: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            let body = reservation_body();
            stack.abandon_private_request(
                OWNER,
                "POST",
                "/v1/uploads",
                &headers,
                Abandoned::whole(body.as_bytes(), linger),
            );
        }
        // A file cut off part-way, and one sent whole but never acknowledged.
        stack.abandon_private_request(
            OWNER,
            "PUT",
            &file(0),
            &[],
            Abandoned {
                declared: PAGE.len(),
                sent: &PAGE[..PAGE.len() / 2],
                linger,
            },
        );
        stack.abandon_private_request(
            OWNER,
            "PUT",
            &file(1),
            &[],
            Abandoned::whole(SCRIPT, linger),
        );
        if round % 2 == 0 {
            // Half the rounds store the first file too, so the dropped
            // finalize below is one that can commit.
            let stored = stack.private_request(Some(OWNER), "PUT", &file(0), &[], PAGE);
            assert!(
                stored.status == 200 || stored.status == 409,
                "{}",
                stored.text()
            );
        }
        stack.abandon_private_request(
            OWNER,
            "POST",
            &format!("/v1/uploads/{upload}/finalize"),
            &[],
            Abandoned::whole(b"", linger),
        );
    }
    assert_the_server_still_works(&mut stack, 2);
}

#[test]
fn a_publisher_killed_part_way_leaves_nothing_half_published() {
    const FILES: usize = 120;
    let mut stack = stack();
    let names: Vec<String> = (1..FILES)
        .map(|index| format!("parts/{index:04}.js"))
        .collect();
    let mut files: Vec<(&str, &[u8])> = vec![("index.html", PAGE)];
    files.extend(names.iter().map(|name| (name.as_str(), SCRIPT)));
    let bundle = stack.bundle(&files);
    let path = bundle.to_str().expect("path");

    let mut killed = 0;
    for round in 0..24_u64 {
        // From before the first request to well into the upload.
        let delay = Duration::from_millis(5 + round * 12);
        let finished =
            stack.cli_killed_after(OWNER, &["publish", path, "--directory", "--public"], delay);
        match finished {
            None => killed += 1,
            Some(code) => assert_eq!(code, 0, "an undisturbed publish failed"),
        }
    }
    assert!(
        killed > 0,
        "no publish was killed part-way; shorten the delays"
    );
    assert_the_server_still_works(&mut stack, FILES as u64);
}
