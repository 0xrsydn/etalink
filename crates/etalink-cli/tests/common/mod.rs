//! Disposable in-process stub of the private API.
//!
//! The stub is a real HTTP server on a loopback port with an ephemeral address.
//! It exists so the CLI can be exercised end to end without contacting anything:
//! no test in this crate talks to a real endpoint, and no test needs a
//! credential that is valid anywhere.
//!
//! The stub records every request it received, including the bytes of the body,
//! and answers from a handler that each test can wrap. The default handler
//! implements the contract of `docs/API_CONTRACT.md` closely enough for a
//! publish, an inspect, a download, and a delete, and computes SHA-256 itself so
//! that a client comparing digests is really being tested.

#![allow(dead_code)]

use std::collections::HashMap;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// The longest one CLI invocation may run before the harness kills it.
const INVOCATION_TIMEOUT: Duration = Duration::from_secs(120);
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::body::{Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::any;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Bearer secret used by the tests. Not a credential anywhere: it is a fixed
/// string that only a disposable stub ever sees.
pub const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// Identifiers the stub answers with.
pub const ARTIFACT_ID: &str = "art_00000000000000000000000000000011";
/// Version identifier the stub answers with.
pub const VERSION_ID: &str = "ver_00000000000000000000000000000012";
/// Upload identifier the stub answers with.
pub const UPLOAD_ID: &str = "upl_00000000000000000000000000000013";
/// Publication identifier the stub answers with.
pub const PUBLICATION_ID: &str = "pub_00000000000000000000000000000014";
/// Public URL the stub answers with.
pub const PUBLIC_URL: &str = "https://share.example.com/p/pub_00000000000000000000000000000014/";

/// Largest request body the stub will collect.
const MAX_BODY: usize = 1 << 26;

/// One request the stub received.
#[derive(Debug, Clone)]
pub struct Recorded {
    /// Uppercase HTTP method.
    pub method: String,
    /// Request path without the query string.
    pub path: String,
    /// Raw query string, when the request has one.
    pub query: Option<String>,
    /// Request headers, including `Authorization`. Never printed by tests.
    pub headers: HeaderMap,
    /// Exact request body bytes.
    pub body: Vec<u8>,
}

impl Recorded {
    /// A header value as text, when present and valid UTF-8.
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }

    /// The body decoded as JSON, when it is JSON.
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }

    /// The body as UTF-8 text, for assertions on non-JSON bodies.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// A response the stub can return.
#[derive(Debug, Clone)]
pub struct Reply {
    /// Status code.
    pub status: u16,
    /// Content type.
    pub content_type: &'static str,
    /// Body bytes.
    pub body: Vec<u8>,
    /// Extra response headers.
    pub headers: Vec<(&'static str, String)>,
    /// How long the stub holds the answer back.
    pub delay: Duration,
}

impl Reply {
    /// A JSON response.
    pub fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: serde_json::to_vec(value).expect("stub JSON must serialize"),
            headers: Vec::new(),
            delay: Duration::ZERO,
        }
    }

    /// Adds a response header.
    pub fn with_header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }

    /// Holds the answer back for `delay`, as a server that is slow to reply.
    pub fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// A shared error envelope.
    pub fn envelope(status: u16, code: &str, message: &str) -> Self {
        Self::json(
            status,
            &json!({"schemaVersion": 1, "error": {"code": code, "message": message}}),
        )
    }

    /// An error envelope with a status taken from the contract table.
    pub fn failure(code: &str, message: &str) -> Self {
        let status = match code {
            "invalid_request" | "invalid_manifest" | "invalid_path" => 400,
            "limit_exceeded" => 413,
            "unsupported" => 501,
            "unauthorized" => 401,
            "forbidden" => 403,
            "not_found" => 404,
            "conflict" => 409,
            "unavailable" => 503,
            _ => 500,
        };
        Self::envelope(status, code, message)
    }

    /// A raw body with a status and a media type.
    pub fn bytes(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            body,
            headers: Vec::new(),
            delay: Duration::ZERO,
        }
    }
}

/// One upload the stub has reserved.
#[derive(Debug, Clone)]
pub struct Reservation {
    /// Declared files in declaration order.
    pub files: Vec<Declared>,
    /// Bodies received per file identifier.
    pub stored: HashMap<String, Vec<u8>>,
    /// Whether finalization was requested.
    pub finalized: bool,
}

/// One declared file of a reservation.
#[derive(Debug, Clone)]
pub struct Declared {
    /// Server-assigned file identifier.
    pub file_id: String,
    /// Declared path.
    pub path: String,
    /// Declared length.
    pub size_bytes: u64,
}

/// State the handler may read and update.
#[derive(Debug, Default)]
pub struct StubState {
    /// Every request, in arrival order.
    pub requests: Vec<Recorded>,
    /// Reservations by upload identifier.
    pub uploads: HashMap<String, Reservation>,
    /// Inventory the download route serves, keyed by file identifier.
    pub inventory: Vec<InventoryFile>,
    /// File transfers whose request has arrived and whose reply is not sent.
    pub transfers_in_flight: usize,
    /// The most file transfers that were in flight at one moment.
    pub max_transfers_in_flight: usize,
}

/// One file in the stub's committed inventory.
#[derive(Debug, Clone)]
pub struct InventoryFile {
    /// File identifier.
    pub file_id: String,
    /// Bundle-relative path.
    pub path: String,
    /// Committed bytes.
    pub body: Vec<u8>,
    /// Committed media type.
    pub media_type: &'static str,
    /// Overrides the digest the client will compare against, for negative
    /// tests.
    pub digest_override: Option<String>,
}

impl InventoryFile {
    /// A committed file whose digest matches its bytes.
    pub fn new(file_id: &str, path: &str, body: &[u8], media_type: &'static str) -> Self {
        Self {
            file_id: file_id.to_owned(),
            path: path.to_owned(),
            body: body.to_vec(),
            media_type,
            digest_override: None,
        }
    }

    /// The digest this entry claims, in wire form.
    pub fn digest(&self) -> String {
        self.digest_override
            .clone()
            .unwrap_or_else(|| format!("sha256:{}", hex(Sha256::digest(&self.body))))
    }
}

impl StubState {
    /// Counts requests with a method and an exact path.
    pub fn count_exact(&self, method: &str, path: &str) -> usize {
        self.requests
            .iter()
            .filter(|request| request.method == method && request.path == path)
            .count()
    }

    /// Counts requests with a method and a path prefix.
    pub fn count(&self, method: &str, path_prefix: &str) -> usize {
        self.requests
            .iter()
            .filter(|request| request.method == method && request.path.starts_with(path_prefix))
            .count()
    }

    /// The last request with a method and an exact path, when there is one.
    pub fn last_exact(&self, method: &str, path: &str) -> Option<&Recorded> {
        self.requests
            .iter()
            .rev()
            .find(|request| request.method == method && request.path == path)
    }

    /// The last request to a path prefix, when there is one.
    pub fn last(&self, method: &str, path_prefix: &str) -> Option<&Recorded> {
        self.requests
            .iter()
            .rev()
            .find(|request| request.method == method && request.path.starts_with(path_prefix))
    }
}

/// The stub server and its recorded state.
pub struct Stub {
    base_url: String,
    state: Arc<Mutex<StubState>>,
    runtime: tokio::runtime::Runtime,
}

impl Stub {
    /// Starts the stub with an empty inventory.
    pub fn start() -> Self {
        Self::with_handler(default_handler)
    }

    /// Starts the stub with a handler that may wrap [`default_handler`].
    pub fn with_handler<F>(handler: F) -> Self
    where
        F: Fn(&mut StubState, &Recorded) -> Reply + Send + Sync + 'static,
    {
        Self::with_transfer_delay(Duration::ZERO, handler)
    }

    /// Starts the stub with a handler, and holds every file transfer for
    /// `delay` after its body arrived and before it is answered, the way a
    /// remote object store would. Transfers that overlap are counted in
    /// [`StubState::max_transfers_in_flight`].
    pub fn with_transfer_delay<F>(delay: Duration, handler: F) -> Self
    where
        F: Fn(&mut StubState, &Recorded) -> Reply + Send + Sync + 'static,
    {
        let state = Arc::new(Mutex::new(StubState::default()));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to build the stub runtime");
        let (address_tx, address_rx) = std::sync::mpsc::channel();
        let handler = Arc::new(handler);
        let router_state = Arc::clone(&state);
        runtime.spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let handler = Arc::clone(&handler);
                let state = Arc::clone(&router_state);
                async move {
                    let (parts, body) = request.into_parts();
                    let transfer = parts.method == axum::http::Method::PUT
                        && parts.uri.path().starts_with("/v1/uploads/");
                    if transfer {
                        let mut guard = state.lock().expect("stub state poisoned");
                        guard.transfers_in_flight += 1;
                        guard.max_transfers_in_flight =
                            guard.max_transfers_in_flight.max(guard.transfers_in_flight);
                    }
                    let bytes: Bytes = to_bytes(body, MAX_BODY).await.unwrap_or_default();
                    if transfer && !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let recorded = Recorded {
                        method: parts.method.as_str().to_owned(),
                        path: parts.uri.path().to_owned(),
                        query: parts.uri.query().map(str::to_owned),
                        headers: parts.headers.clone(),
                        body: bytes.to_vec(),
                    };
                    let reply = {
                        let mut guard = state.lock().expect("stub state poisoned");
                        guard.requests.push(recorded.clone());
                        if transfer {
                            guard.transfers_in_flight -= 1;
                        }
                        handler(&mut guard, &recorded)
                    };
                    if !reply.delay.is_zero() {
                        tokio::time::sleep(reply.delay).await;
                    }
                    let status = StatusCode::from_u16(reply.status)
                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                    let mut response = Response::new(Body::from(reply.body));
                    *response.status_mut() = status;
                    response.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static(reply.content_type),
                    );
                    for (name, value) in reply.headers {
                        if let (Ok(name), Ok(value)) =
                            (HeaderName::try_from(name), HeaderValue::from_str(&value))
                        {
                            response.headers_mut().insert(name, value);
                        }
                    }
                    response
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("failed to bind the stub listener");
            address_tx
                .send(listener.local_addr().expect("stub address"))
                .expect("stub address receiver dropped");
            axum::serve(listener, app)
                .await
                .expect("the stub server stopped");
        });
        let address = address_rx
            .recv()
            .expect("the stub server did not start in time");
        Self {
            base_url: format!("http://{address}"),
            state,
            runtime,
        }
    }

    /// The endpoint a client should use.
    pub fn url(&self) -> &str {
        &self.base_url
    }

    /// A snapshot of every request received so far.
    pub fn requests(&self) -> Vec<Recorded> {
        self.state
            .lock()
            .expect("stub state poisoned")
            .requests
            .clone()
    }

    /// A snapshot of the current state.
    pub fn state(&self) -> StubState {
        let guard = self.state.lock().expect("stub state poisoned");
        StubState {
            requests: guard.requests.clone(),
            uploads: guard.uploads.clone(),
            inventory: guard.inventory.clone(),
            transfers_in_flight: guard.transfers_in_flight,
            max_transfers_in_flight: guard.max_transfers_in_flight,
        }
    }

    /// Replaces the committed inventory the download routes serve.
    pub fn set_inventory(&self, inventory: Vec<InventoryFile>) {
        let mut guard = self.state.lock().expect("stub state poisoned");
        guard.inventory = inventory;
    }

    /// Shuts the server down.
    pub fn stop(self) {
        self.runtime.shutdown_background();
    }
}

/// The contract-shaped default handler.
pub fn default_handler(state: &mut StubState, request: &Recorded) -> Reply {
    let path = request.path.as_str();
    match (request.method.as_str(), path) {
        ("POST", "/v1/uploads") => create_upload(state, request),
        ("POST", _) if path.ends_with("/finalize") => {
            let upload_id = path
                .trim_start_matches("/v1/uploads/")
                .trim_end_matches("/finalize")
                .to_owned();
            finalize(state, &upload_id)
        }
        ("PUT", _) if path.starts_with("/v1/uploads/") => put_file(state, request),
        ("GET", _)
            if path.starts_with("/v1/artifacts/")
                && path.contains("/versions/")
                && path.contains("/files/") =>
        {
            download(state, request)
        }
        ("GET", _) if path.ends_with("/versions") => version_list(),
        ("GET", _) if path.contains("/versions/") => version_detail(state),
        ("GET", _) if path.starts_with("/v1/artifacts/") => artifact_detail(),
        ("GET", "/v1/artifacts") => Reply::json(
            200,
            &json!({"artifacts": [{
                "artifactId": ARTIFACT_ID,
                "title": "Report\u{1b}[31m",
                "kind": "web",
                "accessState": "public",
                "latestVersionId": VERSION_ID,
                "versionCount": 1,
                "createdAt": 1_800_000_100,
                "updatedAt": 1_800_000_100,
                "url": PUBLIC_URL,
            }]}),
        ),
        ("POST", _) if path == format!("/v1/artifacts/{ARTIFACT_ID}/publication") => Reply::json(
            200,
            &json!({
                "artifactId": ARTIFACT_ID,
                "versionId": VERSION_ID,
                "publicationId": PUBLICATION_ID,
                "accessState": "public",
                "publishedAt": 1_800_000_200,
                "followsLatest": true,
                "url": PUBLIC_URL,
            }),
        ),
        ("DELETE", _) if path == format!("/v1/artifacts/{ARTIFACT_ID}/publication") => {
            Reply::bytes(204, "text/plain", Vec::new())
        }
        ("POST", _) if path == format!("/v1/versions/{VERSION_ID}/publication") => Reply::json(
            200,
            &json!({
                "artifactId": ARTIFACT_ID,
                "versionId": VERSION_ID,
                "publicationId": PUBLICATION_ID,
                "accessState": "public",
                "publishedAt": 1_800_000_200,
                "url": PUBLIC_URL,
            }),
        ),
        ("DELETE", _) if path == format!("/v1/versions/{VERSION_ID}/publication") => {
            Reply::bytes(204, "text/plain", Vec::new())
        }
        ("DELETE", _) if path.starts_with("/v1/uploads/") => {
            Reply::bytes(204, "text/plain", Vec::new())
        }
        ("DELETE", _) if path.starts_with("/v1/artifacts/") => Reply::json(
            200,
            &json!({"artifactId": ARTIFACT_ID, "state": "tombstoned", "deletedAt": 1_800_000_100}),
        ),
        _ => Reply::failure("not_found", "not found"),
    }
}

/// `POST /v1/uploads`.
fn create_upload(state: &mut StubState, request: &Recorded) -> Reply {
    let Some(body) = request.json() else {
        return Reply::failure("invalid_request", "request body failed to decode");
    };
    let Some(files) = body.get("files").and_then(Value::as_array) else {
        return Reply::failure("invalid_request", "files must be an array");
    };
    let mut declared = Vec::new();
    let mut total = 0u64;
    for (index, file) in files.iter().enumerate() {
        let path = file
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let size_bytes = file
            .get("sizeBytes")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        total += size_bytes;
        declared.push(Declared {
            file_id: format!("fl_{:032x}", index + 1),
            path,
            size_bytes,
        });
    }
    if declared.is_empty() {
        return Reply::failure("invalid_manifest", "bundle must declare at least one file");
    }
    let upload = Reservation {
        files: declared.clone(),
        stored: HashMap::new(),
        finalized: false,
    };
    let response_files: Vec<Value> = declared
        .iter()
        .map(
            |file| json!({"fileId": file.file_id, "path": file.path, "sizeBytes": file.size_bytes}),
        )
        .collect();
    state.uploads.insert(UPLOAD_ID.to_owned(), upload);
    Reply::json(
        201,
        &json!({
            "uploadId": UPLOAD_ID,
            "artifactId": ARTIFACT_ID,
            "versionId": VERSION_ID,
            "state": "pending",
            "expiresAt": 1_800_003_600,
            "declaredBytes": total,
            "files": response_files,
        }),
    )
}

/// `PUT /v1/uploads/{uploadId}/files/{fileId}`.
fn put_file(state: &mut StubState, request: &Recorded) -> Reply {
    let Some(file_id) = request.path.rsplit('/').next().map(str::to_owned) else {
        return Reply::failure("invalid_request", "no file identifier");
    };
    let Some(upload) = state.uploads.get_mut(UPLOAD_ID) else {
        return Reply::failure("conflict", "unknown upload reservation");
    };
    let Some(declared) = upload.files.iter().find(|file| file.file_id == file_id) else {
        return Reply::failure("not_found", "not found");
    };
    if request.body.len() as u64 != declared.size_bytes {
        return Reply::failure(
            "invalid_request",
            "the transfer length does not match the declared length",
        );
    }
    let digest = format!("sha256:{}", hex(Sha256::digest(&request.body)));
    upload.stored.insert(file_id.clone(), request.body.clone());
    Reply::json(
        200,
        &json!({
            "fileId": file_id,
            "path": declared.path,
            "sizeBytes": declared.size_bytes,
            "sha256": digest,
            "storedAt": 1_800_000_050,
        }),
    )
}

/// `POST /v1/uploads/{uploadId}/finalize`.
fn finalize(state: &mut StubState, upload_id: &str) -> Reply {
    if upload_id != UPLOAD_ID {
        return Reply::failure("not_found", "not found");
    }
    let Some(upload) = state.uploads.get_mut(upload_id) else {
        return Reply::failure("conflict", "unknown upload reservation");
    };
    upload.finalized = true;
    let size_bytes: u64 = upload.files.iter().map(|file| file.size_bytes).sum();
    Reply::json(
        200,
        &json!({
            "artifactId": ARTIFACT_ID,
            "versionId": VERSION_ID,
            "accessState": "private",
            "state": "active",
            "fileCount": upload.files.len(),
            "sizeBytes": size_bytes,
            "finalizedAt": 1_800_000_100,
        }),
    )
}

/// `GET /v1/artifacts/{artifactId}/versions/{versionId}/files/{fileId}`.
fn download(state: &StubState, request: &Recorded) -> Reply {
    let Some(file_id) = request.path.rsplit('/').next() else {
        return Reply::failure("invalid_request", "no file identifier");
    };
    let Some(file) = state.inventory.iter().find(|file| file.file_id == file_id) else {
        return Reply::failure("not_found", "not found");
    };
    Reply::bytes(200, file.media_type, file.body.clone())
}

/// `GET /v1/artifacts/{artifactId}/versions`.
fn version_list() -> Reply {
    Reply::json(
        200,
        &json!({
            "artifactId": ARTIFACT_ID,
            "versions": [{
                "versionId": VERSION_ID,
                "state": "active",
                "accessState": "private",
                "createdAt": 1_800_000_100,
                "fileCount": 1,
                "sizeBytes": 1,
            }],
        }),
    )
}

/// `GET /v1/artifacts/{artifactId}/versions/{versionId}`.
fn version_detail(state: &StubState) -> Reply {
    let entries: Vec<Value> = state
        .inventory
        .iter()
        .map(|file| {
            json!({
                "fileId": file.file_id,
                "path": file.path,
                "sizeBytes": file.body.len(),
                "sha256": file.digest(),
                "mediaType": file.media_type,
            })
        })
        .collect();
    Reply::json(
        200,
        &json!({
            "artifactId": ARTIFACT_ID,
            "versionId": VERSION_ID,
            "title": "Physics demo",
            "kind": "file",
            "state": "active",
            "accessState": "private",
            "createdAt": 1_800_000_100,
            "sizeBytes": 1,
            "inventory": {"entries": entries},
        }),
    )
}

/// `GET /v1/artifacts/{artifactId}`.
fn artifact_detail() -> Reply {
    Reply::json(
        200,
        &json!({
            "artifactId": ARTIFACT_ID,
            "title": "Physics demo",
            "kind": "file",
            "state": "active",
            "accessState": "private",
            "createdAt": 1_800_000_000,
            "versionCount": 1,
        }),
    )
}

/// Lowercase hexadecimal of a digest.
pub fn hex(bytes: impl AsRef<[u8]>) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::new();
    for byte in bytes.as_ref() {
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    text
}

/// How the CLI should be invoked by a test.
pub struct Invocation {
    /// Extra arguments, after the endpoint.
    pub args: Vec<String>,
    /// Environment variables to set.
    pub env: Vec<(String, String)>,
    /// Environment variables to remove.
    pub unset: Vec<String>,
    /// `ETALINK_TOKEN` value, or `None` to leave it unset.
    pub token: Option<String>,
    /// When false, the endpoint is passed through `ETALINK_ENDPOINT` instead
    /// of `--endpoint`.
    pub endpoint_argument: bool,
}

impl Invocation {
    /// An invocation with the test token and no extra arguments.
    pub fn new(args: &[&str]) -> Self {
        Self {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: Vec::new(),
            unset: Vec::new(),
            token: Some(TOKEN.to_owned()),
            endpoint_argument: true,
        }
    }

    /// Selects the stub through `ETALINK_ENDPOINT` rather than `--endpoint`.
    pub fn endpoint_from_environment(mut self) -> Self {
        self.endpoint_argument = false;
        self
    }

    /// Sets an environment variable.
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_owned(), value.to_owned()));
        self
    }

    /// Leaves a variable unset for the child.
    pub fn unset(mut self, key: &str) -> Self {
        self.unset.push(key.to_owned());
        self
    }

    /// Runs the CLI without a token in the environment.
    pub fn without_token(mut self) -> Self {
        self.token = None;
        self
    }

    /// Starts the compiled `etalink` binary against the stub and returns at
    /// once, for a test that signals it. The caller waits for the child.
    pub fn spawn(self, stub: &Stub) -> std::process::Child {
        self.command(stub)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to run the etalink binary")
    }

    /// Starts the compiled `etalink` binary against the stub with stdin
    /// piped, for a test that converses with it (`etalink mcp`).
    pub fn spawn_interactive(self, stub: &Stub) -> std::process::Child {
        self.command(stub)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to run the etalink binary")
    }

    /// Runs the compiled `etalink` binary against the stub.
    pub fn run(self, stub: &Stub) -> Output {
        // Bounded: a server that accepts and never answers must fail the
        // test, not hang it.
        let child = self.spawn(stub);
        let pid = child.id();
        let (finished, watchdog) = std::sync::mpsc::channel::<()>();
        let timer = std::thread::spawn(move || {
            let expired = watchdog.recv_timeout(INVOCATION_TIMEOUT).is_err();
            if expired {
                let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
            }
            expired
        });
        let output = child
            .wait_with_output()
            .expect("failed to wait for the etalink binary");
        let _ = finished.send(());
        // A killed run is a hang, never an ordinary failure a negative test
        // could accept.
        assert!(
            !timer.join().expect("watchdog thread"),
            "the etalink binary ran longer than {INVOCATION_TIMEOUT:?} and was killed"
        );
        output
    }

    /// The command line and environment of this invocation.
    fn command(&self, stub: &Stub) -> Command {
        let binary = env!("CARGO_BIN_EXE_etalink");
        let mut command = Command::new(binary);
        command
            .args(&self.args)
            // The parent environment must not affect the child's behaviour.
            .env_remove("ETALINK_ENDPOINT")
            .env_remove("ETALINK_TOKEN")
            .env_remove("ETALINK_TRANSFERS")
            .env_remove("ETALINK_MODE")
            // The same variables under their names from before the rename,
            // which the CLI still reads.
            .env_remove("ARTIFACT_ENDPOINT")
            .env_remove("ARTIFACT_TOKEN")
            .env_remove("ARTIFACT_TRANSFERS")
            .env_remove("ARTIFACT_MODE")
            // Agent directories that `setup` reads; a test that runs `setup`
            // also sets HOME to a temporary directory.
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("PI_CODING_AGENT_DIR");
        if self.endpoint_argument {
            command.arg("--endpoint").arg(stub.url());
        } else {
            command.env("ETALINK_ENDPOINT", stub.url());
        }
        if let Some(token) = &self.token {
            command.env("ETALINK_TOKEN", token);
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }
        for key in &self.unset {
            command.env_remove(key);
        }
        command
    }
}

/// The standard output of an invocation.
pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The standard error of an invocation.
pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Parses the JSON error envelope from stderr.
pub fn envelope(output: &Output) -> Value {
    serde_json::from_str(stderr(output).trim()).unwrap_or_else(|error| {
        panic!(
            "stderr was not one JSON envelope ({error}); stderr: {:?}, stdout: {:?}",
            stderr(output),
            stdout(output)
        )
    })
}

/// The exit code of an invocation.
pub fn exit_code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

/// A token file with an explicit mode.
pub fn token_file(directory: &std::path::Path, mode: u32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = directory.join("token");
    std::fs::write(&path, TOKEN).expect("failed to write the token file");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
        .expect("failed to set the token file mode");
    path
}

/// A loopback listener that records anything routed to it as an HTTP proxy.
///
/// A client that honours `HTTP_PROXY`/`ALL_PROXY` sends the absolute request
/// line and the `Authorization` header here. The recorder answers every request
/// with `502` so an invocation that wrongly used it fails quickly instead of
/// hanging, and keeps the bytes it received so a test can prove that neither the
/// request nor the credential arrived.
pub struct ProxyRecorder {
    address: std::net::SocketAddr,
    received: Arc<Mutex<Vec<u8>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ProxyRecorder {
    /// Starts a recorder on an ephemeral loopback port.
    pub fn start() -> Self {
        use std::io::{Read, Write};
        use std::sync::atomic::Ordering;

        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("failed to bind the proxy");
        listener
            .set_nonblocking(true)
            .expect("failed to configure the proxy");
        let address = listener.local_addr().expect("the proxy address");
        let received = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_received = Arc::clone(&received);
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut connections: Vec<(std::net::TcpStream, bool)> = Vec::new();
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream
                            .set_nonblocking(true)
                            .expect("failed to configure a proxy stream");
                        connections.push((stream, false));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
                for (stream, answered) in &mut connections {
                    let mut buffer = [0u8; 8192];
                    match stream.read(&mut buffer) {
                        Ok(0) => {}
                        Ok(count) => thread_received
                            .lock()
                            .expect("proxy state poisoned")
                            .extend_from_slice(&buffer[..count]),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => {}
                    }
                    if !*answered {
                        let _ = stream.write_all(
                            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        *answered = true;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        Self {
            address,
            received,
            stop,
            handle: Some(handle),
        }
    }

    /// The proxy URL to place in `HTTP_PROXY` and `ALL_PROXY`.
    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Every byte the recorder received.
    pub fn received(&self) -> Vec<u8> {
        self.received.lock().expect("proxy state poisoned").clone()
    }

    /// Stops the recorder.
    pub fn stop(mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// A one-shot handshake between a test and a blocking stub handler.
///
/// The handler calls [`Gate::reach`] and then waits in [`Gate::wait_for_release`];
/// the test waits in [`Gate::wait_until_reached`], performs its change, and calls
/// [`Gate::release`]. Every wait is bounded, so a test whose handler is never
/// reached fails with a message instead of hanging.
#[derive(Debug, Default)]
pub struct Gate {
    state: Mutex<GateState>,
    condition: std::sync::Condvar,
}

/// The state protected by a [`Gate`]'s mutex.
#[derive(Debug, Default)]
struct GateState {
    reached: bool,
    released: bool,
}

impl Gate {
    /// Builds a closed gate.
    pub fn new() -> Self {
        Self::default()
    }

    /// Signals from the handler that it reached the handshake.
    pub fn reach(&self) {
        let mut state = self.state.lock().expect("gate state poisoned");
        state.reached = true;
        self.condition.notify_all();
    }

    /// Waits, bounded, until the handler reached the handshake.
    pub fn wait_until_reached(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = self.state.lock().expect("gate state poisoned");
        while !state.reached {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            let (next, _) = self
                .condition
                .wait_timeout(state, remaining)
                .expect("gate state poisoned");
            state = next;
        }
        true
    }

    /// Releases the handler from the handshake.
    pub fn release(&self) {
        let mut state = self.state.lock().expect("gate state poisoned");
        state.released = true;
        self.condition.notify_all();
    }

    /// Waits, bounded, in the handler until the test releases it.
    pub fn wait_for_release(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = self.state.lock().expect("gate state poisoned");
        while !state.released {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            let (next, _) = self
                .condition
                .wait_timeout(state, remaining)
                .expect("gate state poisoned");
            state = next;
        }
        true
    }
}
