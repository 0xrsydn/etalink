//! `etalink mcp`: the CLI's commands as Model Context Protocol tools, over
//! stdio, for one local MCP client. See `docs/MCP.md`.
//!
//! Rules this module keeps:
//!
//! - Stdout carries JSON-RPC messages, one per line, and nothing else. Every
//!   command runs with a collecting [`Diagnostics`](crate::diagnostics::Diagnostics) handle, so its warnings and
//!   notes return inside the tool result.
//! - Stderr carries a short log: method and tool names, outcomes, and error
//!   codes. It never holds a bearer secret, a public URL, or a local path.
//! - One tool call runs at a time; later calls wait in order. `ping` and
//!   cancellation are handled while a call runs.
//! - A cancelled publish releases its upload reservation before the call ends
//!   (through [`publish::Interrupt`]), and no response is sent for a cancelled
//!   request. EOF on stdin and SIGINT or SIGTERM cancel the running call the
//!   same way before the server stops.
//! - The handshake revisions (`initialize`) are served. A `server/discover`
//!   probe from a client of a later revision is answered `-32601`, which such
//!   a client takes as the signal to fall back to `initialize`.

mod roots;
mod tools;

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

use etalink_core::ErrorCode;

use crate::cli::{Cli, McpArgs};
use crate::failure::{CliError, CliResult};
use crate::publish;
use crate::settings;

use roots::Roots;
use tools::{Context, Gates, Tool};

/// Protocol revisions served, newest first. Each uses the `initialize`
/// handshake.
const PROTOCOL_VERSIONS: [&str; 2] = ["2025-11-25", "2025-06-18"];

/// The longest message accepted, in bytes. A longer line is refused with a
/// parse error and skipped; the connection continues.
const MAX_MESSAGE_BYTES: usize = 1 << 20;

/// JSON-RPC error codes.
mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
}

/// Guidance the client may show the model.
const INSTRUCTIONS: &str = "Etalink publishes finished files: a single file or a build-output \
directory. Paths must be absolute and inside the roots named in the publish tool. Check a bundle \
with etalink_check before publishing when unsure. Uploads are private unless a public link is \
requested; a public link can be opened by anyone. Read the notices in every result.";

/// Runs the server until stdin closes or a signal stops it.
pub async fn serve(cli: &Cli, args: &McpArgs) -> CliResult<()> {
    let context = Context {
        settings: settings::resolve(cli)?,
        roots: Roots::open(&args.roots)?,
        gates: Gates::from_allow(&args.allow),
        verbose: cli.verbose,
    };
    log("ready");

    let (sender, mut lines) = mpsc::channel(16);
    // Reading runs in its own task, so a line is never lost when the loop
    // below stops waiting for one to finish a tool call.
    tokio::spawn(read_lines(sender));
    let mut stdout = tokio::io::stdout();
    let mut stop = Stop::install();

    let mut initialized = false;
    let mut queue: VecDeque<Queued> = VecDeque::new();
    let mut running: Option<Running<'_>> = None;
    let mut closing = false;
    let mut exit_signal = None;

    loop {
        if running.is_none() {
            match queue.pop_front() {
                Some(next) => running = Some(Running::start(next, &context)),
                None if closing => break,
                None => {}
            }
        }
        tokio::select! {
            line = lines.recv(), if !closing => {
                let Some(line) = line else {
                    // EOF, or stdin failed: the client is gone.
                    closing = true;
                    queue.clear();
                    cancel(&mut running);
                    continue;
                };
                let reply = match line {
                    Line::TooLong => Some(error_response(
                        Value::Null,
                        code::PARSE_ERROR,
                        "the message is longer than 1 MiB",
                    )),
                    Line::Message(bytes) => {
                        match handle(&bytes, &context, &mut initialized) {
                            Action::Reply(message) => Some(message),
                            Action::Enqueue(call) => {
                                queue.push_back(call);
                                None
                            }
                            Action::Cancel(id) => {
                                queue.retain(|call| call.id != id);
                                if running.as_ref().is_some_and(|call| call.id == id) {
                                    cancel(&mut running);
                                }
                                None
                            }
                            Action::Ignore => None,
                        }
                    }
                };
                if let Some(message) = reply
                    && write(&mut stdout, &message).await.is_err()
                {
                    closing = true;
                    queue.clear();
                    cancel(&mut running);
                }
            }
            result = async { running.as_mut().expect("guarded").future.as_mut().await },
                if running.is_some() =>
            {
                let call = running.take().expect("guarded");
                let outcome = if call.cancelled {
                    "cancelled"
                } else if result.get("isError") == Some(&Value::Bool(true)) {
                    result
                        .pointer("/structuredContent/error/code")
                        .and_then(Value::as_str)
                        .unwrap_or("error")
                } else {
                    "ok"
                };
                log(&format!(
                    "{}: {outcome} ({} ms)",
                    call.tool.name(),
                    call.started.elapsed().as_millis()
                ));
                // No response is sent for a cancelled request.
                if !call.cancelled && !closing {
                    let message = json!({ "jsonrpc": "2.0", "id": call.id, "result": result });
                    if write(&mut stdout, &message).await.is_err() {
                        closing = true;
                        queue.clear();
                    }
                }
            }
            signal = stop.next(), if exit_signal.is_none() => {
                exit_signal = Some(signal);
                closing = true;
                queue.clear();
                cancel(&mut running);
            }
        }
    }
    log("stopped");
    if let Some(signal) = exit_signal {
        std::process::exit(128 + signal);
    }
    Ok(())
}

/// Cancels the running call. A publish is told to stop and is awaited, so it
/// can release its reservation; any other call is dropped at once.
fn cancel(running: &mut Option<Running<'_>>) {
    let Some(call) = running else { return };
    if call.cancelled {
        return;
    }
    call.cancelled = true;
    if call.tool.releases_on_cancel() {
        let _ = call.cancel.send(true);
    } else {
        log(&format!("{}: cancelled", call.tool.name()));
        *running = None;
    }
}

/// A tool call waiting its turn.
struct Queued {
    id: Value,
    tool: Tool,
    arguments: Value,
}

/// The tool call in progress.
struct Running<'a> {
    id: Value,
    tool: Tool,
    started: Instant,
    cancel: watch::Sender<bool>,
    cancelled: bool,
    future: Pin<Box<dyn Future<Output = Value> + 'a>>,
}

impl<'a> Running<'a> {
    fn start(call: Queued, context: &'a Context) -> Self {
        let (cancel, receiver) = watch::channel(false);
        Self {
            id: call.id,
            tool: call.tool,
            started: Instant::now(),
            cancel,
            cancelled: false,
            future: Box::pin(tools::call(
                call.tool,
                call.arguments,
                context,
                Cancel { receiver },
            )),
        }
    }
}

/// The adapter's [`publish::Interrupt`]: cancellation of the tool call.
pub struct Cancel {
    receiver: watch::Receiver<bool>,
}

impl publish::Interrupt for Cancel {
    async fn requested(&mut self) -> i32 {
        loop {
            if *self.receiver.borrow() {
                return 0;
            }
            if self.receiver.changed().await.is_err() {
                // The sender is gone without a cancellation: none comes.
                std::future::pending::<()>().await;
            }
        }
    }

    fn stopped(self, _signal: i32, released: bool) -> CliError {
        CliError::reason(
            ErrorCode::Unavailable,
            format!(
                "the call was cancelled; nothing was published, and the unfinished upload {}",
                if released {
                    "was released"
                } else {
                    "expires on the server by itself"
                }
            ),
        )
    }

    fn committed(self) {}
}

/// What to do with one message.
enum Action {
    Reply(Value),
    Enqueue(Queued),
    Cancel(Value),
    Ignore,
}

/// Decodes and answers one message. Tool calls are queued, not run here.
fn handle(bytes: &[u8], context: &Context, initialized: &mut bool) -> Action {
    let Ok(message) = serde_json::from_slice::<Value>(bytes) else {
        return Action::Reply(error_response(
            Value::Null,
            code::PARSE_ERROR,
            "parse error",
        ));
    };
    let Value::Object(message) = message else {
        // Batches were removed from the protocol in 2025-06-18.
        return Action::Reply(error_response(
            Value::Null,
            code::INVALID_REQUEST,
            "a message must be one JSON object",
        ));
    };
    let id = message.get("id").cloned();
    let valid_id = matches!(&id, Some(Value::String(_)) | Some(Value::Number(_)));
    if message.get("jsonrpc") != Some(&Value::String("2.0".to_owned())) {
        return Action::Reply(error_response(
            if valid_id {
                id.unwrap_or(Value::Null)
            } else {
                Value::Null
            },
            code::INVALID_REQUEST,
            "jsonrpc must be \"2.0\"",
        ));
    }
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // A response from the client: this server sends no requests.
        if message.contains_key("result") || message.contains_key("error") {
            return Action::Ignore;
        }
        return Action::Reply(error_response(
            if valid_id {
                id.unwrap_or(Value::Null)
            } else {
                Value::Null
            },
            code::INVALID_REQUEST,
            "the message has no method",
        ));
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);

    let Some(id) = id else {
        // A notification: never answered.
        if method == "notifications/cancelled"
            && let Some(request) = params.get("requestId")
        {
            return Action::Cancel(request.clone());
        }
        return Action::Ignore;
    };
    if !valid_id {
        return Action::Reply(error_response(
            Value::Null,
            code::INVALID_REQUEST,
            "id must be a string or a number",
        ));
    }

    let result = match method {
        "initialize" => {
            *initialized = true;
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            let version = PROTOCOL_VERSIONS
                .into_iter()
                .find(|version| Some(*version) == requested)
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            log(&format!("initialize: protocol {version}"));
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "etalink", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        // Unknown methods, `server/discover` among them, are answered the same
        // way before and after `initialize`.
        "tools/list" | "tools/call" if !*initialized => {
            return Action::Reply(error_response(
                id,
                code::INVALID_REQUEST,
                "the session is not initialized; send initialize first",
            ));
        }
        "tools/list" => tools::list_result(context),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Action::Reply(error_response(id, code::INVALID_PARAMS, "name is required"));
            };
            let Some(tool) = Tool::find(name, context) else {
                return Action::Reply(error_response(id, code::INVALID_PARAMS, "unknown tool"));
            };
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            return Action::Enqueue(Queued {
                id,
                tool,
                arguments,
            });
        }
        _ => {
            return Action::Reply(error_response(
                id,
                code::METHOD_NOT_FOUND,
                "method not found",
            ));
        }
    };
    Action::Reply(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Writes one message and a newline, then flushes.
async fn write(stdout: &mut tokio::io::Stdout, message: &Value) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    stdout.write_all(&bytes).await?;
    stdout.flush().await
}

/// One line from stdin.
enum Line {
    Message(Vec<u8>),
    TooLong,
}

/// Reads stdin line by line, bounding each line, until EOF or an error.
async fn read_lines(sender: mpsc::Sender<Line>) {
    let mut reader = BufReader::new(tokio::io::stdin());
    loop {
        let mut line = Vec::new();
        let mut too_long = false;
        let ended = loop {
            let available = match reader.fill_buf().await {
                Ok(available) => available,
                Err(_) => return,
            };
            if available.is_empty() {
                break true;
            }
            let (chunk, consumed, complete) = match available.iter().position(|byte| *byte == b'\n')
            {
                Some(at) => (&available[..at], at + 1, true),
                None => (available, available.len(), false),
            };
            if !too_long {
                if line.len() + chunk.len() > MAX_MESSAGE_BYTES {
                    too_long = true;
                    line = Vec::new();
                } else {
                    line.extend_from_slice(chunk);
                }
            }
            reader.consume(consumed);
            if complete {
                break false;
            }
        };
        let item = if too_long {
            Some(Line::TooLong)
        } else if line.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            Some(Line::Message(line))
        };
        if let Some(item) = item
            && sender.send(item).await.is_err()
        {
            return;
        }
        if ended {
            return;
        }
    }
}

/// SIGINT and SIGTERM, which stop the server after the running call is
/// cancelled.
struct Stop {
    interrupt: Option<tokio::signal::unix::Signal>,
    terminate: Option<tokio::signal::unix::Signal>,
}

impl Stop {
    fn install() -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        Self {
            interrupt: signal(SignalKind::interrupt()).ok(),
            terminate: signal(SignalKind::terminate()).ok(),
        }
    }

    async fn next(&mut self) -> i32 {
        use tokio::signal::unix::SignalKind;
        let interrupt = async {
            match &mut self.interrupt {
                Some(signal) => signal.recv().await,
                None => std::future::pending().await,
            }
        };
        let terminate = async {
            match &mut self.terminate {
                Some(signal) => signal.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = interrupt => SignalKind::interrupt().as_raw_value(),
            _ = terminate => SignalKind::terminate().as_raw_value(),
        }
    }
}

/// One line of the stderr log. Callers pass names, outcomes, and codes only.
fn log(message: &str) {
    eprintln!("etalink mcp: {message}");
}
