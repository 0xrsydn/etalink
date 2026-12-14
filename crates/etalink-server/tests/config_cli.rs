//! `init`, `storage check`, and `migrate` through the real binary.
//!
//! Every run gets its own HOME and XDG_CONFIG_HOME, so the developer's own
//! configuration is never read.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output};

use bytes::Bytes;
use etalink_core::{FileId, VersionId};
use etalink_store::{
    FilesystemObjectStore, ObjectExpectation, ObjectKey, ObjectStore, StoreLimits,
};
use serde_json::Value;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_etalink-server");

fn run(home: &Path, args: &[&str]) -> Output {
    run_with(home, args, &[])
}

/// [`run`] with extra environment variables.
fn run_with(home: &Path, args: &[&str], env: &[(&str, &Path)]) -> Output {
    let mut command = Command::new(BIN);
    command
        .env_remove("ETALINK_CONFIG")
        .env_remove("ARTIFACT_SHARING_CONFIG");
    for (name, value) in env {
        command.env(name, value);
    }
    command
        .args(args)
        // A default that is relative to the working directory, such as the
        // data directory without `--data-dir`, stays inside the test's home.
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("RUST_LOG")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run etalink-server")
}

fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout is not JSON: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn stderr_json(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stderr);
    let line = text
        .lines()
        .rev()
        .find(|line| line.starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON error on stderr: {text}"));
    serde_json::from_str(line).unwrap()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn init_writes_a_private_configuration_and_checks_it() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("cfg/etalink/config.toml");
    let data = home.path().join("data");
    let config_text = config.to_str().unwrap();
    let output = run(
        home.path(),
        &[
            "init",
            "--non-interactive",
            "--storage",
            "filesystem",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            config_text,
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = stdout_json(&output);
    assert_eq!(report["ok"], true);
    assert_eq!(report["check"]["storage"]["type"], "filesystem");
    let steps: Vec<&str> = report["check"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["name"].as_str().unwrap())
        .collect();
    assert_eq!(steps, ["list", "write", "read", "delete"]);
    assert_eq!(mode(&config), 0o600);
    assert_eq!(mode(config.parent().unwrap()), 0o700);

    // The configuration is used by `storage check`.
    let check = run(
        home.path(),
        &["storage", "check", "--config", config_text, "--json"],
    );
    assert!(check.status.success());
    assert_eq!(stdout_json(&check)["ok"], true);

    // An existing file is never replaced without --force.
    let again = run(
        home.path(),
        &[
            "init",
            "--non-interactive",
            "--storage",
            "filesystem",
            "--output",
            config_text,
            "--json",
        ],
    );
    assert_eq!(again.status.code(), Some(2));
    assert!(
        stderr_json(&again)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--force")
    );
}

#[test]
fn non_interactive_init_lists_every_missing_flag() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let output = run(
        home.path(),
        &[
            "init",
            "--storage",
            "r2",
            "--output",
            config.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    let error = stderr_json(&output);
    let missing: Vec<&str> = error["error"]["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|flag| flag.as_str().unwrap())
        .collect();
    for flag in ["--account-id", "--bucket", "--credentials"] {
        assert!(missing.contains(&flag), "{missing:?}");
    }
    assert!(!config.exists(), "nothing is written on failure");
}

#[test]
fn inline_secrets_and_loose_credential_files_are_refused() {
    let home = TempDir::new().unwrap();
    let inline = home.path().join("inline.toml");
    std::fs::write(
        &inline,
        "[storage]\ntype = \"r2\"\naccount_id = \"0123456789abcdef0123456789abcdef\"\nbucket = \"etalink\"\nsecret_access_key = \"do-not-print-me\"\n",
    )
    .unwrap();
    let output = run(
        home.path(),
        &[
            "storage",
            "check",
            "--config",
            inline.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(!output.status.success());
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(all.contains("storage.secret_access_key"), "{all}");
    assert!(!all.contains("do-not-print-me"), "{all}");

    let credentials = home.path().join("r2.credentials.toml");
    std::fs::write(
        &credentials,
        "access_key_id = \"8f3a1c2d3e4f\"\nsecret_access_key = \"also-secret-0123456789\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o644)).unwrap();
    let config = home.path().join("r2.toml");
    std::fs::write(
        &config,
        format!(
            "[storage]\ntype = \"r2\"\naccount_id = \"0123456789abcdef0123456789abcdef\"\nbucket = \"etalink\"\n[storage.credentials]\nsource = \"file\"\npath = \"{}\"\n",
            credentials.display()
        ),
    )
    .unwrap();
    let output = run(
        home.path(),
        &[
            "storage",
            "check",
            "--config",
            config.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(!output.status.success());
    let message = stderr_json(&output)["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(message.contains("chmod 600"), "{message}");
    assert!(!message.contains("also-secret"), "{message}");
}

fn filesystem_config(path: &Path, data: &Path, objects: &Path) {
    std::fs::write(
        path,
        format!(
            "[server]\ndata_dir = \"{}\"\n\n[storage]\ntype = \"filesystem\"\npath = \"{}\"\n",
            data.display(),
            objects.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// A configuration file that fails to parse, so an error names the file that
/// was read.
fn broken_config(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "[server\n").unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn the_configuration_locations_from_before_the_rename_are_still_read() {
    let home = TempDir::new().unwrap();
    let check = ["storage", "check", "--json"];
    let legacy = home.path().join(".config/artifact-sharing/config.toml");
    let current = home.path().join(".config/etalink/config.toml");

    // Only the old location exists: it is read. A file that does not parse
    // shows which file that was.
    broken_config(&legacy);
    let output = run(home.path(), &check);
    assert!(!output.status.success());
    let message = stderr_json(&output)["error"]["message"].to_string();
    assert!(
        message.contains("artifact-sharing/config.toml"),
        "{message}"
    );

    // A file at the current location wins; the old one is not read.
    std::fs::create_dir_all(current.parent().unwrap()).unwrap();
    filesystem_config(
        &current,
        &home.path().join("data"),
        &home.path().join("objects"),
    );
    let output = run(home.path(), &check);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn the_configuration_variable_from_before_the_rename_is_still_read() {
    let home = TempDir::new().unwrap();
    let check = ["storage", "check", "--json"];
    let good = home.path().join("good.toml");
    filesystem_config(
        &good,
        &home.path().join("data"),
        &home.path().join("objects"),
    );
    let missing = home.path().join("missing.toml");

    // The old variable alone names the file.
    let output = run_with(home.path(), &check, &[("ARTIFACT_SHARING_CONFIG", &good)]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // An old variable that names a missing file is an error that names the
    // variable; the search does not go on to another location.
    let output = run_with(
        home.path(),
        &check,
        &[("ARTIFACT_SHARING_CONFIG", &missing)],
    );
    assert!(!output.status.success());
    let message = stderr_json(&output)["error"]["message"].to_string();
    assert!(message.contains("ARTIFACT_SHARING_CONFIG"), "{message}");
    assert!(message.contains("does not exist"), "{message}");

    // The current variable wins over the old one.
    let output = run_with(
        home.path(),
        &check,
        &[
            ("ETALINK_CONFIG", &good),
            ("ARTIFACT_SHARING_CONFIG", &missing),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn migrate_copies_verifies_and_switches_between_backends() {
    let home = TempDir::new().unwrap();
    let data = home.path().join("data");
    let old_objects = home.path().join("old-objects");
    let new_objects = home.path().join("new-objects");
    let active = home.path().join("config.toml");
    let target = home.path().join("target.toml");
    filesystem_config(&active, &data, &old_objects);
    filesystem_config(&target, &data, &new_objects);

    let store =
        FilesystemObjectStore::new(&old_objects, StoreLimits::new(1 << 20, 1 << 16).unwrap())
            .unwrap();
    let version = VersionId::generate().unwrap();
    for size in [5usize, 70_000] {
        let key = ObjectKey::for_version_file(&version, &FileId::generate().unwrap());
        let data = Bytes::from(vec![9u8; size]);
        let body: etalink_store::ByteStream = Box::pin(futures_util::stream::iter([Ok(data)]));
        store
            .put(&key, body, ObjectExpectation::of_size(size as u64))
            .await
            .unwrap();
    }

    // Without --yes and without a terminal, nothing happens.
    let refused = run(
        home.path(),
        &[
            "migrate",
            "--config",
            active.to_str().unwrap(),
            "--to",
            target.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(stderr_json(&refused)["error"]["missing"][0], "--yes");
    assert!(!new_objects.exists());

    let output = run(
        home.path(),
        &[
            "migrate",
            "--config",
            active.to_str().unwrap(),
            "--to",
            target.to_str().unwrap(),
            "--yes",
            "--switch",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = stdout_json(&output);
    assert_eq!(report["planned"]["objects"], 2);
    assert_eq!(report["copied"]["copied"], 2);
    assert_eq!(report["verification"]["missing"], 0);
    assert_eq!(report["switched"], true);

    // The active configuration now names the new backend; the old one is kept.
    let switched = std::fs::read_to_string(&active).unwrap();
    assert!(
        switched.contains(&new_objects.display().to_string()),
        "{switched}"
    );
    assert!(Path::new(&format!("{}.bak", active.display())).exists());
    assert_eq!(mode(&active), 0o600);

    // Migrating again to the same storage is refused.
    let same = run(
        home.path(),
        &[
            "migrate",
            "--config",
            active.to_str().unwrap(),
            "--to",
            target.to_str().unwrap(),
            "--yes",
            "--json",
        ],
    );
    assert_eq!(same.status.code(), Some(2));

    // An upload that arrived during the copy reaches the target through
    // --from with the kept backup.
    let late = ObjectKey::for_version_file(&version, &FileId::generate().unwrap());
    let body: etalink_store::ByteStream = Box::pin(futures_util::stream::iter([Ok(
        Bytes::from_static(b"late"),
    )]));
    store
        .put(&late, body, ObjectExpectation::of_size(4))
        .await
        .unwrap();
    let backup = format!("{}.bak", active.display());
    let final_pass = run(
        home.path(),
        &[
            "migrate",
            "--config",
            active.to_str().unwrap(),
            "--from",
            &backup,
            "--to",
            target.to_str().unwrap(),
            "--yes",
            "--json",
        ],
    );
    assert!(
        final_pass.status.success(),
        "{}",
        String::from_utf8_lossy(&final_pass.stderr)
    );
    let report = stdout_json(&final_pass);
    assert_eq!(report["copied"]["copied"], 1);
    assert_eq!(report["copied"]["skipped"], 2);
}

const PREVIEW_TABLE: &str =
    "[public.link_preview]\ntitle_color = \"#aabbcc\"\nsite_name = \"Kept\"\n";

fn config_with_preview(path: &Path, data: &Path, objects: &Path, table: &str) {
    std::fs::write(
        path,
        format!(
            "[server]\ndata_dir = \"{}\"\n\n[public]\nbind = \"127.0.0.1:8788\"\n\
             base_url = \"https://share.example.com\"\n{table}\n\
             [storage]\ntype = \"filesystem\"\npath = \"{}\"\n",
            data.display(),
            objects.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn check_validates_the_link_preview_table_like_startup() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    for (table, ok) in [
        (PREVIEW_TABLE, true),
        ("[public.link_preview]\ntitle_color = \"white\"\n", false),
        ("[public.link_preview]\nsite_name = \"\"\n", false),
        (
            "[public.link_preview]\ntemplate = \"/nonexistent/card.png\"\n",
            false,
        ),
    ] {
        config_with_preview(&config, &data, &objects, table);
        let output = run(
            home.path(),
            &["storage", "check", "--config", config.to_str().unwrap()],
        );
        assert_eq!(output.status.success(), ok, "{table}");
        if !ok {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("link"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
fn check_validates_presentation_profiles_like_startup() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    for (line, ok) in [
        ("presentation_profiles = []\n", true),
        ("presentation_profiles = [\"data-viewer-v1\"]\n", true),
        ("presentation_profiles = [\"data-viewer-v2\"]\n", false),
        ("presentation_profiles = [\"Data-Viewer-V1\"]\n", false),
        (
            "presentation_profiles = [\"data-viewer-v1\", \"data-viewer-v1\"]\n",
            false,
        ),
        ("presentation_profiles = \"data-viewer-v1\"\n", false),
    ] {
        config_with_preview(&config, &data, &objects, line);
        let output = run(
            home.path(),
            &["storage", "check", "--config", config.to_str().unwrap()],
        );
        assert_eq!(
            output.status.success(),
            ok,
            "{line}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // A value of the wrong type is a TOML decoding error, reported as for
        // every other key; the profile rules name the key.
        if !ok && line.contains('[') {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("presentation_profiles"), "{stderr}");
            assert!(
                !stderr.contains("Data-Viewer"),
                "the value is not echoed: {stderr}"
            );
        }
    }
}

#[test]
fn init_force_keeps_presentation_profiles_or_refuses() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    config_with_preview(
        &config,
        &data,
        &objects,
        "presentation_profiles = [\"data-viewer-v1\"]\n",
    );
    let original = std::fs::read_to_string(&config).unwrap();
    let init = |extra: &[&str]| {
        let mut args = vec![
            "init",
            "--non-interactive",
            "--force",
            "--storage",
            "filesystem",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            config.to_str().unwrap(),
            "--json",
        ];
        args.extend_from_slice(extra);
        run(home.path(), &args)
    };
    let refused = init(&[]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        stderr_json(&refused)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("presentation_profiles")
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
    let kept = init(&[
        "--public-bind",
        "127.0.0.1:8799",
        "--public-base-url",
        "https://other.example.com",
    ]);
    assert!(
        kept.status.success(),
        "{}",
        String::from_utf8_lossy(&kept.stderr)
    );
    let rewritten = std::fs::read_to_string(&config).unwrap();
    assert!(rewritten.contains("data-viewer-v1"), "{rewritten}");
}

#[test]
fn check_validates_the_site_base_like_startup() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    let direct = "presentation_profiles = [\"direct-v1\"]\n";
    for (lines, ok, names) in [
        (
            "site_base_url = \"https://example.page\"\n".to_owned(),
            true,
            "",
        ),
        (
            format!("site_base_url = \"https://example.page\"\n{direct}"),
            true,
            "",
        ),
        // The profile needs somewhere to serve from.
        (direct.to_owned(), false, "site_base_url"),
        // The share origin, a name inside it, and a name it is inside.
        (
            "site_base_url = \"https://share.example.com\"\n".to_owned(),
            false,
            "separate",
        ),
        (
            "site_base_url = \"https://sites.share.example.com\"\n".to_owned(),
            false,
            "separate",
        ),
        (
            "site_base_url = \"https://example.com\"\n".to_owned(),
            false,
            "separate",
        ),
        (
            "site_base_url = \"http://example.page\"\n".to_owned(),
            false,
            "https",
        ),
        (
            "site_base_url = \"https://127.0.0.1\"\n".to_owned(),
            false,
            "domain",
        ),
        (
            "site_base_url = \"https://example.page/sites\"\n".to_owned(),
            false,
            "path",
        ),
        ("site_base_url = 5\n".to_owned(), false, ""),
    ] {
        config_with_preview(&config, &data, &objects, &lines);
        let output = run(
            home.path(),
            &["storage", "check", "--config", config.to_str().unwrap()],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), ok, "{lines}: {stderr}");
        assert!(stderr.contains(names), "{lines}: {stderr}");
    }
}

#[test]
fn init_force_keeps_the_site_base_or_refuses() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    config_with_preview(
        &config,
        &data,
        &objects,
        "site_base_url = \"https://example.page\"\npresentation_profiles = [\"direct-v1\"]\n",
    );
    let original = std::fs::read_to_string(&config).unwrap();
    let init = |extra: &[&str]| {
        let mut args = vec![
            "init",
            "--non-interactive",
            "--force",
            "--storage",
            "filesystem",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            config.to_str().unwrap(),
            "--json",
        ];
        args.extend_from_slice(extra);
        run(home.path(), &args)
    };
    let refused = init(&[]);
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
    let kept = init(&[
        "--public-bind",
        "127.0.0.1:8799",
        "--public-base-url",
        "https://other.example.com",
    ]);
    assert!(
        kept.status.success(),
        "{}",
        String::from_utf8_lossy(&kept.stderr)
    );
    let rewritten = std::fs::read_to_string(&config).unwrap();
    assert!(
        rewritten.contains("site_base_url = \"https://example.page\""),
        "{rewritten}"
    );
    assert!(rewritten.contains("direct-v1"), "{rewritten}");
}

fn config_with_authorities(path: &Path, data: &Path, objects: &Path, line: &str) {
    std::fs::write(
        path,
        format!(
            "[server]\ndata_dir = \"{}\"\n{line}\n\
             [storage]\ntype = \"filesystem\"\npath = \"{}\"\n",
            data.display(),
            objects.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn check_validates_allowed_authorities_like_startup() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    for (line, ok) in [
        ("allowed_authorities = []\n", true),
        (
            "allowed_authorities = [\"node.tail1234.ts.net:8787\", \"[fd7a:115c:a1e0::1]:8787\"]\n",
            true,
        ),
        ("allowed_authorities = [\"node.tail1234.ts.net\"]\n", false),
        (
            "allowed_authorities = [\"*.tail1234.ts.net:8787\"]\n",
            false,
        ),
        (
            "allowed_authorities = [\"node.tail1234.ts.net.:8787\"]\n",
            false,
        ),
        (
            "allowed_authorities = [\"https://node.example:8787\"]\n",
            false,
        ),
        (
            "allowed_authorities = [\"node.example:8787\", \"NODE.example:8787\"]\n",
            false,
        ),
        ("allowed_authorities = \"node.example:8787\"\n", false),
    ] {
        config_with_authorities(&config, &data, &objects, line);
        let output = run(
            home.path(),
            &["storage", "check", "--config", config.to_str().unwrap()],
        );
        assert_eq!(
            output.status.success(),
            ok,
            "{line}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // A value of the wrong type is a TOML decoding error, reported as for
        // every other key; the authority rules name the setting.
        if !ok && line.contains('[') {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("allowed_authorities") || stderr.contains("allowed authority"),
                "{stderr}"
            );
        }
    }
}

#[test]
fn init_force_keeps_allowed_authorities() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    config_with_authorities(
        &config,
        &data,
        &objects,
        "allowed_authorities = [\"node.tail1234.ts.net:8787\"]\n",
    );
    for data_dir in [Some(data.to_str().unwrap()), None] {
        let mut args = vec![
            "init",
            "--non-interactive",
            "--force",
            "--storage",
            "filesystem",
            "--output",
            config.to_str().unwrap(),
            "--json",
        ];
        if let Some(data_dir) = data_dir {
            args.extend_from_slice(&["--data-dir", data_dir]);
        }
        let kept = run(home.path(), &args);
        assert!(
            kept.status.success(),
            "{}",
            String::from_utf8_lossy(&kept.stderr)
        );
        let rewritten = std::fs::read_to_string(&config).unwrap();
        assert!(
            rewritten.contains("allowed_authorities = [\"node.tail1234.ts.net:8787\"]"),
            "{data_dir:?}: {rewritten}"
        );
    }
    // Without --data-dir the check used the default inside the home.
    assert!(home.path().join("artifact-data").is_dir());
}

#[test]
fn init_force_keeps_the_link_preview_table_or_refuses() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    config_with_preview(&config, &data, &objects, PREVIEW_TABLE);
    let original = std::fs::read_to_string(&config).unwrap();
    let init = |extra: &[&str]| {
        let mut args = vec![
            "init",
            "--non-interactive",
            "--force",
            "--storage",
            "filesystem",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            config.to_str().unwrap(),
            "--json",
        ];
        args.extend_from_slice(extra);
        run(home.path(), &args)
    };

    // Without the public values the table has nowhere to live: refuse and leave
    // the file as it was.
    let refused = init(&[]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        stderr_json(&refused)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("link_preview")
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);

    // With them the table survives the rewrite.
    let kept = init(&[
        "--public-bind",
        "127.0.0.1:8799",
        "--public-base-url",
        "https://other.example.com",
    ]);
    assert!(
        kept.status.success(),
        "{}",
        String::from_utf8_lossy(&kept.stderr)
    );
    let rewritten = std::fs::read_to_string(&config).unwrap();
    assert!(rewritten.contains("other.example.com"), "{rewritten}");
    assert!(rewritten.contains("link_preview"), "{rewritten}");
    assert!(rewritten.contains("#aabbcc"), "{rewritten}");
    assert!(rewritten.contains("Kept"), "{rewritten}");
}

#[test]
fn init_force_refuses_an_existing_file_it_cannot_read_and_writes_nothing() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    let init = |force: bool| {
        let mut args = vec![
            "init",
            "--non-interactive",
            "--storage",
            "filesystem",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            config.to_str().unwrap(),
            "--public-bind",
            "127.0.0.1:8799",
            "--public-base-url",
            "https://other.example.com",
            "--json",
        ];
        if force {
            args.push("--force");
        }
        run(home.path(), &args)
    };

    // A valid table plus an unrelated unknown key, and a syntax error.
    let with_unknown = format!("mystery_key = 1\n{PREVIEW_TABLE}");
    let broken = "[public\nsecret-looking = oops\n".to_owned();
    for text in [with_unknown, broken] {
        std::fs::write(&config, &text).unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
        let before = std::fs::read(&config).unwrap();

        let refused = init(true);
        assert_eq!(refused.status.code(), Some(2), "{text}");
        let message = stderr_json(&refused)["error"]["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(message.contains("Fix the file"), "{message}");
        assert!(message.contains("remove it"), "{message}");
        for echoed in ["mystery_key", "secret-looking", "oops", "#aabbcc"] {
            assert!(!message.contains(echoed), "{message}");
        }
        assert_eq!(std::fs::read(&config).unwrap(), before, "{text}");
        assert!(!config.with_extension("tmp").exists());

        // Without --force the file is refused as before and left alone.
        let plain = init(false);
        assert!(!plain.status.success());
        assert!(
            stderr_json(&plain)["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--force")
                || stderr_json(&plain)["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("link_preview")
        );
        assert_eq!(std::fs::read(&config).unwrap(), before, "{text}");
    }

    // A missing file is created, with or without --force.
    std::fs::remove_file(&config).unwrap();
    let created = init(true);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("other.example.com"));
    assert!(!text.contains("link_preview"));

    // A valid file with the table is still carried over.
    config_with_preview(&config, &data, &objects, PREVIEW_TABLE);
    let kept = init(true);
    assert!(
        kept.status.success(),
        "{}",
        String::from_utf8_lossy(&kept.stderr)
    );
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains("#aabbcc")
    );
}

#[tokio::test]
async fn migrate_switch_keeps_the_link_preview_table() {
    let home = TempDir::new().unwrap();
    let data = home.path().join("data");
    let active = home.path().join("config.toml");
    let target = home.path().join("target.toml");
    config_with_preview(&active, &data, &home.path().join("old"), PREVIEW_TABLE);
    filesystem_config(&target, &data, &home.path().join("new"));
    let output = run(
        home.path(),
        &[
            "migrate",
            "--config",
            active.to_str().unwrap(),
            "--to",
            target.to_str().unwrap(),
            "--yes",
            "--switch",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let switched = std::fs::read_to_string(&active).unwrap();
    assert!(switched.contains("link_preview"), "{switched}");
    assert!(switched.contains("#aabbcc"), "{switched}");
    assert!(switched.contains("Kept"), "{switched}");
}

#[test]
fn check_validates_the_limits_table_like_startup() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    let document = home.path().join("limits.json");
    std::fs::write(&document, "{\"maxFiles\":1}").unwrap();
    for (lines, ok, expected) in [
        ("\n[limits]\nmax_files = 600\n", true, ""),
        ("\n[limits]\n", true, ""),
        (
            "\n[limits]\nmax_files = 0\n",
            false,
            "limits.max_files must be greater than zero",
        ),
        (
            "\n[limits]\nmax_file_bytes = 1048576\n",
            false,
            "limits.max_range_bytes must not exceed limits.max_file_bytes",
        ),
        ("\n[limits]\nmax_everything = 1\n", false, "max_everything"),
        // The limits document is checked too: this one names one limit only.
        (
            &format!("limits = {:?}\n", document.display().to_string()),
            false,
            "missing field",
        ),
        (
            &format!(
                "limits = {:?}\n\n[limits]\nmax_files = 600\n",
                document.display().to_string()
            ),
            false,
            "not both",
        ),
    ] {
        config_with_authorities(&config, &data, &objects, lines);
        let output = run(
            home.path(),
            &["storage", "check", "--config", config.to_str().unwrap()],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), ok, "{lines}: {stderr}");
        assert!(
            stderr.contains(expected),
            "{lines}: wanted {expected:?}: {stderr}"
        );
    }
}

#[test]
fn init_force_keeps_the_limits_table() {
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");
    let (data, objects) = (home.path().join("data"), home.path().join("objects"));
    config_with_authorities(
        &config,
        &data,
        &objects,
        "\n[limits]\nmax_files = 600\nmax_title_chars = 120\n",
    );
    let kept = run(
        home.path(),
        &[
            "init",
            "--non-interactive",
            "--force",
            "--storage",
            "filesystem",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            config.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(
        kept.status.success(),
        "{}",
        String::from_utf8_lossy(&kept.stderr)
    );
    let rewritten = std::fs::read_to_string(&config).unwrap();
    assert!(
        rewritten.contains("[limits]\nmax_files = 600\nmax_title_chars = 120"),
        "{rewritten}"
    );
}
