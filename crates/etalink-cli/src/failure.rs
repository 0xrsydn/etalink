//! The CLI failure type, its JSON envelope, and the documented exit codes.
//!
//! Three kinds of failure reach the operator:
//!
//! - [`CliError::Local`]: detected by this process, carrying the shared typed
//!   [`Error`] from `etalink-core`.
//! - [`CliError::Detail`]: detected by this process where the wire code has no
//!   message field but the reason still matters (a credential file with
//!   permissive permissions, for example). The code is a wire code, so the exit
//!   code and the envelope shape are unchanged.
//! - [`CliError::Remote`]: reported by the server in a valid
//!   [`WIRE_SCHEMA_VERSION`] envelope. The code and the sanitized message are
//!   forwarded, so the operator sees the server's actual decision instead of a
//!   guess at it.
//!
//! Every kind serializes to the same `ErrorEnvelope` shape on stderr under
//! `--json`, and every kind maps to the same exit code for a given
//! [`ErrorCode`].

use etalink_core::{Error, ErrorBody, ErrorCode, ErrorEnvelope, WIRE_SCHEMA_VERSION};

use crate::diagnostics::sanitize_text;

/// Documented process exit codes.
pub mod exit {
    /// The command completed.
    pub const SUCCESS: u8 = 0;
    /// Unexpected internal failure.
    pub const INTERNAL: u8 = 1;
    /// Usage error. clap rejects a malformed command line with this code, and
    /// this process keeps it for the parse failures it renders itself; the
    /// stderr envelope carries `invalid_request` so `--json` consumers still
    /// see a wire code.
    pub const USAGE: u8 = 2;
    /// The requested feature is not implemented in this build.
    pub const UNSUPPORTED: u8 = 3;
    /// The request was rejected: invalid input, authorization failure, missing
    /// resource, conflict, or an unavailable service. The JSON error code
    /// distinguishes these.
    pub const REJECTED: u8 = 4;
}

/// A failure reported to the operator.
#[derive(Debug, Clone)]
pub enum CliError {
    /// Detected by this process, carrying the shared typed error.
    Local(Error),
    /// Detected by this process, with a reason that must reach the operator
    /// even though the wire code has no message field.
    Detail {
        /// Wire code, which selects the exit code and the envelope code.
        code: ErrorCode,
        /// Reason. Never contains a credential or a local path unless the
        /// operator passed `--verbose`.
        detail: String,
    },
    /// Reported by the server with a valid v1 envelope.
    Remote(ErrorBody),
}

impl CliError {
    /// Wraps a locally detected typed failure.
    pub fn local(error: Error) -> Self {
        Self::Local(error)
    }

    /// Builds a locally detected failure with an explicit reason.
    pub fn reason(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self::Detail {
            code,
            detail: detail.into(),
        }
    }

    /// Wraps a server-reported failure.
    pub fn remote(body: ErrorBody) -> Self {
        Self::Remote(body)
    }

    /// The stable machine-readable code of this failure.
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Local(error) => error.code(),
            Self::Detail { code, .. } => *code,
            Self::Remote(body) => body.code,
        }
    }

    /// The shared v1 envelope for this failure.
    ///
    /// A remote message is sanitized so that a hostile or broken server cannot
    /// inject control characters into the terminal. No envelope can contain a
    /// credential: this process never puts one into a message, and remote
    /// messages are the server's own text.
    pub fn envelope(&self) -> ErrorEnvelope {
        let error = match self {
            Self::Local(error) => return ErrorEnvelope::v1(error),
            Self::Detail { code, detail } => ErrorBody {
                code: *code,
                message: sanitize_text(detail),
            },
            Self::Remote(body) => ErrorBody {
                code: body.code,
                message: sanitize_text(&body.message),
            },
        };
        ErrorEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            error,
        }
    }

    /// The human-readable detail of this failure, without repeating the code.
    pub fn detail(&self) -> String {
        match self {
            Self::Local(error) => detail_of(error),
            Self::Detail { detail, .. } => sanitize_text(detail),
            Self::Remote(body) => sanitize_text(&body.message),
        }
    }

    /// The documented exit code for this failure.
    pub fn exit_code(&self) -> u8 {
        match self.code() {
            ErrorCode::Unsupported => exit::UNSUPPORTED,
            ErrorCode::Internal => exit::INTERNAL,
            _ => exit::REJECTED,
        }
    }
}

impl From<Error> for CliError {
    fn from(error: Error) -> Self {
        Self::Local(error)
    }
}

/// The detail of a locally detected failure, without the code prefix.
fn detail_of(error: &Error) -> String {
    match error {
        Error::InvalidRequest(message)
        | Error::InvalidManifest(message)
        | Error::InvalidPath(message)
        | Error::LimitExceeded(message)
        | Error::Conflict(message)
        | Error::Unavailable(message)
        | Error::Internal(message) => sanitize_text(message),
        Error::Unsupported { feature } => {
            format!("{feature} is not implemented in this build")
        }
        Error::Unauthorized => "no valid credential was presented".to_owned(),
        Error::Forbidden => "the credential is not permitted to perform this operation".to_owned(),
        Error::NotFound => "not found".to_owned(),
    }
}

/// A result carrying a [`CliError`].
pub type CliResult<T> = Result<T, CliError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_documented_table() {
        assert_eq!(
            CliError::local(Error::unsupported("sharing")).exit_code(),
            exit::UNSUPPORTED
        );
        assert_eq!(
            CliError::local(Error::Internal("x".to_owned())).exit_code(),
            exit::INTERNAL
        );
        for error in [
            Error::InvalidRequest("x".to_owned()),
            Error::InvalidManifest("x".to_owned()),
            Error::InvalidPath("x".to_owned()),
            Error::LimitExceeded("x".to_owned()),
            Error::Unauthorized,
            Error::Forbidden,
            Error::NotFound,
            Error::Conflict("x".to_owned()),
            Error::Unavailable("x".to_owned()),
        ] {
            assert_eq!(CliError::local(error).exit_code(), exit::REJECTED);
        }
    }

    #[test]
    fn reported_messages_are_bounded() {
        let error = CliError::remote(ErrorBody {
            code: ErrorCode::Internal,
            message: "a".repeat(10_000),
        });
        assert!(error.detail().len() <= 204, "{:?}", error.detail());
        let local = CliError::local(Error::Internal("b".repeat(10_000)));
        assert!(local.detail().len() <= 204, "{:?}", local.detail());
    }
}
