//! The artifact manifest: the client-supplied description of one artifact
//! version.
//!
//! A manifest cannot assign permissions, storage locations, response headers,
//! credentials, or executable handlers. Unknown fields are rejected during
//! decoding so that a future policy-affecting field can never be silently
//! ignored by an older server.
//!
//! Validation has two layers:
//!
//! - [`validate_manifest_document`] validates the untrusted `artifact.json`
//!   document (or the `manifest` member of `POST /v1/uploads`) as bytes: the
//!   configured size bound, strict decoding, `schemaVersion`, `kind`, title
//!   shape, and the entrypoint path rules. Unsupported kinds are refused with
//!   [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported) and are never
//!   downgraded to `file`.
//! - [`ArtifactManifest::validate_shape`] applies the same semantic checks to an
//!   already-decoded value. The membership checks that need the declared file
//!   set (entrypoint must name an included file) live in
//!   [`crate::bundle::validate_bundle`].
//!
//! The derived [`serde::Deserialize`] on [`ArtifactManifest`] remains a shape
//! decoder for committed metadata. A request decoder MUST route the document
//! through [`validate_manifest_document`] instead, so that an unknown `kind`
//! yields `unsupported` rather than a generic decode failure.
//!
//! Decoding `kind` as a string and matching it is deliberate: silently mapping
//! an unknown kind onto [`ArtifactKind::File`] would change how the artifact is
//! presented.

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::limits::Limits;
use crate::paths::{BundlePath, sanitize_text};
use crate::profile::{PresentationProfile, parse_presentation_profile};

/// Manifest schema version understood by this build.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// What the artifact is, which selects the presentation profile later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactKind {
    /// HTML, CSS, JavaScript, and local assets, served as an isolated page.
    Web,
    /// Browser-supported video, audio, or raster image.
    Media,
    /// Anything else; downloaded as an attachment.
    File,
}

/// The `artifact.json` manifest of one artifact bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArtifactManifest {
    /// Manifest schema version; must equal [`MANIFEST_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Human-readable title. Bounded by
    /// `Limits::max_title_chars`; B1 enforces the bound and rejects control
    /// characters.
    pub title: String,
    /// Artifact kind.
    pub kind: ArtifactKind,
    /// Bundle-relative entrypoint path when the kind has one.
    ///
    /// Required for `web` and `media`, rejected for `file`. The value must be a
    /// canonical path (see [`crate::paths`]) and must name a file present in the
    /// declared file set; [`crate::bundle::validate_bundle`] enforces both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    /// Text shown on link previews of a public link.
    ///
    /// Validated by [`validate_description`]: not empty, no control characters,
    /// at most [`MAX_DESCRIPTION_CHARS`] characters, never rewritten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Bundle-relative path of the image used as the link preview image.
    ///
    /// Refused for kind `file`. The value must be a canonical path and must name
    /// a file of the declared file set ([`crate::bundle::validate_bundle`]); at
    /// finalize its inspected media type must be `image/png` or `image/jpeg`.
    #[serde(
        default,
        rename = "previewImage",
        skip_serializing_if = "Option::is_none"
    )]
    pub preview_image: Option<String>,
    /// The Presentation Profile this bundle requires.
    ///
    /// Absent: the default profile, as for every manifest written before
    /// profiles existed. Present: the server must have the profile enabled, or
    /// admission fails; it is allowed only for the kinds the profile names
    /// (see [`PresentationProfile::kinds`]).
    #[serde(
        default,
        rename = "presentationProfile",
        skip_serializing_if = "Option::is_none"
    )]
    pub presentation_profile: Option<PresentationProfile>,
}

/// Longest description accepted, in characters (not bytes).
///
/// A fixed constant rather than a [`Limits`] member: a limits file must name
/// every limit, so a new member would stop deployed servers.
pub const MAX_DESCRIPTION_CHARS: usize = 300;

impl ArtifactKind {
    /// The wire spelling of this kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Media => "media",
            Self::File => "file",
        }
    }
}

/// Maps a wire `kind` text onto the supported set.
///
/// Only the exact lowercase spellings are accepted. An unknown kind, a
/// differently cased kind, and an empty kind are refused with
/// [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported); none of them is
/// downgraded to [`ArtifactKind::File`].
///
/// The offending text is deliberately not echoed: [`Error::Unsupported`] carries
/// a static feature label, and the client already knows which value it sent.
pub fn parse_kind(text: &str) -> Result<ArtifactKind, Error> {
    match text {
        "web" => Ok(ArtifactKind::Web),
        "media" => Ok(ArtifactKind::Media),
        "file" => Ok(ArtifactKind::File),
        _ => Err(Error::Unsupported {
            feature: "artifact kind other than \"web\", \"media\", or \"file\"",
        }),
    }
}

/// Validates an untrusted manifest document against the configured limits.
///
/// `bytes` is the document exactly as received: the `artifact.json` file, or the
/// `manifest` member of a `POST /v1/uploads` body. Checks run in this order:
///
/// 1. document size against [`Limits::max_manifest_bytes`] (`limit_exceeded`);
/// 2. strict decoding, rejecting unknown members and malformed values
///    (`invalid_manifest`);
/// 3. `schemaVersion` equal to [`MANIFEST_SCHEMA_VERSION`] (`invalid_manifest`);
/// 4. `kind` inside the supported set (`unsupported`);
/// 5. `presentationProfile`, when present, names a profile this build knows
///    (`unsupported`; whether the server enables it is decided at admission);
/// 6. [`ArtifactManifest::validate_shape`]: title shape and bound, entrypoint
///    presence per kind, and the canonical entrypoint path rules.
///
/// Decoding is never permissive: unknown members are an error rather than an
/// ignored field, so a future policy-affecting key cannot be accepted by an
/// older server.
pub fn validate_manifest_document(
    bytes: &[u8],
    limits: &Limits,
) -> Result<ArtifactManifest, Error> {
    if bytes.len() as u64 > limits.max_manifest_bytes {
        return Err(Error::LimitExceeded(format!(
            "manifest exceeds maxManifestBytes ({} bytes)",
            limits.max_manifest_bytes
        )));
    }
    let raw: RawManifest = serde_json::from_slice(bytes).map_err(|error| {
        Error::InvalidManifest(format!(
            "manifest failed to decode: {}",
            sanitize_text(&error.to_string())
        ))
    })?;
    let manifest = ArtifactManifest {
        schema_version: raw.schema_version,
        title: raw.title,
        kind: parse_kind(&raw.kind)?,
        entrypoint: raw.entrypoint,
        description: raw.description,
        preview_image: raw.preview_image,
        presentation_profile: raw
            .presentation_profile
            .as_deref()
            .map(parse_presentation_profile)
            .transpose()?,
    };
    manifest.validate_shape(limits)?;
    Ok(manifest)
}

/// Validates a title: non-empty, printable, and within
/// [`Limits::max_title_chars`] characters.
///
/// The title is never trimmed or otherwise rewritten; control characters are
/// refused because the title reaches response bodies, logs, and terminals.
pub fn validate_title(title: &str, limits: &Limits) -> Result<(), Error> {
    if title.is_empty() {
        return Err(Error::InvalidManifest("title must not be empty".to_owned()));
    }
    if let Some(character) = title.chars().find(|character| character.is_control()) {
        return Err(Error::InvalidManifest(format!(
            "title contains control character U+{:04X}",
            u32::from(character)
        )));
    }
    let characters = title.chars().count();
    if characters > limits.max_title_chars as usize {
        return Err(Error::LimitExceeded(format!(
            "title has {characters} characters and exceeds maxTitleChars ({})",
            limits.max_title_chars
        )));
    }
    Ok(())
}

/// Validates a link-preview description: non-empty, printable, and within
/// [`MAX_DESCRIPTION_CHARS`] characters.
///
/// Like the title, the description is never trimmed or otherwise rewritten.
pub fn validate_description(description: &str) -> Result<(), Error> {
    if description.is_empty() {
        return Err(Error::InvalidManifest(
            "description must not be empty".to_owned(),
        ));
    }
    if let Some(character) = description.chars().find(|character| character.is_control()) {
        return Err(Error::InvalidManifest(format!(
            "description contains control character U+{:04X}",
            u32::from(character)
        )));
    }
    let characters = description.chars().count();
    if characters > MAX_DESCRIPTION_CHARS {
        return Err(Error::LimitExceeded(format!(
            "description has {characters} characters and exceeds the maximum of {MAX_DESCRIPTION_CHARS}"
        )));
    }
    Ok(())
}

/// Strict view of the manifest document used for untrusted input.
///
/// `kind` is a string here so that an unrecognized value can be reported as
/// [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported) instead of failing
/// as a malformed enum.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawManifest {
    schema_version: u32,
    title: String,
    kind: String,
    #[serde(default)]
    entrypoint: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    preview_image: Option<String>,
    #[serde(default)]
    presentation_profile: Option<String>,
}

impl ArtifactManifest {
    /// Rejects manifest schema versions this build does not implement.
    ///
    /// Other shape checks (title bounds, entrypoint presence per kind, path
    /// rules) are performed by [`ArtifactManifest::validate_shape`].
    pub fn check_schema_version(&self) -> Result<(), Error> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(Error::InvalidManifest(format!(
                "unsupported manifest schemaVersion {}; this build supports {MANIFEST_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        Ok(())
    }

    /// Validates the manifest independent of the declared file set.
    ///
    /// Rules:
    ///
    /// - `schemaVersion` must equal [`MANIFEST_SCHEMA_VERSION`]
    ///   (`invalid_manifest`).
    /// - `web` and `media` require an entrypoint; `file` must not declare one,
    ///   because the whole file is served as an attachment
    ///   (`invalid_manifest`).
    /// - The title must be non-empty, printable, and within
    ///   [`Limits::max_title_chars`] (`invalid_manifest` / `limit_exceeded`).
    /// - The entrypoint must be a canonical path within
    ///   [`Limits::max_entrypoint_bytes`] (`invalid_path` / `limit_exceeded`).
    ///
    /// - The description, when present, must satisfy [`validate_description`].
    /// - `previewImage`, when present, is refused for `file` (every file of that
    ///   kind is an attachment) and must be a canonical bundle path
    ///   (`invalid_manifest` / `invalid_path` / `limit_exceeded`).
    /// - `presentationProfile`, when present, must allow the kind
    ///   (`invalid_manifest`).
    ///
    /// Entrypoint and preview image membership in the declared file set is
    /// checked by
    /// [`crate::bundle::validate_bundle`].
    pub fn validate_shape(&self, limits: &Limits) -> Result<(), Error> {
        self.check_schema_version()?;
        if let Some(profile) = self.presentation_profile
            && !profile.kinds().contains(&self.kind)
        {
            return Err(Error::InvalidManifest(format!(
                "presentationProfile \"{profile}\" is not available for kind \"{}\"",
                self.kind.as_str()
            )));
        }
        if self.kind == ArtifactKind::File && self.preview_image.is_some() {
            return Err(Error::InvalidManifest(
                "kind \"file\" must not declare a previewImage; every file is an attachment"
                    .to_owned(),
            ));
        }
        match (self.kind, self.entrypoint.as_deref()) {
            (ArtifactKind::File, Some(_)) => {
                return Err(Error::InvalidManifest(
                    "kind \"file\" must not declare an entrypoint; the file is served as an attachment"
                        .to_owned(),
                ));
            }
            (ArtifactKind::Web | ArtifactKind::Media, None) => {
                return Err(Error::InvalidManifest(format!(
                    "kind \"{}\" requires an entrypoint",
                    self.kind.as_str()
                )));
            }
            _ => {}
        }
        validate_title(&self.title, limits)?;
        if let Some(entrypoint) = &self.entrypoint {
            BundlePath::validate_entrypoint(entrypoint, limits)?;
        }
        if let Some(description) = &self.description {
            validate_description(description)?;
        }
        if let Some(preview_image) = &self.preview_image {
            BundlePath::validate(preview_image, limits)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits::conservative_defaults()
    }

    #[test]
    fn document_validation_rejects_missing_and_mistyped_members() {
        for document in [
            &br#"{"title":"t","kind":"file"}"#[..],
            &br#"{"schemaVersion":1,"kind":"file"}"#[..],
            &br#"{"schemaVersion":1,"title":"t"}"#[..],
            &br#"{"schemaVersion":"1","title":"t","kind":"file"}"#[..],
            &br#"{"schemaVersion":1,"title":"t","kind":"file","entrypoint":7}"#[..],
            &br#"[]"#[..],
            &b""[..],
        ] {
            let error = validate_manifest_document(document, &limits()).unwrap_err();
            assert_eq!(
                error.code(),
                crate::ErrorCode::InvalidManifest,
                "{document:?} should fail as invalid_manifest, got {error}"
            );
        }
    }

    #[test]
    fn title_validation_is_utf8_aware() {
        let limits = limits();
        let unicode = "é".repeat(limits.max_title_chars as usize);
        validate_title(&unicode, &limits).unwrap();
        assert_eq!(
            validate_title(&"é".repeat(limits.max_title_chars as usize + 1), &limits)
                .unwrap_err()
                .code(),
            crate::ErrorCode::LimitExceeded
        );
        for rejected in ["", "a\u{0}b", "a\nb", "a\u{7f}b", "a\u{85}b"] {
            assert_eq!(
                validate_title(rejected, &limits).unwrap_err().code(),
                crate::ErrorCode::InvalidManifest,
                "{rejected:?}"
            );
        }
    }
}
