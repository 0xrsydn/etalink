//! Positive, bounded resource limits.
//!
//! Limits are mandatory configuration: a missing, zero, or absurdly large value
//! must prevent startup instead of activating a permissive default. The
//! constants here are provisional bootstrap defaults; staging is expected to
//! justify final values, and lowering them later is always allowed.
//!
//! Every limit in this struct is enforced while streaming, not only against
//! `Content-Length` (task C1), and every byte limit is enforced by counting bytes
//! actually received (task B3).

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::paths::sanitize_text;

/// The configured ceilings for one service instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    /// Maximum total bytes of one upload reservation (all files together).
    pub max_upload_bytes: u64,
    /// Maximum bytes of one file.
    pub max_file_bytes: u64,
    /// Maximum number of files in one artifact bundle.
    pub max_files: u32,
    /// Maximum bytes of one canonical bundle-relative path.
    pub max_path_bytes: u32,
    /// Maximum bytes of the manifest document.
    pub max_manifest_bytes: u64,
    /// Maximum number of characters in an artifact title.
    pub max_title_chars: u32,
    /// Maximum bytes of the entrypoint path.
    pub max_entrypoint_bytes: u32,
    /// Lifetime of an upload reservation before it expires.
    pub upload_expiry_seconds: u64,
    /// Maximum wall-clock duration of one upload transfer.
    pub max_upload_duration_seconds: u64,
    /// Maximum upload reservations open at once for one credential.
    pub max_concurrent_uploads_per_credential: u32,
    /// Maximum bytes served by one range request.
    pub max_range_bytes: u64,
    /// Longest expiry, in seconds from the request, that a publication request
    /// may set. Links published without an expiry are not affected.
    pub max_publication_expiry_seconds: u64,
    /// Longest time a client may take to send one request head, or one request
    /// body that the server decodes as a whole. It also bounds how long an
    /// idle connection waits for its next request.
    pub request_head_timeout_seconds: u64,
    /// Longest time a transfer may make no progress: no chunk of an upload
    /// received, or no byte of a response accepted by the client.
    pub transfer_idle_timeout_seconds: u64,
}

impl Limits {
    /// Hard upper bounds for configuration values.
    ///
    /// A value above these is treated as a configuration mistake, not as
    /// operator intent. They protect against typo-driven permissiveness; they
    /// are not recommendations.
    pub const ABSOLUTE_CEILING: Self = Self {
        max_upload_bytes: 1 << 40, // 1 TiB
        max_file_bytes: 1 << 40,   // 1 TiB
        max_files: 65_536,
        max_path_bytes: 4_096,
        max_manifest_bytes: 16 << 20, // 16 MiB
        max_title_chars: 4_096,
        max_entrypoint_bytes: 4_096,
        upload_expiry_seconds: 604_800,      // 7 days
        max_upload_duration_seconds: 86_400, // 1 day
        max_concurrent_uploads_per_credential: 64,
        max_range_bytes: 1 << 30,                    // 1 GiB
        max_publication_expiry_seconds: 315_360_000, // 3650 days
        request_head_timeout_seconds: 600,
        transfer_idle_timeout_seconds: 3_600,
    };

    /// Provisional conservative defaults for local and staging use.
    ///
    /// Staging determines and records the final values; see the reference system
    /// design, section 6.
    pub const fn conservative_defaults() -> Self {
        Self {
            max_upload_bytes: 1 << 30, // 1 GiB
            max_file_bytes: 1 << 30,   // 1 GiB
            max_files: 512,
            max_path_bytes: 1_024,
            max_manifest_bytes: 64 << 10, // 64 KiB
            max_title_chars: 200,
            max_entrypoint_bytes: 512,
            upload_expiry_seconds: 3_600,
            max_upload_duration_seconds: 1_800,
            max_concurrent_uploads_per_credential: 4,
            max_range_bytes: 16 << 20,                  // 16 MiB
            max_publication_expiry_seconds: 31_536_000, // 365 days
            request_head_timeout_seconds: 30,
            transfer_idle_timeout_seconds: 60,
        }
    }

    /// Validates this configuration, returning the first violation.
    ///
    /// Callers must treat a failure as fatal for startup: never fall back to
    /// defaults or clamp a value silently.
    pub fn validate(&self) -> Result<(), Error> {
        let ceiling = Self::ABSOLUTE_CEILING;
        check(
            "maxUploadBytes",
            self.max_upload_bytes,
            ceiling.max_upload_bytes,
        )?;
        check("maxFileBytes", self.max_file_bytes, ceiling.max_file_bytes)?;
        check(
            "maxFiles",
            u64::from(self.max_files),
            u64::from(ceiling.max_files),
        )?;
        check(
            "maxPathBytes",
            u64::from(self.max_path_bytes),
            u64::from(ceiling.max_path_bytes),
        )?;
        check(
            "maxManifestBytes",
            self.max_manifest_bytes,
            ceiling.max_manifest_bytes,
        )?;
        check(
            "maxTitleChars",
            u64::from(self.max_title_chars),
            u64::from(ceiling.max_title_chars),
        )?;
        check(
            "maxEntrypointBytes",
            u64::from(self.max_entrypoint_bytes),
            u64::from(ceiling.max_entrypoint_bytes),
        )?;
        check(
            "uploadExpirySeconds",
            self.upload_expiry_seconds,
            ceiling.upload_expiry_seconds,
        )?;
        check(
            "maxUploadDurationSeconds",
            self.max_upload_duration_seconds,
            ceiling.max_upload_duration_seconds,
        )?;
        check(
            "maxConcurrentUploadsPerCredential",
            u64::from(self.max_concurrent_uploads_per_credential),
            u64::from(ceiling.max_concurrent_uploads_per_credential),
        )?;
        check(
            "maxRangeBytes",
            self.max_range_bytes,
            ceiling.max_range_bytes,
        )?;
        check(
            "maxPublicationExpirySeconds",
            self.max_publication_expiry_seconds,
            ceiling.max_publication_expiry_seconds,
        )?;
        check(
            "requestHeadTimeoutSeconds",
            self.request_head_timeout_seconds,
            ceiling.request_head_timeout_seconds,
        )?;
        check(
            "transferIdleTimeoutSeconds",
            self.transfer_idle_timeout_seconds,
            ceiling.transfer_idle_timeout_seconds,
        )?;

        not_greater(
            "maxFileBytes",
            self.max_file_bytes,
            "maxUploadBytes",
            self.max_upload_bytes,
        )?;
        not_greater(
            "maxManifestBytes",
            self.max_manifest_bytes,
            "maxUploadBytes",
            self.max_upload_bytes,
        )?;
        not_greater(
            "maxRangeBytes",
            self.max_range_bytes,
            "maxFileBytes",
            self.max_file_bytes,
        )?;
        not_greater(
            "maxEntrypointBytes",
            u64::from(self.max_entrypoint_bytes),
            "maxPathBytes",
            u64::from(self.max_path_bytes),
        )?;
        Ok(())
    }

    /// Decodes configuration from JSON bytes and validates it.
    ///
    /// Every failure is [`Error::Unavailable`]: startup must stop instead of
    /// activating a permissive default. Covered here are a malformed document,
    /// an unknown or missing member, a value of the wrong JSON type, and every
    /// [`Limits::validate`] violation. A value outside the field type (a
    /// negative number, a fractional number, a number above `u32`) fails in
    /// decoding; a value that is representable but zero, above the absolute
    /// ceiling, or inconsistent with a related limit fails in validation. No
    /// input is clamped.
    pub fn from_json(bytes: &[u8]) -> Result<Self, Error> {
        let limits: Self = serde_json::from_slice(bytes).map_err(|error| {
            Error::Unavailable(format!(
                "invalid configuration: {}",
                sanitize_text(&error.to_string())
            ))
        })?;
        limits.validate()?;
        Ok(limits)
    }
}

fn check(name: &'static str, value: u64, ceiling: u64) -> Result<(), Error> {
    if value == 0 {
        return Err(Error::Unavailable(format!(
            "invalid configuration: {name} must be greater than zero"
        )));
    }
    if value > ceiling {
        return Err(Error::Unavailable(format!(
            "invalid configuration: {name} must not exceed the absolute ceiling {ceiling}"
        )));
    }
    Ok(())
}

fn not_greater(
    name: &'static str,
    value: u64,
    bound_name: &'static str,
    bound: u64,
) -> Result<(), Error> {
    if value > bound {
        return Err(Error::Unavailable(format!(
            "invalid configuration: {name} must not exceed {bound_name}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_publication_expiry_limit_is_mandatory_and_bounded() {
        for value in [
            0,
            Limits::ABSOLUTE_CEILING.max_publication_expiry_seconds + 1,
        ] {
            let limits = Limits {
                max_publication_expiry_seconds: value,
                ..Limits::conservative_defaults()
            };
            let error = limits.validate().unwrap_err();
            assert!(
                error.to_string().contains("maxPublicationExpirySeconds"),
                "{error}"
            );
        }
        // A limits document written before the field existed does not load.
        let mut document = serde_json::to_value(Limits::conservative_defaults()).unwrap();
        document
            .as_object_mut()
            .unwrap()
            .remove("maxPublicationExpirySeconds");
        assert!(Limits::from_json(document.to_string().as_bytes()).is_err());
    }

    #[test]
    fn the_timeout_limits_are_mandatory_and_bounded() {
        let defaults = Limits::conservative_defaults();
        let ceiling = Limits::ABSOLUTE_CEILING;
        for (field, limits) in [
            (
                "requestHeadTimeoutSeconds",
                Limits {
                    request_head_timeout_seconds: 0,
                    ..defaults
                },
            ),
            (
                "requestHeadTimeoutSeconds",
                Limits {
                    request_head_timeout_seconds: ceiling.request_head_timeout_seconds + 1,
                    ..defaults
                },
            ),
            (
                "transferIdleTimeoutSeconds",
                Limits {
                    transfer_idle_timeout_seconds: 0,
                    ..defaults
                },
            ),
            (
                "transferIdleTimeoutSeconds",
                Limits {
                    transfer_idle_timeout_seconds: ceiling.transfer_idle_timeout_seconds + 1,
                    ..defaults
                },
            ),
        ] {
            let error = limits.validate().unwrap_err();
            assert!(error.to_string().contains(field), "{error}");
        }
        // A limits document written before the fields existed does not load.
        for field in ["requestHeadTimeoutSeconds", "transferIdleTimeoutSeconds"] {
            let mut document = serde_json::to_value(defaults).unwrap();
            document.as_object_mut().unwrap().remove(field);
            assert!(Limits::from_json(document.to_string().as_bytes()).is_err());
        }
    }

    /// Every limit field set to zero, with all other fields at their defaults.
    fn zero_cases() -> Vec<(&'static str, Limits)> {
        let defaults = Limits::conservative_defaults();
        vec![
            (
                "maxUploadBytes",
                Limits {
                    max_upload_bytes: 0,
                    ..defaults
                },
            ),
            (
                "maxFileBytes",
                Limits {
                    max_file_bytes: 0,
                    ..defaults
                },
            ),
            (
                "maxFiles",
                Limits {
                    max_files: 0,
                    ..defaults
                },
            ),
            (
                "maxPathBytes",
                Limits {
                    max_path_bytes: 0,
                    ..defaults
                },
            ),
            (
                "maxManifestBytes",
                Limits {
                    max_manifest_bytes: 0,
                    ..defaults
                },
            ),
            (
                "maxTitleChars",
                Limits {
                    max_title_chars: 0,
                    ..defaults
                },
            ),
            (
                "maxEntrypointBytes",
                Limits {
                    max_entrypoint_bytes: 0,
                    ..defaults
                },
            ),
            (
                "uploadExpirySeconds",
                Limits {
                    upload_expiry_seconds: 0,
                    ..defaults
                },
            ),
            (
                "maxUploadDurationSeconds",
                Limits {
                    max_upload_duration_seconds: 0,
                    ..defaults
                },
            ),
            (
                "maxConcurrentUploadsPerCredential",
                Limits {
                    max_concurrent_uploads_per_credential: 0,
                    ..defaults
                },
            ),
            (
                "maxRangeBytes",
                Limits {
                    max_range_bytes: 0,
                    ..defaults
                },
            ),
        ]
    }

    #[test]
    fn every_limit_must_be_positive() {
        for (name, limits) in zero_cases() {
            let error = limits.validate().unwrap_err();
            assert_eq!(error.code(), crate::ErrorCode::Unavailable, "{name}");
            assert!(error.to_string().contains(name), "{name}: {error}");
            assert!(error.to_string().contains("greater than zero"), "{name}");
        }
    }

    #[test]
    fn every_limit_must_stay_below_the_absolute_ceiling() {
        let ceiling = Limits::ABSOLUTE_CEILING;
        let defaults = Limits::conservative_defaults();
        let cases = [
            (
                "maxUploadBytes",
                Limits {
                    max_upload_bytes: ceiling.max_upload_bytes + 1,
                    ..defaults
                },
            ),
            (
                "maxFileBytes",
                Limits {
                    max_file_bytes: ceiling.max_file_bytes + 1,
                    ..defaults
                },
            ),
            (
                "maxFiles",
                Limits {
                    max_files: ceiling.max_files + 1,
                    ..defaults
                },
            ),
            (
                "maxPathBytes",
                Limits {
                    max_path_bytes: ceiling.max_path_bytes + 1,
                    ..defaults
                },
            ),
            (
                "maxManifestBytes",
                Limits {
                    max_manifest_bytes: ceiling.max_manifest_bytes + 1,
                    ..defaults
                },
            ),
            (
                "maxTitleChars",
                Limits {
                    max_title_chars: ceiling.max_title_chars + 1,
                    ..defaults
                },
            ),
            (
                "maxEntrypointBytes",
                Limits {
                    max_entrypoint_bytes: ceiling.max_entrypoint_bytes + 1,
                    ..defaults
                },
            ),
            (
                "uploadExpirySeconds",
                Limits {
                    upload_expiry_seconds: ceiling.upload_expiry_seconds + 1,
                    ..defaults
                },
            ),
            (
                "maxUploadDurationSeconds",
                Limits {
                    max_upload_duration_seconds: ceiling.max_upload_duration_seconds + 1,
                    ..defaults
                },
            ),
            (
                "maxConcurrentUploadsPerCredential",
                Limits {
                    max_concurrent_uploads_per_credential: ceiling
                        .max_concurrent_uploads_per_credential
                        + 1,
                    ..defaults
                },
            ),
            (
                "maxRangeBytes",
                Limits {
                    max_range_bytes: ceiling.max_range_bytes + 1,
                    ..defaults
                },
            ),
        ];
        for (name, limits) in cases {
            let error = limits.validate().unwrap_err();
            assert_eq!(error.code(), crate::ErrorCode::Unavailable, "{name}");
            assert!(error.to_string().contains(name), "{name}: {error}");
            assert!(error.to_string().contains("absolute ceiling"), "{name}");
        }
    }

    #[test]
    fn every_relational_rule_is_enforced() {
        let defaults = Limits::conservative_defaults();
        let cases = [
            (
                "maxFileBytes",
                "maxUploadBytes",
                Limits {
                    max_file_bytes: defaults.max_upload_bytes + 1,
                    ..defaults
                },
            ),
            (
                "maxManifestBytes",
                "maxUploadBytes",
                // maxManifestBytes has a 16 MiB ceiling, so shrink the upload
                // bound instead of raising the manifest bound above it.
                Limits {
                    max_upload_bytes: 1_000,
                    max_file_bytes: 1_000,
                    max_manifest_bytes: 1_001,
                    ..defaults
                },
            ),
            (
                "maxRangeBytes",
                "maxFileBytes",
                Limits {
                    max_file_bytes: 1 << 20,
                    max_range_bytes: (1 << 20) + 1,
                    ..defaults
                },
            ),
            (
                "maxEntrypointBytes",
                "maxPathBytes",
                Limits {
                    max_path_bytes: 1_024,
                    max_entrypoint_bytes: 1_025,
                    ..defaults
                },
            ),
        ];
        for (name, bound, limits) in cases {
            let error = limits.validate().unwrap_err();
            assert_eq!(error.code(), crate::ErrorCode::Unavailable, "{name}");
            let message = error.to_string();
            assert!(message.contains(name), "{message}");
            assert!(message.contains(bound), "{message}");
        }
    }

    fn config_json(member: &str, value: serde_json::Value) -> Vec<u8> {
        let mut document = serde_json::to_value(Limits::conservative_defaults()).unwrap();
        assert!(
            document.get_mut(member).is_some(),
            "{member} is not a configuration member"
        );
        document[member] = value;
        serde_json::to_vec(&document).unwrap()
    }

    #[test]
    fn configuration_json_is_typed_and_never_clamped() {
        let defaults = Limits::conservative_defaults();
        let json = serde_json::to_vec(&defaults).unwrap();
        assert_eq!(Limits::from_json(&json).unwrap(), defaults);

        let rejected: Vec<(&str, Vec<u8>)> = vec![
            ("negative", config_json("maxFiles", serde_json::json!(-1))),
            ("zero", config_json("maxFileBytes", serde_json::json!(0))),
            (
                "fractional",
                config_json("uploadExpirySeconds", serde_json::json!(1.5)),
            ),
            (
                "wrong type",
                config_json("maxFiles", serde_json::json!("4")),
            ),
            (
                "above u32",
                config_json("maxPathBytes", serde_json::json!(1u64 << 33)),
            ),
            (
                "above ceiling",
                config_json(
                    "maxUploadBytes",
                    serde_json::json!(Limits::ABSOLUTE_CEILING.max_upload_bytes + 1),
                ),
            ),
            (
                "relational",
                config_json(
                    "maxFileBytes",
                    serde_json::json!(Limits::conservative_defaults().max_upload_bytes + 1),
                ),
            ),
            (
                "data type above the file bound",
                config_json(
                    "maxFileBytes",
                    serde_json::json!(Limits::ABSOLUTE_CEILING.max_file_bytes + 1),
                ),
            ),
        ];
        for (label, document) in rejected {
            let error = Limits::from_json(&document).unwrap_err();
            assert_eq!(error.code(), crate::ErrorCode::Unavailable, "{label}");
            assert!(
                error.to_string().contains("invalid configuration"),
                "{label}"
            );
        }

        for malformed in [&br#"{"#[..], &b"[]"[..], &b""[..], &br#"null"#[..]] {
            assert_eq!(
                Limits::from_json(malformed).unwrap_err().code(),
                crate::ErrorCode::Unavailable
            );
        }

        let mut missing = serde_json::to_value(defaults).unwrap();
        missing.as_object_mut().unwrap().remove("maxTitleChars");
        assert_eq!(
            Limits::from_json(&serde_json::to_vec(&missing).unwrap())
                .unwrap_err()
                .code(),
            crate::ErrorCode::Unavailable
        );

        let mut unknown = serde_json::to_value(defaults).unwrap();
        unknown["maxEverythingBytes"] = serde_json::json!(1);
        assert_eq!(
            Limits::from_json(&serde_json::to_vec(&unknown).unwrap())
                .unwrap_err()
                .code(),
            crate::ErrorCode::Unavailable
        );
    }
}
