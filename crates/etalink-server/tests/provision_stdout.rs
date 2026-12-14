//! `etalink-server provision` must reserve stdout for the credential alone.
//!
//! The secret is captured with command substitution or a pipe, so every
//! diagnostic belongs on stderr. Before the tracing subscriber was pinned to
//! stderr, the default `tracing_subscriber::fmt()` writer added an INFO line to
//! stdout and a consumer that took the first line would authenticate with a
//! truncated secret. These tests run the real binary as a subprocess and prove
//! the channel split and the credential value end to end.

use std::path::Path;
use std::process::{Command, Output};

use etalink_core::{CredentialSecret, Limits, Namespace, Scope};
use etalink_db::{MetadataStore, SqliteMetadataStore};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_etalink-server");

/// Runs `provision` with the given extra environment, capturing both streams.
fn provision(data_dir: &Path, environment: &[(&str, &str)], extra: &[&str]) -> Output {
    let mut command = Command::new(BIN);
    command
        .arg("provision")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--namespace")
        .arg("owner")
        .arg("--scope")
        .arg("upload")
        .args(extra)
        // The harness may have a filter set; each case decides for itself.
        .env_remove("RUST_LOG");
    for (name, value) in environment {
        command.env(name, value);
    }
    command.output().expect("run etalink-server provision")
}

fn stdio(output: &Output) -> (String, String) {
    (
        String::from_utf8(output.stdout.clone()).expect("stdout is utf-8"),
        String::from_utf8(output.stderr.clone()).expect("stderr is utf-8"),
    )
}

/// The credential line, exactly as a command substitution would capture it:
/// one line, with only its terminating newline removed.
fn captured_secret(stdout: &str) -> String {
    let secret = stdout
        .strip_suffix('\n')
        .expect("stdout must end with a newline");
    assert!(!secret.is_empty(), "stdout held no credential");
    assert!(
        !secret.contains('\n'),
        "stdout held more than one line, so a consumer cannot capture the secret"
    );
    assert!(
        !secret.contains("INFO") && !secret.contains("credential registered"),
        "stdout held a diagnostic line, not only the secret"
    );
    secret.to_owned()
}

async fn authenticate(data_dir: &Path, secret: &str) -> etalink_core::Principal {
    let store = SqliteMetadataStore::open(
        data_dir.join("metadata.sqlite"),
        Limits::conservative_defaults(),
    )
    .await
    .expect("open the provisioned metadata store");
    let secret = CredentialSecret::new(secret).expect("captured secret is well formed");
    let principal = store
        .authenticate(&secret)
        .await
        .expect("the captured secret must authenticate");
    store.close().await;
    principal
}

async fn assert_channel_split(environment: &[(&str, &str)]) {
    let directory = TempDir::new().expect("temporary data directory");
    let output = provision(directory.path(), environment, &[]);
    assert!(output.status.success(), "provision failed: {output:?}");

    let (stdout, stderr) = stdio(&output);
    let secret = captured_secret(&stdout);
    assert_eq!(
        stdout,
        format!("{secret}\n"),
        "stdout is not exactly the secret and one newline"
    );

    // Diagnostics are present, went to stderr, and never echo the secret.
    assert!(
        stderr.contains("credential registered"),
        "the registered-credential diagnostic is missing from stderr"
    );
    assert!(
        !stderr.contains(&secret),
        "stderr leaked the credential secret"
    );

    let principal = authenticate(directory.path(), &secret).await;
    assert_eq!(
        principal.namespace,
        Namespace::parse("owner").expect("namespace")
    );
    assert!(principal.has_scope(Scope::Upload));
}

#[tokio::test]
async fn provisioning_writes_only_the_secret_to_stdout_by_default() {
    assert_channel_split(&[]).await;
}

#[tokio::test]
async fn provisioning_writes_only_the_secret_to_stdout_with_explicit_rust_log() {
    assert_channel_split(&[("RUST_LOG", "debug")]).await;
}

#[tokio::test]
async fn secret_file_keeps_stdout_empty_and_writes_only_the_secret() {
    let directory = TempDir::new().expect("temporary data directory");
    let secret_path = directory.path().join("publisher.secret");
    let output = provision(
        directory.path(),
        &[],
        &["--secret-file", secret_path.to_str().expect("path")],
    );
    assert!(output.status.success(), "provision failed: {output:?}");

    let (stdout, stderr) = stdio(&output);
    assert!(
        stdout.is_empty(),
        "stdout held output even though the secret went to a file"
    );
    let secret = std::fs::read_to_string(&secret_path).expect("read the secret file");
    assert!(!secret.trim().is_empty(), "the secret file is empty");
    assert!(
        !secret.contains('\n'),
        "the secret file holds more than the secret"
    );
    assert!(
        stderr.contains("credential registered") && !stderr.contains(&secret),
        "the file diagnostic is missing from stderr or leaked the secret"
    );

    let principal = authenticate(directory.path(), &secret).await;
    assert_eq!(
        principal.namespace,
        Namespace::parse("owner").expect("namespace")
    );
    assert!(principal.has_scope(Scope::Upload));
}

#[tokio::test]
async fn a_supplied_secret_is_registered_once_and_never_printed() {
    let directory = TempDir::new().unwrap();
    let data_dir = directory.path().join("data");
    let secret_path = directory.path().join("token");
    let secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    std::fs::write(&secret_path, format!("{secret}\n")).unwrap();
    let from = secret_path.to_str().unwrap();

    let first = provision(&data_dir, &[], &["--secret-from", from, "--if-missing"]);
    assert!(first.status.success(), "{:?}", stdio(&first));
    let (stdout, stderr) = stdio(&first);
    assert!(stdout.is_empty(), "stdout: {stdout}");
    assert!(!stderr.contains(secret), "the secret was printed");

    // Repeating is a no-op with --if-missing and a conflict without it.
    let repeat = provision(&data_dir, &[], &["--secret-from", from, "--if-missing"]);
    assert!(repeat.status.success(), "{:?}", stdio(&repeat));
    let conflict = provision(&data_dir, &[], &["--secret-from", from]);
    assert!(!conflict.status.success());
    assert!(!stdio(&conflict).1.contains(secret));

    let store = SqliteMetadataStore::open(
        data_dir.join("metadata.sqlite"),
        Limits::conservative_defaults(),
    )
    .await
    .unwrap();
    // The trailing newline is not part of the secret.
    let principal = store
        .authenticate(&CredentialSecret::new(secret).unwrap())
        .await
        .unwrap();
    assert_eq!(principal.namespace, Namespace::parse("owner").unwrap());
    assert_eq!(principal.scopes, vec![Scope::Upload]);
    store.close().await;
}

#[test]
fn if_missing_requires_a_supplied_secret() {
    let directory = TempDir::new().unwrap();
    let output = provision(&directory.path().join("data"), &[], &["--if-missing"]);
    assert!(!output.status.success());
}
