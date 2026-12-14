//! The TOML configuration file and its credential sources.
//!
//! # Lookup
//!
//! The first match wins: `--config PATH`, then `ETALINK_CONFIG`, then
//! `$XDG_CONFIG_HOME/etalink/config.toml` (default
//! `~/.config/etalink/config.toml`), then `/etc/etalink/config.toml`. An
//! explicit path that does not exist is an error; the implicit locations are
//! skipped when absent. Command-line flags override values from the file.
//!
//! The names from before the rename to Etalink are still read, each after its
//! current form: the variable `ARTIFACT_SHARING_CONFIG`, then, after both
//! current files, `~/.config/artifact-sharing/config.toml` and
//! `/etc/artifact-sharing/config.toml`. The same holds for every `ETALINK_*`
//! variable (`etalink_core::legacy`).
//!
//! # Secrets
//!
//! The file never holds a secret. `[storage.credentials]` names where the
//! storage credentials come from:
//!
//! | `source` | Values |
//! | --- | --- |
//! | `file` | A TOML file (`access_key_id`, `secret_access_key`, optional `session_token`) that is a regular file, not a symlink, owned by the current user, and not readable or writable by group or others |
//! | `env` | Environment variables, named by `*_env` keys (default `ETALINK_S3_*`) |
//! | `systemd` | Files in `$CREDENTIALS_DIRECTORY`, named by `*_name` keys (systemd `LoadCredential=`) |
//! | `command` | The standard output of a command (no shell), in the same TOML format as `file` |
//!
//! A key such as `secret_access_key` anywhere in the configuration file is
//! refused before parsing, with an error that names the key and never the value.
//! Errors about a credential source name the source, never its content.

use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use etalink_core::{Error, Limits, PresentationProfile, parse_presentation_profile};
use etalink_store::{S3Config, S3Credentials};

use crate::authority::Authority;

use crate::card::{
    CARD_HEIGHT, CARD_WIDTH, CardFont, CardStyle, MARGIN, MAX_DESCRIPTION_GAP, MAX_FONT_BYTES,
    MAX_FONT_PX, MAX_LINE_HEIGHT, MAX_LINES, MAX_TEMPLATE_BYTES, MAX_TITLE_SIZES, MAX_TRACKING,
    MIN_FONT_PX, MIN_LINE_HEIGHT, MIN_TEXT_WIDTH, Rgb, Template, TitleSize,
};

/// Environment variable that names the configuration file.
pub const CONFIG_ENV: &str = "ETALINK_CONFIG";

/// The configuration file of a system service.
pub const SYSTEM_CONFIG: &str = "/etc/etalink/config.toml";

/// [`SYSTEM_CONFIG`] before the rename to Etalink. Read when no file exists at
/// a current location.
pub const LEGACY_SYSTEM_CONFIG: &str = "/etc/artifact-sharing/config.toml";

/// Directory name under the user's configuration and data directories.
const USER_DIRECTORY: &str = "etalink";

/// [`USER_DIRECTORY`] before the rename.
const LEGACY_USER_DIRECTORY: &str = "artifact-sharing";

/// Keys that hold secret material and are refused in the configuration file.
const SECRET_KEYS: &[&str] = &[
    "access_key_id",
    "secret_access_key",
    "session_token",
    "secret",
    "password",
    "token",
];

/// How long a `command` credential source may run.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest credential document accepted from a file or a command.
const MAX_CREDENTIAL_BYTES: u64 = 64 * 1024;

/// The whole configuration file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    /// Listener and data directory settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerSection>,
    /// Overrides of the built-in limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<LimitsSection>,
    /// The public read-only listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<PublicSection>,
    /// Where stored files live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageSection>,
}

/// `[server]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSection {
    /// Directory for `metadata.sqlite` (and `objects/` for the filesystem
    /// backend). `~/` is expanded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<String>,
    /// Private listener address: loopback or a literal tailnet address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<SocketAddr>,
    /// Path of a JSON limits document that names every limit. A file uses
    /// this or the `[limits]` table, not both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<String>,
    /// Further `host:port` names the private listener answers to, besides the
    /// address it is bound to; for example a MagicDNS name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_authorities: Option<Vec<String>>,
}

impl ServerSection {
    /// Parses `allowed_authorities`. An invalid or repeated entry is an error.
    pub fn resolve_allowed_authorities(&self) -> Result<Vec<Authority>, Error> {
        let mut resolved: Vec<Authority> = Vec::new();
        for text in self.allowed_authorities.iter().flatten() {
            let authority = Authority::parse_configured(text)?;
            if resolved.contains(&authority) {
                return Err(Error::Unavailable(
                    "invalid configuration: server.allowed_authorities names an authority twice"
                        .to_owned(),
                ));
            }
            resolved.push(authority);
        }
        Ok(resolved)
    }
}

/// `[limits]`: overrides of the built-in limits (`docs/API_CONTRACT.md`
/// section 7). Every key is optional; an absent key keeps its built-in
/// default. The result is validated as a whole, like a limits file: a value
/// that is zero, above its ceiling, or inconsistent with a related limit stops
/// startup, and nothing is clamped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsSection {
    /// `maxUploadBytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_upload_bytes: Option<u64>,
    /// `maxFileBytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_bytes: Option<u64>,
    /// `maxFiles`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_files: Option<u32>,
    /// `maxPathBytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_path_bytes: Option<u32>,
    /// `maxManifestBytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_manifest_bytes: Option<u64>,
    /// `maxTitleChars`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_title_chars: Option<u32>,
    /// `maxEntrypointBytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_entrypoint_bytes: Option<u32>,
    /// `uploadExpirySeconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_expiry_seconds: Option<u64>,
    /// `maxUploadDurationSeconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_upload_duration_seconds: Option<u64>,
    /// `maxConcurrentUploadsPerCredential`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_uploads_per_credential: Option<u32>,
    /// `maxRangeBytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_range_bytes: Option<u64>,
    /// `maxPublicationExpirySeconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_publication_expiry_seconds: Option<u64>,
    /// `requestHeadTimeoutSeconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_head_timeout_seconds: Option<u64>,
    /// `transferIdleTimeoutSeconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_idle_timeout_seconds: Option<u64>,
}

/// Each limit's name in the contract and its key in the file, so that a
/// validation error about the table names the key the operator wrote.
const LIMIT_KEYS: [(&str, &str); 14] = [
    ("maxUploadBytes", "limits.max_upload_bytes"),
    ("maxFileBytes", "limits.max_file_bytes"),
    ("maxFiles", "limits.max_files"),
    ("maxPathBytes", "limits.max_path_bytes"),
    ("maxManifestBytes", "limits.max_manifest_bytes"),
    ("maxTitleChars", "limits.max_title_chars"),
    ("maxEntrypointBytes", "limits.max_entrypoint_bytes"),
    ("uploadExpirySeconds", "limits.upload_expiry_seconds"),
    (
        "maxUploadDurationSeconds",
        "limits.max_upload_duration_seconds",
    ),
    (
        "maxConcurrentUploadsPerCredential",
        "limits.max_concurrent_uploads_per_credential",
    ),
    ("maxRangeBytes", "limits.max_range_bytes"),
    (
        "maxPublicationExpirySeconds",
        "limits.max_publication_expiry_seconds",
    ),
    (
        "requestHeadTimeoutSeconds",
        "limits.request_head_timeout_seconds",
    ),
    (
        "transferIdleTimeoutSeconds",
        "limits.transfer_idle_timeout_seconds",
    ),
];

impl LimitsSection {
    /// The built-in limits with this table's values applied, validated.
    pub fn resolve(&self) -> Result<Limits, Error> {
        let defaults = Limits::conservative_defaults();
        let limits = Limits {
            max_upload_bytes: self.max_upload_bytes.unwrap_or(defaults.max_upload_bytes),
            max_file_bytes: self.max_file_bytes.unwrap_or(defaults.max_file_bytes),
            max_files: self.max_files.unwrap_or(defaults.max_files),
            max_path_bytes: self.max_path_bytes.unwrap_or(defaults.max_path_bytes),
            max_manifest_bytes: self
                .max_manifest_bytes
                .unwrap_or(defaults.max_manifest_bytes),
            max_title_chars: self.max_title_chars.unwrap_or(defaults.max_title_chars),
            max_entrypoint_bytes: self
                .max_entrypoint_bytes
                .unwrap_or(defaults.max_entrypoint_bytes),
            upload_expiry_seconds: self
                .upload_expiry_seconds
                .unwrap_or(defaults.upload_expiry_seconds),
            max_upload_duration_seconds: self
                .max_upload_duration_seconds
                .unwrap_or(defaults.max_upload_duration_seconds),
            max_concurrent_uploads_per_credential: self
                .max_concurrent_uploads_per_credential
                .unwrap_or(defaults.max_concurrent_uploads_per_credential),
            max_range_bytes: self.max_range_bytes.unwrap_or(defaults.max_range_bytes),
            max_publication_expiry_seconds: self
                .max_publication_expiry_seconds
                .unwrap_or(defaults.max_publication_expiry_seconds),
            request_head_timeout_seconds: self
                .request_head_timeout_seconds
                .unwrap_or(defaults.request_head_timeout_seconds),
            transfer_idle_timeout_seconds: self
                .transfer_idle_timeout_seconds
                .unwrap_or(defaults.transfer_idle_timeout_seconds),
        };
        limits.validate().map_err(|error| match error {
            Error::Unavailable(message) => Error::Unavailable(
                LIMIT_KEYS
                    .iter()
                    .fold(message, |text, (name, key)| replace_name(&text, name, key)),
            ),
            other => other,
        })?;
        Ok(limits)
    }
}

/// Replaces `name` in `text` where it stands as a whole word, so that
/// `maxFiles` is not found inside `maxFileBytes`.
fn replace_name(text: &str, name: &str, key: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(name) {
        let end = at + name.len();
        let before = rest[..at].chars().next_back();
        let after = rest[end..].chars().next();
        let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        out.push_str(&rest[..at]);
        out.push_str(if word(before) || word(after) {
            name
        } else {
            key
        });
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The limits in force: the `--limits` file when given, else the file's
/// `server.limits` document or `[limits]` table, else the built-in defaults.
///
/// A configuration file that sets both `server.limits` and `[limits]` is
/// refused even when `--limits` is given, because the file is ambiguous on its
/// own.
pub fn resolve_limits(flag: Option<&Path>, file: &ConfigFile) -> Result<Limits, Error> {
    let document = file
        .server
        .as_ref()
        .and_then(|server| server.limits.as_deref());
    if document.is_some() && file.limits.is_some() {
        return Err(invalid(
            "set the limits either with server.limits (a JSON file) or with a [limits] table, \
             not both"
                .to_owned(),
        ));
    }
    if let Some(path) = flag {
        return load_limits_document(path);
    }
    match (document, &file.limits) {
        (Some(text), _) => load_limits_document(&expand_home(text)?),
        (None, Some(table)) => table.resolve(),
        (None, None) => Ok(Limits::conservative_defaults()),
    }
}

/// Reads and validates a JSON limits document, which names every limit.
fn load_limits_document(path: &Path) -> Result<Limits, Error> {
    let bytes = std::fs::read(path)
        .map_err(|error| Error::Unavailable(format!("invalid configuration: {error}")))?;
    Limits::from_json(&bytes)
}

/// `[public]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicSection {
    /// Loopback address of the public viewer.
    pub bind: SocketAddr,
    /// Origin viewers use, for example `https://share.example.com`.
    pub base_url: String,
    /// The site base, for example `https://example.page`: a separate domain
    /// whose hosts serve `direct-v1` publications, one host each. Absent: no
    /// site origins, and `direct-v1` cannot be enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_base_url: Option<String>,
    /// `[public.link_preview]`: its presence turns link previews on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_preview: Option<LinkPreviewSection>,
    /// Presentation Profiles to enable, by wire name (for example
    /// `"data-viewer-v1"`). Absent or empty: only the default profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation_profiles: Option<Vec<String>>,
    /// `[public.view_counts]`: its presence turns view counting on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_counts: Option<ViewCountsSection>,
}

/// `[public.view_counts]`: counts opens of public links.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewCountsSection {
    /// Request header that carries the visitor's address, set by the reverse
    /// proxy (for example `Artifact-Client-IP`). It is read only from a
    /// loopback peer. Absent: the peer address is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ip_header: Option<String>,
    /// `[public.view_counts.umami]`: its presence also posts every counted
    /// view to Umami.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub umami: Option<UmamiSection>,
}

/// `[public.view_counts.umami]`: forwards counted views to a local Umami.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UmamiSection {
    /// Umami's collect endpoint, `http://` on a literal loopback address, for
    /// example `http://127.0.0.1:3003/api/send`.
    pub endpoint: String,
    /// The website ID Umami shows for the public site.
    pub website_id: String,
}

impl ViewCountsSection {
    /// Validates the table.
    pub fn resolve(&self) -> Result<crate::views::ViewCountConfig, Error> {
        let client_ip_header = match &self.client_ip_header {
            None => None,
            Some(name) => Some(axum::http::HeaderName::from_bytes(name.as_bytes()).map_err(
                |_| {
                    invalid(
                        "public.view_counts.client_ip_header must be an HTTP header name"
                            .to_owned(),
                    )
                },
            )?),
        };
        let umami = match &self.umami {
            None => None,
            Some(section) => Some(
                crate::umami::UmamiConfig::parse(&section.endpoint, &section.website_id)
                    .map_err(invalid)?,
            ),
        };
        Ok(crate::views::ViewCountConfig {
            client_ip_header,
            umami,
        })
    }
}

impl PublicSection {
    /// The enabled profiles. An unknown or repeated name stops startup; it is
    /// never ignored, so a typo cannot leave an operator believing a profile is
    /// on, and no name falls back to another profile.
    pub fn resolve_presentation_profiles(&self) -> Result<Vec<PresentationProfile>, Error> {
        let mut profiles = Vec::new();
        for name in self.presentation_profiles.iter().flatten() {
            // The value is not echoed: the operator has the file, and the
            // message must stay printable whatever the file holds.
            let profile = parse_presentation_profile(name).map_err(|_| {
                Error::Unavailable(format!(
                    "invalid configuration: public.presentation_profiles names a profile this \
                     build does not know; it knows {}",
                    PresentationProfile::ALL
                        .iter()
                        .map(|profile| format!("{:?}", profile.as_str()))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;
            if profiles.contains(&profile) {
                return Err(Error::Unavailable(format!(
                    "invalid configuration: public.presentation_profiles names {:?} twice",
                    profile.as_str()
                )));
            }
            profiles.push(profile);
        }
        if profiles.contains(&PresentationProfile::DirectV1) && self.site_base_url.is_none() {
            return Err(Error::Unavailable(
                "invalid configuration: presentation profile \"direct-v1\" needs \
                 public.site_base_url"
                    .to_owned(),
            ));
        }
        Ok(profiles)
    }

    /// The validated site base, checked against this table's `base_url`.
    pub fn resolve_site_base(&self) -> Result<Option<crate::SiteBase>, Error> {
        let Some(text) = &self.site_base_url else {
            return Ok(None);
        };
        let site_base = crate::SiteBase::parse(text)?;
        site_base.check_separate_from(&crate::config::parse_base_url(&self.base_url)?)?;
        Ok(Some(site_base))
    }
}

/// `[public.link_preview]`: Open Graph cards for public links.
///
/// Colours are `#` plus six hexadecimal digits. The template is a PNG of exactly
/// 1200x630 pixels and at most 8 MiB; it is read once, at startup. The text box
/// (`text_left`, `text_top`, `text_width`, in pixels) holds all drawn text, so a
/// template can keep the rest of the card for artwork. The fonts are TrueType
/// or OpenType files of at most 32 MiB, read once at startup; without them the
/// embedded DejaVu Sans faces draw the text. Sizes and the gap are whole
/// pixels, line heights are percent of the font size.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkPreviewSection {
    /// Background image path. `~/` is expanded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Title colour; default `#ffffff`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_color: Option<String>,
    /// Description colour; default `#c0c8d0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_color: Option<String>,
    /// Solid background colour; default `#101418`. Unused with a template
    /// except under its transparent pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_color: Option<String>,
    /// Name given as `og:site_name` and drawn at the bottom left of the text
    /// box: 1 to 60 characters, no control characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_name: Option<String>,
    /// Left edge of the text box; default 80.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_left: Option<u32>,
    /// Top edge of the text box; default 80.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_top: Option<u32>,
    /// Width of the text box; default: up to 80 pixels from the right edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_width: Option<u32>,
    /// Whether the card shows `site_name`; default `true`. `og:site_name` is
    /// given either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw_site_name: Option<bool>,
    /// The account of the site on X, given as `twitter:site`: the handle, with
    /// or without a leading `@`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub twitter_site: Option<String>,
    /// Font file of the title. `~/` is expanded. Default: DejaVu Sans Bold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_font: Option<String>,
    /// Font file of the description and the site name. Default: DejaVu Sans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_font: Option<String>,
    /// Title line height in percent of the size; default 120.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_line_height: Option<u32>,
    /// Pixels added after every title glyph; default 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_tracking: Option<i32>,
    /// Description font size; default 28.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_size: Option<u32>,
    /// Most description lines; default 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_lines: Option<u32>,
    /// Description line height in percent of the size; default 130.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_line_height: Option<u32>,
    /// Pixels between the title block and the description; default 16.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_gap: Option<u32>,
    /// Site-name font size; default 24.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_name_size: Option<u32>,
    /// Title sizes, tried in order; default one size, 56 pixels on 3 lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_sizes: Option<Vec<TitleSizeSection>>,
}

/// One entry of `title_sizes`: a font size and the most lines a title may take
/// at that size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TitleSizeSection {
    /// Font size in pixels.
    pub size: u32,
    /// Most lines.
    pub lines: u32,
}

/// Most characters of an X handle, without the `@`.
pub const MAX_X_HANDLE_CHARS: usize = 15;

/// Most characters of `site_name`.
pub const MAX_SITE_NAME_CHARS: usize = 60;

impl LinkPreviewSection {
    /// Validates the table and reads the template, if any.
    ///
    /// Any violation is a configuration error: there is no fallback to a
    /// default look.
    pub fn resolve(&self) -> Result<CardStyle, Error> {
        let defaults = CardStyle::default();
        let colour = |name: &str, value: &Option<String>, default: Rgb| match value {
            None => Ok(default),
            Some(text) => Rgb::parse(text).ok_or_else(|| {
                invalid(format!(
                    "public.link_preview.{name} must be # followed by six hexadecimal digits"
                ))
            }),
        };
        let title_color = colour("title_color", &self.title_color, defaults.title_color)?;
        let description_color = colour(
            "description_color",
            &self.description_color,
            defaults.description_color,
        )?;
        let background_color = colour(
            "background_color",
            &self.background_color,
            defaults.background_color,
        )?;
        if let Some(name) = &self.site_name
            && (name.is_empty()
                || name.chars().count() > MAX_SITE_NAME_CHARS
                || name.chars().any(char::is_control))
        {
            return Err(invalid(format!(
                "public.link_preview.site_name must be 1 to {MAX_SITE_NAME_CHARS} characters \
                 with no control characters"
            )));
        }
        // An X handle is 1 to 15 ASCII letters, digits, or underscores. It is
        // kept with one leading `@`, as the `twitter:site` tag wants it.
        let twitter_site = match &self.twitter_site {
            None => None,
            Some(text) => {
                let handle = text.strip_prefix('@').unwrap_or(text);
                let valid = !handle.is_empty()
                    && handle.len() <= MAX_X_HANDLE_CHARS
                    && handle
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
                if !valid {
                    return Err(invalid(format!(
                        "public.link_preview.twitter_site must be an X handle: 1 to \
                         {MAX_X_HANDLE_CHARS} letters, digits, or underscores, with or without \
                         a leading @"
                    )));
                }
                Some(format!("@{handle}"))
            }
        };
        let most_left = CARD_WIDTH - MIN_TEXT_WIDTH;
        let text_left = self.text_left.unwrap_or(defaults.text_left);
        if text_left > most_left {
            return Err(invalid(format!(
                "public.link_preview.text_left must be 0 to {most_left}"
            )));
        }
        let text_top = self.text_top.unwrap_or(defaults.text_top);
        // Without a width the box ends one margin from the right edge, but is
        // never narrower than the minimum.
        let most_width = CARD_WIDTH - text_left;
        let text_width = self
            .text_width
            .unwrap_or_else(|| most_width.saturating_sub(MARGIN).max(MIN_TEXT_WIDTH));
        if !(MIN_TEXT_WIDTH..=most_width).contains(&text_width) {
            return Err(invalid(format!(
                "public.link_preview.text_width must be {MIN_TEXT_WIDTH} to {most_width} \
                 with text_left = {text_left}"
            )));
        }
        let sizes = MIN_FONT_PX..=MAX_FONT_PX;
        let lines = 1..=MAX_LINES;
        let line_heights = MIN_LINE_HEIGHT..=MAX_LINE_HEIGHT;
        let title_sizes = match &self.title_sizes {
            None => defaults.title_sizes,
            Some(steps) => {
                if steps.is_empty() || steps.len() > MAX_TITLE_SIZES {
                    return Err(invalid(format!(
                        "public.link_preview.title_sizes must hold 1 to {MAX_TITLE_SIZES} sizes"
                    )));
                }
                steps
                    .iter()
                    .map(|step| {
                        Ok(TitleSize {
                            size: bounded("title_sizes size", Some(step.size), 0, &sizes)?,
                            lines: bounded("title_sizes lines", Some(step.lines), 0, &lines)?,
                        })
                    })
                    .collect::<Result<Vec<_>, Error>>()?
            }
        };
        let title_tracking = self.title_tracking.unwrap_or(defaults.title_tracking);
        if !(-MAX_TRACKING..=MAX_TRACKING).contains(&title_tracking) {
            return Err(invalid(format!(
                "public.link_preview.title_tracking must be -{MAX_TRACKING} to {MAX_TRACKING}"
            )));
        }
        let mut style = CardStyle {
            title_color,
            description_color,
            background_color,
            template: None,
            site_name: self.site_name.clone(),
            text_left,
            text_top,
            text_width,
            draw_site_name: self.draw_site_name.unwrap_or(defaults.draw_site_name),
            twitter_site,
            title_font: defaults.title_font,
            description_font: defaults.description_font,
            title_sizes,
            title_line_height: bounded(
                "title_line_height",
                self.title_line_height,
                defaults.title_line_height,
                &line_heights,
            )?,
            title_tracking,
            description_size: bounded(
                "description_size",
                self.description_size,
                defaults.description_size,
                &sizes,
            )?,
            description_lines: bounded(
                "description_lines",
                self.description_lines,
                defaults.description_lines,
                &lines,
            )?,
            description_line_height: bounded(
                "description_line_height",
                self.description_line_height,
                defaults.description_line_height,
                &line_heights,
            )?,
            description_gap: bounded(
                "description_gap",
                self.description_gap,
                defaults.description_gap,
                &(0..=MAX_DESCRIPTION_GAP),
            )?,
            site_name_size: bounded(
                "site_name_size",
                self.site_name_size,
                defaults.site_name_size,
                &sizes,
            )?,
        };
        // The fullest card must end inside the card.
        let tallest = style.tallest_text();
        if u64::from(text_top) + tallest > u64::from(CARD_HEIGHT) {
            return Err(invalid(format!(
                "public.link_preview.text_top = {text_top} and the tallest text of this type \
                 scale ({tallest} pixels) must together be at most {CARD_HEIGHT}"
            )));
        }
        // Files last: every other error is reported without reading one.
        if let Some(text) = &self.template {
            style.template = Some(load_template(&expand_home(text)?)?);
        }
        if let Some(text) = &self.title_font {
            style.title_font = load_font(&expand_home(text)?)?;
        }
        if let Some(text) = &self.description_font {
            style.description_font = load_font(&expand_home(text)?)?;
        }
        Ok(style)
    }
}

/// A configured number, or its default, inside `range`.
fn bounded(
    name: &str,
    value: Option<u32>,
    default: u32,
    range: &std::ops::RangeInclusive<u32>,
) -> Result<u32, Error> {
    let value = value.unwrap_or(default);
    if range.contains(&value) {
        Ok(value)
    } else {
        Err(invalid(format!(
            "public.link_preview.{name} must be {} to {}",
            range.start(),
            range.end()
        )))
    }
}

/// Reads a regular file of at most `limit` bytes. `what` names it in errors.
fn read_bounded(path: &Path, what: &str, limit: u64) -> Result<Vec<u8>, Error> {
    let shown = path.display();
    let unreadable =
        |error: std::io::Error| invalid(format!("cannot read the {what} {shown}: {error}"));
    let too_large = || invalid(format!("the {what} {shown} is larger than {limit} bytes"));
    let metadata = std::fs::metadata(path).map_err(unreadable)?;
    if !metadata.is_file() {
        return Err(invalid(format!("the {what} {shown} is not a regular file")));
    }
    if metadata.len() > limit {
        return Err(too_large());
    }
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

/// Reads and checks a link-preview font file.
fn load_font(path: &Path) -> Result<CardFont, Error> {
    let bytes = read_bounded(path, "link-preview font", MAX_FONT_BYTES)?;
    CardFont::decode(bytes)
        .map_err(|error| invalid(format!("the link-preview font {} {error}", path.display())))
}

/// Reads and decodes the link-preview template.
fn load_template(path: &Path) -> Result<Template, Error> {
    let bytes = read_bounded(path, "link-preview template", MAX_TEMPLATE_BYTES)?;
    Template::decode(&bytes).map_err(|error| {
        invalid(format!(
            "the link-preview template {} {error}",
            path.display()
        ))
    })
}

/// Storage backend types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StorageType {
    /// A local directory.
    Filesystem,
    /// Any S3-compatible service: Garage, MinIO, AWS S3, …
    S3,
    /// Cloudflare R2.
    R2,
}

impl StorageType {
    /// The wire and file spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Filesystem => "filesystem",
            Self::S3 => "s3",
            Self::R2 => "r2",
        }
    }
}

/// Cloudflare R2 jurisdictions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum R2Jurisdiction {
    /// The default jurisdiction.
    #[default]
    Default,
    /// EU data residency.
    Eu,
    /// FedRAMP.
    Fedramp,
}

/// `[storage]`. Each `type` accepts only its own keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageSection {
    /// Backend type.
    #[serde(rename = "type")]
    pub kind: StorageType,
    /// `filesystem`: object root; default `<data_dir>/objects`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `s3`: endpoint URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// `s3`: region name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// `s3`, `r2`: bucket name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    /// `r2`: Cloudflare account identifier (not a secret).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// `r2`: jurisdiction of the bucket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jurisdiction: Option<R2Jurisdiction>,
    /// `s3`, `r2`: where the credentials come from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<CredentialsSection>,
}

/// Credential source kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CredentialSourceKind {
    /// A protected TOML file.
    File,
    /// Environment variables.
    Env,
    /// systemd credentials (`$CREDENTIALS_DIRECTORY`).
    Systemd,
    /// The output of a command.
    Command,
}

impl CredentialSourceKind {
    /// The file spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Env => "env",
            Self::Systemd => "systemd",
            Self::Command => "command",
        }
    }
}

/// `[storage.credentials]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialsSection {
    /// Where the credentials come from.
    pub source: CredentialSourceKind,
    /// `file`: path of the credentials document. `~/` is expanded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `env`: variable holding the access key identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key_id_env: Option<String>,
    /// `env`: variable holding the secret access key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_access_key_env: Option<String>,
    /// `env`: variable holding an optional session token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token_env: Option<String>,
    /// `systemd`: credential name of the access key identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key_id_name: Option<String>,
    /// `systemd`: credential name of the secret access key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_access_key_name: Option<String>,
    /// `systemd`: credential name of an optional session token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token_name: Option<String>,
    /// `command`: program and arguments; run without a shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
}

/// The credentials document of the `file` and `command` sources.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialsDocument {
    access_key_id: String,
    secret_access_key: String,
    #[serde(default)]
    session_token: Option<String>,
}

/// A loaded configuration file and where it came from.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    /// The file that was read, or `None` when no file exists.
    pub path: Option<PathBuf>,
    /// Its content; empty when no file exists.
    pub file: ConfigFile,
}

/// Where stored files live, resolved and ready to open.
#[derive(Debug, Clone)]
pub enum ResolvedStorage {
    /// A local object root.
    Filesystem(PathBuf),
    /// An S3-compatible bucket.
    S3 {
        /// Endpoint, region, bucket, and credentials.
        config: S3Config,
        /// `s3` or `r2`.
        kind: StorageType,
        /// Where the credentials came from.
        credentials: CredentialSourceKind,
    },
}

/// A secret-free description of the resolved storage, for reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageDescription {
    /// `filesystem`, `s3`, or `r2`.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Object root of the filesystem backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Endpoint URL of an S3 backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Bucket of an S3 backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    /// Credential source of an S3 backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials_source: Option<&'static str>,
    /// First characters of the access key identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_key_id_hint: Option<String>,
}

impl ResolvedStorage {
    /// The secret-free description.
    pub fn describe(&self) -> StorageDescription {
        match self {
            Self::Filesystem(path) => StorageDescription {
                kind: StorageType::Filesystem.as_str(),
                path: Some(path.display().to_string()),
                endpoint: None,
                bucket: None,
                credentials_source: None,
                access_key_id_hint: None,
            },
            Self::S3 {
                config,
                kind,
                credentials,
            } => StorageDescription {
                kind: kind.as_str(),
                path: None,
                endpoint: Some(config.endpoint_url().to_owned()),
                bucket: Some(config.bucket().to_owned()),
                credentials_source: Some(credentials.as_str()),
                access_key_id_hint: Some(config.credentials().access_key_id_hint()),
            },
        }
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Unavailable(format!("invalid configuration: {}", message.into()))
}

/// `$XDG_CONFIG_HOME/etalink/config.toml`, or `~/.config/etalink/config.toml`.
pub fn user_config_path() -> Option<PathBuf> {
    user_config_path_in(USER_DIRECTORY)
}

/// [`user_config_path`] before the rename:
/// `~/.config/etalink/config.toml`.
fn legacy_user_config_path() -> Option<PathBuf> {
    user_config_path_in(LEGACY_USER_DIRECTORY)
}

fn user_config_path_in(directory: &str) -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(base) => PathBuf::from(base),
        None => PathBuf::from(std::env::var_os("HOME").filter(|value| !value.is_empty())?)
            .join(".config"),
    };
    Some(base.join(directory).join("config.toml"))
}

/// `$XDG_DATA_HOME/etalink`, or `~/.local/share/etalink`.
pub fn user_data_dir() -> Option<PathBuf> {
    if let Some(base) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(base).join(USER_DIRECTORY));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".local/share")
                .join(USER_DIRECTORY)
        })
}

/// Expands a leading `~/` with `$HOME`.
pub fn expand_home(text: &str) -> Result<PathBuf, Error> {
    match text.strip_prefix("~/") {
        Some(rest) => {
            let home = std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| invalid(format!("cannot expand {text}: HOME is not set")))?;
            Ok(PathBuf::from(home).join(rest))
        }
        None => Ok(PathBuf::from(text)),
    }
}

/// Finds the configuration file to use, following the lookup order.
pub fn locate(explicit: Option<&Path>) -> Result<Option<PathBuf>, Error> {
    if let Some(path) = explicit {
        return if path.exists() {
            Ok(Some(path.to_path_buf()))
        } else {
            Err(invalid(format!("{} does not exist", path.display())))
        };
    }
    // The variable, then its name from before the rename. A variable that is
    // set names the file: a missing file is an error, not a reason to search on.
    let legacy_env = etalink_core::legacy::legacy_variable(CONFIG_ENV);
    for name in std::iter::once(CONFIG_ENV).chain(legacy_env.as_deref()) {
        if let Some(value) = std::env::var_os(name).filter(|value| !value.is_empty()) {
            let path = PathBuf::from(value);
            return if path.exists() {
                Ok(Some(path))
            } else {
                Err(invalid(format!(
                    "{} (from {name}) does not exist",
                    path.display()
                )))
            };
        }
    }
    // Current locations first, then the locations from before the rename, so a
    // file under the new name always wins over one under the old name.
    for candidate in user_config_path()
        .into_iter()
        .chain(std::iter::once(PathBuf::from(SYSTEM_CONFIG)))
        .chain(legacy_user_config_path())
        .chain(std::iter::once(PathBuf::from(LEGACY_SYSTEM_CONFIG)))
    {
        if candidate.exists() {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// Locates and parses the configuration file.
pub fn load(explicit: Option<&Path>) -> Result<LoadedConfig, Error> {
    match locate(explicit)? {
        Some(path) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| invalid(format!("cannot read {}: {error}", path.display())))?;
            let file = parse(&text)
                .map_err(|error| prefix_error(error, &format!("{}: ", path.display())))?;
            Ok(LoadedConfig {
                path: Some(path),
                file,
            })
        }
        None => Ok(LoadedConfig {
            path: None,
            file: ConfigFile::default(),
        }),
    }
}

fn prefix_error(error: Error, prefix: &str) -> Error {
    match error {
        Error::Unavailable(message) => {
            Error::Unavailable(match message.strip_prefix("invalid configuration: ") {
                Some(rest) => format!("invalid configuration: {prefix}{rest}"),
                None => format!("{prefix}{message}"),
            })
        }
        other => other,
    }
}

/// Parses a configuration document. Secret keys are refused first.
pub fn parse(text: &str) -> Result<ConfigFile, Error> {
    let value: toml::Value = text.parse().map_err(|error: toml::de::Error| {
        invalid(format!("not valid TOML: {}", error.message()))
    })?;
    refuse_secrets(&value, "")?;
    let file: ConfigFile = value
        .try_into()
        .map_err(|error: toml::de::Error| invalid(error.message().to_owned()))?;
    if let Some(storage) = &file.storage {
        check_storage_keys(storage)?;
    }
    Ok(file)
}

/// Refuses any key that holds secret material, wherever it appears.
fn refuse_secrets(value: &toml::Value, path: &str) -> Result<(), Error> {
    match value {
        toml::Value::Table(table) => {
            for (key, inner) in table {
                let here = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if SECRET_KEYS.contains(&key.as_str()) {
                    return Err(invalid(format!(
                        "`{here}` holds a secret; secrets never go in the configuration file. \
                         Use [storage.credentials] with source = \"file\", \"env\", \"systemd\", \
                         or \"command\""
                    )));
                }
                refuse_secrets(inner, &here)?;
            }
            Ok(())
        }
        toml::Value::Array(items) => {
            for item in items {
                refuse_secrets(item, path)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Refuses keys that do not belong to the storage type, and missing ones.
fn check_storage_keys(storage: &StorageSection) -> Result<(), Error> {
    let kind = storage.kind.as_str();
    let present = [
        ("path", storage.path.is_some()),
        ("endpoint", storage.endpoint.is_some()),
        ("region", storage.region.is_some()),
        ("bucket", storage.bucket.is_some()),
        ("account_id", storage.account_id.is_some()),
        ("jurisdiction", storage.jurisdiction.is_some()),
        ("credentials", storage.credentials.is_some()),
    ];
    let (allowed, required): (&[&str], &[&str]) = match storage.kind {
        StorageType::Filesystem => (&["path"], &[]),
        StorageType::S3 => (
            &["endpoint", "region", "bucket", "credentials"],
            &["endpoint", "region", "bucket", "credentials"],
        ),
        StorageType::R2 => (
            &["account_id", "bucket", "jurisdiction", "credentials"],
            &["account_id", "bucket", "credentials"],
        ),
    };
    for (key, is_present) in present {
        if is_present && !allowed.contains(&key) {
            return Err(invalid(format!(
                "storage type \"{kind}\" does not use `storage.{key}`"
            )));
        }
    }
    for key in required {
        let is_present = present
            .iter()
            .any(|(name, is_present)| name == key && *is_present);
        if !is_present {
            return Err(invalid(format!(
                "storage type \"{kind}\" needs `storage.{key}`"
            )));
        }
    }
    if let Some(credentials) = &storage.credentials {
        check_credential_keys(credentials)?;
    }
    Ok(())
}

fn check_credential_keys(credentials: &CredentialsSection) -> Result<(), Error> {
    let source = credentials.source.as_str();
    let present = [
        ("path", credentials.path.is_some()),
        ("access_key_id_env", credentials.access_key_id_env.is_some()),
        (
            "secret_access_key_env",
            credentials.secret_access_key_env.is_some(),
        ),
        ("session_token_env", credentials.session_token_env.is_some()),
        (
            "access_key_id_name",
            credentials.access_key_id_name.is_some(),
        ),
        (
            "secret_access_key_name",
            credentials.secret_access_key_name.is_some(),
        ),
        (
            "session_token_name",
            credentials.session_token_name.is_some(),
        ),
        ("command", credentials.command.is_some()),
    ];
    let (allowed, required): (&[&str], &[&str]) = match credentials.source {
        CredentialSourceKind::File => (&["path"], &["path"]),
        CredentialSourceKind::Env => (
            &[
                "access_key_id_env",
                "secret_access_key_env",
                "session_token_env",
            ],
            &[],
        ),
        CredentialSourceKind::Systemd => (
            &[
                "access_key_id_name",
                "secret_access_key_name",
                "session_token_name",
            ],
            &["access_key_id_name", "secret_access_key_name"],
        ),
        CredentialSourceKind::Command => (&["command"], &["command"]),
    };
    for (key, is_present) in present {
        if is_present && !allowed.contains(&key) {
            return Err(invalid(format!(
                "credential source \"{source}\" does not use `storage.credentials.{key}`"
            )));
        }
    }
    for key in required {
        if !present
            .iter()
            .any(|(name, is_present)| name == key && *is_present)
        {
            return Err(invalid(format!(
                "credential source \"{source}\" needs `storage.credentials.{key}`"
            )));
        }
    }
    if credentials
        .command
        .as_ref()
        .is_some_and(|command| command.is_empty() || command[0].is_empty())
    {
        return Err(invalid("`storage.credentials.command` needs a program"));
    }
    Ok(())
}

/// The R2 S3 endpoint for an account and jurisdiction.
pub fn r2_endpoint(account_id: &str, jurisdiction: R2Jurisdiction) -> Result<String, Error> {
    let valid = (16..=64).contains(&account_id.len())
        && account_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if !valid {
        return Err(invalid(
            "`storage.account_id` must be a Cloudflare account ID (lowercase hexadecimal)",
        ));
    }
    let infix = match jurisdiction {
        R2Jurisdiction::Default => "",
        R2Jurisdiction::Eu => ".eu",
        R2Jurisdiction::Fedramp => ".fedramp",
    };
    Ok(format!(
        "https://{account_id}{infix}.r2.cloudflarestorage.com"
    ))
}

/// Resolves the storage section: paths, endpoints, and credentials.
///
/// `data_dir` is the absolute data directory; the filesystem backend defaults
/// to `<data_dir>/objects`.
pub fn resolve_storage(
    storage: &StorageSection,
    data_dir: &Path,
) -> Result<ResolvedStorage, Error> {
    resolve_storage_with(storage, data_dir, &etalink_core::legacy::variable)
}

/// [`resolve_storage`] with an injectable environment lookup, for tests.
pub fn resolve_storage_with(
    storage: &StorageSection,
    data_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedStorage, Error> {
    match storage.kind {
        StorageType::Filesystem => {
            let path = match &storage.path {
                Some(path) => expand_home(path)?,
                None => data_dir.join("objects"),
            };
            if !path.is_absolute() {
                return Err(invalid("`storage.path` must be absolute"));
            }
            Ok(ResolvedStorage::Filesystem(path))
        }
        StorageType::S3 | StorageType::R2 => {
            let (endpoint, region) = if storage.kind == StorageType::R2 {
                let account = storage.account_id.as_deref().unwrap_or_default();
                (
                    r2_endpoint(account, storage.jurisdiction.unwrap_or_default())?,
                    "auto".to_owned(),
                )
            } else {
                (
                    storage.endpoint.clone().unwrap_or_default(),
                    storage.region.clone().unwrap_or_default(),
                )
            };
            let section = storage
                .credentials
                .as_ref()
                .ok_or_else(|| invalid("`storage.credentials` is missing"))?;
            let credentials = load_credentials_with(section, env)?;
            let config = S3Config::new(
                endpoint,
                region,
                storage.bucket.clone().unwrap_or_default(),
                credentials,
            )?;
            Ok(ResolvedStorage::S3 {
                config,
                kind: storage.kind,
                credentials: section.source,
            })
        }
    }
}

/// Loads credentials from their configured source.
pub fn load_credentials(section: &CredentialsSection) -> Result<S3Credentials, Error> {
    load_credentials_with(section, &etalink_core::legacy::variable)
}

/// [`load_credentials`] with an injectable environment lookup, for tests.
pub fn load_credentials_with(
    section: &CredentialsSection,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<S3Credentials, Error> {
    match section.source {
        CredentialSourceKind::File => {
            let path = expand_home(section.path.as_deref().unwrap_or_default())?;
            let bytes = read_protected_file(&path)?;
            document_credentials(&bytes, &format!("the credentials file {}", path.display()))
        }
        CredentialSourceKind::Env => {
            let read = |name: &str| -> Result<String, Error> {
                env(name).ok_or_else(|| {
                    Error::Unavailable(format!(
                        "credentials: environment variable {name} is not set"
                    ))
                })
            };
            let access = section
                .access_key_id_env
                .as_deref()
                .unwrap_or(S3Config::ACCESS_KEY_ENV);
            let secret = section
                .secret_access_key_env
                .as_deref()
                .unwrap_or(S3Config::SECRET_KEY_ENV);
            let token = match &section.session_token_env {
                Some(name) => Some(read(name)?),
                None => None,
            };
            S3Credentials::new(read(access)?, read(secret)?, token).map_err(|_| {
                Error::Unavailable("credentials from the environment are malformed".to_owned())
            })
        }
        CredentialSourceKind::Systemd => {
            let directory = env("CREDENTIALS_DIRECTORY")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    Error::Unavailable(
                        "credentials: CREDENTIALS_DIRECTORY is not set (systemd LoadCredential=)"
                            .to_owned(),
                    )
                })?;
            let directory = PathBuf::from(directory);
            let read = |name: &str| -> Result<String, Error> {
                if name.is_empty() || name.contains('/') || name.starts_with('.') {
                    return Err(invalid(format!("invalid systemd credential name {name:?}")));
                }
                let path = directory.join(name);
                let mut text = String::new();
                std::fs::File::open(&path)
                    .and_then(|file| file.take(MAX_CREDENTIAL_BYTES).read_to_string(&mut text))
                    .map_err(|error| {
                        Error::Unavailable(format!(
                            "credentials: cannot read systemd credential {name}: {error}"
                        ))
                    })?;
                Ok(text.strip_suffix('\n').unwrap_or(&text).to_owned())
            };
            let token = match &section.session_token_name {
                Some(name) => Some(read(name)?),
                None => None,
            };
            S3Credentials::new(
                read(section.access_key_id_name.as_deref().unwrap_or_default())?,
                read(
                    section
                        .secret_access_key_name
                        .as_deref()
                        .unwrap_or_default(),
                )?,
                token,
            )
            .map_err(|_| Error::Unavailable("systemd credentials are malformed".to_owned()))
        }
        CredentialSourceKind::Command => {
            let command = section.command.as_deref().unwrap_or_default();
            let output = run_credential_command(command)?;
            document_credentials(&output, &format!("the output of `{}`", command[0]))
        }
    }
}

/// Parses a credentials document; errors name `what`, never the content.
fn document_credentials(bytes: &[u8], what: &str) -> Result<S3Credentials, Error> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| Error::Unavailable(format!("credentials: {what} is not UTF-8")))?;
    let document: CredentialsDocument = toml::from_str(text).map_err(|_| {
        Error::Unavailable(format!(
            "credentials: {what} must be TOML with access_key_id and secret_access_key \
             (and optionally session_token)"
        ))
    })?;
    S3Credentials::new(
        document.access_key_id,
        document.secret_access_key,
        document.session_token,
    )
    .map_err(|_| Error::Unavailable(format!("credentials: {what} holds a malformed value")))
}

/// Reads a file only when it is a regular file, not a symlink, owned by the
/// current user, and closed to group and others.
pub fn read_protected_file(path: &Path) -> Result<Vec<u8>, Error> {
    use std::os::unix::fs::MetadataExt as _;

    let unreadable =
        |reason: String| Error::Unavailable(format!("credentials: {}: {reason}", path.display()));
    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| unreadable(error.to_string()))?;
    if metadata.file_type().is_symlink() {
        return Err(unreadable("is a symlink".to_owned()));
    }
    if !metadata.is_file() {
        return Err(unreadable("is not a regular file".to_owned()));
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(unreadable(
            "is readable or writable by group or others; run chmod 600".to_owned(),
        ));
    }
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(unreadable("is owned by another user".to_owned()));
    }
    if metadata.len() > MAX_CREDENTIAL_BYTES {
        return Err(unreadable("is too large".to_owned()));
    }
    std::fs::read(path).map_err(|error| unreadable(error.to_string()))
}

/// Runs a credential command without a shell, with a timeout and an output
/// limit. Its standard error is discarded, because it may echo secrets.
fn run_credential_command(command: &[String]) -> Result<Vec<u8>, Error> {
    let program = &command[0];
    let failed =
        |reason: String| Error::Unavailable(format!("credentials: command `{program}` {reason}"));
    let mut child = Command::new(program)
        .args(&command[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| failed(format!("could not start: {error}")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| failed("has no output".to_owned()))?;
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let result = (&mut stdout)
            .take(MAX_CREDENTIAL_BYTES + 1)
            .read_to_end(&mut output);
        result.map(|_| output)
    });
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(format!(
                    "did not finish within {} seconds",
                    COMMAND_TIMEOUT.as_secs()
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(failed(format!("could not be waited for: {error}"))),
        }
    };
    let output = reader
        .join()
        .map_err(|_| failed("output could not be read".to_owned()))?
        .map_err(|error| failed(format!("output could not be read: {error}")))?;
    if !status.success() {
        return Err(failed(format!("exited with {status}")));
    }
    if output.len() as u64 > MAX_CREDENTIAL_BYTES {
        return Err(failed("printed too much output".to_owned()));
    }
    Ok(output)
}

/// Renders a configuration file as TOML.
pub fn render(file: &ConfigFile) -> Result<String, Error> {
    let body = toml::to_string_pretty(file)
        .map_err(|error| Error::Internal(format!("cannot render the configuration: {error}")))?;
    Ok(format!(
        "# etalink configuration. Secrets never go in this file; see\n\
         # [storage.credentials].\n\n{body}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    const R2: &str = r#"
[storage]
type = "r2"
account_id = "0123456789abcdef0123456789abcdef"
bucket = "etalink"

[storage.credentials]
source = "env"
access_key_id_env = "TEST_R2_KEY"
secret_access_key_env = "TEST_R2_SECRET"
"#;

    #[test]
    fn inline_secrets_are_refused_by_name_without_their_value() {
        for (document, key) in [
            (
                "[storage]\ntype = \"s3\"\nsecret_access_key = \"hunter2hunter2\"\n",
                "storage.secret_access_key",
            ),
            (
                "[storage.credentials]\nsource = \"file\"\naccess_key_id = \"AKIAEXAMPLE\"\n",
                "storage.credentials.access_key_id",
            ),
            ("token = \"abc123secret\"\n", "token"),
        ] {
            let error = parse(document).unwrap_err().to_string();
            assert!(error.contains(key), "{error}");
            assert!(
                !error.contains("hunter2")
                    && !error.contains("AKIAEXAMPLE")
                    && !error.contains("abc123"),
                "{error}"
            );
        }
    }

    #[test]
    fn unknown_and_misplaced_keys_are_refused() {
        assert!(parse("[storage]\ntype = \"s3\"\nendpont = \"x\"\n").is_err());
        let error = parse("[storage]\ntype = \"filesystem\"\nbucket = \"b\"\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("does not use `storage.bucket`"), "{error}");
        let error = parse("[storage]\ntype = \"r2\"\nbucket = \"etalink\"\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("needs `storage.account_id`"), "{error}");
        let error = parse(
            "[storage]\ntype = \"s3\"\nendpoint = \"https://s3.example\"\nregion = \"r\"\nbucket = \"b-b\"\n[storage.credentials]\nsource = \"file\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("needs `storage.credentials.path`"),
            "{error}"
        );
    }

    #[test]
    fn view_counts_are_a_table_inside_public() {
        let base =
            "[public]\nbind = \"127.0.0.1:8788\"\nbase_url = \"https://share.example.com\"\n";
        let off = parse(base).unwrap();
        assert_eq!(off.public.unwrap().view_counts, None);

        let on = parse(&format!("{base}[public.view_counts]\n")).unwrap();
        let section = on.public.unwrap().view_counts.unwrap();
        assert_eq!(section.resolve().unwrap().client_ip_header, None);

        let header = parse(&format!(
            "{base}[public.view_counts]\nclient_ip_header = \"Artifact-Client-IP\"\n"
        ))
        .unwrap();
        let resolved = header
            .public
            .unwrap()
            .view_counts
            .unwrap()
            .resolve()
            .unwrap();
        assert_eq!(
            resolved.client_ip_header.as_ref().map(|name| name.as_str()),
            Some("artifact-client-ip")
        );

        let invalid_name = parse(&format!(
            "{base}[public.view_counts]\nclient_ip_header = \"not a header\"\n"
        ))
        .unwrap();
        let error = invalid_name
            .public
            .unwrap()
            .view_counts
            .unwrap()
            .resolve()
            .unwrap_err()
            .to_string();
        assert!(error.contains("client_ip_header"), "{error}");
        assert!(parse(&format!("{base}[public.view_counts]\nenabled = true\n")).is_err());

        let umami = |table: &str| {
            parse(&format!(
                "{base}[public.view_counts]\n[public.view_counts.umami]\n{table}"
            ))
        };
        let on = umami(
            "endpoint = \"http://127.0.0.1:3003/api/send\"\nwebsite_id = \"a0f1138c-9673-480d-8f1e-c26ff2dfe4cb\"\n",
        )
        .unwrap();
        let config = on.public.unwrap().view_counts.unwrap().resolve().unwrap();
        assert_eq!(
            config.umami.unwrap().address,
            "127.0.0.1:3003".parse().unwrap()
        );
        // Both keys are required, unknown keys are refused, and the endpoint
        // must stay on loopback.
        assert!(umami("endpoint = \"http://127.0.0.1:3003/api/send\"\n").is_err());
        assert!(
            umami("endpoint = \"http://127.0.0.1:3003\"\nwebsite_id = \"a0f1138c-9673-480d-8f1e-c26ff2dfe4cb\"\nsecret = 1\n")
                .is_err()
        );
        let remote = umami(
            "endpoint = \"https://umami.example.com/api/send\"\nwebsite_id = \"a0f1138c-9673-480d-8f1e-c26ff2dfe4cb\"\n",
        )
        .unwrap();
        let error = remote
            .public
            .unwrap()
            .view_counts
            .unwrap()
            .resolve()
            .unwrap_err()
            .to_string();
        assert!(error.contains("loopback"), "{error}");
    }

    #[test]
    fn r2_derives_its_endpoint_and_region() {
        assert_eq!(
            r2_endpoint("0123456789abcdef0123456789abcdef", R2Jurisdiction::Default).unwrap(),
            "https://0123456789abcdef0123456789abcdef.r2.cloudflarestorage.com"
        );
        assert_eq!(
            r2_endpoint("0123456789abcdef0123456789abcdef", R2Jurisdiction::Eu).unwrap(),
            "https://0123456789abcdef0123456789abcdef.eu.r2.cloudflarestorage.com"
        );
        assert!(r2_endpoint("not-an-account", R2Jurisdiction::Default).is_err());
        assert!(r2_endpoint("0123456789ABCDEF0123456789ABCDEF", R2Jurisdiction::Default).is_err());

        let file = parse(R2).unwrap();
        let storage = file.storage.as_ref().unwrap();
        let env = |name: &str| match name {
            "TEST_R2_KEY" => Some("8f3a1c2d3e4f".to_owned()),
            "TEST_R2_SECRET" => Some("s3cr3t-value-0123456789".to_owned()),
            _ => None,
        };
        let resolved = resolve_storage_with(storage, Path::new("/data"), &env).unwrap();
        let description = resolved.describe();
        assert_eq!(description.kind, "r2");
        assert_eq!(
            description.endpoint.as_deref(),
            Some("https://0123456789abcdef0123456789abcdef.r2.cloudflarestorage.com")
        );
        assert_eq!(description.access_key_id_hint.as_deref(), Some("8f3a…"));
        let shown = format!("{description:?} {resolved:?}");
        assert!(!shown.contains("s3cr3t"), "{shown}");

        let missing = resolve_storage_with(storage, Path::new("/data"), &|_| None)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("TEST_R2_KEY is not set"), "{missing}");
    }

    #[test]
    fn systemd_credentials_are_read_from_the_credentials_directory() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("key-id"), "sysd1234\n").unwrap();
        std::fs::write(
            directory.path().join("key-secret"),
            "sysd-secret-0123456789",
        )
        .unwrap();
        let section = CredentialsSection {
            source: CredentialSourceKind::Systemd,
            path: None,
            access_key_id_env: None,
            secret_access_key_env: None,
            session_token_env: None,
            access_key_id_name: Some("key-id".to_owned()),
            secret_access_key_name: Some("key-secret".to_owned()),
            session_token_name: None,
            command: None,
        };
        let root = directory.path().display().to_string();
        let env = move |name: &str| (name == "CREDENTIALS_DIRECTORY").then(|| root.clone());
        assert_eq!(
            load_credentials_with(&section, &env)
                .unwrap()
                .access_key_id_hint(),
            "sysd…"
        );
        let escape = CredentialsSection {
            access_key_id_name: Some("../etc/passwd".to_owned()),
            ..section
        };
        assert!(load_credentials_with(&escape, &env).is_err());
    }

    #[test]
    fn credential_files_must_be_private_and_hold_both_keys() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("r2.toml");
        std::fs::write(
            &path,
            "access_key_id = \"8f3a1c2d3e4f\"\nsecret_access_key = \"s3cr3t-value-0123456789\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let section = CredentialsSection {
            source: CredentialSourceKind::File,
            path: Some(path.display().to_string()),
            access_key_id_env: None,
            secret_access_key_env: None,
            session_token_env: None,
            access_key_id_name: None,
            secret_access_key_name: None,
            session_token_name: None,
            command: None,
        };
        let error = load_credentials(&section).unwrap_err().to_string();
        assert!(error.contains("chmod 600"), "{error}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let credentials = load_credentials(&section).unwrap();
        assert_eq!(credentials.access_key_id_hint(), "8f3a…");

        let link = directory.path().join("link.toml");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let linked = CredentialsSection {
            path: Some(link.display().to_string()),
            ..section.clone()
        };
        assert!(
            load_credentials(&linked)
                .unwrap_err()
                .to_string()
                .contains("symlink")
        );

        std::fs::write(&path, "access_key_id = \"only-one\"\n").unwrap();
        let error = load_credentials(&section).unwrap_err().to_string();
        assert!(error.contains("must be TOML"), "{error}");
        assert!(!error.contains("only-one"), "{error}");
    }

    #[test]
    fn a_credential_command_supplies_the_document() {
        let section = CredentialsSection {
            source: CredentialSourceKind::Command,
            path: None,
            access_key_id_env: None,
            secret_access_key_env: None,
            session_token_env: None,
            access_key_id_name: None,
            secret_access_key_name: None,
            session_token_name: None,
            command: Some(vec![
                "printf".to_owned(),
                "access_key_id = \"cmdkey1234\"\\nsecret_access_key = \"cmd-secret-0123456789\"\\n"
                    .to_owned(),
            ]),
        };
        assert_eq!(
            load_credentials(&section).unwrap().access_key_id_hint(),
            "cmdk…"
        );
        let failing = CredentialsSection {
            command: Some(vec!["false".to_owned()]),
            ..section
        };
        assert!(
            load_credentials(&failing)
                .unwrap_err()
                .to_string()
                .contains("exited")
        );
    }

    #[test]
    fn a_limits_table_overrides_only_the_keys_it_names() {
        let file = parse("[limits]\nmax_files = 600\nmax_range_bytes = 1048576\n").unwrap();
        let limits = resolve_limits(None, &file).unwrap();
        let defaults = Limits::conservative_defaults();
        assert_eq!(limits.max_files, 600);
        assert_eq!(limits.max_range_bytes, 1 << 20);
        assert_eq!(
            Limits {
                max_files: defaults.max_files,
                max_range_bytes: defaults.max_range_bytes,
                ..limits
            },
            defaults
        );
        // An empty table, and no table, are the built-in defaults.
        assert_eq!(
            resolve_limits(None, &parse("[limits]\n").unwrap()).unwrap(),
            defaults
        );
        assert_eq!(resolve_limits(None, &parse("").unwrap()).unwrap(), defaults);
    }

    #[test]
    fn a_limits_table_violation_names_the_key_of_the_table() {
        for (table, expected) in [
            (
                "max_files = 0",
                "limits.max_files must be greater than zero",
            ),
            (
                "max_path_bytes = 4097",
                "limits.max_path_bytes must not exceed the absolute ceiling 4096",
            ),
            (
                "max_file_bytes = 1048576",
                "limits.max_range_bytes must not exceed limits.max_file_bytes",
            ),
            (
                "max_path_bytes = 256",
                "limits.max_entrypoint_bytes must not exceed limits.max_path_bytes",
            ),
        ] {
            let file = parse(&format!("[limits]\n{table}\n")).unwrap();
            let error = resolve_limits(None, &file).unwrap_err().to_string();
            assert!(error.contains(expected), "{table}: {error}");
        }
        let error = parse("[limits]\nmax_files = 1\nmaxFiles = 2\n").unwrap_err();
        assert!(error.to_string().contains("maxFiles"), "{error}");
    }

    #[test]
    fn a_contract_name_is_replaced_only_as_a_whole_word() {
        assert_eq!(
            replace_name("maxFiles and maxFileBytes", "maxFiles", "limits.max_files"),
            "limits.max_files and maxFileBytes"
        );
        assert_eq!(
            replace_name("maxFileBytes, xmaxFileBytes", "maxFileBytes", "k"),
            "k, xmaxFileBytes"
        );
    }

    #[test]
    fn limits_are_set_one_way_per_file_and_the_flag_wins_over_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut document = serde_json::to_value(Limits::conservative_defaults()).unwrap();
        document["maxFiles"] = 7.into();
        let path = dir.path().join("limits.json");
        std::fs::write(&path, document.to_string()).unwrap();

        let both = parse(&format!(
            "[server]\nlimits = {:?}\n\n[limits]\nmax_files = 600\n",
            path.display().to_string()
        ))
        .unwrap();
        for flag in [None, Some(path.as_path())] {
            let error = resolve_limits(flag, &both).unwrap_err().to_string();
            assert!(error.contains("not both"), "{error}");
        }

        let table = parse("[limits]\nmax_files = 600\n").unwrap();
        assert_eq!(resolve_limits(Some(&path), &table).unwrap().max_files, 7);
        let document_only = parse(&format!(
            "[server]\nlimits = {:?}\n",
            path.display().to_string()
        ))
        .unwrap();
        assert_eq!(resolve_limits(None, &document_only).unwrap().max_files, 7);
    }

    #[test]
    fn a_limits_table_survives_rendering() {
        let file = parse("[limits]\nmax_files = 600\n").unwrap();
        let again = parse(&render(&file).unwrap()).unwrap();
        assert_eq!(again.limits, file.limits);
    }
}
