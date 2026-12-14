//! Reading the publisher credential.
//!
//! Two sources exist, and nothing else:
//!
//! - the environment variable `ETALINK_TOKEN`;
//! - a file named by `--token-file`, which must be a regular file that is not
//!   readable or writable by group or others (`mode & 0o077 == 0`).
//!
//! The secret is never accepted on the command line: command lines are visible
//! to other processes through `/proc` and end up in shell history. It is never
//! printed, never written into a diagnostic, and never serialized: the value is
//! wrapped in [`CredentialSecret`], whose `Debug` output is redacted and which
//! is not `Serialize`.
//!
//! Failures use [`ErrorCode::Unauthorized`]: no valid credential was presented.
//! The reason is kept in the message, because "the file is world-readable" and
//! "no credential was configured" need different fixes. No message contains the
//! secret, and a local path appears only under `--verbose`.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use etalink_core::{CredentialSecret, ErrorCode, MAX_CREDENTIAL_SECRET_BYTES};

use crate::diagnostics::Diagnostics;
use crate::failure::{CliError, CliResult};
use crate::safe_fs;

/// Environment variable that carries the bearer secret.
pub const TOKEN_VARIABLE: &str = "ETALINK_TOKEN";

/// Largest credential file that will be read, before any trimming.
const MAX_CREDENTIAL_FILE_BYTES: u64 = 4096;

/// Where the bearer secret comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// The environment variable [`TOKEN_VARIABLE`].
    Environment,
    /// An explicit file with restrictive permissions.
    File(PathBuf),
}

/// Loads the credential from `source`.
pub fn load(source: &CredentialSource, diagnostics: Diagnostics) -> CliResult<CredentialSecret> {
    match source {
        CredentialSource::Environment => {
            // The new name first, then the name from before the rename. A
            // variable that is set but unreadable stops the search: falling
            // through to another credential would hide the mistake.
            let legacy = etalink_core::legacy::legacy_variable(TOKEN_VARIABLE);
            for name in std::iter::once(TOKEN_VARIABLE).chain(legacy.as_deref()) {
                match std::env::var(name) {
                    Ok(value) => return parse_secret(&value, name),
                    Err(std::env::VarError::NotPresent) => {}
                    Err(std::env::VarError::NotUnicode(_)) => {
                        return Err(CliError::reason(
                            ErrorCode::Unauthorized,
                            format!("{name} is not valid UTF-8"),
                        ));
                    }
                }
            }
            Err(CliError::reason(
                ErrorCode::Unauthorized,
                format!(
                    "no credential: set {TOKEN_VARIABLE} or pass --token-file; \
                     credentials are never accepted on the command line"
                ),
            ))
        }
        CredentialSource::File(path) => {
            let (mut file, metadata) = safe_fs::open_regular(path, diagnostics)
                .map_err(|error| file_failure(&error, path, diagnostics))?;
            if metadata.mode() & 0o077 != 0 {
                return Err(CliError::reason(
                    ErrorCode::Unauthorized,
                    format!(
                        "the credential file is readable or writable by group or others; \
                         restrict it to the owner (mode 0600){}",
                        diagnostics.path_suffix(path)
                    ),
                ));
            }
            if metadata.len() > MAX_CREDENTIAL_FILE_BYTES {
                return Err(CliError::reason(
                    ErrorCode::Unauthorized,
                    format!(
                        "the credential file is larger than {MAX_CREDENTIAL_FILE_BYTES} bytes{}",
                        diagnostics.path_suffix(path)
                    ),
                ));
            }
            let text = read_text(&mut file, path, diagnostics)?;
            parse_secret(
                &text,
                &format!("the credential file{}", diagnostics.path_suffix(path)),
            )
        }
    }
}

/// Reads a bounded amount of UTF-8 text from an already opened handle.
fn read_text(file: &mut File, path: &Path, diagnostics: Diagnostics) -> CliResult<String> {
    let mut text = String::new();
    file.take(MAX_CREDENTIAL_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| {
            CliError::reason(
                ErrorCode::Unauthorized,
                format!(
                    "the credential file could not be read: {}{}",
                    crate::diagnostics::sanitize_text(&error.to_string()),
                    diagnostics.path_suffix(path)
                ),
            )
        })?;
    Ok(text)
}

/// Validates the secret text itself.
///
/// One trailing newline (with an optional carriage return) is accepted, because
/// files written by editors and `echo` carry one. Every other whitespace or
/// control character is refused rather than trimmed: a silently trimmed secret
/// would be a different secret than the one the operator provisioned.
fn parse_secret(text: &str, source: &str) -> CliResult<CredentialSecret> {
    let trimmed = text
        .strip_suffix('\n')
        .map(|rest| rest.strip_suffix('\r').unwrap_or(rest))
        .unwrap_or(text);
    if trimmed.is_empty() {
        return Err(CliError::reason(
            ErrorCode::Unauthorized,
            format!("{source} is empty"),
        ));
    }
    if !trimmed.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(CliError::reason(
            ErrorCode::Unauthorized,
            format!(
                "{source} contains a character outside the printable ASCII range; \
                 the secret is refused rather than trimmed"
            ),
        ));
    }
    CredentialSecret::new(trimmed.to_owned()).map_err(|_| {
        CliError::reason(
            ErrorCode::Unauthorized,
            format!("{source} is longer than {MAX_CREDENTIAL_SECRET_BYTES} bytes"),
        )
    })
}

/// Re-reports a handle-level failure as an unauthorized credential.
fn file_failure(error: &etalink_core::Error, path: &Path, diagnostics: Diagnostics) -> CliError {
    let reason = CliError::local(error.clone()).detail();
    CliError::reason(
        ErrorCode::Unauthorized,
        format!(
            "the credential file could not be used: {reason}{}",
            diagnostics.path_suffix(path)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostics() -> Diagnostics {
        Diagnostics::new(false, false)
    }

    #[test]
    fn accepts_a_plain_secret_with_one_trailing_newline() {
        let secret = parse_secret("0123456789abcdef\n", "test").unwrap();
        assert_eq!(secret.expose_secret(), "0123456789abcdef");
        let secret = parse_secret("0123456789abcdef\r\n", "test").unwrap();
        assert_eq!(secret.expose_secret(), "0123456789abcdef");
        let secret = parse_secret("0123456789abcdef", "test").unwrap();
        assert_eq!(secret.expose_secret(), "0123456789abcdef");
    }

    #[test]
    fn refuses_empty_whitespace_and_oversized_secrets() {
        for rejected in ["", "\n", " ", " lead", "trail ", "in ner", "tab\there"] {
            let error = parse_secret(rejected, "ETALINK_TOKEN").unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unauthorized, "{rejected:?}");
            assert!(
                !error.detail().contains(rejected.trim()) || rejected.trim().is_empty(),
                "the detail echoed the secret: {}",
                error.detail()
            );
        }
        let oversized = "a".repeat(MAX_CREDENTIAL_SECRET_BYTES + 1);
        assert_eq!(
            parse_secret(&oversized, "test").unwrap_err().code(),
            ErrorCode::Unauthorized
        );
    }

    #[test]
    fn a_symlinked_credential_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("token");
        std::fs::write(&target, b"0123456789abcdef").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = directory.path().join("token-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = load(&CredentialSource::File(link), diagnostics()).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unauthorized);
        assert!(error.detail().contains("symlink"), "{}", error.detail());
    }
}
