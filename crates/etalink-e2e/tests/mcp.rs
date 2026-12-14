//! `etalink mcp` against the real server: a publish through the adapter is
//! served on the public listener, and the server's scopes still decide when the
//! adapter's `--allow` gate is open.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout};
use std::time::{Duration, Instant};

use etalink_e2e::{OWNER, Stack, UPLOAD_ONLY};
use serde_json::{Value, json};

/// The longest the test waits for one reply.
const WAIT: Duration = Duration::from_secs(60);

/// One `etalink mcp` conversation. Replies are read on the test thread, one
/// line each; the server answers one call before the next is sent.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Session {
    fn open(stack: &Stack, credential: &str, args: &[&str]) -> Self {
        let mut child = stack.mcp(credential, args);
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut session = Self {
            child,
            stdin,
            stdout,
        };
        let reply = session.request(
            1,
            "initialize",
            json!({ "protocolVersion": "2025-11-25", "capabilities": {} }),
        );
        assert_eq!(reply["result"]["protocolVersion"], "2025-11-25", "{reply}");
        session
    }

    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let stdin = self.stdin.as_mut().expect("stdin");
        writeln!(stdin, "{message}").expect("write");
        stdin.flush().expect("flush");
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read");
        let reply: Value = serde_json::from_str(&line)
            .unwrap_or_else(|_| panic!("stdout carried a line that is not JSON: {line}"));
        assert_eq!(reply["id"], json!(id), "{reply}");
        reply
    }

    fn call(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        let reply = self.request(
            id,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        reply["result"].clone()
    }

    /// Closes stdin and returns stderr after the exit.
    fn close(mut self) -> String {
        drop(self.stdin.take());
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                assert!(status.success(), "etalink mcp exited with {status}");
                break;
            }
            assert!(Instant::now() < deadline, "etalink mcp did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
        }
        stderr
    }
}

#[test]
fn a_publish_through_the_adapter_is_served_publicly() {
    let mut stack = Stack::start();
    let page = b"<!doctype html><title>Via MCP</title><p>via mcp</p>";
    let bundle = stack.bundle(&[("index.html", page)]);
    let bundle = bundle.canonicalize().expect("bundle");
    let root = bundle
        .parent()
        .expect("root")
        .to_str()
        .expect("utf-8")
        .to_owned();
    let path = bundle.to_str().expect("utf-8").to_owned();

    let mut session = Session::open(
        &stack,
        OWNER,
        &["--root", &root, "--allow", "publish-public"],
    );
    let result = session.call(
        2,
        "etalink_publish",
        json!({ "path": path, "directory": true, "title": "Via MCP", "public": true }),
    );
    assert_eq!(result["isError"], false, "{result}");
    let report = &result["structuredContent"];
    assert_eq!(report["accessState"], "public", "{result}");
    let url = report["url"].as_str().expect("url").to_owned();
    let artifact_id = report["artifactId"]
        .as_str()
        .expect("artifactId")
        .to_owned();

    let response = stack.public_get(&stack.url_path(&url));
    assert_eq!(response.status, 200);
    assert_eq!(response.body, page);

    // The CLI and the adapter read the same server state.
    let listed = session.call(3, "etalink_list", json!({}));
    assert_eq!(
        listed["structuredContent"]["artifacts"][0]["artifactId"],
        artifact_id.as_str()
    );
    let private = session.call(
        4,
        "etalink_make_private",
        json!({ "artifactId": artifact_id }),
    );
    assert_eq!(private["isError"], false, "{private}");
    assert_eq!(stack.public_get(&stack.url_path(&url)).status, 404);

    let stderr = session.close();
    assert!(
        !stderr.contains(stack.secret(OWNER)),
        "stderr carried the secret"
    );
    assert!(!stderr.contains(&url), "stderr carried the public URL");
    assert!(!stderr.contains(&root), "stderr carried a local path");
    assert!(!stack.server_log().contains(stack.secret(OWNER)));
}

#[test]
fn the_server_scopes_decide_when_the_gate_is_open() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("notes.txt", b"notes")]);
    let file = bundle.join("notes.txt").canonicalize().expect("file");
    let root = bundle
        .canonicalize()
        .expect("root")
        .to_str()
        .expect("utf-8")
        .to_owned();

    // An upload-only credential behind an open gate: the upload commits
    // privately, the link is refused by the server, and nothing is public.
    let mut session = Session::open(
        &stack,
        UPLOAD_ONLY,
        &["--root", &root, "--allow", "publish-public"],
    );
    let result = session.call(
        2,
        "etalink_publish",
        json!({ "path": file.to_str().unwrap(), "public": true }),
    );
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(
        result["structuredContent"]["error"]["code"], "forbidden",
        "{result}"
    );
    session.close();

    let listing = stack.cli(OWNER, &["list"]).json();
    let artifacts = listing["artifacts"].as_array().expect("artifacts");
    assert_eq!(artifacts.len(), 1, "{listing}");
    assert!(
        artifacts[0].get("url").is_none(),
        "an artifact became public: {listing}"
    );
    let artifact_id = artifacts[0]["artifactId"].as_str().unwrap().to_owned();

    let mut session = Session::open(
        &stack,
        UPLOAD_ONLY,
        &["--root", &root, "--allow", "publish-public"],
    );
    let result = session.call(
        3,
        "etalink_make_public",
        json!({ "artifactId": artifact_id }),
    );
    assert_eq!(
        result["structuredContent"]["error"]["code"], "forbidden",
        "{result}"
    );
    session.close();
    let listing = stack.cli(OWNER, &["list"]).json();
    assert!(listing["artifacts"][0].get("url").is_none(), "{listing}");
}
