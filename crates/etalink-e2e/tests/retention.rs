//! Scheduled deletion end to end: `--delete-after`, `--temporary`, `retain`,
//! and `etalink-server cleanup` removing the objects. The only sleeping test
//! uses the shortest duration (`2s`) and waits only until the server's own
//! deadline has passed.

use std::path::Path;
use std::time::Duration;

use etalink_e2e::{OTHER, OWNER, Options, Stack, UPLOAD_ONLY, sleep_until_after, unix_now};

const BODY: &[u8] = b"<!doctype html><title>temporary</title><p>temporary</p>";

/// Regular files below `root`.
fn files_under(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                files_under(&path)
            } else {
                usize::from(path.is_file())
            }
        })
        .sum()
}

#[test]
fn a_temporary_share_ends_and_cleanup_removes_the_objects() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("index.html", BODY)]);
    let started = unix_now();
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--temporary",
                "2s",
                "--title",
                "Temporary report",
            ],
        )
        .json();
    let finished = unix_now();
    let id = published["artifactId"].as_str().unwrap().to_owned();
    let delete_after = published["deleteAfter"].as_u64().expect("deleteAfter");
    let expires_at = published["expiresAt"].as_u64().expect("expiresAt");
    for (name, at) in [("deleteAfter", delete_after), ("expiresAt", expires_at)] {
        assert!(
            (started + 2..=finished + 2).contains(&at),
            "{name} {at} is not two seconds after the server's clock ({started}..={finished})"
        );
    }
    assert_eq!(published["accessState"], "public");
    let path = stack.url_path(published["url"].as_str().unwrap());

    // Before the deadline the share works; a scheduling delay past it skips the
    // check rather than failing it.
    let live = stack.public_get(&path);
    if unix_now() < delete_after.min(expires_at) {
        assert_eq!(live.status, 200);
        assert_eq!(live.body, BODY);
    }
    let objects = stack.data_dir().join("objects");
    assert!(files_under(&objects) > 0, "the upload stored its objects");

    // Past the deadline the artifact is gone for every reader, before any
    // cleanup has run.
    sleep_until_after(delete_after.max(expires_at), Duration::from_millis(300));
    assert_eq!(stack.public_get(&path).status, 404);
    stack.cli(OWNER, &["inspect", &id]).failed(4, "not_found");
    let output = stack.scratch("after-deletion");
    stack
        .cli(
            OWNER,
            &["download", &id, "--output", output.to_str().unwrap()],
        )
        .failed(4, "not_found");
    stack
        .cli(OWNER, &["retain", &id, "--keep"])
        .failed(4, "not_found");
    let listing = stack.cli(OWNER, &["list"]).json();
    assert_eq!(listing["artifacts"], serde_json::json!([]), "{listing}");
    assert!(files_under(&objects) > 0, "objects stay until cleanup runs");

    // Cleanup records the tombstone and removes the objects in one pass.
    stack.stop();
    let data_dir = stack.data_dir();
    let cleanup = stack.server_subcommand(&[
        "cleanup",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--limit",
        "10",
    ]);
    cleanup.ok();
    assert!(
        cleanup.stdout.contains("retention_tombstoned=1")
            && cleanup.stdout.contains("tombstones_completed=1")
            && cleanup.stdout.contains("failures=0"),
        "{}",
        cleanup.stdout
    );
    assert_eq!(files_under(&objects), 0, "cleanup removed every object");

    // A second pass has nothing left to do, and the artifact stays deleted.
    let again = stack.server_subcommand(&[
        "cleanup",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--limit",
        "10",
    ]);
    again.ok();
    assert!(
        again.stdout.contains("retention_tombstoned=0"),
        "{}",
        again.stdout
    );
    stack.restart();
    stack.cli(OWNER, &["inspect", &id]).failed(4, "not_found");
    assert_eq!(stack.public_get(&path).status, 404);
}

#[test]
fn retain_schedules_replaces_and_cancels_a_deletion() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("index.html", BODY)]);
    let published = stack
        .cli(OWNER, &["publish", bundle.to_str().unwrap(), "--directory"])
        .json();
    let id = published["artifactId"].as_str().unwrap().to_owned();
    assert!(published.get("deleteAfter").is_none(), "{published}");

    let started = unix_now();
    let scheduled = stack
        .cli(OWNER, &["retain", &id, "--delete-after", "1h"])
        .json();
    let finished = unix_now();
    let first = scheduled["deleteAfter"].as_u64().expect("deleteAfter");
    assert!((started + 3_600..=finished + 3_600).contains(&first));
    assert_eq!(
        stack.cli(OWNER, &["inspect", &id]).json()["deleteAfter"],
        first
    );
    assert_eq!(
        stack.cli(OWNER, &["list"]).json()["artifacts"][0]["deleteAfter"],
        first
    );

    // A new schedule replaces the old one, in either direction.
    let replaced = stack
        .cli(OWNER, &["retain", &id, "--delete-after", "2h"])
        .json();
    assert!(replaced["deleteAfter"].as_u64().unwrap() >= first + 3_600);

    // --keep cancels; repeating it is harmless.
    for _ in 0..2 {
        let kept = stack.cli(OWNER, &["retain", &id, "--keep"]).json();
        assert!(kept.get("deleteAfter").is_none(), "{kept}");
    }
    let inspected = stack.cli(OWNER, &["inspect", &id]).json();
    assert!(inspected.get("deleteAfter").is_none(), "{inspected}");
    let human = stack.cli_human(OWNER, &["retain", &id, "--keep"]);
    human.ok();
    assert!(
        human.stdout.contains("kept until deleted"),
        "{}",
        human.stdout
    );

    // Scheduling a deletion needs the delete scope and the owning namespace.
    stack
        .cli(UPLOAD_ONLY, &["retain", &id, "--delete-after", "1h"])
        .failed(4, "forbidden");
    stack
        .cli(OTHER, &["retain", &id, "--delete-after", "1h"])
        .failed(4, "not_found");
    stack
        .cli(OTHER, &["retain", &id, "--keep"])
        .failed(4, "not_found");
    assert!(
        stack
            .cli(OWNER, &["inspect", &id])
            .json()
            .get("deleteAfter")
            .is_none(),
        "a refused request changed nothing"
    );

    // Malformed requests never reach the server.
    for args in [
        vec!["retain", id.as_str()],
        vec!["retain", id.as_str(), "--keep", "--delete-after", "1h"],
        vec!["retain", id.as_str(), "--delete-after", "0s"],
        vec!["retain", id.as_str(), "--delete-after", "1"],
    ] {
        let run = stack.cli(OWNER, &args);
        assert_eq!(run.code, 2, "{args:?}: {}", run.stderr);
    }
}

#[test]
fn a_credential_without_delete_cannot_create_a_temporary_link() {
    let mut options = Options::default();
    options.credentials.push((
        "publisher".to_owned(),
        "owner".to_owned(),
        ["upload", "read_private", "publish_public"]
            .map(str::to_owned)
            .to_vec(),
    ));
    let mut stack = Stack::start_with(&options);
    let bundle = stack.bundle(&[("index.html", BODY)]);
    stack
        .cli(
            "publisher",
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--temporary",
                "1h",
            ],
        )
        .failed(4, "forbidden");
    let human = stack.cli_human(
        "publisher",
        &[
            "publish",
            bundle.to_str().unwrap(),
            "--directory",
            "--temporary",
            "1h",
        ],
    );
    assert_ne!(human.code, 0);
    assert!(
        human.stderr.contains("its deletion is not scheduled")
            && human.stderr.contains("no new public link was created"),
        "{}",
        human.stderr
    );

    // The uploads were committed, privately, with no schedule and no link.
    let listing = stack.cli(OWNER, &["list"]).json();
    let artifacts = listing["artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 2, "{listing}");
    for entry in artifacts {
        assert_eq!(entry["accessState"], "private", "{entry}");
        assert!(
            entry.get("url").is_none() && entry.get("deleteAfter").is_none(),
            "{entry}"
        );
    }
}

#[test]
fn delete_after_composes_with_privacy_and_link_expiry() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("index.html", BODY)]);

    // A private artifact can be scheduled for deletion without any link.
    let private = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--delete-after",
                "1h",
            ],
        )
        .json();
    assert_eq!(private["accessState"], "private");
    assert!(private.get("url").is_none(), "{private}");
    assert!(private["deleteAfter"].as_u64().is_some(), "{private}");

    // A link may expire before the deletion; the reverse earns a note.
    let shorter = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--public",
                "--expires-in",
                "1h",
                "--delete-after",
                "2h",
            ],
        )
        .json();
    assert!(
        shorter["expiresAt"].as_u64().unwrap() < shorter["deleteAfter"].as_u64().unwrap(),
        "{shorter}"
    );
    let outliving = stack.cli_human(
        OWNER,
        &[
            "publish",
            bundle.to_str().unwrap(),
            "--directory",
            "--public",
            "--expires-in",
            "2h",
            "--delete-after",
            "1h",
        ],
    );
    outliving.ok();
    assert!(
        outliving
            .stderr
            .contains("link expiry is after the scheduled deletion"),
        "{}",
        outliving.stderr
    );
    assert!(
        outliving.stdout.contains("deleteAfter: "),
        "{}",
        outliving.stdout
    );

    // An update keeps, and reports, the artifact's schedule.
    let id = private["artifactId"].as_str().unwrap();
    let updated = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--update",
                id,
            ],
        )
        .json();
    assert_eq!(updated["deleteAfter"], private["deleteAfter"], "{updated}");

    // --temporary is shorthand; it does not combine with the long forms.
    for extra in [
        ["--expires-in", "1h"],
        ["--delete-after", "1h"],
        ["--visibility", "private"],
    ] {
        let mut args = vec![
            "publish",
            bundle.to_str().unwrap(),
            "--directory",
            "--temporary",
            "1h",
        ];
        args.extend(extra);
        let run = stack.cli(OWNER, &args);
        assert_eq!(run.code, 2, "{args:?}: {}", run.stderr);
    }
}

#[test]
fn an_update_without_delete_commits_nothing_an_existing_link_could_serve() {
    let mut options = Options::default();
    options.credentials.push((
        "publisher".to_owned(),
        "owner".to_owned(),
        ["upload", "read_private", "publish_public"]
            .map(str::to_owned)
            .to_vec(),
    ));
    let mut stack = Stack::start_with(&options);
    let original = stack.bundle(&[("index.html", b"<!doctype html><p>original</p>")]);
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                original.to_str().unwrap(),
                "--directory",
                "--public",
            ],
        )
        .json();
    let id = published["artifactId"].as_str().unwrap().to_owned();
    let path = stack.url_path(published["url"].as_str().unwrap());

    // The schedule is requested before the upload, so the missing delete scope
    // stops the command before a new version exists.
    let replacement = stack.bundle(&[("index.html", b"<!doctype html><p>replacement</p>")]);
    for temporary in [true, false] {
        let mut args = vec![
            "publish",
            replacement.to_str().unwrap(),
            "--directory",
            "--update",
            id.as_str(),
        ];
        args.extend(if temporary {
            ["--temporary", "1h"]
        } else {
            ["--delete-after", "1h"]
        });
        stack.cli("publisher", &args).failed(4, "forbidden");
    }
    let human = stack.cli_human(
        "publisher",
        &[
            "publish",
            replacement.to_str().unwrap(),
            "--directory",
            "--update",
            &id,
            "--temporary",
            "1h",
        ],
    );
    assert_ne!(human.code, 0);
    assert!(
        human.stderr.contains("nothing was uploaded")
            && human.stderr.contains("its deletion is not scheduled"),
        "{}",
        human.stderr
    );

    let live = stack.public_get(&path);
    assert_eq!(live.status, 200);
    assert_eq!(live.body, b"<!doctype html><p>original</p>");
    let inspected = stack.cli(OWNER, &["inspect", &id]).json();
    assert_eq!(inspected["versionCount"], 1, "{inspected}");
    assert!(inspected.get("deleteAfter").is_none(), "{inspected}");
}
