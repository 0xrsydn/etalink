//! Credential secret generation and hashing.
//!
//! A credential secret is opaque random material of at least 256 bits. The store
//! keeps only the SHA-256 digest of the secret text; nothing in this module ever
//! writes a secret to the database, an error message, or an audit row.

use etalink_core::{CredentialSecret, Error};
use sha2::{Digest, Sha256};

/// Random bytes behind one generated credential secret (256 bits).
pub(crate) const SECRET_BYTES: usize = 32;

/// Minimum accepted length in bytes of a caller-provisioned credential secret.
///
/// A generated secret is [`SECRET_BYTES`] bytes encoded as 64 hexadecimal
/// characters, so a conforming secret is always accepted. The bound exists so
/// that provisioning cannot quietly register a guessable secret.
pub(crate) const MIN_SECRET_BYTES: usize = 32;

/// Generates a credential secret from operating-system randomness.
///
/// The result is 256 bits rendered as 64 lowercase hexadecimal characters. Use
/// this for every newly issued credential; hand-written secrets are for
/// disposable local tests only.
pub fn generate_credential_secret() -> Result<CredentialSecret, Error> {
    let mut bytes = [0u8; SECRET_BYTES];
    getrandom::fill(&mut bytes).map_err(|error| {
        Error::Internal(format!("operating-system randomness unavailable: {error}"))
    })?;
    CredentialSecret::new(hex::encode(bytes))
}

/// The stored form of a credential secret: SHA-256 of its text, lowercase hex.
pub(crate) fn hash_secret(secret: &CredentialSecret) -> String {
    hash_bytes(secret.expose_secret().as_bytes())
}

/// SHA-256 of arbitrary bytes, lowercase hexadecimal.
pub(crate) fn hash_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Compares two digests without an early exit on the first differing byte.
///
/// Comparison of equal-length values always reads every byte. A length mismatch
/// returns immediately, which discloses only the digest length and never secret
/// material.
pub(crate) fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right.iter()) {
        difference |= left ^ right;
    }
    core::hint::black_box(difference) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashing_is_sha256_of_the_secret_text() {
        let secret = CredentialSecret::new("0123456789abcdef").unwrap();
        let digest = hash_secret(&secret);
        assert_eq!(digest.len(), 64);
        assert_eq!(digest, hash_bytes(b"0123456789abcdef"));
        assert_ne!(digest, secret.expose_secret());
        assert!(!digest.contains(secret.expose_secret()));
    }

    #[test]
    fn constant_time_comparison_accepts_only_equal_digests() {
        let digest = hash_bytes(b"value");
        assert!(constant_time_eq(&digest, &digest));
        assert!(!constant_time_eq(&digest, &hash_bytes(b"other")));
        // A differing final byte must still be unequal.
        let mut last_byte_different = digest.clone();
        let last = last_byte_different.pop().unwrap();
        last_byte_different.push(if last == '0' { '1' } else { '0' });
        assert!(!constant_time_eq(&digest, &last_byte_different));
        // A length mismatch is unequal and is not a panic; equal values compare
        // equal even when they are not valid digests.
        assert!(!constant_time_eq(&digest, "short"));
        assert!(constant_time_eq("", ""));
    }
}
