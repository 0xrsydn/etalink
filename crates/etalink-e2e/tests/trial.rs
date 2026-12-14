//! `publish --trial`: a separate temporary copy to review before an update
//! goes live. The live artifact, its link, and its schedule do not change.

use etalink_e2e::{OWNER, Options, Stack};

const V1: &[u8] = b"<!doctype html><title>Report</title><p>version one</p>";
const V2: &[u8] = b"<!doctype html><title>Report</title><p>version two</p>";

#[test]
fn a_trial_of_an_update_leaves_the_live_link_on_the_old_version() {
    let mut stack = Stack::start();
    let first = stack.bundle(&[("index.html", V1)]);
    let live = stack
        .cli(
            OWNER,
            &[
                "publish",
                first.to_str().unwrap(),
                "--directory",
                "--public",
                "--title",
                "Report",
            ],
        )
        .json();
    let live_id = live["artifactId"].as_str().unwrap().to_owned();
    let live_path = stack.url_path(live["url"].as_str().unwrap());

    // The command that would go live, with --trial added.
    let second = stack.bundle(&[("index.html", V2)]);
    let update = [
        "publish",
        second.to_str().unwrap(),
        "--directory",
        "--public",
        "--title",
        "Report",
        "--update",
        &live_id,
    ];
    let mut trial_args = update.to_vec();
    trial_args.extend(["--trial", "1h"]);
    let trial = stack.cli(OWNER, &trial_args).json();
    assert_eq!(trial["trial"], true);
    assert_eq!(trial["trialOf"], live_id.as_str());
    assert_ne!(trial["artifactId"], live_id.as_str());
    assert_eq!(trial["accessState"], "public");
    assert!(
        trial["expiresAt"].is_u64() && trial["deleteAfter"].is_u64(),
        "{trial}"
    );
    let trial_path = stack.url_path(trial["url"].as_str().unwrap());
    assert_ne!(trial_path, live_path);

    // The trial copy serves the new bytes under the same policy shape; the
    // live link still serves the old ones.
    let trial_page = stack.public_get(&trial_path);
    assert_eq!(trial_page.status, 200);
    assert_eq!(trial_page.body, V2);
    let live_page = stack.public_get(&live_path);
    assert_eq!(live_page.body, V1);
    let scope = |path: &str| format!("connect-src {}{path} ", stack.public_base());
    assert!(
        trial_page
            .header("content-security-policy")
            .is_some_and(|policy| policy.contains(&scope(&trial_path))),
        "the trial copy is not served under its own scope"
    );

    // The live artifact has one version, no schedule, and no expiry.
    let inspected = stack.cli(OWNER, &["inspect", &live_id]).json();
    assert!(inspected.get("deleteAfter").is_none(), "{inspected}");
    let listing = stack.cli(OWNER, &["list"]).json();
    let entry = listing["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["artifactId"] == live_id.as_str())
        .unwrap()
        .clone();
    assert_eq!(entry["latestVersionId"], live["versionId"], "{entry}");
    assert!(entry.get("expiresAt").is_none(), "{entry}");

    // Going live is the same command without --trial.
    let updated = stack.cli(OWNER, &update).json();
    assert_eq!(updated["artifactId"], live_id.as_str());
    assert!(updated.get("trial").is_none(), "{updated}");
    assert_eq!(stack.public_get(&live_path).body, V2);
}

#[test]
fn a_trial_without_the_delete_scope_makes_nothing_public() {
    let mut options = Options::default();
    options.credentials.push((
        "publisher".to_owned(),
        "owner".to_owned(),
        ["upload", "read_private", "publish_public"]
            .map(str::to_owned)
            .to_vec(),
    ));
    let mut stack = Stack::start_with(&options);
    let bundle = stack.bundle(&[("index.html", V1)]);
    stack
        .cli(
            "publisher",
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--trial",
                "1h",
            ],
        )
        .failed(4, "forbidden");
    // In text mode the note names the copy that stays behind.
    let human = stack.cli_human(
        "publisher",
        &[
            "publish",
            bundle.to_str().unwrap(),
            "--directory",
            "--trial",
            "1h",
        ],
    );
    assert_ne!(human.code, 0);
    assert!(
        human
            .stderr
            .contains("the trial copy remains, private, until it is deleted")
            && human.stderr.contains("its deletion is not scheduled"),
        "{}",
        human.stderr
    );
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
