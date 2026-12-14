//! The single error type shared by every crate, plus its stable wire encoding.
//!
//! Two rules apply to every message produced here:
//!
//! 1. Never include credentials, share secrets, storage endpoints, or content
//!    from artifacts the client is not allowed to read. Echoing a value the
//!    client already supplied (an identifier, a schema version) is allowed.
//! 2. Prefer a generic `NotFound`/`Forbidden` over a message that distinguishes
//!    "does not exist" from "exists but belongs to another namespace".

use std::fmt;

use serde::{Deserialize, Serialize};

/// Wire schema version for the private API envelopes (`ErrorEnvelope`,
/// `HealthResponse`). A client that sees a different value must not guess at the
/// shape of the response.
pub const WIRE_SCHEMA_VERSION: u32 = 1;

/// Stable machine-readable error code.
///
/// Codes are part of the wire contract: `docs/API_CONTRACT.md` maps each code to
/// an HTTP status. Adding a code is a contract change and needs coordinator
/// approval; renaming one is a breaking change for every client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The request is malformed, or a field has an unsupported value.
    InvalidRequest,
    /// The artifact manifest failed schema or shape validation.
    InvalidManifest,
    /// A client-supplied path failed the canonical path rules.
    InvalidPath,
    /// A positive configured limit would be exceeded.
    LimitExceeded,
    /// The requested feature is not implemented in this build.
    Unsupported,
    /// No valid publisher credential was presented.
    Unauthorized,
    /// The credential is valid but not permitted to perform this operation.
    Forbidden,
    /// The resource does not exist or is not visible to this credential.
    NotFound,
    /// The request conflicts with current state (idempotency reuse, finalized
    /// upload, tombstoned artifact).
    Conflict,
    /// A required service is unavailable; the request had no effect.
    Unavailable,
    /// An invariant failed. The request had no effect.
    Internal,
}

impl ErrorCode {
    /// The wire spelling of this code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidManifest => "invalid_manifest",
            Self::InvalidPath => "invalid_path",
            Self::LimitExceeded => "limit_exceeded",
            Self::Unsupported => "unsupported",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A failure that crosses a crate boundary inside this workspace.
///
/// The server maps [`Error::code`] to an HTTP status and serializes the message
/// into an [`ErrorEnvelope`]; the CLI maps it to an exit code and the same JSON.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The request is malformed or carries an unsupported value.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// The artifact manifest failed schema or shape validation.
    #[error("invalid manifest: {0}")]
    InvalidManifest(String),
    /// A client-supplied path failed the canonical path rules.
    #[error("invalid path: {0}")]
    InvalidPath(String),
    /// A positive configured limit would be exceeded.
    #[error("limit exceeded: {0}")]
    LimitExceeded(String),
    /// The feature named by `feature` is not implemented in this build.
    ///
    /// Used by the bootstrap stubs and by every unimplemented adapter. It must
    /// never be replaced by a silent success or a fake result.
    #[error("unsupported: {feature} is not implemented in this build")]
    Unsupported {
        /// Human-readable name of the unimplemented feature.
        feature: &'static str,
    },
    /// No valid publisher credential was presented.
    #[error("unauthorized")]
    Unauthorized,
    /// The credential is valid but not permitted to perform this operation.
    #[error("forbidden")]
    Forbidden,
    /// Not found, or not visible to this credential.
    #[error("not found")]
    NotFound,
    /// The request conflicts with current state.
    #[error("conflict: {0}")]
    Conflict(String),
    /// A required service is unavailable; the request had no effect.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// An invariant failed; the request had no effect.
    #[error("internal error: {0}")]
    Internal(String),
}

impl Error {
    /// Builds an [`Error::Unsupported`] for an unimplemented feature.
    pub const fn unsupported(feature: &'static str) -> Self {
        Self::Unsupported { feature }
    }

    /// The stable code for this failure.
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidRequest(_) => ErrorCode::InvalidRequest,
            Self::InvalidManifest(_) => ErrorCode::InvalidManifest,
            Self::InvalidPath(_) => ErrorCode::InvalidPath,
            Self::LimitExceeded(_) => ErrorCode::LimitExceeded,
            Self::Unsupported { .. } => ErrorCode::Unsupported,
            Self::Unauthorized => ErrorCode::Unauthorized,
            Self::Forbidden => ErrorCode::Forbidden,
            Self::NotFound => ErrorCode::NotFound,
            Self::Conflict(_) => ErrorCode::Conflict,
            Self::Unavailable(_) => ErrorCode::Unavailable,
            Self::Internal(_) => ErrorCode::Internal,
        }
    }

    /// True when this failure means "not implemented in this build".
    pub const fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported { .. })
    }
}

/// The `error` member of an [`ErrorEnvelope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// Stable machine-readable code.
    pub code: ErrorCode,
    /// Human-readable explanation. Never contains credentials or private
    /// content; do not parse this field.
    pub message: String,
}

impl ErrorBody {
    /// Builds a body from an error.
    pub fn from_error(error: &Error) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
        }
    }
}

/// The JSON body of every failed response and every CLI error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorEnvelope {
    /// Always [`WIRE_SCHEMA_VERSION`] for this build.
    pub schema_version: u32,
    /// The failure.
    pub error: ErrorBody,
}

impl ErrorEnvelope {
    /// Wraps an error in the current wire envelope.
    pub fn v1(error: &Error) -> Self {
        Self {
            schema_version: WIRE_SCHEMA_VERSION,
            error: ErrorBody::from_error(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_error_maps_to_its_code() {
        let cases = [
            (Error::InvalidRequest("x".into()), ErrorCode::InvalidRequest),
            (
                Error::InvalidManifest("x".into()),
                ErrorCode::InvalidManifest,
            ),
            (Error::InvalidPath("x".into()), ErrorCode::InvalidPath),
            (Error::LimitExceeded("x".into()), ErrorCode::LimitExceeded),
            (Error::unsupported("upload"), ErrorCode::Unsupported),
            (Error::Unauthorized, ErrorCode::Unauthorized),
            (Error::Forbidden, ErrorCode::Forbidden),
            (Error::NotFound, ErrorCode::NotFound),
            (Error::Conflict("x".into()), ErrorCode::Conflict),
            (Error::Unavailable("x".into()), ErrorCode::Unavailable),
            (Error::Internal("x".into()), ErrorCode::Internal),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code, "unexpected code for {error:?}");
        }
    }
}
