//! Mapping from the shared error type to HTTP responses.
//!
//! Every failure leaves this module as the shared `ErrorEnvelope`, with the
//! status the contract pins for its code, and with the headers a restricted
//! response must carry. Two rules hold here:
//!
//! - A `401` always carries `WWW-Authenticate: Bearer`, so a client knows how to
//!   authenticate without the body telling it anything about the resource.
//! - No response or log line adds information the shared error does not already
//!   carry: credentials, paths, and storage placement never appear, and the
//!   message of a failure that came from the metadata or storage adapter is the
//!   one that adapter documented as client-visible and free of local paths.

use axum::Json;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use etalink_core::{Error, ErrorCode, ErrorEnvelope};

/// The HTTP status for a stable error code.
///
/// This mapping is part of the contract in `docs/API_CONTRACT.md`. Statuses are
/// chosen so that a client can act without parsing messages, and so that no code
/// discloses more than the error code itself.
///
/// One contract case pins a status that is more specific than this table: an
/// unsatisfiable byte range is `416` with the `invalid_request` code, so the
/// download route builds that response with [`ApiError::with_status`]. The code
/// is still the documented code; only the status is narrowed.
pub const fn status_for(code: ErrorCode) -> StatusCode {
    match code {
        ErrorCode::InvalidRequest | ErrorCode::InvalidManifest | ErrorCode::InvalidPath => {
            StatusCode::BAD_REQUEST
        }
        ErrorCode::LimitExceeded => StatusCode::PAYLOAD_TOO_LARGE,
        ErrorCode::Unsupported => StatusCode::NOT_IMPLEMENTED,
        ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
        ErrorCode::Forbidden => StatusCode::FORBIDDEN,
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::Conflict => StatusCode::CONFLICT,
        ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Applies the headers every private response carries.
///
/// `Cache-Control: private, no-store` keeps a restricted response out of shared
/// caches, and `X-Content-Type-Options: nosniff` keeps a browser from
/// reinterpreting a body as a type the server did not choose.
pub(crate) fn restricted_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

/// A failed request, ready to be rendered as a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    error: Error,
    /// Status the contract pins for this response, overriding the code mapping.
    status: Option<StatusCode>,
}

impl ApiError {
    /// Wraps a shared error.
    pub const fn new(error: Error) -> Self {
        Self {
            error,
            status: None,
        }
    }

    /// Wraps a shared error with a status the contract pins for one route case.
    ///
    /// Use only where `docs/API_CONTRACT.md` names a status outside the
    /// code-to-status table (an unsatisfiable range is `416`).
    pub const fn with_status(error: Error, status: StatusCode) -> Self {
        Self {
            error,
            status: Some(status),
        }
    }

    /// The wrapped error.
    pub const fn error(&self) -> &Error {
        &self.error
    }

    /// The status this failure is rendered with.
    pub fn status(&self) -> StatusCode {
        self.status.unwrap_or_else(|| status_for(self.error.code()))
    }
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        Self::new(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let code = self.error.code();
        // Logs carry the status and the stable code only. A client-visible
        // message is already on the wire; a log line is a second disclosure
        // channel, so nothing else is copied into it.
        if matches!(code, ErrorCode::Internal | ErrorCode::Unavailable) {
            tracing::warn!(status = status.as_u16(), code = %code, "request failed");
        } else {
            tracing::debug!(status = status.as_u16(), code = %code, "request rejected");
        }
        let mut response = (status, Json(ErrorEnvelope::v1(&self.error))).into_response();
        restricted_headers(response.headers_mut());
        if code == ErrorCode::Unauthorized {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

/// Result type for request handlers.
pub type ApiResult<T> = Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_has_a_documented_status() {
        let cases = [
            (ErrorCode::InvalidRequest, StatusCode::BAD_REQUEST),
            (ErrorCode::InvalidManifest, StatusCode::BAD_REQUEST),
            (ErrorCode::InvalidPath, StatusCode::BAD_REQUEST),
            (ErrorCode::LimitExceeded, StatusCode::PAYLOAD_TOO_LARGE),
            (ErrorCode::Unsupported, StatusCode::NOT_IMPLEMENTED),
            (ErrorCode::Unauthorized, StatusCode::UNAUTHORIZED),
            (ErrorCode::Forbidden, StatusCode::FORBIDDEN),
            (ErrorCode::NotFound, StatusCode::NOT_FOUND),
            (ErrorCode::Conflict, StatusCode::CONFLICT),
            (ErrorCode::Unavailable, StatusCode::SERVICE_UNAVAILABLE),
            (ErrorCode::Internal, StatusCode::INTERNAL_SERVER_ERROR),
        ];
        assert_eq!(cases.len(), 11, "a new error code needs a status mapping");
        for (code, expected) in cases {
            assert_eq!(status_for(code), expected, "wrong status for {code}");
        }
    }
}
