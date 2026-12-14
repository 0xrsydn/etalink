//! The private workflow end to end: real server, real CLI, real filesystem.
//!
//! Publish, list, inspect, download, and delete as a credential holder, plus
//! the refusals: a bad credential, another namespace, missing scopes, and a
//! server without a public listener.

use etalink_e2e::{NO_PUBLISH, OTHER, OWNER, Options, Stack, UPLOAD_ONLY, http};
use serde_json::Value;

/// A minimal HTML page that contains `label`.
fn html(label: &str) -> Vec<u8> {
    format!("<!doctype html><title>{label}</title><p>{label}</p>").into_bytes()
}

const PAGE: &[u8] = b"<!doctype html><title>report</title><script src=app.js></script>";
const SCRIPT: &[u8] = b"document.title = 'ran';\n";
const DATA: &[u8] = b"{\"rows\":[1,2,3]}";

fn publish_report(stack: &mut Stack) -> Value {
    let bundle = stack.bundle(&[
        ("index.html", PAGE),
        ("app.js", SCRIPT),
        ("data/rows.json", DATA),
    ]);
    stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--title",
                "Quarterly Report",
            ],
        )
        .json()
}

#[test]
fn private_publish_list_inspect_download_delete() {
    let mut stack = Stack::start();
    let published = publish_report(&mut stack);
    let id = published["artifactId"].as_str().unwrap().to_owned();
    assert!(id.starts_with("art_") && id.len() == 36, "{published}");
    assert!(published["versionId"].as_str().unwrap().starts_with("ver_"));
    assert_eq!(published["accessState"], "private");
    assert!(
        published.get("url").is_none(),
        "a private publish has no URL"
    );
    assert_eq!(
        published.as_object().map(|object| object.len()),
        Some(3),
        "publish printed more than identifiers and the access state: {published}"
    );

    // list
    let listing = stack.cli(OWNER, &["list"]).json();
    let entries = listing["artifacts"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{listing}");
    assert_eq!(entries[0]["artifactId"], id);
    assert_eq!(entries[0]["title"], "Quarterly Report");
    assert_eq!(entries[0]["kind"], "web");
    assert_eq!(entries[0]["accessState"], "private");
    assert!(entries[0].get("url").is_none());
    let filtered = stack
        .cli(OWNER, &["list", "--title", "no such title"])
        .json();
    assert_eq!(filtered["artifacts"].as_array().unwrap().len(), 0);

    // inspect
    let inspected = stack.cli(OWNER, &["inspect", &id]).json();
    assert_eq!(inspected["title"], "Quarterly Report");
    assert_eq!(inspected["state"], "active");
    assert_eq!(inspected["versionCount"], 1);
    assert_eq!(inspected["accessState"], "private");

    // The private bytes are not served by the public listener.
    let guess = stack.public_get(&format!("/p/{id}/"));
    assert_eq!(guess.status, 404);

    // download: every committed byte comes back, and nothing is overwritten.
    let output = stack.scratch("download");
    let downloaded = stack
        .cli(
            OWNER,
            &["download", &id, "--output", output.to_str().unwrap()],
        )
        .json();
    assert_eq!(downloaded["fileCount"], 3, "{downloaded}");
    assert_eq!(
        downloaded["paths"],
        serde_json::json!(["app.js", "data/rows.json", "index.html"])
    );
    assert_eq!(
        downloaded["bytesWritten"].as_u64().unwrap(),
        (PAGE.len() + SCRIPT.len() + DATA.len()) as u64
    );
    assert_eq!(std::fs::read(output.join("index.html")).unwrap(), PAGE);
    assert_eq!(std::fs::read(output.join("app.js")).unwrap(), SCRIPT);
    assert_eq!(std::fs::read(output.join("data/rows.json")).unwrap(), DATA);
    let again = stack.cli(
        OWNER,
        &["download", &id, "--output", output.to_str().unwrap()],
    );
    assert_eq!(again.code, 4, "an existing destination needs --force");
    assert_eq!(std::fs::read(output.join("index.html")).unwrap(), PAGE);

    // With --force the same destination is replaced, and the result names
    // bundle paths only, never a local path.
    let forced = stack.cli(
        OWNER,
        &[
            "download",
            &id,
            "--output",
            output.to_str().unwrap(),
            "--force",
        ],
    );
    let printed = forced.ok().stdout.clone();
    assert!(
        !printed.contains(output.to_str().unwrap())
            && !printed.contains(stack.home_dir().to_str().unwrap())
            && !printed.contains("etalink-e2e"),
        "a local path reached the result: {printed}"
    );
    assert_eq!(std::fs::read(output.join("app.js")).unwrap(), SCRIPT);

    // A symlinked destination root is refused, and nothing is written through
    // it, with or without --force.
    let real = stack.scratch("real-target");
    std::fs::create_dir(&real).unwrap();
    let link = stack.scratch("link-root");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    for extra in [&[][..], &["--force"][..]] {
        let mut args = vec!["download", &id, "--output", link.to_str().unwrap()];
        args.extend_from_slice(extra);
        // A symlink is not a directory to the client, so the several-file
        // destination is refused as an invalid request.
        let envelope = stack.cli(OWNER, &args).failed(4, "invalid_request");
        let text = envelope["error"]["message"].as_str().unwrap();
        assert!(text.contains("must be a directory"), "{text}");
        assert_eq!(
            std::fs::read_dir(&real).unwrap().count(),
            0,
            "a file was written through the symlinked root"
        );
    }

    // delete: tombstoned, then invisible everywhere; repeating is idempotent.
    let deleted = stack.cli(OWNER, &["delete", &id]).json();
    assert_eq!(deleted["state"], "tombstoned");
    let repeated = stack.cli(OWNER, &["delete", &id]).json();
    assert_eq!(repeated["state"], "tombstoned");
    stack.cli(OWNER, &["inspect", &id]).failed(4, "not_found");
    let gone = stack.scratch("gone");
    stack
        .cli(
            OWNER,
            &["download", &id, "--output", gone.to_str().unwrap()],
        )
        .failed(4, "not_found");
    assert!(!gone.exists(), "a refused download wrote something");
    let listing = stack.cli(OWNER, &["list"]).json();
    assert_eq!(listing["artifacts"].as_array().unwrap().len(), 0);
}

#[test]
fn a_single_file_publishes_with_a_generated_manifest_and_downloads_identically() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("notes.txt", b"plain notes\n")]);
    let file = bundle.join("notes.txt");
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                file.to_str().unwrap(),
                "--kind",
                "file",
                "--title",
                "Notes",
            ],
        )
        .json();
    let id = published["artifactId"].as_str().unwrap();
    let output = stack.scratch("notes");
    stack
        .cli(
            OWNER,
            &["download", id, "--output", output.to_str().unwrap()],
        )
        .ok();
    assert_eq!(std::fs::read(&output).unwrap(), b"plain notes\n");

    // A destination that is a symlink is refused even with --force, and the
    // file it points at is left alone.
    let target = stack.scratch("target");
    std::fs::write(&target, b"precious").unwrap();
    let link = stack.scratch("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    stack
        .cli(
            OWNER,
            &[
                "download",
                id,
                "--output",
                link.to_str().unwrap(),
                "--force",
            ],
        )
        .failed(4, "invalid_path");
    assert_eq!(std::fs::read(&target).unwrap(), b"precious");
}

#[test]
fn a_bad_credential_is_refused_by_every_command_and_changes_nothing() {
    let mut stack = Stack::start();
    let published = publish_report(&mut stack);
    let id = published["artifactId"].as_str().unwrap().to_owned();
    let version = published["versionId"].as_str().unwrap().to_owned();
    let bundle = stack.bundle(&[("index.html", PAGE)]);
    let wrong = "0".repeat(43);
    let output = stack.scratch("denied");

    let attempts: Vec<Vec<&str>> = vec![
        vec!["publish", bundle.to_str().unwrap(), "--directory"],
        vec!["list"],
        vec!["inspect", &id],
        vec!["download", &id, "--output", output.to_str().unwrap()],
        vec!["delete", &id],
        vec!["make-public", &id],
        vec!["make-private", &id],
        vec!["make-public", &id, "--version", &version],
    ];
    for args in &attempts {
        let run = stack.cli_with_token(&wrong, args);
        let envelope = run.failed(4, "unauthorized");
        assert!(
            !run.stderr.contains(&wrong) && !run.stdout.contains(&wrong),
            "{args:?} echoed the secret"
        );
        assert!(!envelope.to_string().contains(&id), "{args:?}: {envelope}");
    }
    assert!(!output.exists());

    // Raw HTTP: 401 carries the Bearer challenge and discloses nothing.
    let private = stack.private_addr();
    let anonymous = http::get(private, &format!("/v1/artifacts/{id}"));
    assert_eq!(anonymous.status, 401);
    assert_eq!(anonymous.header("www-authenticate"), Some("Bearer"));
    let bad = http::request(
        private,
        "GET",
        &format!("/v1/artifacts/{id}"),
        &[("Authorization", &format!("Bearer {wrong}"))],
    );
    assert_eq!(bad.status, 401);
    assert_eq!(bad.body, anonymous.body, "401 bodies must not differ");

    // The owner's artifact is untouched.
    let inspected = stack.cli(OWNER, &["inspect", &id]).json();
    assert_eq!(inspected["state"], "active");
    assert_eq!(inspected["versionCount"], 1);
    assert_eq!(inspected["accessState"], "private");
    let listing = stack.cli(OWNER, &["list"]).json();
    assert_eq!(listing["artifacts"].as_array().unwrap().len(), 1);
}

#[test]
fn another_namespace_sees_nothing_and_can_change_nothing() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("index.html", PAGE)]);
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--public",
                "--title",
                "Mine",
            ],
        )
        .json();
    let id = published["artifactId"].as_str().unwrap().to_owned();
    let version = published["versionId"].as_str().unwrap().to_owned();
    let url = published["url"].as_str().unwrap().to_owned();
    let path = stack.url_path(&url);
    let unknown = "art_00000000000000000000000000000000";
    let output = stack.scratch("foreign");

    // Another namespace gets the same answer as for an identifier that does
    // not exist: no existence disclosure.
    for (args, label) in [
        (vec!["inspect", id.as_str()], "inspect"),
        (
            vec![
                "download",
                id.as_str(),
                "--output",
                output.to_str().unwrap(),
            ],
            "download",
        ),
        (vec!["delete", id.as_str()], "delete"),
        (vec!["make-public", id.as_str()], "make-public"),
        (vec!["make-private", id.as_str()], "make-private"),
        (
            vec!["make-public", id.as_str(), "--version", version.as_str()],
            "make-public --version",
        ),
    ] {
        let foreign = stack.cli(OTHER, &args).failed(4, "not_found");
        let mut probe = args.clone();
        probe[1] = unknown;
        let missing = stack.cli(OTHER, &probe).failed(4, "not_found");
        assert_eq!(
            foreign["error"]["message"], missing["error"]["message"],
            "{label}: a foreign artifact must look like a missing one"
        );
    }
    assert!(!output.exists());
    let listing = stack.cli(OTHER, &["list"]).json();
    assert_eq!(
        listing["artifacts"].as_array().unwrap().len(),
        0,
        "{listing}"
    );
    let other_bundle = stack.bundle(&[("index.html", html("other").as_slice())]);
    let update = stack.cli(
        OTHER,
        &[
            "publish",
            other_bundle.to_str().unwrap(),
            "--directory",
            "--update",
            &id,
        ],
    );
    update.failed(4, "not_found");

    // The owner's artifact and public link are untouched.
    assert_eq!(stack.public_get(&path).status, 200);
    let inspected = stack.cli(OWNER, &["inspect", &id]).json();
    assert_eq!(inspected["state"], "active");
    assert_eq!(inspected["versionCount"], 1);
}

#[test]
fn scopes_limit_what_a_credential_can_do() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("index.html", PAGE)]);
    let dir = bundle.to_str().unwrap();

    // An upload-only credential can upload, and nothing else.
    let uploaded = stack
        .cli(
            UPLOAD_ONLY,
            &["publish", dir, "--directory", "--title", "Upload only"],
        )
        .json();
    let id = uploaded["artifactId"].as_str().unwrap().to_owned();
    for args in [
        vec!["list"],
        vec!["inspect", id.as_str()],
        vec!["delete", id.as_str()],
        vec!["make-public", id.as_str()],
        vec!["make-private", id.as_str()],
    ] {
        stack.cli(UPLOAD_ONLY, &args).failed(4, "forbidden");
    }

    // Without publish_public, `publish --public` still commits the version,
    // refuses the link, and leaves the artifact private.
    let refused = stack.cli(
        NO_PUBLISH,
        &[
            "publish",
            dir,
            "--directory",
            "--public",
            "--title",
            "Refused",
        ],
    );
    refused.failed(4, "forbidden");
    stack
        .cli(NO_PUBLISH, &["make-public", &id])
        .failed(4, "forbidden");
    let listing = stack.cli(OWNER, &["list"]).json();
    let entries = listing["artifacts"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{listing}");
    for entry in entries {
        assert_eq!(entry["accessState"], "private", "{entry}");
        assert!(entry.get("url").is_none(), "{entry}");
    }
    assert_eq!(stack.public_get(&format!("/p/{id}/")).status, 404);
}

#[test]
fn without_a_public_listener_publishing_a_link_is_unsupported_and_creates_nothing() {
    let mut stack = Stack::start_with(&Options {
        public_listener: false,
        ..Options::default()
    });
    let bundle = stack.bundle(&[("index.html", PAGE)]);
    let run = stack.cli(
        OWNER,
        &[
            "publish",
            bundle.to_str().unwrap(),
            "--directory",
            "--public",
            "--title",
            "No listener",
        ],
    );
    let envelope = run.failed(3, "unsupported");
    let text = envelope["error"]["message"].as_str().unwrap();
    assert!(
        text.starts_with("unsupported: ") && text.ends_with("is not implemented in this build"),
        "{text}"
    );
    let listing = stack.cli(OWNER, &["list"]).json();
    let entries = listing["artifacts"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "the version stays committed: {listing}");
    assert_eq!(entries[0]["accessState"], "private");
    let id = entries[0]["artifactId"].as_str().unwrap();
    stack
        .cli(OWNER, &["make-public", id])
        .failed(3, "unsupported");
}
