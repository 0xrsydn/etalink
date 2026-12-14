//! Opaque, typed identifiers for artifacts, versions, uploads, and files.
//!
//! Format: `<prefix>_<32 lowercase hexadecimal characters>`, for example
//! `art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a`. The 128 random bits come from the
//! operating system and make collisions negligible.
//!
//! Identifiers are **not** credentials. Knowing an identifier grants nothing:
//! every private route still requires a publisher credential and a namespace
//! check. Do not treat an identifier as a secret, and do not put authorization
//! material in one.
//!
//! Parsing is strict and never normalizes: uppercase hex, other prefixes, and
//! wrong lengths are rejected rather than repaired, so two spellings can never
//! refer to the same identifier.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::Error;
use crate::hex;

/// Random bytes behind each generated identifier (128 bits).
const ID_RANDOM_BYTES: usize = 16;
/// Hexadecimal characters per identifier.
pub(crate) const ID_HEX_LEN: usize = ID_RANDOM_BYTES * 2;
/// Maximum accepted length of an idempotency key.
pub const MAX_IDEMPOTENCY_KEY_BYTES: usize = 128;

macro_rules! define_id {
    ($(#[$outer:meta])* $name:ident, $prefix:literal) => {
        $(#[$outer])*
        ///
        /// See the module documentation for the format and the security rules.
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            /// The required prefix, including the trailing underscore.
            pub const PREFIX: &'static str = concat!($prefix, "_");

            /// Generates a new identifier from operating-system randomness.
            pub fn generate() -> Result<Self, Error> {
                let mut bytes = [0u8; ID_RANDOM_BYTES];
                getrandom::fill(&mut bytes).map_err(|error| {
                    Error::Internal(format!("operating-system randomness unavailable: {error}"))
                })?;
                Ok(Self(format!("{}{}", Self::PREFIX, hex::encode(&bytes))))
            }

            /// Parses an identifier, rejecting anything that is not exactly
            /// `PREFIX` followed by 32 lowercase hex characters.
            pub fn parse(value: &str) -> Result<Self, Error> {
                let Some(rest) = value.strip_prefix(Self::PREFIX) else {
                    return Err(Self::malformed());
                };
                let is_lower_hex = rest.len() == ID_HEX_LEN
                    && rest
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
                if !is_lower_hex {
                    return Err(Self::malformed());
                }
                Ok(Self(value.to_owned()))
            }

            /// The identifier as text.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            fn malformed() -> Error {
                Error::InvalidRequest(format!(
                    "identifier must be {}<{} lowercase hexadecimal characters>",
                    Self::PREFIX,
                    ID_HEX_LEN
                ))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::parse(&raw).map_err(serde::de::Error::custom)
            }
        }
    };
}

define_id! {
    /// Identifies an artifact (a named output with one or more versions).
    ArtifactId, "art"
}

define_id! {
    /// Identifies an immutable artifact version.
    VersionId, "ver"
}

define_id! {
    /// Identifies an upload reservation.
    UploadId, "upl"
}

define_id! {
    /// Identifies one declared file inside an upload reservation.
    FileId, "fl"
}

define_id! {
    /// Identifies a publisher credential without disclosing the secret.
    CredentialId, "cred"
}

define_id! {
    /// Identifies a public Publication of one version.
    ///
    /// Unlike the other identifiers, this one appears in the public URL and is
    /// the only thing a viewer needs: its 128 random bits make the URL
    /// unguessable. It is a bearer capability for public, read-only viewing,
    /// never for any private route. Withdrawing the publication invalidates it,
    /// and publishing again generates a new one.
    PublicationId, "pub"
}

/// A caller-supplied idempotency key.
///
/// Scope rules (enforced by `etalink-db`, task B2): a key belongs to one
/// credential and one request fingerprint. Reuse with a different fingerprint is
/// a conflict, never a second effect. Idempotency keys are not secrets, but keep
/// them out of routine logs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    /// Parses an idempotency key: 1 to 128 characters from `[A-Za-z0-9._~-]`.
    pub fn parse(value: &str) -> Result<Self, Error> {
        let is_valid = !value.is_empty()
            && value.len() <= MAX_IDEMPOTENCY_KEY_BYTES
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-')
            });
        if !is_valid {
            return Err(Error::InvalidRequest(format!(
                "idempotency key must be 1-{MAX_IDEMPOTENCY_KEY_BYTES} characters of [A-Za-z0-9._~-]"
            )));
        }
        Ok(Self(value.to_owned()))
    }

    /// The key as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for IdempotencyKey {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for IdempotencyKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for IdempotencyKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a";

    #[test]
    fn parsing_rejects_every_deviation_without_normalizing() {
        let wrong_prefix = "ver_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a";
        let uppercase = "art_9F2C1D7A4B6E8F0A1C3D5E7F9B1D3F5A";
        let short = "art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5";
        let long = "art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5aa";
        let non_hex = "art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5g";
        let empty_suffix = "art_";
        for (label, candidate) in [
            ("wrong prefix", wrong_prefix),
            ("uppercase", uppercase),
            ("short", short),
            ("long", long),
            ("non-hex", non_hex),
            ("empty suffix", empty_suffix),
            ("no prefix", SAMPLE.trim_start_matches("art_")),
        ] {
            assert!(
                ArtifactId::parse(candidate).is_err(),
                "accepted invalid identifier: {label}"
            );
        }
    }

    #[test]
    fn serde_round_trips_and_rejects_invalid_text() {
        let id = VersionId::parse("ver_00000000000000000000000000000001").unwrap();
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, "\"ver_00000000000000000000000000000001\"");
        let decoded: VersionId = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, id);
        assert!(
            serde_json::from_str::<VersionId>("\"ver_0000000000000000000000000000000G\"").is_err()
        );
        assert!(
            serde_json::from_str::<VersionId>("\"art_00000000000000000000000000000001\"").is_err()
        );
    }

    #[test]
    fn distinct_prefixes_do_not_parse_as_each_other() {
        let artifact = ArtifactId::parse(SAMPLE).unwrap();
        assert!(ArtifactId::parse(artifact.as_str()).is_ok());
        assert!(UploadId::parse(artifact.as_str()).is_err());
        assert!(FileId::parse(artifact.as_str()).is_err());
        assert!(CredentialId::parse(artifact.as_str()).is_err());
    }

    #[test]
    fn idempotency_keys_are_bounded_and_restricted() {
        assert!(IdempotencyKey::parse("retry-1_ok").is_ok());
        assert!(IdempotencyKey::parse("").is_err());
        assert!(IdempotencyKey::parse("has space").is_err());
        assert!(IdempotencyKey::parse("with/slash").is_err());
        assert!(IdempotencyKey::parse(&"a".repeat(MAX_IDEMPOTENCY_KEY_BYTES)).is_ok());
        assert!(IdempotencyKey::parse(&"a".repeat(MAX_IDEMPOTENCY_KEY_BYTES + 1)).is_err());
    }
}
