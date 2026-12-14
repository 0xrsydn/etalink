//! A publisher that is told to stop (SIGTERM, SIGINT) gives its upload slot
//! back at once instead of holding it until the reservation expires.
//!
//! The credential here may hold one upload at a time, so a reservation that
//! an interrupted publish left behind would fail the very next reservation.

use std::time::{Duration, Instant};

use etalink_e2e::http::Abandoned;
use etalink_e2e::{OWNER, Options, Stack};
use serde_json::{Value, json};

const PAGE: &[u8] = b"<!doctype html><title>stop</title><p>stop</p>";
const SCRIPT: &[u8] = b"document.title = 'stopped';\n";
const FILES: usize = 100;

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
            "maxConcurrentUploadsPerCredential": 1,
            "maxRangeBytes": 16 << 20,
            "maxPublicationExpirySeconds": 31_536_000,
            "requestHeadTimeoutSeconds": 30,
            "transferIdleTimeoutSeconds": 60,
        })),
        ..Options::default()
    })
}

/// Reserves a one-file upload and returns its identifier, or the refusal.
fn reserve(stack: &Stack, key: &str) -> Result<String, String> {
    let body = json!({
        "manifest": {"schemaVersion": 1, "title": "Probe", "kind": "file"},
        "files": [{"path": "probe.txt", "sizeBytes": 5}]
    })
    .to_string();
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
    if created.status != 201 {
        return Err(created.text().to_owned());
    }
    let created: Value = serde_json::from_str(created.text()).expect("reservation");
    Ok(created["uploadId"].as_str().expect("upload id").to_owned())
}

fn abort(stack: &Stack, upload: &str) -> u16 {
    stack
        .private_request(
            Some(OWNER),
            "DELETE",
            &format!("/v1/uploads/{upload}"),
            &[],
            b"",
        )
        .status
}

fn artifact_count(stack: &Stack) -> usize {
    stack.cli(OWNER, &["list"]).ok().json()["artifacts"]
        .as_array()
        .expect("artifacts")
        .len()
}

#[test]
fn an_interrupted_publish_frees_its_upload_slot_at_once() {
    let mut stack = stack();
    let names: Vec<String> = (1..FILES)
        .map(|index| format!("parts/{index:04}.js"))
        .collect();
    let mut files: Vec<(&str, &[u8])> = vec![("index.html", PAGE)];
    files.extend(names.iter().map(|name| (name.as_str(), SCRIPT)));
    let bundle = stack.bundle(&files);
    let path = bundle.to_str().expect("path");
    let publish = ["publish", path, "--directory"];

    // How long an undisturbed publish takes here, so that the signals below
    // land inside the upload on a fast machine and on a loaded one.
    let started = Instant::now();
    stack.cli(OWNER, &publish).ok();
    let whole = started.elapsed();
    let mut committed = 1;

    const ROUNDS: u32 = 10;
    let mut released = 0;
    for round in 0..ROUNDS {
        let signal = if round % 2 == 0 { "TERM" } else { "INT" };
        let delay = whole * (round + 1) / (ROUNDS + 2);
        let run = stack.cli_signalled_after(OWNER, &publish, delay, signal);
        let interrupted = run.stderr.contains("etalink: interrupted;");
        match run.code {
            // Finished before the signal.
            0 => committed += 1,
            // Stopped before the command asked for a reservation.
            -1 => {}
            143 | 130 if interrupted => {
                assert!(
                    run.stderr.contains("the unfinished upload was released"),
                    "{}",
                    run.stderr
                );
                assert_eq!(run.stdout, "", "an interrupted publish reported a result");
                released += 1;
            }
            // Stopped after the version was committed.
            143 | 130 => committed += 1,
            code => panic!("unexpected exit code {code}: {}", run.stderr),
        }
        // Whatever the round did, the credential's only slot is free now.
        let upload = reserve(&stack, &format!("probe-{round}"))
            .unwrap_or_else(|refusal| panic!("round {round} left its slot taken: {refusal}"));
        assert_eq!(abort(&stack, &upload), 204);
        assert_eq!(artifact_count(&stack), committed, "round {round}");
    }
    assert!(released > 0, "no publish was interrupted during its upload");

    // An abort whose client disconnects takes effect or does not; either way
    // the next one succeeds and the slot is free afterwards.
    for round in 0..12_u64 {
        let upload = reserve(&stack, &format!("dropped-abort-{round}")).expect("reserve");
        stack.abandon_private_request(
            OWNER,
            "DELETE",
            &format!("/v1/uploads/{upload}"),
            &[],
            Abandoned::whole(b"", Duration::from_micros(round * 250)),
        );
        assert_eq!(abort(&stack, &upload), 204);
    }
    stack.cli(OWNER, &publish).ok();
    assert_eq!(artifact_count(&stack), committed + 1);

    for line in stack.server_log().lines() {
        assert!(
            !line.contains("ERROR") && !line.contains("request failed"),
            "the server logged a failure of its own: {line}"
        );
    }
}
