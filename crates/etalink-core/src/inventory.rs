//! Artifact inventory: the server-generated record of what a version contains.
//!
//! The server computes each digest and length while streaming an upload, and
//! approves each media type. Client-supplied digests, lengths, and media types
//! are never trusted; the inventory is what the server committed.
//!
//! Storage placement (object keys, storage endpoints) is deliberately absent from
//! these wire types. It stays in metadata state and is never disclosed through
//! the private API.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::hex;
use crate::ids::FileId;
use crate::limits::Limits;
use crate::manifest::ArtifactKind;
use crate::paths::{BundlePath, fold_ascii_case};
use crate::profile::PresentationProfile;

/// A SHA-256 digest of a stored file.
///
/// The wire form is `sha256:` followed by 64 lowercase hexadecimal characters.
/// This type carries and validates that text; computing digests is the storage
/// layer's job (task B3) and must use a maintained library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Algorithm prefix of the wire form.
    pub const ALGORITHM: &'static str = "sha256";
    /// Digest length in bytes.
    pub const LEN: usize = 32;

    /// Wraps raw digest bytes.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The raw digest bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Parses `sha256:<64 lowercase hex>`.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let Some(rest) = text.strip_prefix("sha256:") else {
            return Err(Self::malformed());
        };
        let bytes = hex::decode_exact(rest, Self::LEN).ok_or_else(Self::malformed)?;
        let bytes: [u8; 32] = bytes.try_into().map_err(|_| Self::malformed())?;
        Ok(Self(bytes))
    }

    /// The digest as 64 lowercase hexadecimal characters, without a prefix.
    pub fn to_hex(&self) -> String {
        hex::encode(&self.0)
    }

    fn malformed() -> Error {
        Error::InvalidRequest(
            "digest must be sha256:<64 lowercase hexadecimal characters>".to_owned(),
        )
    }
}

impl std::fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sha256:{}", self.to_hex())
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// An approved concrete media type, for example `text/html` or `video/mp4`.
///
/// Rules: lowercase; exactly one `/`; non-empty type and subtype of at most 63
/// characters each; characters limited to ASCII alphanumerics and
/// `!#$&^_.+-`. Parameters (`; charset=...`), wildcards, uppercase, and
/// whitespace are rejected rather than normalized, so a value that reaches a
/// response header is never ambiguous. The allowlist of approvable types belongs
/// to tasks B1 and B3; this type only rejects malformed text.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MediaType(String);

impl MediaType {
    /// Parses and validates a media type.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let malformed = || {
            Error::InvalidRequest(
                "media type must be a lowercase type/subtype without parameters".to_owned(),
            )
        };
        if text.len() < 3 || text.len() > 127 {
            return Err(malformed());
        }
        let mut parts = text.split('/');
        let (Some(kind), Some(subtype), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(malformed());
        };
        if !is_media_token(kind) || !is_media_token(subtype) {
            return Err(malformed());
        }
        Ok(Self(text.to_owned()))
    }

    /// The media type as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_media_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 63
        && token.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(
                    byte,
                    b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                )
        })
}

impl std::fmt::Display for MediaType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for MediaType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for MediaType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// One committed file of an artifact version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InventoryEntry {
    /// Server-assigned identifier used by download routes.
    pub file_id: FileId,
    /// Bundle-relative path after canonical validation (task B1). Never an
    /// absolute path and never a storage key.
    pub path: String,
    /// Exact stored length in bytes.
    pub size_bytes: u64,
    /// Digest of the stored bytes.
    pub sha256: Sha256Digest,
    /// Server-approved media type.
    pub media_type: MediaType,
}

/// The complete, immutable inventory of one artifact version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactInventory {
    /// Committed files. Path and file identifier uniqueness is enforced before
    /// commit by task B1; this type rejects duplicates defensively at lookup.
    pub entries: Vec<InventoryEntry>,
}

impl ArtifactInventory {
    /// Wraps committed entries.
    pub fn new(entries: Vec<InventoryEntry>) -> Self {
        Self { entries }
    }

    /// The committed entries, in commit order.
    pub fn entries(&self) -> &[InventoryEntry] {
        &self.entries
    }

    /// Number of committed files.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the inventory has no files.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Sum of every committed file length.
    ///
    /// Saturates rather than wrapping; configured upload limits keep the value
    /// far below `u64::MAX`.
    pub fn total_bytes(&self) -> u64 {
        self.entries
            .iter()
            .fold(0u64, |total, entry| total.saturating_add(entry.size_bytes))
    }

    /// Finds one committed file by identifier.
    ///
    /// Returns [`Error::NotFound`] when no entry matches, and
    /// [`Error::Internal`] when the inventory holds duplicates, which must never
    /// have been committed.
    pub fn find_file(&self, file_id: &FileId) -> Result<&InventoryEntry, Error> {
        let mut matches = self
            .entries
            .iter()
            .filter(|entry| &entry.file_id == file_id);
        let entry = matches.next().ok_or(Error::NotFound)?;
        if matches.next().is_some() {
            return Err(Error::Internal(
                "inventory contains duplicate file identifiers".to_owned(),
            ));
        }
        Ok(entry)
    }

    /// Validates a committed inventory against the configured limits.
    ///
    /// Rules and error codes:
    ///
    /// - an empty inventory is `invalid_manifest`: a version always has files;
    /// - more than [`Limits::max_files`] entries is `limit_exceeded`;
    /// - every path must be canonical ([`BundlePath::validate`]):
    ///   `invalid_path`, or `limit_exceeded` above [`Limits::max_path_bytes`];
    /// - paths must be unique when folded to ASCII case, and file identifiers
    ///   must be unique: `invalid_manifest`. Two paths that differ only by case
    ///   name one file on a case-insensitive client filesystem;
    /// - every size must be positive (`invalid_manifest`) and at most
    ///   [`Limits::max_file_bytes`]; the total must be at most
    ///   [`Limits::max_upload_bytes`], and an overflowing sum is
    ///   `limit_exceeded` as well.
    ///
    /// Media types are not checked here; [`validate_inventory`] adds the per-kind
    /// allowlist because it needs the artifact kind.
    pub fn validate(&self, limits: &Limits) -> Result<(), Error> {
        if self.entries.is_empty() {
            return Err(Error::InvalidManifest(
                "inventory must contain at least one file".to_owned(),
            ));
        }
        if self.entries.len() > limits.max_files as usize {
            return Err(Error::LimitExceeded(format!(
                "inventory has {} files and exceeds maxFiles ({})",
                self.entries.len(),
                limits.max_files
            )));
        }
        let mut paths = BTreeSet::new();
        let mut file_ids = BTreeSet::new();
        let mut total: u64 = 0;
        for entry in &self.entries {
            let path = BundlePath::validate(&entry.path, limits)?;
            if !paths.insert(fold_ascii_case(path.as_str())) {
                return Err(Error::InvalidManifest(format!(
                    "duplicate inventory path {path}"
                )));
            }
            if !file_ids.insert(&entry.file_id) {
                return Err(Error::InvalidManifest(format!(
                    "duplicate inventory file identifier {}",
                    entry.file_id
                )));
            }
            if entry.size_bytes == 0 {
                return Err(Error::InvalidManifest(format!(
                    "inventory entry {path} declares zero bytes"
                )));
            }
            if entry.size_bytes > limits.max_file_bytes {
                return Err(Error::LimitExceeded(format!(
                    "inventory entry {path} exceeds maxFileBytes ({})",
                    limits.max_file_bytes
                )));
            }
            total = total
                .checked_add(entry.size_bytes)
                .filter(|total| *total <= limits.max_upload_bytes)
                .ok_or_else(|| {
                    Error::LimitExceeded(format!(
                        "inventory exceeds maxUploadBytes ({})",
                        limits.max_upload_bytes
                    ))
                })?;
        }
        Ok(())
    }
}

/// Media types approved for the `web` kind.
///
/// Presentation assets, plus `application/wasm`. A WebAssembly module is active
/// content, but it is never the entrypoint and runs only when a page's script
/// instantiates it, so it gains nothing a `text/javascript` file does not
/// already have.
///
/// `image/svg+xml` is an image for a page to show (`<img>`, CSS `url()`). SVG
/// can carry script and a viewer may open it as a document of its own, so the
/// public viewer serves this type with a policy that runs no script and
/// requests no subresource (`etalink-server`, `public.rs`), stricter than
/// the policy of an HTML page of the same bundle. It is never a `web`
/// entrypoint, a preview image, or a `media` file.
const WEB_MEDIA_TYPES: [&str; 14] = [
    "text/html",
    "text/css",
    "text/javascript",
    "application/json",
    "application/wasm",
    "text/plain",
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/svg+xml",
    "font/woff",
    "font/woff2",
];

/// Model weights and archives a `web` page may fetch and read itself, in
/// addition to `WEB_MEDIA_TYPES`.
///
/// These let a page run a machine-learning model in the browser: ONNX and its
/// ONNX Runtime format, GGUF, safetensors, TensorFlow Lite, NumPy arrays, and
/// zip archives (NumPy `.npz`, PyTorch, Keras, MediaPipe tasks, Python wheels).
/// PMTiles archives let a page draw a map from vector or raster tiles it reads
/// by range.
/// A browser interprets none of them. The public viewer serves each under its
/// own type with `nosniff` and as an attachment, so a link to one downloads it
/// and only a script of the same publication reads it.
///
/// Content inspection names a format from its leading bytes, and a zip archive
/// may hold any file, so a recorded type says what a file claims to be, not
/// that it is a working model. What keeps such a file inert is how it is
/// served. None is ever a `web` entrypoint, a preview image, or a `media` file.
/// Raw weight shards without a signature (TensorFlow.js and WebLLM `.bin`
/// files) stay opaque and are refused.
pub const MODEL_AND_ARCHIVE_MEDIA_TYPES: [&str; 8] = [
    "application/zip",
    "application/vnd.pmtiles",
    "application/x-onnx",
    "application/x-ort",
    "application/x-gguf",
    "application/x-safetensors",
    "application/x-tflite",
    "application/x-npy",
];

/// True for a type of [`MODEL_AND_ARCHIVE_MEDIA_TYPES`].
pub fn is_model_or_archive(media_type: &MediaType) -> bool {
    MODEL_AND_ARCHIVE_MEDIA_TYPES.contains(&media_type.as_str())
}

/// Media types approved for the `media` kind: browser-playable video, audio, and
/// raster images. No transcoding or codec fallback happens in this build.
const MEDIA_MEDIA_TYPES: [&str; 13] = [
    "video/mp4",
    "video/webm",
    "video/ogg",
    "audio/mp4",
    "audio/mpeg",
    "audio/ogg",
    "audio/wav",
    "audio/flac",
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
];

/// Media types approved for the `file` kind.
///
/// Exactly one: a `file` artifact is always served with attachment disposition,
/// so its stored media type never influences rendering. A more specific type
/// would be metadata the server cannot act on.
const FILE_MEDIA_TYPES: [&str; 1] = ["application/octet-stream"];

/// Decides whether an approved media type may be committed for an artifact kind.
///
/// The caller supplies the media type. In this build that value must come from
/// content inspection of the stored bytes (task B3), or be
/// `application/octet-stream` for [`ArtifactKind::File`]; it must never be
/// derived from a file extension, from the declared path, or from a
/// client-supplied manifest value. This module deliberately exposes no
/// extension-to-media-type mapping, and a rejected type is never widened to a
/// permitted one.
///
/// Approved values are compared literally against the per-kind allowlist;
/// parameters, wildcards, and uppercase text cannot reach this function because
/// [`MediaType`] rejects them. An unapproved type is
/// [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported).
///
/// This is the rule of the default Presentation Profile; see
/// [`approve_media_type_in_profile`] for a version that requests another one.
pub fn approve_media_type(kind: ArtifactKind, media_type: &MediaType) -> Result<(), Error> {
    approve_media_type_in_profile(kind, None, media_type)
}

/// [`approve_media_type`] for a version with an optional Presentation Profile.
///
/// A profile adds its data types ([`PresentationProfile::data_media_types`])
/// to the allowlist of its kind and removes nothing. `None` is the default
/// profile, whose rule is exactly [`approve_media_type`]. A profile requested
/// for a kind it does not name admits nothing extra; manifest validation has
/// refused that combination already.
pub fn approve_media_type_in_profile(
    kind: ArtifactKind,
    profile: Option<PresentationProfile>,
    media_type: &MediaType,
) -> Result<(), Error> {
    if let Some(profile) = profile
        && profile.kinds().contains(&kind)
        && profile.data_media_types().contains(&media_type.as_str())
    {
        return Ok(());
    }
    let allowed: &[&str] = match kind {
        ArtifactKind::Web => &WEB_MEDIA_TYPES,
        ArtifactKind::Media => &MEDIA_MEDIA_TYPES,
        ArtifactKind::File => &FILE_MEDIA_TYPES,
    };
    if allowed.contains(&media_type.as_str())
        || (kind == ArtifactKind::Web && is_model_or_archive(media_type))
    {
        return Ok(());
    }
    Err(Error::Unsupported {
        feature: match kind {
            ArtifactKind::Web => "media type outside the web-kind allowlist",
            ArtifactKind::Media => "media type outside the media-kind allowlist",
            ArtifactKind::File => {
                "media type other than application/octet-stream for kind \"file\""
            }
        },
    })
}

/// Decides whether a media type may be committed for the entrypoint file.
///
/// Stricter than [`approve_media_type`]: the `web` entrypoint is the isolated
/// page and must be `text/html`; a `media` entrypoint must be one of the
/// approved `media` types; `file` has no entrypoint at all.
pub fn approve_entrypoint_media_type(
    kind: ArtifactKind,
    media_type: &MediaType,
) -> Result<(), Error> {
    match kind {
        ArtifactKind::Web => {
            if media_type.as_str() == "text/html" {
                Ok(())
            } else {
                Err(Error::Unsupported {
                    feature: "web entrypoint media type other than text/html",
                })
            }
        }
        ArtifactKind::Media => approve_media_type(kind, media_type),
        ArtifactKind::File => Err(Error::Unsupported {
            feature: "entrypoint media type for a kind \"file\" bundle",
        }),
    }
}

/// Decides whether a media type may be committed for the link preview image.
///
/// Exactly `image/png` or `image/jpeg`; anything else is `invalid_manifest`,
/// the same way a wrong entrypoint type fails at finalize.
pub fn approve_preview_image_media_type(media_type: &MediaType) -> Result<(), Error> {
    match media_type.as_str() {
        "image/png" | "image/jpeg" => Ok(()),
        _ => Err(Error::InvalidManifest(
            "previewImage must be an image/png or image/jpeg file".to_owned(),
        )),
    }
}

/// Validates a committed inventory against the configured limits and the media
/// allowlist of its artifact kind.
///
/// Rules: at least one entry; at most [`Limits::max_files`] entries;
/// [`ArtifactInventory::validate`] (canonical paths, unique paths and file
/// identifiers, positive per-file sizes) and then the per-kind media allowlist
/// for every entry.
pub fn validate_inventory(
    kind: ArtifactKind,
    inventory: &ArtifactInventory,
    limits: &Limits,
) -> Result<(), Error> {
    validate_inventory_in_profile(kind, None, inventory, limits)
}

/// [`validate_inventory`] for a version with an optional Presentation Profile,
/// using [`approve_media_type_in_profile`] for every entry.
pub fn validate_inventory_in_profile(
    kind: ArtifactKind,
    profile: Option<PresentationProfile>,
    inventory: &ArtifactInventory,
    limits: &Limits,
) -> Result<(), Error> {
    inventory.validate(limits)?;
    for entry in inventory.entries() {
        approve_media_type_in_profile(kind, profile, &entry.media_type)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_id(last: char) -> FileId {
        FileId::parse(&format!("fl_{}", last.to_string().repeat(32))).unwrap()
    }

    fn entry(path: &str, size_bytes: u64, byte: u8, file: FileId) -> InventoryEntry {
        InventoryEntry {
            file_id: file,
            path: path.to_owned(),
            size_bytes,
            sha256: Sha256Digest::from_bytes([byte; 32]),
            media_type: MediaType::parse("text/html").unwrap(),
        }
    }

    #[test]
    fn digest_parsing_rejects_other_algorithms_and_case() {
        let hex = "ab".repeat(32);
        for candidate in [
            format!("sha512:{hex}"),
            format!("sha256:{}", hex.to_uppercase()),
            format!("sha256:{}", "ab".repeat(31)),
            format!("sha256:{}", "ab".repeat(33)),
            format!("sha256:{}", "zz".repeat(32)),
            hex.clone(),
        ] {
            assert!(
                Sha256Digest::parse(&candidate).is_err(),
                "accepted invalid digest: {candidate}"
            );
        }
    }

    #[test]
    fn media_types_accept_concrete_lowercase_types_only() {
        for accepted in ["text/html", "video/mp4", "application/pdf", "image/svg+xml"] {
            assert_eq!(MediaType::parse(accepted).unwrap().as_str(), accepted);
        }
        for rejected in [
            "text/HTML",
            "text",
            "text/",
            "/html",
            "text/html; charset=utf-8",
            "text/*",
            "text/html ",
            "te xt/html",
            "text/html/extra",
        ] {
            assert!(
                MediaType::parse(rejected).is_err(),
                "accepted invalid media type: {rejected}"
            );
        }
    }

    #[test]
    fn inventory_lookup_fails_closed() {
        let inventory = ArtifactInventory::new(vec![entry("index.html", 10, 0x01, file_id('a'))]);
        assert_eq!(
            inventory.find_file(&file_id('b')).unwrap_err().code(),
            crate::ErrorCode::NotFound
        );

        let duplicated = ArtifactInventory::new(vec![
            entry("index.html", 10, 0x01, file_id('a')),
            entry("other.html", 11, 0x02, file_id('a')),
        ]);
        assert_eq!(
            duplicated.find_file(&file_id('a')).unwrap_err().code(),
            crate::ErrorCode::Internal
        );
    }

    fn limits() -> Limits {
        Limits::conservative_defaults()
    }

    fn media(text: &str) -> MediaType {
        MediaType::parse(text).unwrap()
    }

    fn with_media(mut entry: InventoryEntry, media_type: &str) -> InventoryEntry {
        entry.media_type = media(media_type);
        entry
    }

    #[test]
    fn media_allowlist_is_per_kind_and_closed() {
        for (kind, accepted) in [
            (ArtifactKind::Web, "text/html"),
            (ArtifactKind::Web, "image/png"),
            (ArtifactKind::Web, "font/woff2"),
            (ArtifactKind::Web, "application/wasm"),
            (ArtifactKind::Web, "image/svg+xml"),
            (ArtifactKind::Web, "application/zip"),
            (ArtifactKind::Web, "application/x-onnx"),
            (ArtifactKind::Web, "application/x-gguf"),
            (ArtifactKind::Media, "video/mp4"),
            (ArtifactKind::Media, "audio/mpeg"),
            (ArtifactKind::Media, "image/webp"),
            (ArtifactKind::File, "application/octet-stream"),
        ] {
            approve_media_type(kind, &media(accepted))
                .unwrap_or_else(|error| panic!("{kind:?} rejected {accepted}: {error}"));
        }
        for (kind, rejected) in [
            (ArtifactKind::Web, "application/octet-stream"),
            (ArtifactKind::Web, "application/xml"),
            (ArtifactKind::Web, "application/pdf"),
            (ArtifactKind::Web, "video/mp4"),
            (ArtifactKind::Media, "text/html"),
            (ArtifactKind::Media, "image/svg+xml"),
            (ArtifactKind::Media, "application/wasm"),
            (ArtifactKind::File, "text/html"),
            (ArtifactKind::File, "application/wasm"),
            (ArtifactKind::Web, "application/x-unknown-model"),
            (ArtifactKind::File, "image/svg+xml"),
            (ArtifactKind::File, "application/pdf"),
            (ArtifactKind::File, "text/plain"),
        ] {
            let error = approve_media_type(kind, &media(rejected)).unwrap_err();
            assert_eq!(
                error.code(),
                crate::ErrorCode::Unsupported,
                "{kind:?} accepted {rejected}"
            );
        }
    }

    #[test]
    fn model_and_archive_types_are_web_files_only() {
        for text in MODEL_AND_ARCHIVE_MEDIA_TYPES {
            let media_type = media(text);
            approve_media_type(ArtifactKind::Web, &media_type)
                .unwrap_or_else(|error| panic!("web rejected {text}: {error}"));
            for kind in [ArtifactKind::Media, ArtifactKind::File] {
                assert!(
                    approve_media_type(kind, &media_type).is_err(),
                    "{kind:?} {text}"
                );
                assert!(approve_entrypoint_media_type(kind, &media_type).is_err());
            }
            assert!(approve_entrypoint_media_type(ArtifactKind::Web, &media_type).is_err());
            assert!(approve_preview_image_media_type(&media_type).is_err());
            assert!(is_model_or_archive(&media_type));
        }
        assert!(!is_model_or_archive(&media("application/octet-stream")));
        assert!(!is_model_or_archive(&media("application/wasm")));
    }

    #[test]
    fn entrypoint_media_types_are_stricter_than_file_media_types() {
        approve_entrypoint_media_type(ArtifactKind::Web, &media("text/html")).unwrap();
        approve_entrypoint_media_type(ArtifactKind::Media, &media("video/mp4")).unwrap();
        for (kind, rejected) in [
            (ArtifactKind::Web, "image/png"),
            (ArtifactKind::Web, "text/css"),
            (ArtifactKind::Media, "text/html"),
            (ArtifactKind::File, "application/octet-stream"),
        ] {
            assert_eq!(
                approve_entrypoint_media_type(kind, &media(rejected))
                    .unwrap_err()
                    .code(),
                crate::ErrorCode::Unsupported,
                "{kind:?} accepted entrypoint {rejected}"
            );
        }
    }

    #[test]
    fn inventory_validation_is_closed_on_shape_and_limits() {
        let limits = limits();
        let ok = ArtifactInventory::new(vec![
            entry("index.html", 10, 0x01, file_id('a')),
            entry("assets/app.js", 32, 0x02, file_id('b')),
        ]);
        ok.validate(&limits).unwrap();

        let empty = ArtifactInventory::new(Vec::new());
        assert_eq!(
            empty.validate(&limits).unwrap_err().code(),
            crate::ErrorCode::InvalidManifest
        );

        let duplicate_path = ArtifactInventory::new(vec![
            entry("index.html", 10, 0x01, file_id('a')),
            entry("INDEX.HTML", 11, 0x02, file_id('b')),
        ]);
        assert_eq!(
            duplicate_path.validate(&limits).unwrap_err().code(),
            crate::ErrorCode::InvalidManifest
        );

        let duplicate_id = ArtifactInventory::new(vec![
            entry("index.html", 10, 0x01, file_id('a')),
            entry("other.html", 11, 0x02, file_id('a')),
        ]);
        assert_eq!(
            duplicate_id.validate(&limits).unwrap_err().code(),
            crate::ErrorCode::InvalidManifest
        );

        let traversal =
            ArtifactInventory::new(vec![entry("../index.html", 10, 0x01, file_id('a'))]);
        assert_eq!(
            traversal.validate(&limits).unwrap_err().code(),
            crate::ErrorCode::InvalidPath
        );

        let zero = ArtifactInventory::new(vec![entry("index.html", 0, 0x01, file_id('a'))]);
        assert_eq!(
            zero.validate(&limits).unwrap_err().code(),
            crate::ErrorCode::InvalidManifest
        );

        let small = Limits {
            max_files: 1,
            max_file_bytes: 100,
            max_upload_bytes: 150,
            ..limits
        };
        assert_eq!(
            ok.validate(&small).unwrap_err().code(),
            crate::ErrorCode::LimitExceeded,
            "file count above maxFiles"
        );

        let per_file = Limits {
            max_file_bytes: 9,
            max_upload_bytes: 1000,
            ..limits
        };
        assert_eq!(
            ArtifactInventory::new(vec![entry("index.html", 10, 0x01, file_id('a'))])
                .validate(&per_file)
                .unwrap_err()
                .code(),
            crate::ErrorCode::LimitExceeded
        );

        let total = Limits {
            max_file_bytes: 100,
            max_upload_bytes: 41,
            ..limits
        };
        assert_eq!(
            ok.validate(&total).unwrap_err().code(),
            crate::ErrorCode::LimitExceeded
        );

        let huge = Limits {
            max_file_bytes: u64::MAX,
            max_upload_bytes: u64::MAX,
            ..limits
        };
        let overflow = ArtifactInventory::new(vec![
            entry("a.bin", u64::MAX, 0x01, file_id('a')),
            entry("b.bin", u64::MAX, 0x02, file_id('b')),
        ]);
        assert_eq!(
            overflow.validate(&huge).unwrap_err().code(),
            crate::ErrorCode::LimitExceeded
        );
    }

    #[test]
    fn inventory_media_types_are_approved_without_extension_guessing() {
        let limits = limits();
        let plausible_path_wrong_type = ArtifactInventory::new(vec![with_media(
            entry("index.html", 10, 0x01, file_id('a')),
            "application/octet-stream",
        )]);
        let error =
            validate_inventory(ArtifactKind::Web, &plausible_path_wrong_type, &limits).unwrap_err();
        assert_eq!(error.code(), crate::ErrorCode::Unsupported, "{error}");

        let web = ArtifactInventory::new(vec![
            with_media(entry("index.html", 10, 0x01, file_id('a')), "text/html"),
            with_media(
                entry("assets/app.js", 32, 0x02, file_id('b')),
                "text/javascript",
            ),
        ]);
        validate_inventory(ArtifactKind::Web, &web, &limits).unwrap();

        let html_as_file = ArtifactInventory::new(vec![with_media(
            entry("index.html", 10, 0x01, file_id('a')),
            "text/html",
        )]);
        assert_eq!(
            validate_inventory(ArtifactKind::File, &html_as_file, &limits)
                .unwrap_err()
                .code(),
            crate::ErrorCode::Unsupported
        );
    }
}
