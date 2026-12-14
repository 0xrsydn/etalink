//! Operator-facing diagnostics: warnings, notes, and path redaction.
//!
//! Rules this module keeps:
//!
//! - A local path reaches a diagnostic only when the operator passed
//!   `--verbose`. Paths name private material and diagnostics travel to logs,
//!   terminals, and chat transcripts.
//! - Warnings and notes go to stderr in every output mode, including `--json`:
//!   they are not part of the machine-readable result on stdout, and a warning
//!   that only appeared in human mode would be silently dropped for scripts.
//! - Warning text never claims that a name-based check proves safety.
//! - Where a diagnostic goes is the caller's choice ([`Sink`]), not the
//!   command's: the CLI writes to stderr, and a caller that has no terminal
//!   (an MCP tool call) collects the notices and returns them with the
//!   result. Stdout never receives a diagnostic.

use std::cell::RefCell;
use std::future::Future;
use std::path::Path;

use serde::Serialize;

/// How much of a decoded text field may reach a diagnostic.
const TEXT_LIMIT: usize = 200;

/// Where warnings and notes go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sink {
    /// Written to stderr. With `json`, notes that only explain a failure to a
    /// person ([`Diagnostics::human_note`]) are left out: the error envelope
    /// is the whole machine-readable failure.
    Stderr {
        /// The command was run with `--json`.
        json: bool,
    },
    /// Kept in the notice log of the enclosing [`collect`] scope, and returned
    /// with the result instead of being written anywhere.
    Collect,
}

/// The severity of one notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Level {
    /// Something the caller should look at before trusting the result.
    Warning,
    /// Information about what the command did.
    Note,
}

/// One collected warning or note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    /// Warning or note.
    pub level: Level,
    /// The text, with the same redaction rules as stderr.
    pub message: String,
}

tokio::task_local! {
    /// The notice log of the enclosing [`collect`] scope.
    static NOTICES: RefCell<Vec<Notice>>;
}

/// Runs `work` with a fresh notice log and returns its output with every
/// notice a [`Sink::Collect`] handle recorded while it ran.
///
/// The log belongs to the task that polls `work`. A task spawned inside it does
/// not inherit the log; no command reports a diagnostic from one.
pub async fn collect<F: Future>(work: F) -> (F::Output, Vec<Notice>) {
    NOTICES
        .scope(RefCell::new(Vec::new()), async {
            let output = work.await;
            let notices = NOTICES.with(|log| log.take());
            (output, notices)
        })
        .await
}

/// Diagnostic settings and the warning sink.
#[derive(Debug, Clone, Copy)]
pub struct Diagnostics {
    verbose: bool,
    sink: Sink,
}

impl Diagnostics {
    /// Builds a handle that writes to stderr, as the CLI does. `verbose`
    /// enables local paths in diagnostics; `json` is the CLI's `--json`.
    pub const fn new(verbose: bool, json: bool) -> Self {
        Self {
            verbose,
            sink: Sink::Stderr { json },
        }
    }

    /// Builds a handle that records notices in the enclosing [`collect`]
    /// scope.
    pub const fn collecting(verbose: bool) -> Self {
        Self {
            verbose,
            sink: Sink::Collect,
        }
    }

    /// A ` (path)` suffix for a message, empty unless `--verbose` was passed.
    pub fn path_suffix(self, path: &Path) -> String {
        if self.verbose {
            format!(" ({})", path.display())
        } else {
            String::new()
        }
    }

    /// Reports a warning.
    pub fn warn(self, message: impl AsRef<str>) {
        self.record(Level::Warning, message.as_ref());
    }

    /// Reports an informational note.
    pub fn note(self, message: impl AsRef<str>) {
        self.record(Level::Note, message.as_ref());
    }

    /// Whether [`Diagnostics::human_note`] reports anything. A note that costs
    /// a request to compose is composed only when this is true, so `--json`
    /// sends exactly the requests it always sent.
    pub fn wants_human_notes(self) -> bool {
        self.sink != (Sink::Stderr { json: true })
    }

    /// Reports a note that explains a failure, or a surprising result, to a
    /// reader of the result: it is left out of `--json` output, whose error
    /// envelope stands alone, and kept everywhere else.
    pub fn human_note(self, message: impl AsRef<str>) {
        if self.wants_human_notes() {
            self.record(Level::Note, message.as_ref());
        }
    }

    fn record(self, level: Level, message: &str) {
        if self.sink == Sink::Collect {
            let notice = Notice {
                level,
                message: message.to_owned(),
            };
            match NOTICES.try_with(|log| log.borrow_mut().push(notice)) {
                Ok(()) => return,
                // A collecting handle outside its scope is a bug. The notice
                // still reaches stderr rather than being dropped, and never
                // stdout.
                Err(_) => debug_assert!(false, "a collecting Diagnostics outside collect()"),
            }
        }
        let label = match level {
            Level::Warning => "warning",
            Level::Note => "note",
        };
        eprintln!("etalink: {label}: {message}");
    }
}

/// Replaces non-printable characters and truncates decoded text.
///
/// Text produced by a server, a path, or a decoder must never carry control
/// bytes into a terminal, a log line, or a JSON string field.
pub fn sanitize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(TEXT_LIMIT));
    for character in text.chars() {
        if out.len() >= TEXT_LIMIT {
            out.push_str("...");
            break;
        }
        if character.is_ascii_graphic() || character == ' ' {
            out.push(character);
        } else {
            out.push('?');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizing_removes_control_bytes_and_bounds_length() {
        assert_eq!(sanitize_text("a\u{0}b\u{7f}c"), "a?b?c");
        assert_eq!(sanitize_text("plain text"), "plain text");
        let long = sanitize_text(&"x".repeat(1_000));
        assert!(long.len() <= TEXT_LIMIT + 3, "{}", long.len());
        assert!(long.ends_with("..."));
    }
}
