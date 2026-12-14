//! Binary-level ownership and cleanup command behavior.

mod support;

use std::fs;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use etalink_core::{CredentialSecret, Error, Limits, Scope, Timestamp};
use etalink_db::{MetadataStore, SqliteMetadataStore};
use etalink_store::{FilesystemObjectStore, ObjectKey, ObjectStore, StoreLimits};
use support::{TestServer, manifest_for, upload_body};
use tempfile::tempdir;

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_etalink-server"))
}

#[test]
fn cleanup_bounds_output_and_rejects_invalid_limits_before_state_changes() {
    let directory = tempdir().expect("tempdir");
    let absent = directory.path().join("not-created");
    for limit in ["0", "1001"] {
        let output = binary()
            .args(["cleanup", "--data-dir"])
            .arg(&absent)
            .args(["--limit", limit])
            .output()
            .expect("run invalid cleanup");
        assert!(!output.status.success());
        assert!(!absent.exists());
    }

    let data = directory.path().join("state");
    let output = binary()
        .args(["cleanup", "--data-dir"])
        .arg(&data)
        .args(["--limit", "1"])
        .output()
        .expect("run cleanup");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary = String::from_utf8(output.stdout).expect("UTF-8 summary");
    assert_eq!(
        summary,
        "cleanup retention_tombstoned=0 uploads_seen=0 uploads_completed=0 tombstones_seen=0 tombstones_completed=0 failures=0\n"
    );
    assert!(!summary.contains(data.to_str().expect("path")));
}

#[test]
fn listener_excludes_listener_provisioning_and_cleanup_processes() {
    let directory = tempdir().expect("tempdir");
    let data = directory.path().join("state");
    fs::create_dir(&data).expect("data directory");
    let mut listener = binary()
        .args(["--data-dir"])
        .arg(&data)
        .args(["--bind", "127.0.0.1:0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start listener");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !data.join(".etalink-server.lock").exists() && Instant::now() < deadline {
        assert!(
            listener.try_wait().expect("listener status").is_none(),
            "listener exited"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        data.join(".etalink-server.lock").exists(),
        "listener did not acquire lock"
    );

    let second_listener = binary()
        .args(["--data-dir"])
        .arg(&data)
        .args(["--bind", "127.0.0.1:0"])
        .output()
        .expect("run second listener");
    assert!(!second_listener.status.success());
    assert!(String::from_utf8_lossy(&second_listener.stderr).contains("already in use"));

    let provision = binary()
        .args(["provision", "--data-dir"])
        .arg(&data)
        .args(["--namespace", "owner", "--scope", "upload", "--secret-file"])
        .arg(directory.path().join("token"))
        .output()
        .expect("run provisioning");
    assert!(!provision.status.success());
    assert!(!directory.path().join("token").exists());

    let cleanup = binary()
        .args(["cleanup", "--data-dir"])
        .arg(&data)
        .args(["--limit", "1"])
        .output()
        .expect("run cleanup beside listener");
    assert!(!cleanup.status.success());
    assert!(cleanup.stdout.is_empty());

    listener.kill().expect("stop listener");
    listener.wait().expect("reap listener");
    let output = binary()
        .args(["cleanup", "--data-dir"])
        .arg(&data)
        .args(["--limit", "1"])
        .output()
        .expect("cleanup after listener exit");
    assert!(output.status.success());
}

#[tokio::test]
async fn filesystem_cleanup_removes_only_expired_and_tombstoned_objects() {
    let server = TestServer::start().await;
    let credential = server
        .credential("owner", &[Scope::Upload, Scope::ReadPrivate, Scope::Delete])
        .await;
    let current = Timestamp::now().expect("system time").unix_seconds();
    server
        .clock
        .advance(-(server.limits.upload_expiry_seconds as i64 + 100));

    let abandoned_body = upload_body(
        &manifest_for("file", &["abandoned.bin"]),
        &[("abandoned.bin", 3)],
    );
    let abandoned = server
        .create_upload(&credential, "cleanup-expired", &abandoned_body)
        .await;
    assert!(abandoned.status.is_success());
    let abandoned = abandoned.json();
    let abandoned_version = abandoned["versionId"]
        .as_str()
        .expect("version ID")
        .to_owned();
    let abandoned_file = abandoned["files"][0]["fileId"]
        .as_str()
        .expect("file ID")
        .to_owned();
    assert!(
        server
            .put_file(
                &credential,
                abandoned["uploadId"].as_str().expect("upload ID"),
                &abandoned_file,
                b"old",
            )
            .await
            .status
            .is_success()
    );

    server
        .clock
        .advance(server.limits.upload_expiry_seconds as i64 + 100);
    // The store clock started at the wall clock when the server was built,
    // which can be a second before `current` was read; close that gap so the
    // offline cleanup (wall clock) and the store agree on what has expired.
    let lag = current - server.clock.now();
    if lag > 0 {
        server.clock.advance(lag);
    }
    assert!(server.clock.now() >= current);
    let active_body = upload_body(&manifest_for("file", &["active.bin"]), &[("active.bin", 4)]);
    let active_upload = server
        .create_upload(&credential, "cleanup-unexpired", &active_body)
        .await;
    assert!(active_upload.status.is_success());
    let active_upload = active_upload.json();
    let active_upload_version = active_upload["versionId"]
        .as_str()
        .expect("version ID")
        .to_owned();
    let active_upload_file = active_upload["files"][0]["fileId"]
        .as_str()
        .expect("file ID")
        .to_owned();
    assert!(
        server
            .put_file(
                &credential,
                active_upload["uploadId"].as_str().expect("upload ID"),
                &active_upload_file,
                b"live",
            )
            .await
            .status
            .is_success()
    );

    let active_committed = server
        .publish_file(&credential, "active.bin", b"stay")
        .await;
    let deleted = server
        .publish_file(&credential, "deleted.bin", b"gone")
        .await;
    assert!(
        server
            .delete(&deleted.artifact_uri(), Some(&credential))
            .await
            .status
            .is_success()
    );

    let data = server.layout().root().to_path_buf();
    server.metadata.close().await;
    fs::rename(data.join("storage"), data.join("objects"))
        .expect("move fixture storage into binary layout");
    let output = binary()
        .args(["cleanup", "--data-dir"])
        .arg(&data)
        .args(["--limit", "10"])
        .output()
        .expect("run cleanup command");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("uploads_completed=1"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("tombstones_completed=1"));

    let objects = FilesystemObjectStore::new(
        data.join("objects"),
        StoreLimits::from_limits(&Limits::conservative_defaults()).expect("limits"),
    )
    .expect("reopen objects");
    let object_key = |version: &str, file: &str| {
        ObjectKey::parse(&format!("versions/{version}/{file}")).expect("server key")
    };
    assert_eq!(
        objects
            .head(&object_key(&abandoned_version, &abandoned_file))
            .await,
        Err(Error::NotFound)
    );
    assert!(
        objects
            .head(&object_key(&active_upload_version, &active_upload_file))
            .await
            .is_ok()
    );
    assert!(
        objects
            .head(&object_key(
                &active_committed.version_id,
                &active_committed.file_ids[0]
            ))
            .await
            .is_ok()
    );
    assert!(
        objects
            .head(&object_key(&deleted.version_id, &deleted.file_ids[0]))
            .await
            .is_err()
    );

    let reopened = SqliteMetadataStore::open(
        data.join("metadata.sqlite"),
        Limits::conservative_defaults(),
    )
    .await
    .expect("reopen metadata");
    let secret = CredentialSecret::new(credential.secret).expect("credential secret");
    let principal = reopened
        .authenticate(&secret)
        .await
        .expect("authenticate after cleanup");
    assert_eq!(
        reopened
            .get_artifact(
                &principal,
                &etalink_core::ArtifactId::parse(&deleted.artifact_id).expect("artifact ID")
            )
            .await,
        Err(Error::NotFound)
    );
}

#[tokio::test]
async fn deletion_failures_leave_cleanup_candidates_retryable() {
    let server = TestServer::start().await;
    let credential = server
        .credential("owner", &[Scope::Upload, Scope::ReadPrivate, Scope::Delete])
        .await;
    let current = Timestamp::now().expect("system time").unix_seconds();
    server
        .clock
        .advance(-(server.limits.upload_expiry_seconds as i64 + 100));

    let body = upload_body(
        &manifest_for("file", &["abandoned.bin"]),
        &[("abandoned.bin", 3)],
    );
    let abandoned = server
        .create_upload(&credential, "cleanup-failure", &body)
        .await;
    assert!(abandoned.status.is_success());
    let abandoned = abandoned.json();
    let upload_id = abandoned["uploadId"]
        .as_str()
        .expect("upload ID")
        .to_owned();
    let abandoned_key = ObjectKey::parse(&format!(
        "versions/{}/{}",
        abandoned["versionId"].as_str().expect("version ID"),
        abandoned["files"][0]["fileId"].as_str().expect("file ID")
    ))
    .expect("server key");
    assert!(
        server
            .put_file(
                &credential,
                &upload_id,
                abandoned["files"][0]["fileId"].as_str().expect("file ID"),
                b"old",
            )
            .await
            .status
            .is_success()
    );

    server
        .clock
        .advance(server.limits.upload_expiry_seconds as i64 + 100);
    // The store clock started at the wall clock when the server was built,
    // which can be a second before `current` was read; close that gap so the
    // offline cleanup (wall clock) and the store agree on what has expired.
    let lag = current - server.clock.now();
    if lag > 0 {
        server.clock.advance(lag);
    }
    assert!(server.clock.now() >= current);
    let deleted = server
        .publish_file(&credential, "deleted.bin", b"gone")
        .await;
    assert!(
        server
            .delete(&deleted.artifact_uri(), Some(&credential))
            .await
            .status
            .is_success()
    );
    let deleted_key = ObjectKey::parse(&format!(
        "versions/{}/{}",
        deleted.version_id, deleted.file_ids[0]
    ))
    .expect("server key");

    for key in [&abandoned_key, &deleted_key] {
        let path = server
            .layout()
            .storage_root()
            .join("objects")
            .join(key.as_str());
        fs::remove_file(&path).expect("remove object before sabotage");
        fs::create_dir(&path).expect("replace object with an undeletable directory");
    }

    let data = server.layout().root().to_path_buf();
    server.metadata.close().await;
    fs::rename(data.join("storage"), data.join("objects"))
        .expect("move fixture storage into binary layout");
    let output = binary()
        .args(["cleanup", "--data-dir"])
        .arg(&data)
        .args(["--limit", "10"])
        .output()
        .expect("run cleanup command");
    assert!(!output.status.success());
    let summary = String::from_utf8(output.stdout).expect("UTF-8 summary");
    assert!(summary.contains("uploads_completed=0"));
    assert!(summary.contains("tombstones_completed=0"));
    assert!(summary.contains("failures=2"));

    let reopened = SqliteMetadataStore::open(
        data.join("metadata.sqlite"),
        Limits::conservative_defaults(),
    )
    .await
    .expect("reopen metadata");
    let uploads = reopened
        .cleanup_eligible(Timestamp::now().expect("system time"), 10)
        .await
        .expect("eligible uploads");
    assert!(
        uploads
            .iter()
            .any(|candidate| candidate.upload_id.as_str() == upload_id)
    );
    let tombstones = reopened
        .tombstone_cleanup_eligible(10)
        .await
        .expect("eligible tombstones");
    assert!(
        tombstones
            .iter()
            .any(|candidate| candidate.artifact_id.as_str() == deleted.artifact_id)
    );
}
