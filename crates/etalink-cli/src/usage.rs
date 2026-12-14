//! Rendering of command-line parse failures.
//!
//! clap's own error text repeats the offending argument verbatim, so an operator
//! who pastes a path where a subcommand or a flag belongs would see that path on
//! stderr — including under `--json`, which documents itself as never echoing
//! local paths. This module therefore renders parse failures itself:
//!
//! - `--help` and `--version` stay exactly as clap renders them, on stdout, with
//!   exit code `0`, because they are requests rather than failures.
//! - Every other parse failure exits with the documented usage code `2`.
//! - With `--json`, stderr carries one shared error envelope with code
//!   `invalid_request` and a message from clap's value-free kind description; no
//!   raw argument is echoed and no help text is mixed into the JSON stream.
//! - Without `--json`, the message is the same value-free description followed
//!   by the command's usage line, which is static help text.
//!
//! `--verbose` does not re-enable argument echoing here: a parse failure can be
//! triggered by an argument the operator did not intend to pass at all.

use std::process::ExitCode;

use clap::CommandFactory;
use clap::error::ErrorKind;

use etalink_core::{ErrorBody, ErrorCode, ErrorEnvelope, WIRE_SCHEMA_VERSION};

use crate::cli::{Cli, json_requested};
use crate::failure::exit;

/// Last-resort error line, used only if the envelope cannot be serialized.
const FALLBACK_ERROR_JSON: &str =
    r#"{"schemaVersion":1,"error":{"code":"invalid_request","message":"usage error"}}"#;

/// Renders one parse failure and returns the exit code for it.
pub fn handle(error: clap::Error) -> ExitCode {
    let kind = error.kind();
    if matches!(kind, ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
        // A request for help or the version is not a failure: clap writes it to
        // stdout and the documented success code is used.
        let _ = error.print();
        return ExitCode::from(exit::SUCCESS);
    }
    if json_requested(std::env::args_os()) {
        let envelope = ErrorEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            error: ErrorBody {
                code: ErrorCode::InvalidRequest,
                message: message(kind),
            },
        };
        let text =
            serde_json::to_string(&envelope).unwrap_or_else(|_| FALLBACK_ERROR_JSON.to_owned());
        eprintln!("{text}");
        return ExitCode::from(exit::USAGE);
    }
    if matches!(kind, ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand) {
        // clap renders the complete help for this case; it is static text with
        // no user-supplied values, and it is what an operator needs next.
        let _ = error.print();
        return ExitCode::from(exit::USAGE);
    }
    eprintln!("etalink: usage: {}", message(kind));
    let mut command = Cli::command();
    eprintln!("\n{}", command.render_usage());
    eprintln!("For more information, try '--help'.");
    ExitCode::from(exit::USAGE)
}

/// Refuses a command line that parsed but combines options that cannot work
/// together, with the usage exit code. `message` is static text.
pub fn conflict(message: &str) -> ExitCode {
    if json_requested(std::env::args_os()) {
        let envelope = ErrorEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            error: ErrorBody {
                code: ErrorCode::InvalidRequest,
                message: message.to_owned(),
            },
        };
        let text =
            serde_json::to_string(&envelope).unwrap_or_else(|_| FALLBACK_ERROR_JSON.to_owned());
        eprintln!("{text}");
    } else {
        eprintln!("etalink: usage: {message}");
    }
    ExitCode::from(exit::USAGE)
}

/// clap's value-free description of a parse failure.
///
/// The kind description names the *category* ("unexpected argument found"), not
/// the argument, which is what keeps a pasted path out of stderr.
pub fn message(kind: ErrorKind) -> String {
    kind.as_str()
        .unwrap_or("the command line could not be parsed")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_documented_kind_has_a_value_free_description() {
        for kind in [
            ErrorKind::InvalidValue,
            ErrorKind::UnknownArgument,
            ErrorKind::InvalidSubcommand,
            ErrorKind::NoEquals,
            ErrorKind::ValueValidation,
            ErrorKind::TooManyValues,
            ErrorKind::TooFewValues,
            ErrorKind::WrongNumberOfValues,
            ErrorKind::ArgumentConflict,
            ErrorKind::MissingRequiredArgument,
            ErrorKind::MissingSubcommand,
            ErrorKind::InvalidUtf8,
        ] {
            let description = message(kind);
            assert!(!description.is_empty(), "{kind:?}");
            assert!(
                description.chars().all(|character| !character.is_control()),
                "{kind:?}"
            );
        }
        assert_eq!(
            message(ErrorKind::UnknownArgument),
            "unexpected argument found"
        );
    }
}
