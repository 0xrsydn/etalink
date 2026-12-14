//! Bearer credential extraction and route authorization.
//!
//! Every private route calls [`authorize`] before it parses a parameter, reads
//! metadata, or touches storage. The three steps are ordered deliberately:
//!
//! 1. Parse the `Authorization` header into an opaque secret. A missing,
//!    duplicated, or malformed header is [`Error::Unauthorized`] and produces the
//!    same response as an unknown credential, so nothing distinguishes them.
//! 2. Verify the secret through `MetadataStore::authenticate`, which is the
//!    single place that knows about hashing, expiry, and revocation.
//! 3. Require the route's scope on the returned principal.
//!
//! The namespace check is not repeated here: every store method that takes a
//! `Principal` scopes its own reads and writes to that credential's namespace and
//! reports a foreign resource as [`Error::NotFound`].
//! Adding a second namespace filter in the server would risk disagreeing with
//! that rule, so the server keeps exactly one such layer — the store's.
//!
//! Nothing in this module logs or echoes the presented secret.

use axum::http::{HeaderMap, header};

use etalink_core::{CredentialSecret, Error, Principal, Scope};

use crate::AppState;

/// Extracts the bearer credential a request presents.
///
/// Exactly one `Authorization: Bearer <secret>` header value is accepted. The
/// scheme is matched case-insensitively, the secret must be non-empty and free of
/// whitespace or control bytes, and [`CredentialSecret`] bounds its length.
/// Everything else — a missing header, a repeated header, another scheme, a
/// non-ASCII value — is [`Error::Unauthorized`].
pub(crate) fn presented_secret(headers: &HeaderMap) -> Result<CredentialSecret, Error> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return Err(Error::Unauthorized);
    };
    if values.next().is_some() {
        // Two credentials in one request are ambiguous; refuse rather than
        // choosing one.
        return Err(Error::Unauthorized);
    }
    let text = value.to_str().map_err(|_| Error::Unauthorized)?;
    let Some((scheme, secret)) = text.split_once(' ') else {
        return Err(Error::Unauthorized);
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(Error::Unauthorized);
    }
    if secret.is_empty()
        || secret
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(Error::Unauthorized);
    }
    CredentialSecret::new(secret)
}

/// Authenticates the request and requires `scope`.
///
/// Call this first in every private route handler. A failure is
/// [`Error::Unauthorized`] (no valid credential) or [`Error::Forbidden`]
/// (credential without the scope), never a disclosure about the resource.
/// Authenticates the presented credential without requiring a scope.
///
/// For routes every valid credential may read, such as the capability report.
/// Failures are the same `401` as [`authorize`].
pub(crate) async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Principal, Error> {
    let secret = presented_secret(headers)?;
    state.metadata().authenticate(&secret).await
}

pub(crate) async fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    scope: Scope,
) -> Result<Principal, Error> {
    let secret = presented_secret(headers)?;
    let principal = state.metadata().authenticate(&secret).await?;
    principal.require_scope(scope)?;
    Ok(principal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;

    fn headers(value: Option<&str>) -> HeaderMap {
        let mut builder = Request::builder();
        if let Some(value) = value {
            builder = builder.header(header::AUTHORIZATION, value);
        }
        let request = builder.body(()).map_err(|error| error.to_string()).unwrap();
        request.into_parts().0.headers
    }

    #[test]
    fn accepts_a_well_formed_bearer_header() {
        for accepted in ["Bearer secret-value", "bearer secret-value"] {
            let secret = presented_secret(&headers(Some(accepted))).unwrap();
            assert_eq!(secret.expose_secret(), "secret-value");
        }
    }

    #[test]
    fn rejects_every_malformed_authorization_header() {
        let cases = [
            None,
            Some(""),
            Some("Bearer"),
            Some("Bearer "),
            Some("Bearer  double-space"),
            Some("Bearer\ttab"),
            Some("Basic c2VjcmV0"),
            Some("bearer"),
            Some("secret-value"),
            Some("Bearer secret with spaces"),
        ];
        for candidate in cases {
            let error =
                presented_secret(&headers(candidate)).expect_err("malformed credential accepted");
            assert_eq!(error, Error::Unauthorized, "{candidate:?}");
        }
    }

    #[test]
    fn rejects_a_secret_longer_than_the_documented_bound() {
        let long = format!("Bearer {}", "x".repeat(513));
        assert_eq!(
            presented_secret(&headers(Some(&long))).unwrap_err(),
            Error::Unauthorized
        );
        let at_bound = format!("Bearer {}", "x".repeat(512));
        assert!(presented_secret(&headers(Some(&at_bound))).is_ok());
    }
}
