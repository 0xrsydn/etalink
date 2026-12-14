//! The harness never lets a server read the host's configuration.
//!
//! The server looks for its configuration in `--config`, the
//! `ETALINK_CONFIG` variable, the user's file, and then
//! `/etc/etalink/config.toml`. The harness passes `--config` with a
//! file in the test's temporary directory (filesystem storage), clears the
//! environment, and plants an invalid decoy at the user's location. If any
//! invocation fell through to a host file, a configured machine could hand the
//! e2e server real storage settings or credential sources.

use std::time::Duration;

use etalink_e2e::{OWNER, Stack, run_server_once};

#[test]
fn a_server_uses_the_harness_configuration_and_ignores_the_user_file() {
    let mut stack = Stack::start();

    // The decoy sits where the server would look next, and is unreadable as
    // configuration: a server that loaded it could not have started.
    let decoy = std::fs::read_to_string(stack.decoy_config_path()).expect("decoy");
    assert!(
        decoy.starts_with("decoy = this is not valid TOML"),
        "{decoy}"
    );

    // The server reports which file it loaded: the harness file, nothing else.
    let log = stack.server_log();
    let config = stack.config_path();
    assert!(
        log.contains("configuration loaded") && log.contains(config.to_str().unwrap()),
        "the server did not report the harness configuration: {log}"
    );
    assert!(
        !log.contains(stack.decoy_config_path().to_str().unwrap()) && !log.contains("/etc/etalink"),
        "{log}"
    );

    // The harness configuration is what selected storage: filesystem, below
    // the temporary directory.
    let bundle = stack.bundle(&[("index.html", b"<!doctype html><p>isolated</p>")]);
    stack
        .cli(OWNER, &["publish", bundle.to_str().unwrap(), "--directory"])
        .json();
    let objects = stack.data_dir().join("objects");
    assert!(
        walk_files(&objects) > 0,
        "no object was stored below {}",
        objects.display()
    );
}

#[test]
fn every_server_invocation_is_given_the_explicit_configuration() {
    // `run_server_once` is the harness path for the startup tests: it must run
    // with the same explicit configuration (and so the same decoy never read).
    let run = run_server_once(&["--bind", "[::]:0"], Duration::from_secs(10))
        .expect("a wildcard bind must be refused");
    assert_ne!(run.code, 0);
    assert!(
        run.stderr.contains("configuration loaded") && run.stderr.contains("server.toml"),
        "the refusal did not come from the harness configuration: {}",
        run.stderr
    );
    assert!(
        !run.stderr.contains("config.toml"),
        "a user or system configuration was named: {}",
        run.stderr
    );
}

fn walk_files(root: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() { walk_files(&path) } else { 1 }
        })
        .sum()
}
