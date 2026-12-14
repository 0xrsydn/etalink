//! `etalink-server credentials list` and `credentials revoke` against the real
//! binaries: a revoked credential is refused by the next server start, the
//! listing never holds a secret, and revocation is safe to repeat.

use etalink_e2e::{ALL_SCOPES, OTHER, OWNER, Options, Run, Stack};
use serde_json::Value;

/// Two credentials and no public listener: provisioning writes to disk, and
/// these tests need no more than an owner and one other.
fn start(credentials: &[&str]) -> Stack {
    Stack::start_with(&Options {
        public_listener: false,
        credentials: credentials
            .iter()
            .map(|name| {
                (
                    (*name).to_owned(),
                    (*name).to_owned(),
                    ALL_SCOPES.iter().map(|scope| (*scope).to_owned()).collect(),
                )
            })
            .collect(),
        ..Options::default()
    })
}

fn json(run: &Run) -> Value {
    serde_json::from_str(&run.stdout)
        .unwrap_or_else(|error| panic!("not JSON ({error}): {} / {}", run.stdout, run.stderr))
}

#[test]
fn a_revoked_credential_is_refused_and_the_others_keep_working() {
    let mut stack = start(&[OWNER, OTHER]);
    stack.cli(OTHER, &["list"]).ok();

    stack.stop();
    let listed = stack.server_subcommand(&["--json", "credentials", "list"]);
    assert_eq!(listed.code, 0, "{}", listed.stderr);
    let listing = json(&listed);
    let credentials = listing["credentials"].as_array().expect("credentials");
    assert_eq!(credentials.len(), 2, "{listing}");
    for entry in credentials {
        assert!(
            entry["credentialId"].as_str().unwrap().starts_with("cred_"),
            "{entry}"
        );
        assert!(entry["revokedAt"].is_null(), "{entry}");
    }
    assert!(
        credentials.iter().any(|entry| entry["namespace"] == "other"
            && entry["scopes"]
                .as_array()
                .is_some_and(|scopes| scopes.len() == 4)),
        "{listing}"
    );
    for name in [OWNER, OTHER] {
        let secret = stack.secret(name);
        assert!(!listed.stdout.contains(secret) && !listed.stderr.contains(secret));
    }

    // Revoke by the file that holds the secret.
    let secret_file = stack.scratch("other-secret");
    std::fs::write(&secret_file, format!("{}\n", stack.secret(OTHER))).expect("secret file");
    let secret_path = secret_file.to_str().unwrap();
    let revoked = stack.server_subcommand(&[
        "--json",
        "credentials",
        "revoke",
        "--secret-from",
        secret_path,
    ]);
    assert_eq!(revoked.code, 0, "{}", revoked.stderr);
    let report = json(&revoked);
    assert_eq!(report["changed"], true, "{report}");
    let id = report["credentialId"]
        .as_str()
        .expect("credential id")
        .to_owned();
    let at = report["revokedAt"].clone();
    assert!(!revoked.stdout.contains(stack.secret(OTHER)));

    // Again: nothing changes, and the first revocation time is kept.
    let again =
        stack.server_subcommand(&["--json", "credentials", "revoke", "--credential-id", &id]);
    assert_eq!(again.code, 0, "{}", again.stderr);
    let report = json(&again);
    assert_eq!(report["changed"], false, "{report}");
    assert_eq!(report["revokedAt"], at, "{report}");

    let listing = json(&stack.server_subcommand(&["--json", "credentials", "list"]));
    let entry = listing["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["credentialId"] == id.as_str())
        .expect("the revoked credential is still listed");
    assert_eq!(entry["revokedAt"], at, "{entry}");

    stack.restart();
    stack.cli(OTHER, &["list"]).failed(4, "unauthorized");
    stack.cli(OWNER, &["list"]).ok();
}

#[test]
fn revoking_what_does_not_exist_fails_unless_asked_to_tolerate_it() {
    let mut stack = start(&[OWNER, OTHER]);
    stack.stop();

    let unknown = "cred_00000000000000000000000000000000";
    let missing = stack.server_subcommand(&["credentials", "revoke", "--credential-id", unknown]);
    assert_eq!(missing.code, 1, "{} / {}", missing.stdout, missing.stderr);

    let tolerated = stack.server_subcommand(&[
        "--json",
        "credentials",
        "revoke",
        "--credential-id",
        unknown,
        "--if-present",
    ]);
    assert_eq!(tolerated.code, 0, "{}", tolerated.stderr);
    let report = json(&tolerated);
    assert_eq!(report["changed"], false, "{report}");
    assert!(report["credentialId"].is_null(), "{report}");

    // A secret that was never registered, with and without --if-present.
    let secret_file = stack.scratch("unregistered");
    std::fs::write(
        &secret_file,
        "a-secret-that-was-never-registered-0123456789",
    )
    .unwrap();
    let path = secret_file.to_str().unwrap();
    let missing = stack.server_subcommand(&["credentials", "revoke", "--secret-from", path]);
    assert_eq!(missing.code, 1, "{}", missing.stderr);
    let tolerated = stack.server_subcommand(&[
        "credentials",
        "revoke",
        "--secret-from",
        path,
        "--if-present",
    ]);
    assert_eq!(tolerated.code, 0, "{}", tolerated.stderr);
    assert!(!tolerated.stdout.contains("never-registered"));

    // Usage errors: a malformed identifier, and neither way of naming one.
    let malformed = stack.server_subcommand(&["credentials", "revoke", "--credential-id", "owner"]);
    assert_eq!(malformed.code, 2, "{}", malformed.stderr);
    let neither = stack.server_subcommand(&["credentials", "revoke"]);
    assert_ne!(neither.code, 0);

    // Nothing was revoked along the way.
    stack.restart();
    stack.cli(OWNER, &["list"]).ok();
    stack.cli(OTHER, &["list"]).ok();
}

#[test]
fn a_data_directory_without_a_database_is_reported_and_never_created() {
    let mut stack = start(&[]);
    stack.stop();
    let empty = stack.scratch("empty-data");
    std::fs::create_dir_all(&empty).unwrap();
    let dir = empty.to_str().unwrap();

    let listed = stack.server_subcommand(&["credentials", "list", "--data-dir", dir]);
    assert_eq!(listed.code, 2, "{}", listed.stderr);
    assert!(
        listed.stderr.contains("no metadata database"),
        "{}",
        listed.stderr
    );

    let tolerated = stack.server_subcommand(&[
        "credentials",
        "revoke",
        "--data-dir",
        dir,
        "--credential-id",
        "cred_00000000000000000000000000000000",
        "--if-present",
    ]);
    assert_eq!(tolerated.code, 0, "{}", tolerated.stderr);
    assert_eq!(
        std::fs::read_dir(&empty).unwrap().count(),
        0,
        "nothing was created"
    );
}
