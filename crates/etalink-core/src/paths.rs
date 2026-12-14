//! Canonical bundle-path rules (task B1).
//!
//! A *bundle path* is the client-supplied name of one file inside an artifact
//! bundle. It is untrusted input: it never becomes a storage key, and download
//! routes resolve a file through the committed inventory rather than through the
//! path. Paths still reach clients in manifests, inventories, and download
//! metadata, so exactly one canonical form is accepted at the boundary and no
//! value is ever rewritten into a permitted one.
//!
//! ## Canonical form
//!
//! A path is accepted only when every rule below holds:
//!
//! - Not empty, and at most [`Limits::max_path_bytes`] bytes
//!   ([`Limits::max_entrypoint_bytes`] for an entrypoint).
//! - Composed only of ASCII `A-Z`, `a-z`, `0-9`, `/`, `.`, `_`, `-`, `~`.
//!   Control bytes (including NUL and DEL), non-ASCII text, spaces, and every
//!   other byte are rejected.
//! - Does not begin with `/`, and contains no `\`, `:`, `%`, `?`, or `#`.
//! - Has no empty segment: no leading, trailing, or doubled `/`.
//! - Has no `.` or `..` segment.
//! - Its first segment is not in the reserved namespace.
//!
//! ## Why these rules
//!
//! - `%` is rejected outright, so no percent-decoding step exists at all and no
//!   value can be decoded twice into a different name (`%2e%2e`, `%2f`,
//!   `..%2fx`, and uppercase variants are rejected, never decoded).
//! - `\` and `:` are rejected because Windows resolves `a\b`, `C:`, and
//!   `\\server\share` differently from the server's `/`.
//! - Non-ASCII is rejected so that Unicode normalization, case folding, or
//!   overlong encodings in a client filesystem cannot map two declared names
//!   onto one file. JSON string escapes are decoded by the decoder before these
//!   rules apply, so `\u002e\u002e/x` is refused as traversal rather than
//!   rewritten.
//! - Rejection is total and lazy-free: `a/../b`, `a/./b`, and `a//b` fail. They
//!   are never collapsed, trimmed, or otherwise normalized into a valid path.
//!
//! ## Reserved namespace
//!
//! Server-owned routes on a version origin must never be shadowed by bundle
//! files. The reserved namespace is therefore every path whose first segment
//! begins with `_` or `.`: the planned activation route
//! ([`RESERVED_ACTIVATION_SEGMENT`]), future `_`-prefixed server routes, and
//! RFC 8615 `/.well-known/...` paths. Because the rule is a prefix rule, a later
//! rename of the activation page cannot collide with an already accepted bundle.
//!
//! ## Error codes
//!
//! A canonical-form violation is [`ErrorCode::InvalidPath`]. Exceeding the
//! configured byte bound is [`ErrorCode::LimitExceeded`].
//!
//! [`ErrorCode::InvalidPath`]: crate::ErrorCode::InvalidPath
//! [`ErrorCode::LimitExceeded`]: crate::ErrorCode::LimitExceeded

use std::fmt;

use crate::error::Error;
use crate::limits::Limits;

/// First byte of a reserved first segment: `_` for server routes and `.` for
/// dot-prefixed names including RFC 8615 `/.well-known`.
pub const RESERVED_FIRST_SEGMENT_PREFIXES: [char; 2] = ['_', '.'];

/// Planned activation route of a future trusted browser flow.
///
/// The whole `_`-prefixed namespace is reserved (see
/// [`RESERVED_FIRST_SEGMENT_PREFIXES`]); this constant names the specific
/// server-owned path the reference design requires bundles not to replace.
pub const RESERVED_ACTIVATION_SEGMENT: &str = "_activate";

/// A canonical bundle-relative path.
///
/// Values of this type have passed every rule in the module documentation, so
/// they are equal to their own canonical form. Construct one with
/// [`BundlePath::validate`] or [`BundlePath::validate_entrypoint`]; the type has
/// no other constructor, which keeps unchecked paths out of validated
/// structures.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BundlePath(String);

impl BundlePath {
    /// Validates one declared file path against [`Limits::max_path_bytes`].
    pub fn validate(path: &str, limits: &Limits) -> Result<Self, Error> {
        canonical(path, limits.max_path_bytes, "maxPathBytes")
    }

    /// Validates an entrypoint against [`Limits::max_entrypoint_bytes`].
    ///
    /// The canonical form is identical to a declared file path; only the byte
    /// bound differs.
    pub fn validate_entrypoint(path: &str, limits: &Limits) -> Result<Self, Error> {
        canonical(path, limits.max_entrypoint_bytes, "maxEntrypointBytes")
    }

    /// The path text, exactly as it was accepted.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BundlePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for BundlePath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Case-folded form used to detect names that differ only by ASCII case.
///
/// Two declared paths that fold to the same value are duplicates: a
/// case-insensitive client filesystem cannot represent both.
pub(crate) fn fold_ascii_case(path: &str) -> String {
    path.to_ascii_lowercase()
}

/// Replaces non-printable characters and truncates, for use inside error
/// messages.
///
/// Messages built from decoded input (a JSON decoder error, for example) must
/// never carry control bytes into logs or response bodies.
pub(crate) fn sanitize_text(text: &str) -> String {
    const LIMIT: usize = 200;
    let mut out = String::with_capacity(text.len().min(LIMIT));
    for ch in text.chars() {
        if out.len() >= LIMIT {
            out.push_str("...");
            break;
        }
        if ch.is_ascii_graphic() || ch == ' ' {
            out.push(ch);
        } else {
            out.push('?');
        }
    }
    out
}

fn canonical(path: &str, limit_bytes: u32, limit_name: &'static str) -> Result<BundlePath, Error> {
    if path.is_empty() {
        return Err(invalid("path must not be empty"));
    }
    let limit_bytes = limit_bytes as usize;
    if path.len() > limit_bytes {
        return Err(Error::LimitExceeded(format!(
            "path exceeds {limit_name} ({limit_bytes} bytes)"
        )));
    }
    if path.starts_with('/') {
        return Err(invalid("absolute paths are not permitted"));
    }
    if path.contains('\\') {
        return Err(invalid(
            "backslash is not a permitted separator; use / between segments",
        ));
    }
    if path.contains(':') {
        return Err(invalid(
            "colon is not permitted (drive letters and alternate streams)",
        ));
    }
    if path.contains('%') {
        return Err(invalid(
            "percent is not permitted; paths are never percent-encoded or decoded",
        ));
    }
    if !path.is_ascii() {
        return Err(invalid("non-ASCII paths are not permitted"));
    }
    for (offset, byte) in path.bytes().enumerate() {
        if byte < 0x20 || byte == 0x7f {
            return Err(invalid(format!(
                "control byte 0x{byte:02x} at offset {offset} is not permitted"
            )));
        }
        if !is_path_byte(byte) {
            return Err(invalid(format!(
                "byte 0x{byte:02x} at offset {offset} is outside the canonical path alphabet"
            )));
        }
    }
    for segment in path.split('/') {
        if segment.is_empty() {
            return Err(invalid(
                "empty path segment (leading, trailing, or doubled separator)",
            ));
        }
        if segment == "." {
            return Err(invalid("a . segment is not permitted"));
        }
        if segment == ".." {
            return Err(invalid("a .. segment is not permitted"));
        }
    }
    let first = path.split('/').next().unwrap_or_default();
    if first.starts_with(RESERVED_FIRST_SEGMENT_PREFIXES) {
        return Err(invalid(format!(
            "first segment is reserved for server routes (leading _ or ., includes \"{RESERVED_ACTIVATION_SEGMENT}\")"
        )));
    }
    Ok(BundlePath(path.to_owned()))
}

fn is_path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b'~')
}

fn invalid(reason: impl fmt::Display) -> Error {
    Error::InvalidPath(reason.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_text_removes_control_and_non_ascii_bytes() {
        assert_eq!(sanitize_text("ok\n\u{7}\u{1b}[31m"), "ok???[31m");
        assert_eq!(sanitize_text("caf\u{e9}"), "caf?");
        let long = sanitize_text(&"x".repeat(500));
        assert_eq!(long.len(), 203);
        assert!(long.ends_with("..."));
    }
}
