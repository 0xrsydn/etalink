//! `etalink mcp` against the disposable stub: the protocol, the tool table,
//! path confinement, the `--allow` gates, cancellation, and output hygiene.
//!
//! Every test talks to the real binary over its stdin and stdout. Every line
//! the server writes to stdout must parse as one JSON-RPC message; the session
//! fails the test otherwise.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Child, ChildStdin};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};

use common::{Invocation, PUBLIC_URL, Stub, TOKEN};

/// The longest a test waits for one message.
const WAIT: Duration = Duration::from_secs(60);

/// One running `etalink mcp`.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    stderr: Option<JoinHandle<String>>,
    /// Every message received, in order.
    seen: Vec<Value>,
}

impl Session {
    fn start(stub: &Stub, args: &[&str]) -> Self {
        Self::start_with(stub, Invocation::new(&prepend_mcp(args)))
    }

    fn start_with(stub: &Stub, invocation: Invocation) -> Self {
        let mut child = invocation.spawn_interactive(stub);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout");
        let mut stderr = child.stderr.take().expect("stderr");
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut stderr, &mut text);
            text
        });
        Self {
            child,
            stdin,
            lines,
            stderr: Some(stderr),
            seen: Vec::new(),
        }
    }

    /// A session that has completed the handshake.
    fn ready(stub: &Stub, args: &[&str]) -> Self {
        let mut session = Self::start(stub, args);
        let reply = session.request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" },
            }),
        );
        assert_eq!(reply["result"]["protocolVersion"], "2025-11-25", "{reply}");
        session.notify("notifications/initialized", json!({}));
        session
    }

    fn send_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin.write_all(line.as_bytes()).expect("write");
        stdin.write_all(b"\n").expect("write");
        stdin.flush().expect("flush");
    }

    fn send(&mut self, message: &Value) {
        self.send_raw(&message.to_string());
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// The next message; every line must be one JSON-RPC 2.0 object.
    fn next(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(WAIT)
            .expect("no message from the server in time");
        let message: Value = serde_json::from_str(&line)
            .unwrap_or_else(|_| panic!("stdout carried a line that is not JSON: {line}"));
        assert_eq!(message["jsonrpc"], "2.0", "{message}");
        self.seen.push(message.clone());
        message
    }

    /// Sends a request and waits for the response with its id.
    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        self.response(id)
    }

    fn response(&mut self, id: i64) -> Value {
        loop {
            let message = self.next();
            if message["id"] == json!(id) {
                return message;
            }
        }
    }

    /// Calls a tool and returns its `CallToolResult`.
    fn call(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        let reply = self.request(
            id,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        reply
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("tools/call failed at the protocol level: {reply}"))
    }

    fn tool_names(&mut self, id: i64) -> Vec<String> {
        let reply = self.request(id, "tools/list", json!({}));
        reply["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("name").to_owned())
            .collect()
    }

    /// Closes stdin, waits for the exit, and returns the exit status, every
    /// remaining stdout message, and stderr.
    fn close(mut self) -> (std::process::ExitStatus, Vec<Value>, String) {
        drop(self.stdin.take());
        let status = wait_bounded(&mut self.child);
        while let Ok(line) = self.lines.recv_timeout(Duration::from_millis(200)) {
            let message: Value = serde_json::from_str(&line)
                .unwrap_or_else(|_| panic!("stdout carried a line that is not JSON: {line}"));
            self.seen.push(message);
        }
        let stderr = self.stderr.take().expect("stderr").join().expect("stderr");
        (status, self.seen, stderr)
    }
}

fn wait_bounded(child: &mut Child) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("wait") {
            return status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("etalink mcp did not exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn prepend_mcp<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut all = vec!["mcp"];
    all.extend_from_slice(args);
    all
}

fn error_code(result: &Value) -> &str {
    assert_eq!(result["isError"], true, "{result}");
    result["structuredContent"]["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no error code: {result}"))
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

/// A temporary directory with a root `out` that holds `out/site/index.html`
/// and `out/notes.txt`, and a sibling `outside/secret.txt`.
struct Tree {
    _directory: tempfile::TempDir,
    base: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        // Canonical, so the configured root and the test's paths agree on
        // every component.
        let base = directory.path().canonicalize().unwrap();
        std::fs::create_dir_all(base.join("out/site")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(base.join("out/site/index.html"), "<h1>hello</h1>").unwrap();
        std::fs::write(base.join("out/notes.txt"), "notes").unwrap();
        std::fs::write(base.join("outside/secret.txt"), "not for upload").unwrap();
        Self {
            _directory: directory,
            base,
        }
    }

    fn path(&self, relative: &str) -> String {
        self.base.join(relative).to_str().unwrap().to_owned()
    }

    fn root(&self) -> String {
        self.path("out")
    }
}

#[test]
fn the_handshake_and_tool_list_follow_the_options() {
    let stub = Stub::start();
    let tree = Tree::new();

    // Before initialize: unknown methods (a modern client's discovery probe
    // among them) are -32601, tools are refused, ping works.
    let mut session = Session::start(&stub, &[]);
    let probe = session.request(1, "server/discover", json!({}));
    assert_eq!(probe["error"]["code"], -32601, "{probe}");
    let early = session.request(2, "tools/list", json!({}));
    assert_eq!(early["error"]["code"], -32600, "{early}");
    let ping = session.request(3, "ping", json!({}));
    assert_eq!(ping["result"], json!({}), "{ping}");
    // An unknown protocol version is answered with the newest one served.
    let reply = session.request(
        4,
        "initialize",
        json!({ "protocolVersion": "1999-01-01", "capabilities": {} }),
    );
    assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(reply["result"]["serverInfo"]["name"], "etalink");
    let reply = session.request(
        5,
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {} }),
    );
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
    // Without a root or a gate: no path tools and no gated tools.
    let names = session.tool_names(6);
    assert_eq!(
        names,
        [
            "etalink_capabilities",
            "etalink_list",
            "etalink_inspect",
            "etalink_views",
            "etalink_make_private",
        ]
    );
    // A tool that is not offered is an unknown tool.
    let refused = session.request(
        7,
        "tools/call",
        json!({ "name": "etalink_publish", "arguments": { "path": tree.path("out/notes.txt") } }),
    );
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    let (status, _, _) = session.close();
    assert!(status.success());
    assert!(stub.requests().is_empty(), "no request was due");

    // With a root and both gates: every tool, and publish offers the gated
    // arguments.
    let root = tree.root();
    let mut session = Session::ready(
        &stub,
        &[
            "--root",
            &root,
            "--allow",
            "publish-public",
            "--allow",
            "delete",
        ],
    );
    let reply = session.request(2, "tools/list", json!({}));
    let tools = reply["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10, "{reply}");
    let publish = tools
        .iter()
        .find(|tool| tool["name"] == "etalink_publish")
        .unwrap();
    for argument in [
        "path",
        "public",
        "expiresIn",
        "deleteAfter",
        "temporary",
        "trial",
    ] {
        assert!(
            publish["inputSchema"]["properties"].get(argument).is_some(),
            "{argument} missing: {publish}"
        );
    }
    assert_eq!(publish["inputSchema"]["additionalProperties"], false);
    assert!(
        publish["inputSchema"]["properties"]["path"]["description"]
            .as_str()
            .unwrap()
            .contains(&root),
        "the path description names the roots"
    );
    session.close();

    // With a root and no gate: publish has no public or deletion arguments.
    let mut session = Session::ready(&stub, &["--root", &root]);
    let reply = session.request(2, "tools/list", json!({}));
    let publish = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "etalink_publish")
        .cloned()
        .unwrap();
    for argument in ["public", "expiresIn", "deleteAfter", "temporary", "trial"] {
        assert!(
            publish["inputSchema"]["properties"].get(argument).is_none(),
            "{argument} offered without its gate"
        );
    }
    session.close();
}

#[test]
fn json_output_is_refused_for_mcp_as_a_usage_error() {
    let stub = Stub::start();
    let output = Invocation::new(&["--json", "mcp"]).run(&stub);
    assert_eq!(common::exit_code(&output), 2);
    assert!(common::stdout(&output).is_empty());
    assert_eq!(
        common::envelope(&output)["error"]["code"],
        "invalid_request"
    );
}

#[test]
fn unusable_roots_stop_the_server_before_it_starts() {
    let stub = Stub::start();
    let tree = Tree::new();
    let file = tree.path("out/notes.txt");
    let relative = "out";
    let unnormal = format!("{}/", tree.root());
    for root in [
        file.as_str(),
        relative,
        unnormal.as_str(),
        "/",
        "/nonexistent-etalink-root",
    ] {
        let output = Invocation::new(&["mcp", "--root", root]).run(&stub);
        assert_eq!(common::exit_code(&output), 4, "{root}");
        assert!(common::stdout(&output).is_empty(), "{root}");
        let stderr = common::stderr(&output);
        assert!(!stderr.contains(tree.base.to_str().unwrap()), "{stderr}");
    }
}

#[test]
fn paths_outside_the_roots_or_not_in_normal_form_are_refused_before_any_request() {
    let stub = Stub::start();
    let tree = Tree::new();
    let base = tree.base.to_str().unwrap().to_owned();
    // A symbolic link at the end and in the middle, both pointing outside.
    symlink(
        tree.base.join("outside/secret.txt"),
        tree.base.join("out/link.txt"),
    )
    .unwrap();
    symlink(tree.base.join("outside"), tree.base.join("out/linked")).unwrap();
    // A link that stays inside the root is refused too.
    symlink(
        tree.base.join("out/notes.txt"),
        tree.base.join("out/inner.txt"),
    )
    .unwrap();
    let root = tree.root();
    let mut session = Session::ready(&stub, &["--root", &root, "--allow", "publish-public"]);

    let refused = [
        ("out/notes.txt".to_owned(), "must be absolute"),
        (format!("{base}/outside/secret.txt"), "outside every --root"),
        (format!("{base}/outside-of-out"), "outside every --root"),
        (
            format!("{base}/out/../outside/secret.txt"),
            ". or .. component",
        ),
        (format!("{base}/out/./notes.txt"), ". or .. component"),
        (format!("{base}/out//notes.txt"), "repeat a separator"),
        (format!("{base}/out/site/"), "end with a separator"),
        (format!("{base}/out/link.txt"), "symbolic link"),
        (format!("{base}/out/linked/secret.txt"), "symbolic link"),
        (format!("{base}/out/inner.txt"), "symbolic link"),
        (format!("{base}/out/missing.txt"), "does not exist"),
    ];
    let mut id = 10;
    for (path, reason) in &refused {
        for tool in ["etalink_check", "etalink_publish"] {
            id += 1;
            let result = session.call(id, tool, json!({ "path": path }));
            assert_eq!(
                error_code(&result),
                "invalid_path",
                "{tool} {path}: {result}"
            );
            let message = text(&result);
            assert!(message.contains(reason), "{tool} {path}: {message}");
            assert!(!message.contains(&base), "the path was echoed: {message}");
        }
    }
    // The sibling `outside` shares the root's prefix but is not inside it.
    id += 1;
    std::fs::create_dir_all(tree.base.join("outx")).unwrap();
    std::fs::write(tree.base.join("outx/a.txt"), "a").unwrap();
    let result = session.call(
        id,
        "etalink_check",
        json!({ "path": format!("{root}x/a.txt") }),
    );
    assert_eq!(error_code(&result), "invalid_path", "{result}");
    // A manifest outside the roots is refused like a path.
    id += 1;
    std::fs::write(
        tree.base.join("outside/artifact.json"),
        r#"{"schemaVersion":1,"title":"x","kind":"file"}"#,
    )
    .unwrap();
    let result = session.call(
        id,
        "etalink_publish",
        json!({
            "path": tree.path("out/notes.txt"),
            "manifest": tree.path("outside/artifact.json"),
        }),
    );
    assert_eq!(error_code(&result), "invalid_path", "{result}");
    // A directory that contains a link to the outside is refused while it is
    // walked, even though the directory itself is inside the root.
    id += 1;
    let result = session.call(
        id,
        "etalink_publish",
        json!({ "path": root, "directory": true }),
    );
    assert_eq!(result["isError"], true, "{result}");
    let (_, _, stderr) = session.close();
    assert!(
        stub.requests().is_empty(),
        "a refused path reached the server"
    );
    assert!(
        !stderr.contains(&base),
        "stderr named a local path: {stderr}"
    );
}

#[test]
fn malformed_arguments_are_refused_before_any_request() {
    let stub = Stub::start();
    let tree = Tree::new();
    let root = tree.root();
    let file = tree.path("out/notes.txt");
    let mut session = Session::ready(
        &stub,
        &[
            "--root",
            &root,
            "--allow",
            "publish-public",
            "--allow",
            "delete",
        ],
    );
    let cases = [
        (
            "etalink_check",
            json!({ "path": file, "unknown": true }),
            "does not take",
        ),
        (
            "etalink_check",
            json!({ "path": file, "public": true }),
            "does not take",
        ),
        (
            "etalink_publish",
            json!({ "path": file, "server": true }),
            "does not take",
        ),
        (
            "etalink_publish",
            json!({ "path": file, "allowRepositoryLayout": true }),
            "does not take",
        ),
        (
            "etalink_publish",
            json!({ "path": file, "public": "yes" }),
            "wrong type",
        ),
        ("etalink_publish", json!({}), "missing"),
        (
            "etalink_publish",
            json!({ "path": file, "public": true, "expiresIn": "soon" }),
            "invalid tool arguments",
        ),
        (
            "etalink_publish",
            json!({ "path": file, "temporary": "1d", "deleteAfter": "2d" }),
            "invalid tool arguments",
        ),
        // A value is bound to its flag and never read as one.
        (
            "etalink_publish",
            json!({ "path": file, "title": "--public" }),
            "",
        ),
        ("etalink_list", json!({ "limit": "ten" }), "wrong type"),
        ("etalink_inspect", json!({ "artifactId": "--help" }), ""),
        ("etalink_delete", json!({ "artifactIds": [] }), "1 to 100"),
        (
            "etalink_retain",
            json!({ "artifactId": common::ARTIFACT_ID }),
            "invalid tool arguments",
        ),
    ];
    for (index, (tool, arguments, expected)) in cases.iter().enumerate() {
        let before = stub.requests().len();
        let result = session.call(100 + index as i64, tool, arguments.clone());
        if expected.is_empty() {
            // `--public` as a title is just a title; `--help` as an
            // identifier is just a malformed identifier.
            if *tool == "etalink_publish" {
                assert_eq!(result["isError"], false, "{result}");
                assert_eq!(
                    result["structuredContent"]["accessState"], "private",
                    "{result}"
                );
            } else {
                assert_eq!(error_code(&result), "invalid_request", "{result}");
                assert_eq!(stub.requests().len(), before);
            }
            continue;
        }
        assert_eq!(
            error_code(&result),
            "invalid_request",
            "{tool} {arguments}: {result}"
        );
        assert!(
            text(&result).contains(expected),
            "{tool} {arguments}: {}",
            text(&result)
        );
        assert_eq!(
            stub.requests().len(),
            before,
            "{tool} {arguments} sent a request"
        );
    }
    session.close();
}

/// The shared command code names CLI flags; a tool result names the tool
/// arguments instead, while the operator's flags keep their names.
#[test]
fn messages_name_tool_arguments_not_cli_flags() {
    let stub = Stub::start();
    let tree = Tree::new();
    let root = tree.root();
    let file = tree.path("out/notes.txt");
    let mut session = Session::ready(&stub, &["--root", &root, "--allow", "publish-public"]);
    let cases = [
        (
            json!({ "path": file, "expiresIn": "1d" }),
            "expiresIn applies to a public link; add public: true",
        ),
        (json!({ "path": root }), "pass directory: true to confirm"),
        (
            json!({ "path": file, "directory": true }),
            "directory: true was given but the selected path is a regular file",
        ),
    ];
    for (index, (arguments, expected)) in cases.iter().enumerate() {
        let result = session.call(10 + index as i64, "etalink_publish", arguments.clone());
        assert_eq!(
            error_code(&result),
            "invalid_request",
            "{arguments}: {result}"
        );
        let message = result["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        for shown in [text(&result), message] {
            assert!(shown.contains(expected), "{arguments}: {shown}");
            assert!(
                !shown.contains("--expires-in")
                    && !shown.contains("--public")
                    && !shown.contains("--directory"),
                "{arguments}: {shown}"
            );
        }
    }
    // A gate names the operator's option, which is a real flag.
    let mut closed = Session::ready(&stub, &["--root", &root]);
    let result = closed.call(
        20,
        "etalink_publish",
        json!({ "path": file, "public": true }),
    );
    assert!(
        text(&result).contains(
            "a public link needs this MCP server to be started with --allow publish-public"
        ),
        "{}",
        text(&result)
    );
    closed.close();
    session.close();
    assert!(
        stub.requests().is_empty(),
        "a refused request reached the server"
    );
}

#[test]
fn gated_requests_are_refused_without_their_allow_option() {
    let stub = Stub::start();
    let tree = Tree::new();
    let root = tree.root();
    let file = tree.path("out/notes.txt");
    let mut session = Session::ready(&stub, &["--root", &root]);
    for (index, arguments) in [
        json!({ "path": file, "public": true }),
        json!({ "path": file, "update": common::ARTIFACT_ID }),
        json!({ "path": file, "deleteAfter": "1d" }),
        json!({ "path": file, "temporary": "1d" }),
        json!({ "path": file, "trial": "1h" }),
    ]
    .into_iter()
    .enumerate()
    {
        let result = session.call(10 + index as i64, "etalink_publish", arguments.clone());
        assert_eq!(error_code(&result), "forbidden", "{arguments}: {result}");
        assert!(text(&result).contains("--allow"), "{}", text(&result));
    }
    for (index, tool) in ["etalink_make_public", "etalink_retain", "etalink_delete"]
        .into_iter()
        .enumerate()
    {
        let reply = session.request(
            20 + index as i64,
            "tools/call",
            json!({ "name": tool, "arguments": { "artifactId": common::ARTIFACT_ID } }),
        );
        assert_eq!(reply["error"]["code"], -32602, "{tool}: {reply}");
    }
    session.close();
    assert!(
        stub.requests().is_empty(),
        "a gated request reached the server"
    );
}

#[test]
fn a_publish_returns_the_cli_report_with_its_notices_and_keeps_secrets_out_of_the_log() {
    let stub = Stub::start();
    let tree = Tree::new();
    std::fs::write(tree.base.join("out/site/credentials.json"), "{}").unwrap();
    let root = tree.root();
    let mut session = Session::ready(&stub, &["--root", &root, "--allow", "publish-public"]);

    let result = session.call(
        2,
        "etalink_publish",
        json!({ "path": tree.path("out/site"), "directory": true, "public": true }),
    );
    assert_eq!(result["isError"], false, "{result}");
    let report = &result["structuredContent"];
    assert_eq!(report["artifactId"], common::ARTIFACT_ID);
    assert_eq!(report["versionId"], common::VERSION_ID);
    assert_eq!(report["accessState"], "public");
    assert_eq!(report["url"], PUBLIC_URL);
    let notices = report["notices"].as_array().expect("notices");
    assert!(
        notices.iter().any(|notice| notice["level"] == "warning"
            && notice["message"]
                .as_str()
                .unwrap()
                .contains("credentials.json")),
        "the secret-looking name was not reported: {notices:?}"
    );
    assert!(text(&result).contains(PUBLIC_URL), "{}", text(&result));
    // Both files reached the stub, and the upload was finalized.
    let state = stub.state();
    let upload = state.uploads.values().next().expect("an upload");
    assert!(upload.finalized);
    assert_eq!(upload.files.len(), 2);

    // The same session keeps serving: check, list, inspect.
    let check = session.call(
        3,
        "etalink_check",
        json!({ "path": tree.path("out/site"), "directory": true }),
    );
    assert_eq!(check["isError"], false, "{check}");
    assert_eq!(check["structuredContent"]["fileCount"], 2);
    let list = session.call(4, "etalink_list", json!({}));
    assert_eq!(list["isError"], false, "{list}");
    let inspect = session.call(
        5,
        "etalink_inspect",
        json!({ "artifactId": common::ARTIFACT_ID }),
    );
    assert_eq!(inspect["isError"], false, "{inspect}");

    let (status, seen, stderr) = session.close();
    assert!(status.success());
    let stdout: String = seen.iter().map(Value::to_string).collect();
    assert!(!stdout.contains(TOKEN), "stdout carried the bearer secret");
    assert!(!stderr.contains(TOKEN), "stderr carried the bearer secret");
    assert!(
        !stderr.contains(PUBLIC_URL),
        "stderr carried a public URL: {stderr}"
    );
    assert!(
        !stderr.contains(tree.base.to_str().unwrap()),
        "stderr carried a local path: {stderr}"
    );
    assert!(stderr.contains("etalink_publish: ok"), "{stderr}");
}

#[test]
fn a_check_with_problems_is_an_error_that_still_carries_its_report() {
    let stub = Stub::start();
    let tree = Tree::new();
    std::fs::write(
        tree.base.join("out/site/index.html"),
        r#"<script src="missing.js"></script>"#,
    )
    .unwrap();
    let root = tree.root();
    let mut session = Session::ready(&stub, &["--root", &root]);
    let result = session.call(
        2,
        "etalink_check",
        json!({ "path": tree.path("out/site"), "directory": true }),
    );
    assert_eq!(error_code(&result), "invalid_request", "{result}");
    let report = &result["structuredContent"]["report"];
    assert_eq!(report["ok"], false, "{result}");
    let problems = report["problems"].as_array().expect("problems");
    assert!(
        problems
            .iter()
            .any(|problem| problem.as_str().unwrap().contains("missing.js")),
        "{result}"
    );
    session.close();
    assert!(stub.requests().is_empty());
}

#[test]
fn a_cancelled_publish_releases_its_reservation_and_gets_no_response() {
    // Every file transfer is held long enough to cancel during it.
    let stub = Stub::with_transfer_delay(Duration::from_secs(30), common::default_handler);
    let tree = Tree::new();
    let root = tree.root();
    let mut session = Session::ready(&stub, &["--root", &root]);
    session.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": { "name": "etalink_publish", "arguments": { "path": tree.path("out/notes.txt") } },
    }));
    wait_for(
        || stub.state().transfers_in_flight > 0,
        "a transfer in flight",
    );
    session.notify(
        "notifications/cancelled",
        json!({ "requestId": 7, "reason": "test" }),
    );
    wait_for(
        || {
            stub.state().requests.iter().any(|request| {
                request.method == "DELETE" && request.path.starts_with("/v1/uploads/")
            })
        },
        "the reservation release",
    );
    // The server keeps serving, and answers nothing for the cancelled call.
    let ping = session.request(8, "ping", json!({}));
    assert_eq!(ping["result"], json!({}));
    let (status, seen, stderr) = session.close();
    assert!(status.success());
    assert!(
        seen.iter().all(|message| message["id"] != json!(7)),
        "a cancelled request was answered: {seen:?}"
    );
    let state = stub.state();
    assert!(
        state.uploads.values().all(|upload| !upload.finalized),
        "a cancelled upload was finalized"
    );
    assert!(stderr.contains("etalink_publish: cancelled"), "{stderr}");
}

#[test]
fn closing_stdin_during_a_publish_releases_the_reservation_before_exit() {
    let stub = Stub::with_transfer_delay(Duration::from_secs(30), common::default_handler);
    let tree = Tree::new();
    let root = tree.root();
    let mut session = Session::ready(&stub, &["--root", &root]);
    session.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": { "name": "etalink_publish", "arguments": { "path": tree.path("out/notes.txt") } },
    }));
    wait_for(
        || stub.state().transfers_in_flight > 0,
        "a transfer in flight",
    );
    let (status, _, _) = session.close();
    assert!(status.success());
    assert!(
        stub.state()
            .requests
            .iter()
            .any(|request| request.method == "DELETE" && request.path.starts_with("/v1/uploads/")),
        "the reservation was not released"
    );
}

#[test]
fn protocol_errors_are_answered_and_the_session_continues() {
    let stub = Stub::start();
    let mut session = Session::ready(&stub, &[]);
    session.send_raw("not json");
    assert_eq!(session.next()["error"]["code"], -32700);
    session.send_raw("[1, 2]");
    assert_eq!(session.next()["error"]["code"], -32600);
    session.send_raw(r#"{"jsonrpc":"1.0","id":3,"method":"ping"}"#);
    assert_eq!(session.next()["error"]["code"], -32600);
    session.send_raw(&format!(
        r#"{{"jsonrpc":"2.0","id":4,"method":"ping","params":"{}"}}"#,
        "x".repeat(1 << 20)
    ));
    let too_long = session.next();
    assert_eq!(too_long["error"]["code"], -32700, "{too_long}");
    let unknown = session.request(5, "resources/list", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);
    let ping = session.request(6, "ping", json!({}));
    assert_eq!(ping["result"], json!({}));
    session.close();
}

#[test]
fn a_missing_credential_fails_the_call_not_the_server() {
    let stub = Stub::start();
    let mut session = Session::start_with(&stub, Invocation::new(&["mcp"]).without_token());
    session.request(
        1,
        "initialize",
        json!({ "protocolVersion": "2025-11-25", "capabilities": {} }),
    );
    let result = session.call(2, "etalink_list", json!({}));
    assert_eq!(error_code(&result), "unauthorized", "{result}");
    let ping = session.request(3, "ping", json!({}));
    assert_eq!(ping["result"], json!({}));
    session.close();
}

fn wait_for(condition: impl Fn() -> bool, what: &str) {
    let deadline = std::time::Instant::now() + WAIT;
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
