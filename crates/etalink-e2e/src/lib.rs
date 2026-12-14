//! End-to-end harness: the real `etalink-server` and `etalink` binaries.
//!
//! A [`Stack`] owns one disposable data directory, provisions credentials with
//! the real `etalink-server provision` command, starts the real server on two
//! loopback ports (the private API and the public listener), and runs the real
//! CLI against it. Tests then fetch public URLs from the public listener with a
//! raw HTTP client ([`http`]), as a browser would.
//!
//! Binary lookup:
//!
//! 1. `ETALINK_SERVER_BIN` and `ETALINK_BIN` name the executables. The Nix
//!    `e2e` check sets both to the already-built package, so nothing is rebuilt.
//! 2. Otherwise the executables are taken from the cargo target directory of
//!    the running test. When they are missing, or older than any source file
//!    of the other workspace crates, one `cargo build -p etalink-server -p
//!    etalink-cli` runs first, so a plain `cargo test -p etalink-e2e` never
//!    runs stale binaries, while `cargo test --workspace` (which has just
//!    built them) does not build them twice. Set `ETALINK_E2E_NO_BUILD=1` to
//!    skip the check.
//!
//! Everything is loopback-only, synthetic, and removed with the temporary
//! directory. Nothing here talks to a real service or reads a real credential.

pub mod http;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// Every scope the provisioning command accepts.
pub const ALL_SCOPES: &[&str] = &["upload", "read_private", "delete", "publish_public"];

/// Credential used by the default stack: namespace `owner`, every scope.
pub const OWNER: &str = "owner";
/// Credential in another namespace (`other`), every scope.
pub const OTHER: &str = "other";
/// Credential in namespace `owner` limited to `upload`.
pub const UPLOAD_ONLY: &str = "upload-only";
/// Credential in namespace `owner` that cannot create public links.
pub const NO_PUBLISH: &str = "no-publish";

struct Binaries {
    server: PathBuf,
    cli: PathBuf,
}

fn binaries() -> &'static Binaries {
    static BINARIES: OnceLock<Binaries> = OnceLock::new();
    BINARIES.get_or_init(|| {
        let server = std::env::var_os("ETALINK_SERVER_BIN").map(PathBuf::from);
        let cli = std::env::var_os("ETALINK_BIN").map(PathBuf::from);
        let (server, cli) = match (server, cli) {
            (Some(server), Some(cli)) => (server, cli),
            (None, None) => {
                let directory = target_profile_dir();
                if std::env::var_os("ETALINK_E2E_NO_BUILD").is_none() && is_stale(&directory) {
                    build_binaries(&directory);
                }
                (directory.join("etalink-server"), directory.join("etalink"))
            }
            _ => panic!("set both ETALINK_SERVER_BIN and ETALINK_BIN, or neither"),
        };
        for binary in [&server, &cli] {
            assert!(binary.is_file(), "missing executable {}", binary.display());
        }
        Binaries { server, cli }
    })
}

/// `target/<profile>`, taken from the path of the running test executable
/// (`target/<profile>/deps/<test>`), so `CARGO_TARGET_DIR` and custom profiles
/// are honored without guessing.
fn target_profile_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("test executable path");
    exe.parent()
        .and_then(Path::parent)
        .expect("test executable has no target profile directory")
        .to_path_buf()
}

/// True when a binary is missing or older than a source file of the crates
/// that build it. Any doubt (an unreadable directory, no timestamp) counts as
/// stale, because a needless build is cheap and a stale binary is not.
fn is_stale(profile_dir: &Path) -> bool {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let oldest_binary = ["etalink-server", "etalink"]
        .iter()
        .map(|name| fs::metadata(profile_dir.join(name)).and_then(|meta| meta.modified()))
        .collect::<Result<Vec<_>, _>>()
        .map(|times| times.into_iter().min());
    let Ok(Some(oldest_binary)) = oldest_binary else {
        return true;
    };
    let mut newest_source = None;
    let mut pending = vec![
        workspace.join("Cargo.toml"),
        workspace.join("Cargo.lock"),
        workspace.join("crates"),
    ];
    while let Some(path) = pending.pop() {
        let Ok(meta) = fs::metadata(&path) else {
            return true;
        };
        if meta.is_dir() {
            // This crate holds tests only; its edits do not change a binary.
            if path.file_name().is_some_and(|name| name == "etalink-e2e") {
                continue;
            }
            let Ok(entries) = fs::read_dir(&path) else {
                return true;
            };
            pending.extend(
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path()),
            );
        } else {
            let Ok(modified) = meta.modified() else {
                return true;
            };
            newest_source = newest_source.max(Some(modified));
        }
    }
    newest_source.is_none_or(|newest| newest > oldest_binary)
}

fn build_binaries(profile_dir: &Path) {
    let profile = profile_dir
        .file_name()
        .and_then(|name| name.to_str())
        .expect("profile directory name");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.args([
        "build",
        "--quiet",
        "-p",
        "etalink-server",
        "-p",
        "etalink-cli",
    ]);
    match profile {
        "debug" => {}
        "release" => {
            command.arg("--release");
        }
        other => {
            command.args(["--profile", other]);
        }
    }
    let status = command
        .status()
        .expect("cannot run cargo to build the binaries");
    assert!(status.success(), "cargo build of the binaries failed");
}

/// Name of the limits document in a stack's directory, when it has one.
const LIMITS_FILE: &str = "limits.json";

/// Which credentials and listeners a [`Stack`] has.
#[derive(Debug, Clone)]
pub struct Options {
    /// Start the public listener (`--public-bind`, `--public-base-url`).
    pub public_listener: bool,
    /// `(name, namespace, scopes)` credentials to provision before start.
    pub credentials: Vec<(String, String, Vec<String>)>,
    /// A complete limits document for `--limits`; `None` uses the built-in
    /// defaults.
    pub limits: Option<Value>,
    /// The body of a `[limits]` table in the configuration file (its
    /// `key = value` lines); `None` writes no table.
    pub limits_table: Option<String>,
    /// The body of a `[public.link_preview]` table (its `key = value` lines).
    /// `Some` writes the table, with the `[public]` table it belongs to, into
    /// the configuration file; `None` leaves link previews off. Requires
    /// [`Options::public_listener`].
    pub link_preview: Option<String>,
    /// Presentation Profiles to enable (`[public] presentation_profiles`).
    /// Non-empty writes the `[public]` table. Requires
    /// [`Options::public_listener`].
    pub presentation_profiles: Vec<String>,
    /// Write `[public] site_base_url = "http://localhost:<public port>"`, so
    /// the site of a `direct-v1` publication is `<label>.localhost:<port>`.
    /// Requires [`Options::public_listener`].
    pub site_base: bool,
    /// The server's `RUST_LOG`; `None` is `info`.
    pub log_filter: Option<String>,
    /// `[server] allowed_authorities`: names the private listener answers to
    /// besides its address.
    pub allowed_authorities: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        let credential = |name: &str, namespace: &str, scopes: &[&str]| {
            (
                name.to_owned(),
                namespace.to_owned(),
                scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            )
        };
        Self {
            public_listener: true,
            credentials: vec![
                credential(OWNER, "owner", ALL_SCOPES),
                credential(OTHER, "other", ALL_SCOPES),
                credential(UPLOAD_ONLY, "owner", &["upload"]),
                credential(NO_PUBLISH, "owner", &["upload", "read_private", "delete"]),
            ],
            limits: None,
            limits_table: None,
            link_preview: None,
            presentation_profiles: Vec::new(),
            site_base: false,
            log_filter: None,
            allowed_authorities: Vec::new(),
        }
    }
}

/// Result of one CLI run.
#[derive(Debug)]
pub struct Run {
    /// Process exit code.
    pub code: i32,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
}

impl Run {
    /// Requires exit code 0 and returns the run.
    ///
    /// # Panics
    ///
    /// Panics with the captured output when the command failed.
    pub fn ok(&self) -> &Self {
        assert_eq!(
            self.code, 0,
            "command failed\nstdout: {}\nstderr: {}",
            self.stdout, self.stderr
        );
        self
    }

    /// The single JSON object a successful `--json` command prints.
    ///
    /// # Panics
    ///
    /// Panics unless the command succeeded and printed one JSON document.
    pub fn json(&self) -> Value {
        self.ok();
        serde_json::from_str(self.stdout.trim())
            .unwrap_or_else(|error| panic!("stdout is not JSON ({error}): {}", self.stdout))
    }

    /// Requires a failure with `exit_code` and the given JSON error code, and
    /// returns the error envelope.
    ///
    /// # Panics
    ///
    /// Panics when the exit code or the error code differs.
    pub fn failed(&self, exit_code: i32, error_code: &str) -> Value {
        assert_eq!(
            self.code, exit_code,
            "unexpected exit code\nstdout: {}\nstderr: {}",
            self.stdout, self.stderr
        );
        let line = self
            .stderr
            .lines()
            .rev()
            .find(|line| line.starts_with('{'))
            .unwrap_or_else(|| panic!("no JSON error on stderr: {}", self.stderr));
        let envelope: Value = serde_json::from_str(line).expect("error envelope");
        assert_eq!(
            envelope["error"]["code"], error_code,
            "unexpected error code: {line}"
        );
        envelope
    }
}

/// A running server, its data directory, and its credentials.
pub struct Stack {
    dir: tempfile::TempDir,
    private: SocketAddr,
    public: Option<SocketAddr>,
    secrets: BTreeMap<String, String>,
    server: Option<Child>,
    counter: u32,
    link_preview: Option<String>,
    presentation_profiles: Vec<String>,
    site_base: bool,
    log_filter: Option<String>,
    allowed_authorities: Vec<String>,
    limits_table: Option<String>,
}

impl Stack {
    /// Starts the default stack: public listener and the four default credentials.
    pub fn start() -> Self {
        Self::start_with(&Options::default())
    }

    /// Starts a stack with `options`.
    ///
    /// # Panics
    ///
    /// Panics when provisioning or startup fails after several port attempts.
    pub fn start_with(options: &Options) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("etalink-e2e.")
            .tempdir()
            .expect("temporary directory");
        fs::create_dir(dir.path().join("data")).expect("data dir");
        fs::create_dir(dir.path().join("work")).expect("work dir");
        prepare_directory(dir.path());
        let mut secrets = BTreeMap::new();
        for (name, namespace, scopes) in &options.credentials {
            let secret_file = dir.path().join(format!("secret-{name}"));
            let mut command = server_command(dir.path());
            command.args(["provision", "--namespace", namespace]);
            for scope in scopes {
                command.args(["--scope", scope]);
            }
            command.arg("--secret-file").arg(&secret_file);
            command.arg("--data-dir").arg(dir.path().join("data"));
            let output = command.output().expect("run provision");
            assert!(
                output.status.success(),
                "provision failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            secrets.insert(
                name.clone(),
                fs::read_to_string(&secret_file).expect("secret file"),
            );
        }
        if let Some(limits) = &options.limits {
            fs::write(dir.path().join(LIMITS_FILE), limits.to_string()).expect("limits file");
        }
        let mut stack = Self {
            dir,
            private: SocketAddr::from(([127, 0, 0, 1], 0)),
            public: None,
            secrets,
            server: None,
            counter: 0,
            link_preview: options.link_preview.clone(),
            presentation_profiles: options.presentation_profiles.clone(),
            site_base: options.site_base,
            log_filter: options.log_filter.clone(),
            allowed_authorities: options.allowed_authorities.clone(),
            limits_table: options.limits_table.clone(),
        };
        // A port picked by binding port 0 can be taken before the server binds
        // it, so a failed start retries with new ports.
        for attempt in 1..=5 {
            stack.private = free_address();
            stack.public = options.public_listener.then(free_address);
            match stack.spawn_server() {
                Ok(()) => return stack,
                Err(reason) if attempt == 5 => panic!("server did not start: {reason}"),
                Err(_) => {}
            }
        }
        unreachable!("the loop returns or panics")
    }

    fn spawn_server(&mut self) -> Result<(), String> {
        let public_table = self
            .public
            .filter(|_| {
                self.link_preview.is_some()
                    || !self.presentation_profiles.is_empty()
                    || self.site_base
            })
            .map(|public| {
                public_toml(
                    public,
                    &self.presentation_profiles,
                    self.link_preview.as_deref(),
                    self.site_base,
                )
            });
        let limits_table = self
            .limits_table
            .as_deref()
            .map(|body| format!("\n[limits]\n{body}\n"));
        let extra = [public_table.as_deref(), limits_table.as_deref()]
            .into_iter()
            .flatten()
            .collect::<String>();
        // Rewritten on every start, so a restart can change the table.
        write_config(
            self.dir.path(),
            &self.allowed_authorities,
            (!extra.is_empty()).then_some(extra.as_str()),
        );
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .expect("server log");
        let mut command = server_command(self.dir.path());
        if let Some(filter) = &self.log_filter {
            command.env("RUST_LOG", filter);
        }
        command
            .arg("--data-dir")
            .arg(self.dir.path().join("data"))
            .arg("--bind")
            .arg(self.private.to_string());
        let limits = self.dir.path().join(LIMITS_FILE);
        if limits.exists() {
            command.arg("--limits").arg(limits);
        }
        if let Some(public) = self.public {
            command
                .arg("--public-bind")
                .arg(public.to_string())
                .arg("--public-base-url")
                .arg(format!("http://{public}"));
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn etalink-server");
        let deadline = Instant::now() + Duration::from_secs(20);
        let addresses: Vec<SocketAddr> = std::iter::once(self.private).chain(self.public).collect();
        loop {
            if let Some(status) = child.try_wait().expect("poll server") {
                return Err(format!(
                    "server exited early with {status}: {}",
                    self.log_tail()
                ));
            }
            if addresses.iter().all(|address| healthy(*address)) {
                self.server = Some(child);
                return Ok(());
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("server not ready in 20s: {}", self.log_tail()));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn log_path(&self) -> PathBuf {
        self.dir.path().join("server.log")
    }

    fn log_tail(&self) -> String {
        let bytes = fs::read(self.log_path()).unwrap_or_default();
        let start = bytes.len().saturating_sub(4096);
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }

    /// What a failed test prints about its server: every warning and error of
    /// the whole log, then its last lines. The failures are what explain a
    /// broken test, and a busy server pushes them out of any fixed-size tail.
    fn failure_report(&self) -> String {
        const FAILURES: usize = 200;
        const TAIL: usize = 40;
        let log = self.server_log();
        let lines: Vec<&str> = log.lines().collect();
        let failures: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|line| line.contains("WARN") || line.contains("ERROR"))
            .collect();
        let mut report = format!(
            "--- etalink-server warnings and errors ({} of {} log lines) ---\n",
            failures.len(),
            lines.len()
        );
        for line in failures.iter().take(FAILURES) {
            report.push_str(line);
            report.push('\n');
        }
        if failures.len() > FAILURES {
            report.push_str(&format!("... {} more\n", failures.len() - FAILURES));
        }
        report.push_str("--- etalink-server log (tail) ---\n");
        for line in &lines[lines.len().saturating_sub(TAIL)..] {
            report.push_str(line);
            report.push('\n');
        }
        report
    }

    /// Copies the whole server log into `ETALINK_E2E_LOG_DIR`, when that is
    /// set, under the name of the running test. Returns where it went.
    fn keep_log(&self) -> Option<PathBuf> {
        let directory = PathBuf::from(std::env::var_os("ETALINK_E2E_LOG_DIR")?);
        fs::create_dir_all(&directory).ok()?;
        let thread = std::thread::current();
        let test: String = thread
            .name()
            .unwrap_or("unnamed")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        // A test may start several servers; none overwrites another's log.
        let kept = (0..)
            .map(|index| directory.join(format!("{test}.{index}.server.log")))
            .find(|path| !path.exists())?;
        fs::copy(self.log_path(), &kept).ok()?;
        Some(kept)
    }

    /// Everything the server wrote to stderr so far.
    pub fn server_log(&self) -> String {
        fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    /// Stops the server (SIGKILL, as in a crash) and waits for it to exit.
    pub fn stop(&mut self) {
        if let Some(mut child) = self.server.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Starts the server again on the same ports and data directory.
    ///
    /// # Panics
    ///
    /// Panics when the server does not become ready.
    pub fn restart(&mut self) {
        self.stop();
        self.spawn_server().expect("restart");
    }

    /// Restarts the server with another set of enabled Presentation Profiles,
    /// on the same ports and data directory.
    ///
    /// # Panics
    ///
    /// Panics when the server does not become ready.
    pub fn restart_with_profiles(&mut self, profiles: &[&str]) {
        self.presentation_profiles = profiles.iter().map(|name| (*name).to_owned()).collect();
        self.restart();
    }

    /// Address of the private API.
    pub fn private_addr(&self) -> SocketAddr {
        self.private
    }

    /// Address of the public listener.
    ///
    /// # Panics
    ///
    /// Panics when the stack has no public listener.
    pub fn public_addr(&self) -> SocketAddr {
        self.public.expect("this stack has no public listener")
    }

    /// `http://127.0.0.1:<port>` of the public listener: the configured base URL.
    pub fn public_base(&self) -> String {
        format!("http://{}", self.public_addr())
    }

    /// The secret of a provisioned credential.
    ///
    /// # Panics
    ///
    /// Panics for a name that was not provisioned.
    pub fn secret(&self, credential: &str) -> &str {
        self.secrets
            .get(credential)
            .unwrap_or_else(|| panic!("no credential {credential}"))
    }

    /// The explicit configuration file every server invocation of this stack is
    /// given with `--config`.
    pub fn config_path(&self) -> PathBuf {
        config_path_in(self.dir.path())
    }

    /// The decoy user configuration planted under [`Stack::home_dir`]: invalid
    /// TOML that the server fails on if it ever reads it.
    pub fn decoy_config_path(&self) -> PathBuf {
        self.home_dir().join(".config/etalink/config.toml")
    }

    /// The `HOME` the CLI and the server run with.
    pub fn home_dir(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// A request on the private API, authenticated as `credential` (or not at
    /// all for `None`).
    pub fn private_request(
        &self,
        credential: Option<&str>,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> http::Response {
        let authorization = credential.map(|name| format!("Bearer {}", self.secret(name)));
        let mut all: Vec<(&str, &str)> = headers.to_vec();
        if let Some(value) = &authorization {
            all.push(("Authorization", value));
        }
        http::send(self.private, method, target, &all, body)
    }

    /// The data directory (for assertions about on-disk state only).
    pub fn data_dir(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    /// Writes a bundle of `(relative path, bytes)` files into a fresh directory
    /// and returns it.
    ///
    /// # Panics
    ///
    /// Panics on a filesystem error.
    pub fn bundle(&mut self, files: &[(&str, &[u8])]) -> PathBuf {
        self.counter += 1;
        let root = self
            .dir
            .path()
            .join("work")
            .join(format!("bundle-{}", self.counter));
        for (path, bytes) in files {
            let target = root.join(path);
            fs::create_dir_all(target.parent().expect("parent")).expect("bundle directory");
            fs::write(target, bytes).expect("bundle file");
        }
        root
    }

    /// A scratch path inside the work directory (not created).
    pub fn scratch(&mut self, name: &str) -> PathBuf {
        self.counter += 1;
        self.dir
            .path()
            .join("work")
            .join(format!("{name}-{}", self.counter))
    }

    /// Runs `etalink --json <args>` as `credential`.
    pub fn cli(&self, credential: &str, args: &[&str]) -> Run {
        self.cli_with_token(self.secret(credential), args)
    }

    /// Runs `etalink --json <args>` with an explicit bearer secret.
    ///
    /// # Panics
    ///
    /// Panics when the CLI cannot be started.
    pub fn cli_with_token(&self, token: &str, args: &[&str]) -> Run {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        self.cli_os_with_token(token, &args)
    }

    /// Runs `etalink --json <args>` as `credential` with arguments that need
    /// not be UTF-8.
    pub fn cli_os(&self, credential: &str, args: &[&OsStr]) -> Run {
        self.cli_os_with_token(self.secret(credential), args)
    }

    /// Runs `artifact <args>` as `credential` in human mode (no `--json`), for
    /// assertions on the notes the CLI prints only to people.
    pub fn cli_human(&self, credential: &str, args: &[&str]) -> Run {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        self.cli_command(self.secret(credential), false, &args)
    }

    /// Starts `etalink --json <args>` as `credential` and kills it (SIGKILL)
    /// after `delay`, as a publisher that crashes part-way does. Returns the
    /// exit code when the command finished by itself first.
    ///
    /// # Panics
    ///
    /// Panics when the CLI cannot be started.
    pub fn cli_killed_after(
        &self,
        credential: &str,
        args: &[&str],
        delay: Duration,
    ) -> Option<i32> {
        let mut child = Command::new(&binaries().cli)
            .env_clear()
            .env("HOME", self.dir.path().join("home"))
            .env("ETALINK_ENDPOINT", format!("http://{}", self.private))
            .env("ETALINK_TOKEN", self.secret(credential))
            .arg("--json")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("run etalink");
        std::thread::sleep(delay);
        let finished = child.try_wait().expect("poll etalink");
        let _ = child.kill();
        let _ = child.wait();
        finished.map(|status| status.code().unwrap_or(-1))
    }

    /// Starts `etalink --json <args>` as `credential`, sends it `signal`
    /// (`TERM` or `INT`) after `delay`, and waits for it, as an operator or a
    /// supervisor that stops a publisher does. The code is -1 when the signal
    /// ended the process before the command handled it.
    ///
    /// # Panics
    ///
    /// Panics when the CLI or `kill` cannot be started.
    pub fn cli_signalled_after(
        &self,
        credential: &str,
        args: &[&str],
        delay: Duration,
        signal: &str,
    ) -> Run {
        let child = Command::new(&binaries().cli)
            .env_clear()
            .env("HOME", self.dir.path().join("home"))
            .env("ETALINK_ENDPOINT", format!("http://{}", self.private))
            .env("ETALINK_TOKEN", self.secret(credential))
            .arg("--json")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run etalink");
        std::thread::sleep(delay);
        // The child is not reaped yet, so its identifier cannot name another
        // process; the signal is lost only if the command already finished.
        let _ = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(child.id().to_string())
            .stderr(Stdio::null())
            .status()
            .expect("run kill");
        let output = child.wait_with_output().expect("wait for etalink");
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// Sends a request on the private API as `credential` and disconnects
    /// without reading the answer; see [`http::abandon`].
    pub fn abandon_private_request(
        &self,
        credential: &str,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: http::Abandoned<'_>,
    ) {
        let authorization = format!("Bearer {}", self.secret(credential));
        let mut all: Vec<(&str, &str)> = headers.to_vec();
        all.push(("Authorization", &authorization));
        http::abandon(self.private, method, target, &all, body);
    }

    /// Runs `etalink-server <args>` with this stack's configuration, for an
    /// offline subcommand such as `cleanup`. Those take the data-directory
    /// lock, so [`Stack::stop`] the server first.
    ///
    /// # Panics
    ///
    /// Panics when the server binary cannot be started.
    pub fn server_subcommand(&self, args: &[&str]) -> Run {
        let output = server_command(self.dir.path())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run etalink-server");
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn cli_os_with_token(&self, token: &str, args: &[&OsStr]) -> Run {
        self.cli_command(token, true, args)
    }

    /// Starts `etalink mcp <args>` as `credential` with stdin, stdout, and
    /// stderr piped, for a test that speaks the protocol to it. The caller
    /// closes stdin and waits for the child.
    ///
    /// # Panics
    ///
    /// Panics when the CLI cannot be started.
    pub fn mcp(&self, credential: &str, args: &[&str]) -> Child {
        Command::new(&binaries().cli)
            .env_clear()
            .env("HOME", self.dir.path().join("home"))
            .env("ETALINK_ENDPOINT", format!("http://{}", self.private))
            .env("ETALINK_TOKEN", self.secret(credential))
            .arg("mcp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run etalink mcp")
    }

    fn cli_command(&self, token: &str, json: bool, args: &[&OsStr]) -> Run {
        let mut command = Command::new(&binaries().cli);
        command
            .env_clear()
            .env("HOME", self.dir.path().join("home"))
            .env("ETALINK_ENDPOINT", format!("http://{}", self.private))
            .env("ETALINK_TOKEN", token);
        if json {
            command.arg("--json");
        }
        let output = command
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run artifact");
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// `GET` on the public listener.
    pub fn public_get(&self, target: &str) -> http::Response {
        http::get(self.public_addr(), target)
    }

    /// A request on the public listener.
    pub fn public_request(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
    ) -> http::Response {
        http::request(self.public_addr(), method, target, headers)
    }

    /// Path part of a public URL the CLI printed, after checking that it names
    /// this stack's public base URL.
    ///
    /// # Panics
    ///
    /// Panics when the URL does not start with the public base URL.
    pub fn url_path(&self, url: &str) -> String {
        let base = self.public_base();
        let path = url
            .strip_prefix(&base)
            .unwrap_or_else(|| panic!("{url} is not under {base}"));
        assert!(path.starts_with("/p/") && path.ends_with('/'), "{url}");
        path.to_owned()
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprint!("{}", self.failure_report());
            if let Some(kept) = self.keep_log() {
                eprintln!(
                    "--- whole etalink-server log kept at {} ---",
                    kept.display()
                );
            }
        }
        self.stop();
    }
}

/// The explicit configuration file of one disposable stack.
fn config_path_in(directory: &Path) -> PathBuf {
    directory.join("server.toml")
}

/// Writes everything a server invocation reads from the user's side of the
/// filesystem: a `HOME`, a decoy user configuration that is invalid on purpose,
/// and the explicit configuration the harness always passes.
///
/// The server looks for its configuration in `--config`, then the
/// `ETALINK_CONFIG` variable, then `$HOME/.config/...`, then
/// `/etc/etalink/config.toml`. Passing `--config` stops the search at
/// the first step, so neither the user's nor the system's file can select real
/// storage or credential sources; the invalid decoy fails the run loudly if
/// that ever stops being true.
fn prepare_directory(directory: &Path) {
    prepare_directory_with(directory, None);
}

/// The `[public]` table with the enabled profiles, then a
/// `[public.link_preview]` table when one is given. The addresses equal the
/// `--public-bind` and `--public-base-url` flags.
fn public_toml(
    public: SocketAddr,
    profiles: &[String],
    link_preview: Option<&str>,
    site_base: bool,
) -> String {
    let mut table = format!("\n[public]\nbind = \"{public}\"\nbase_url = \"http://{public}\"\n");
    if site_base {
        table.push_str(&format!(
            "site_base_url = \"http://localhost:{}\"\n",
            public.port()
        ));
    }
    if !profiles.is_empty() {
        let names: Vec<String> = profiles.iter().map(|name| format!("{name:?}")).collect();
        table.push_str(&format!("presentation_profiles = [{}]\n", names.join(", ")));
    }
    if let Some(body) = link_preview {
        table.push_str(&format!("\n[public.link_preview]\n{body}\n"));
    }
    table
}

fn prepare_directory_with(directory: &Path, extra: Option<&str>) {
    let home = directory.join("home");
    let decoy_dir = home.join(".config/etalink");
    fs::create_dir_all(&decoy_dir).expect("home directory");
    fs::write(
        decoy_dir.join("config.toml"),
        "decoy = this is not valid TOML and must never be read\n",
    )
    .expect("decoy configuration");
    write_config(directory, &[], extra);
}

/// Writes the harness configuration, followed by `extra` TOML.
fn write_config(directory: &Path, allowed_authorities: &[String], extra: Option<&str>) {
    let data = directory.join("data");
    let authorities = if allowed_authorities.is_empty() {
        String::new()
    } else {
        format!("allowed_authorities = {allowed_authorities:?}\n")
    };
    fs::write(
        config_path_in(directory),
        format!(
            "[server]\ndata_dir = {data:?}\n{authorities}\n[storage]\ntype = \"filesystem\"\npath = {objects:?}\n{extra}",
            objects = data.join("objects"),
            extra = extra.unwrap_or(""),
        ),
    )
    .expect("harness configuration");
}

fn server_command(directory: &Path) -> Command {
    let mut command = Command::new(&binaries().server);
    command
        .env_clear()
        .env("HOME", directory.join("home"))
        .env("RUST_LOG", "info")
        // Explicit configuration for every subcommand, filesystem storage in
        // the temporary directory.
        .arg("--config")
        .arg(config_path_in(directory));
    command
}

fn free_address() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("free loopback port")
}

fn healthy(address: SocketAddr) -> bool {
    std::net::TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok()
        && std::panic::catch_unwind(|| http::get(address, "/healthz").status == 200)
            .unwrap_or(false)
}

/// Runs `etalink-server <args>` against a fresh, empty data directory and
/// waits up to `wait` for it to exit.
///
/// Returns the exit result when the process exited by itself, or `None` when
/// it kept running (it is killed). A server that refuses its configuration
/// exits before it binds anything.
///
/// # Panics
///
/// Panics when the process cannot be started.
pub fn run_server_once(args: &[&str], wait: Duration) -> Option<Run> {
    let dir = tempfile::Builder::new()
        .prefix("etalink-e2e-once.")
        .tempdir()
        .expect("temporary directory");
    let data = dir.path().join("data");
    fs::create_dir(&data).expect("data dir");
    prepare_directory(dir.path());
    let mut command = server_command(dir.path());
    command.arg("--data-dir").arg(&data).args(args);
    wait_for_exit(command, wait)
}

fn wait_for_exit(mut command: Command, wait: Duration) -> Option<Run> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn etalink-server");
    let deadline = Instant::now() + wait;
    loop {
        if child.try_wait().expect("poll server").is_some() {
            let output = child.wait_with_output().expect("server output");
            return Some(Run {
                code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Like [`run_server_once`], with `extra` TOML (whole tables) appended to the
/// harness configuration file.
///
/// # Panics
///
/// Panics when the process cannot be started.
pub fn run_server_with_config(extra: &str, args: &[&str], wait: Duration) -> Option<Run> {
    let dir = tempfile::Builder::new()
        .prefix("etalink-e2e-once.")
        .tempdir()
        .expect("temporary directory");
    let data = dir.path().join("data");
    fs::create_dir(&data).expect("data dir");
    prepare_directory_with(dir.path(), Some(extra));
    let mut command = server_command(dir.path());
    command.arg("--data-dir").arg(&data).args(args);
    wait_for_exit(command, wait)
}

/// Like [`run_server_once`], with a `[public.link_preview]` table whose body is
/// `link_preview`. Both listeners get free loopback ports.
///
/// # Panics
///
/// Panics when the process cannot be started.
pub fn run_server_with_link_preview(link_preview: &str, wait: Duration) -> Option<Run> {
    run_server_with_public_table(&[], Some(link_preview), wait)
}

/// Like [`run_server_with_link_preview`], with `presentation_profiles` set to
/// these literal TOML values (for example `"\"data-viewer-v1\""`).
///
/// # Panics
///
/// Panics when the process cannot be started.
pub fn run_server_with_profiles(profiles: &[&str], wait: Duration) -> Option<Run> {
    let profiles: Vec<String> = profiles.iter().map(|value| (*value).to_owned()).collect();
    run_server_with_public_table(&profiles, None, wait)
}

fn run_server_with_public_table(
    profiles: &[String],
    link_preview: Option<&str>,
    wait: Duration,
) -> Option<Run> {
    let dir = tempfile::Builder::new()
        .prefix("etalink-e2e-once.")
        .tempdir()
        .expect("temporary directory");
    let data = dir.path().join("data");
    fs::create_dir(&data).expect("data dir");
    let (private, public) = (free_address(), free_address());
    let mut table = format!("\n[public]\nbind = \"{public}\"\nbase_url = \"http://{public}\"\n");
    if !profiles.is_empty() {
        table.push_str(&format!(
            "presentation_profiles = [{}]\n",
            profiles.join(", ")
        ));
    }
    if let Some(body) = link_preview {
        table.push_str(&format!("\n[public.link_preview]\n{body}\n"));
    }
    prepare_directory_with(dir.path(), Some(&table));
    let mut command = server_command(dir.path());
    command
        .arg("--data-dir")
        .arg(&data)
        .arg("--bind")
        .arg(private.to_string())
        .arg("--public-bind")
        .arg(public.to_string())
        .arg("--public-base-url")
        .arg(format!("http://{public}"));
    wait_for_exit(command, wait)
}

/// Seconds since the Unix epoch on this machine's clock.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before 1970")
        .as_secs()
}

/// Sleeps until this machine's clock is `margin` past the Unix second `target`.
pub fn sleep_until_after(target: u64, margin: Duration) {
    let target = UNIX_EPOCH + Duration::from_secs(target) + margin;
    if let Ok(remaining) = target.duration_since(SystemTime::now()) {
        std::thread::sleep(remaining);
    }
}
