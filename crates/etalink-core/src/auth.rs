//! Publisher credentials, namespaces, and scopes as shared types.
//!
//! This module defines the vocabulary and two pure predicates. It does **not**
//! implement authentication or authorization:
//!
//! - Verifying a credential secret (hashing, lookup, expiry, revocation) is
//!   `etalink-db`'s job (task B2), behind `MetadataStore::authenticate`.
//! - Deciding which route requires which scope, and mapping a resource to a
//!   namespace, is task C1's job, and must happen before any data or metadata is
//!   read on every response path, including `HEAD`, conditional requests, and
//!   range requests.
//!
//! The bootstrap server never reaches these predicates: every private route
//! returns `unsupported`. That is fail-closed, but it is not authorization, and
//! it must not be described as such.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::ids::CredentialId;

/// Maximum accepted credential secret length in bytes.
pub const MAX_CREDENTIAL_SECRET_BYTES: usize = 512;

/// An owner namespace. Every artifact belongs to exactly one namespace, and a
/// credential may only touch resources inside its own namespace.
///
/// The wire and storage form is a single lowercase label: 1 to 64 characters of
/// `[a-z0-9-]`, starting and ending with an alphanumeric character. Comparisons
/// are exact: no case folding, no prefix matching, no trimming.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Namespace(String);

impl Namespace {
    /// Parses a namespace label.
    pub fn parse(value: &str) -> Result<Self, Error> {
        let bytes = value.as_bytes();
        let valid = !value.is_empty()
            && value.len() <= 64
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
            && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes.last().is_some_and(u8::is_ascii_alphanumeric);
        if !valid {
            return Err(Error::InvalidRequest(
                "namespace must be 1-64 characters of [a-z0-9-], starting and ending alphanumeric"
                    .to_owned(),
            ));
        }
        Ok(Self(value.to_owned()))
    }

    /// The namespace as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for Namespace {
    type Error = Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<Namespace> for String {
    fn from(value: Namespace) -> Self {
        value.0
    }
}

/// One authority a publisher credential can hold.
///
/// Credentials receive the smallest set of scopes that their task needs.
/// Autonomous clients default to [`Scope::Upload`] only; an upload-only
/// credential must not be able to read, delete, or disclose anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Create upload reservations, stream declared files, and finalize them.
    Upload,
    /// Inspect metadata and download private content inside the namespace.
    ReadPrivate,
    /// Tombstone an artifact and revoke its disclosure state.
    Delete,
    /// Create and revoke version-pinned Share Grants. Reserved: no route in this
    /// wave implements share grants.
    Share,
    /// Create and withdraw public Publications. Reserved: no route in this wave
    /// implements publications.
    PublishPublic,
    /// Revoke share grants without the ability to create them.
    Revoke,
}

impl Scope {
    /// The wire spelling of this scope.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::ReadPrivate => "read_private",
            Self::Delete => "delete",
            Self::Share => "share",
            Self::PublishPublic => "publish_public",
            Self::Revoke => "revoke",
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An authenticated publisher credential, as returned by
/// `MetadataStore::authenticate`.
///
/// A principal is not an authorization decision: route handlers still check the
/// required scope and the resource namespace before reading anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Principal {
    /// Identifier of the credential, safe to log and to store in audit events.
    pub credential_id: CredentialId,
    /// The only namespace this credential may act in.
    pub namespace: Namespace,
    /// The authority this credential currently holds.
    pub scopes: Vec<Scope>,
}

impl Principal {
    /// True when this principal holds `scope`.
    pub fn has_scope(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }

    /// Requires `scope`, returning [`Error::Forbidden`] when it is missing.
    ///
    /// Call this before reading metadata or content, not after.
    pub fn require_scope(&self, scope: Scope) -> Result<(), Error> {
        if self.has_scope(scope) {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }

    /// Requires that `namespace` is exactly this principal's namespace.
    ///
    /// Exact equality only. Resources in another namespace must be reported as
    /// [`Error::NotFound`] by the caller rather than distinguished from missing
    /// resources, so the API does not disclose that they exist.
    pub fn require_namespace(&self, namespace: &Namespace) -> Result<(), Error> {
        if &self.namespace == namespace {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
}

/// An opaque publisher credential secret.
///
/// Deliberately not `Serialize` and deliberately redacted in `Debug`: no code
/// path in this workspace may write a secret to a log, an error message, a
/// response, or a CLI output. Reading the secret requires the explicit
/// [`CredentialSecret::expose_secret`] call.
///
/// The type does not zero its buffer. Claiming memory zeroization would need a
/// reviewed, maintained zeroization library, which is not part of this wave.
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialSecret(String);

impl CredentialSecret {
    /// Wraps a secret received from a client.
    ///
    /// Length is bounded but the *format* is deliberately not fixed here:
    /// credential generation and hashing belong to task B2, and clients must not
    /// depend on a token shape this crate invents.
    pub fn new(secret: impl Into<String>) -> Result<Self, Error> {
        let secret = secret.into();
        if secret.is_empty() || secret.len() > MAX_CREDENTIAL_SECRET_BYTES {
            return Err(Error::Unauthorized);
        }
        Ok(Self(secret))
    }

    /// Borrows the secret. Use only for verification against stored material.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for CredentialSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CredentialSecret([redacted; {} bytes])", self.0.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaces_are_strict_labels() {
        for accepted in ["a", "owner-b", "team1", &"a".repeat(64)] {
            assert_eq!(Namespace::parse(accepted).unwrap().as_str(), accepted);
        }
        for rejected in [
            "", "-owner", "owner-", "Owner", "owner_b", "owner.b", " own", "öwner",
        ] {
            assert!(
                Namespace::parse(rejected).is_err(),
                "accepted invalid namespace: {rejected:?}"
            );
        }
        assert!(Namespace::parse(&"a".repeat(65)).is_err());
    }

    #[test]
    fn scopes_have_stable_wire_spellings() {
        assert_eq!(
            serde_json::to_string(&Scope::ReadPrivate).unwrap(),
            "\"read_private\""
        );
        assert_eq!(
            serde_json::to_string(&Scope::PublishPublic).unwrap(),
            "\"publish_public\""
        );
        assert!(serde_json::from_str::<Scope>("\"read\"").is_err());
        assert!(serde_json::from_str::<Scope>("\"READ_PRIVATE\"").is_err());
    }

    #[test]
    fn secret_is_redacted_in_debug_output() {
        let secret = CredentialSecret::new("super-secret-token-value").unwrap();
        let debug = format!("{secret:?}");
        assert!(!debug.contains("super-secret-token-value"), "{debug}");
        assert!(debug.contains("redacted"), "{debug}");
        assert_eq!(secret.expose_secret(), "super-secret-token-value");
    }

    #[test]
    fn secret_length_is_bounded() {
        assert!(CredentialSecret::new("").is_err());
        assert!(CredentialSecret::new("x").is_ok());
        assert!(CredentialSecret::new("x".repeat(MAX_CREDENTIAL_SECRET_BYTES)).is_ok());
        assert_eq!(
            CredentialSecret::new("x".repeat(MAX_CREDENTIAL_SECRET_BYTES + 1)).unwrap_err(),
            Error::Unauthorized
        );
    }
}
