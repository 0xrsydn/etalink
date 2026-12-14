//! Manifest sourcing, generation, and client-side validation.
//!
//! Every publish validates the manifest and the declared file set with
//! `etalink-core`'s validation functions *before* the first request, so a
//! bundle the server would refuse is reported without a network round trip and
//! without streaming a single byte.
//!
//! A manifest is taken from, in order:
//!
//! 1. `--manifest PATH`;
//! 2. `artifact.json` in the root of a directory selection;
//! 3. a manifest generated for a single-file selection, using `--title` (which
//!    defaults to the file name), `--kind` (which defaults to the kind implied
//!    by the file extension), and the optional `--description` and
//!    `--preview-image`;
//! 4. a manifest generated for a directory selection without `artifact.json`:
//!    `--kind` defaults to `web` when the root holds `index.html` and to `file`
//!    otherwise, a `web` bundle uses `index.html` as its entrypoint, and
//!    `--title` defaults to the directory name. A `media` directory still needs
//!    `artifact.json`, because no single file is its obvious entrypoint.
//!
//! `--description` and `--preview-image` follow `--title` exactly: they set the
//! generated manifest and are refused next to a supplied manifest.
//!
//! A generated manifest is serialized and then validated through
//! [`validate_manifest_document`], the same path a supplied document takes, so
//! the two cannot diverge. The client never sends a media type: media types are
//! inspected and approved server-side from the stored bytes, and inventing one
//! here could only hide a mismatch.

use std::io::Read;
use std::path::{Path, PathBuf};

use etalink_core::{
    ArtifactKind, ArtifactManifest, DeclaredFile, Error, Limits, MANIFEST_SCHEMA_VERSION,
    parse_kind, validate_bundle, validate_manifest_document,
};

use crate::diagnostics::{Diagnostics, sanitize_text};
use crate::failure::{CliError, CliResult};
use crate::safe_fs;
use crate::selection::{InputPolicy, Selection, admit};
use etalink_core::PresentationProfile;

/// Where the manifest comes from.
#[derive(Debug, Clone)]
pub enum ManifestChoice {
    /// `--manifest PATH`.
    Explicit(PathBuf),
    /// Generate one for a single-file or directory selection.
    Generated {
        /// `--title`, defaulting to the file name.
        title: Option<String>,
        /// `--kind`, defaulting to the kind implied by the file extension.
        kind: Option<String>,
        /// `--description`; absent by default.
        description: Option<String>,
        /// `--preview-image`, a bundle-relative path; absent by default.
        preview_image: Option<String>,
        /// `--mode`; absent means [`MODE_VARIABLE`], else `sandboxed`.
        mode: Option<String>,
    },
}

/// A manifest and declared file set that passed client-side validation.
#[derive(Debug, Clone)]
pub struct PreparedBundle {
    /// Validated manifest.
    pub manifest: ArtifactManifest,
    /// Declared files in the same order as [`Selection::files`].
    pub declared: Vec<DeclaredFile>,
}

/// Maps `publish` arguments onto a manifest choice.
///
/// `--manifest` and the generation flags are mutually exclusive: silently
/// ignoring `--title` next to a supplied document would publish a title the
/// operator did not ask for.
pub fn choose(args: &crate::cli::PublishArgs) -> CliResult<ManifestChoice> {
    choose_from(&args.manifest_args())
}

/// The manifest flags shared by `publish` and `check`.
#[derive(Debug, Clone, Default)]
pub struct ManifestArgs {
    /// `--manifest`.
    pub manifest: Option<PathBuf>,
    /// `--title`.
    pub title: Option<String>,
    /// `--kind`.
    pub kind: Option<String>,
    /// `--description`.
    pub description: Option<String>,
    /// `--preview-image`.
    pub preview_image: Option<String>,
    /// `--mode`.
    pub mode: Option<String>,
}

/// The variable that sets the mode of a generated manifest when `--mode` is
/// absent. It never changes a supplied manifest.
pub const MODE_VARIABLE: &str = "ETALINK_MODE";

/// The Presentation Profile a mode name selects for a generated manifest.
///
/// `sandboxed` is the default profile (no `presentationProfile`); `direct` is
/// `direct-v1`. `flag` is `--mode` and wins over `variable`: the value of
/// [`MODE_VARIABLE`] and the name it was read from, which is that name or the
/// one from before the rename. An unknown name is refused, never read as the
/// default: a typo must not publish a site in a mode the operator did not
/// choose.
pub fn mode_profile(
    flag: Option<&str>,
    variable: Option<(&str, &str)>,
) -> CliResult<Option<PresentationProfile>> {
    let (name, source) = match (flag, variable) {
        (Some(name), _) => (name, "--mode"),
        (None, Some((name, variable))) if !name.is_empty() => (name, variable),
        _ => return Ok(None),
    };
    match name {
        "sandboxed" => Ok(None),
        "direct" => Ok(Some(PresentationProfile::DirectV1)),
        _ => Err(CliError::local(Error::InvalidRequest(format!(
            "{source} must be \"sandboxed\" or \"direct\""
        )))),
    }
}

/// [`mode_profile`] with the variable read from the environment.
fn generated_profile(flag: Option<&str>) -> CliResult<Option<PresentationProfile>> {
    let variable =
        etalink_core::legacy::variable_with(MODE_VARIABLE, &|name| std::env::var(name).ok());
    mode_profile(
        flag,
        variable
            .as_ref()
            .map(|(value, name)| (value.as_str(), name.as_str())),
    )
}

/// [`choose`] for any command that takes the manifest flags.
pub fn choose_from(args: &ManifestArgs) -> CliResult<ManifestChoice> {
    match &args.manifest {
        Some(path) => {
            if args.title.is_some() {
                return Err(CliError::local(Error::InvalidRequest(
                    "--title applies only to a generated manifest; edit the manifest named by \
                     --manifest instead"
                        .to_owned(),
                )));
            }
            if args.kind.is_some() {
                return Err(CliError::local(Error::InvalidRequest(
                    "--kind applies only to a generated manifest; edit the manifest named by \
                     --manifest instead"
                        .to_owned(),
                )));
            }
            if args.mode.is_some() {
                return Err(CliError::local(Error::InvalidRequest(
                    "--mode applies only to a generated manifest; set presentationProfile in \
                     the manifest named by --manifest instead"
                        .to_owned(),
                )));
            }
            for (flag, present) in [
                ("--description", args.description.is_some()),
                ("--preview-image", args.preview_image.is_some()),
            ] {
                if present {
                    return Err(CliError::local(Error::InvalidRequest(format!(
                        "{flag} applies only to a generated manifest; edit the manifest named \
                         by --manifest instead"
                    ))));
                }
            }
            Ok(ManifestChoice::Explicit(path.clone()))
        }
        None => Ok(ManifestChoice::Generated {
            title: args.title.clone(),
            kind: args.kind.clone(),
            description: args.description.clone(),
            preview_image: args.preview_image.clone(),
            mode: args.mode.clone(),
        }),
    }
}

/// Resolves, validates, and prepares the bundle for upload.
///
/// `policy` is applied to the manifest document as to every selected file.
pub fn prepare(
    selection: &Selection,
    choice: &ManifestChoice,
    limits: &Limits,
    policy: Option<&dyn InputPolicy>,
    diagnostics: Diagnostics,
) -> CliResult<PreparedBundle> {
    let manifest = match choice {
        ManifestChoice::Explicit(path) => {
            if selection.manifest_path.is_some() {
                diagnostics.note(
                    "artifact.json in the selected root is ignored because --manifest was given",
                );
            }
            reject_generation_flags(choice, "the manifest named by --manifest")?;
            load_document(path, limits, policy, diagnostics)?
        }
        ManifestChoice::Generated { .. } => match &selection.manifest_path {
            Some(path) => {
                diagnostics.note("using artifact.json from the selected root as the manifest");
                reject_generation_flags(choice, "the manifest from artifact.json")?;
                load_document(path, limits, policy, diagnostics)?
            }
            None => match &selection.root {
                Some(root) => generate_for_directory(selection, root, choice, limits)?,
                None => generate(selection, choice, limits)?,
            },
        },
    };
    let declared: Vec<DeclaredFile> = selection
        .files
        .iter()
        .map(|file| DeclaredFile {
            path: file.bundle_path.as_str().to_owned(),
            size_bytes: file.size_bytes,
        })
        .collect();
    validate_bundle(&manifest, &declared, limits)?;
    check_preview_image(selection, &manifest, diagnostics)?;
    Ok(PreparedBundle { manifest, declared })
}

/// Refuses `--title`/`--kind` when a supplied manifest is used, instead of
/// silently ignoring them.
fn reject_generation_flags(choice: &ManifestChoice, manifest: &str) -> CliResult<()> {
    let ManifestChoice::Generated {
        title,
        kind,
        description,
        preview_image,
        mode,
    } = choice
    else {
        return Ok(());
    };
    if mode.is_some() {
        return Err(CliError::local(Error::InvalidRequest(format!(
            "--mode applies only to a generated manifest; set presentationProfile in {manifest} \
             instead"
        ))));
    }
    if title.is_some() {
        return Err(CliError::local(Error::InvalidRequest(format!(
            "--title applies only to a generated manifest; edit {manifest} instead"
        ))));
    }
    if kind.is_some() {
        return Err(CliError::local(Error::InvalidRequest(format!(
            "--kind applies only to a generated manifest; edit {manifest} instead"
        ))));
    }
    if description.is_some() {
        return Err(CliError::local(Error::InvalidRequest(format!(
            "--description applies only to a generated manifest; edit {manifest} instead"
        ))));
    }
    if preview_image.is_some() {
        return Err(CliError::local(Error::InvalidRequest(format!(
            "--preview-image applies only to a generated manifest; edit {manifest} instead"
        ))));
    }
    Ok(())
}

/// Reads and validates one manifest document.
fn load_document(
    path: &Path,
    limits: &Limits,
    policy: Option<&dyn InputPolicy>,
    diagnostics: Diagnostics,
) -> CliResult<ArtifactManifest> {
    let (file, metadata) = safe_fs::open_regular(path, diagnostics)?;
    admit(policy, path, &metadata, diagnostics)?;
    if metadata.len() > limits.max_manifest_bytes {
        return Err(CliError::local(Error::LimitExceeded(format!(
            "the manifest exceeds maxManifestBytes ({} bytes)",
            limits.max_manifest_bytes
        ))));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limits.max_manifest_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            CliError::local(Error::InvalidManifest(format!(
                "the manifest could not be read: {}{}",
                sanitize_text(&error.to_string()),
                diagnostics.path_suffix(path)
            )))
        })?;
    validate_manifest_document(&bytes, limits).map_err(CliError::local)
}

/// Generates and validates a manifest for a single-file selection.
fn generate(
    selection: &Selection,
    choice: &ManifestChoice,
    limits: &Limits,
) -> CliResult<ArtifactManifest> {
    let ManifestChoice::Generated {
        title,
        kind,
        description,
        preview_image,
        mode,
    } = choice
    else {
        return Err(CliError::local(Error::Internal(
            "manifest generation requires a generated manifest choice".to_owned(),
        )));
    };
    let presentation_profile = generated_profile(mode.as_deref())?;
    let [file] = selection.files.as_slice() else {
        return Err(CliError::local(Error::InvalidManifest(
            "a generated manifest describes exactly one file".to_owned(),
        )));
    };
    let name = file.bundle_path.as_str().to_owned();
    let kind = match kind.as_deref() {
        Some(text) => parse_kind(text)?,
        None => infer_kind(&name),
    };
    let entrypoint = match kind {
        ArtifactKind::File => None,
        ArtifactKind::Web | ArtifactKind::Media => Some(name.clone()),
    };
    let manifest = ArtifactManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        title: title.clone().unwrap_or(name),
        kind,
        entrypoint,
        description: description.clone(),
        preview_image: preview_image.clone(),
        presentation_profile,
    };
    // Serialize and validate through the same document path a supplied
    // manifest takes, so the two cannot disagree.
    let bytes = serde_json::to_vec(&manifest).map_err(|error| {
        CliError::local(Error::Internal(format!(
            "the generated manifest could not be serialized: {error}"
        )))
    })?;
    validate_manifest_document(&bytes, limits).map_err(CliError::local)
}

/// The largest preview image that earns no note: some platforms ignore larger
/// link preview images.
const PREVIEW_IMAGE_NOTE_BYTES: u64 = 1024 * 1024;

/// The PNG file signature.
const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

/// The JPEG start-of-image marker followed by the first marker prefix.
const JPEG_SIGNATURE: [u8; 3] = [0xFF, 0xD8, 0xFF];

/// True when `prefix` begins with the PNG signature or the JPEG SOI marker.
fn has_image_signature(prefix: &[u8]) -> bool {
    prefix.starts_with(&PNG_SIGNATURE) || prefix.starts_with(&JPEG_SIGNATURE)
}

/// Checks the preview image the manifest names, before any request.
///
/// `etalink-core` has already confirmed the path is canonical, belongs to the
/// declared file set, and is not used with kind `file`. This adds the one check
/// only the client can make cheaply: the first bytes of the local file, read
/// through the same pinned, non-following open as the upload, must be a PNG or
/// JPEG signature. The server still inspects the committed content.
fn check_preview_image(
    selection: &Selection,
    manifest: &ArtifactManifest,
    diagnostics: Diagnostics,
) -> CliResult<()> {
    let Some(preview_image) = &manifest.preview_image else {
        return Ok(());
    };
    let selected = selection
        .files
        .iter()
        .find(|file| file.bundle_path.as_str() == preview_image)
        .ok_or_else(|| {
            CliError::local(Error::InvalidManifest(
                "previewImage is not one of the selected files".to_owned(),
            ))
        })?;
    let prefix = selected.read_prefix(PNG_SIGNATURE.len(), diagnostics)?;
    if !has_image_signature(&prefix) {
        return Err(CliError::local(Error::InvalidManifest(
            "previewImage must be a PNG or JPEG file; its content does not start with a PNG \
             signature or a JPEG marker"
                .to_owned(),
        )));
    }
    if selected.size_bytes > PREVIEW_IMAGE_NOTE_BYTES {
        diagnostics.note(
            "the preview image is larger than 1 MiB; some platforms ignore large link preview \
             images",
        );
    }
    Ok(())
}

/// The entrypoint a generated `web` directory manifest uses.
const DIRECTORY_INDEX: &str = "index.html";

/// Generates and validates a manifest for a directory without `artifact.json`.
fn generate_for_directory(
    selection: &Selection,
    root: &Path,
    choice: &ManifestChoice,
    limits: &Limits,
) -> CliResult<ArtifactManifest> {
    let ManifestChoice::Generated {
        title,
        kind,
        description,
        preview_image,
        mode,
    } = choice
    else {
        return Err(CliError::local(Error::Internal(
            "manifest generation requires a generated manifest choice".to_owned(),
        )));
    };
    let presentation_profile = generated_profile(mode.as_deref())?;
    let has_index = selection
        .files
        .iter()
        .any(|file| file.bundle_path.as_str() == DIRECTORY_INDEX);
    let kind = match kind.as_deref() {
        Some(text) => parse_kind(text)?,
        None if has_index => ArtifactKind::Web,
        None => ArtifactKind::File,
    };
    let entrypoint = match kind {
        ArtifactKind::File => None,
        ArtifactKind::Web if has_index => Some(DIRECTORY_INDEX.to_owned()),
        ArtifactKind::Web => {
            return Err(CliError::local(Error::InvalidManifest(
                "a web directory needs index.html in its root, or artifact.json naming the \
                 entrypoint"
                    .to_owned(),
            )));
        }
        ArtifactKind::Media => {
            return Err(CliError::local(Error::InvalidManifest(
                "a media directory needs artifact.json naming the entrypoint; publish a single \
                 media file directly instead"
                    .to_owned(),
            )));
        }
    };
    let title = match title {
        Some(title) => title.clone(),
        None => root
            .file_name()
            .map(|name| sanitize_text(&name.to_string_lossy()))
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "artifact".to_owned()),
    };
    let manifest = ArtifactManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        title,
        kind,
        entrypoint,
        description: description.clone(),
        preview_image: preview_image.clone(),
        presentation_profile,
    };
    let bytes = serde_json::to_vec(&manifest).map_err(|error| {
        CliError::local(Error::Internal(format!(
            "the generated manifest could not be serialized: {error}"
        )))
    })?;
    validate_manifest_document(&bytes, limits).map_err(CliError::local)
}

/// The kind implied by a file extension.
///
/// Extensions only select a presentation profile; the server inspects the
/// content and approves the media type. Everything unrecognized becomes
/// [`ArtifactKind::File`], which is served as an attachment.
fn infer_kind(name: &str) -> ArtifactKind {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "html" | "htm" => ArtifactKind::Web,
        "mp4" | "webm" | "ogg" | "ogv" | "mp3" | "m4a" | "wav" | "flac" | "png" | "jpg"
        | "jpeg" | "gif" | "webp" | "avif" => ArtifactKind::Media,
        _ => ArtifactKind::File,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::{SelectionOptions, select};

    fn diagnostics() -> Diagnostics {
        Diagnostics::new(false, false)
    }

    fn limits() -> Limits {
        Limits::conservative_defaults()
    }

    fn file(name: &str, bytes: &[u8]) -> (tempfile::TempDir, Selection) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let options = SelectionOptions {
            directory: false,
            allow_repository_layout: false,
            policy: None,
        };
        let selection = select(&path, &options, &limits(), diagnostics()).unwrap();
        (directory, selection)
    }

    fn generated(title: Option<&str>, kind: Option<&str>) -> ManifestChoice {
        ManifestChoice::Generated {
            title: title.map(str::to_owned),
            kind: kind.map(str::to_owned),
            description: None,
            preview_image: None,
            mode: None,
        }
    }

    #[test]
    fn a_media_file_generates_a_media_manifest_and_other_files_are_attachments() {
        let (_directory, selection) = file("clip.mp4", b"not really a video");
        let prepared = prepare(
            &selection,
            &generated(Some("Clip"), None),
            &limits(),
            None,
            diagnostics(),
        )
        .unwrap();
        assert_eq!(prepared.manifest.kind, ArtifactKind::Media);
        assert_eq!(prepared.manifest.title, "Clip");
        assert_eq!(prepared.manifest.entrypoint.as_deref(), Some("clip.mp4"));

        let (_directory, selection) = file("notes.txt", b"text");
        let prepared = prepare(
            &selection,
            &generated(None, Some("file")),
            &limits(),
            None,
            diagnostics(),
        )
        .unwrap();
        assert_eq!(prepared.manifest.kind, ArtifactKind::File);
        assert_eq!(prepared.manifest.entrypoint, None);
    }

    #[test]
    fn an_oversized_manifest_is_refused_by_the_configured_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("artifact.json");
        let mut document = String::from(r#"{"schemaVersion":1,"title":""#);
        document.push_str(&"t".repeat(4096));
        document.push_str(r#"","kind":"file"}"#);
        std::fs::write(&path, document).unwrap();
        let limits = Limits {
            max_manifest_bytes: 128,
            ..limits()
        };
        let (_dir, selection) = file("report.bin", b"bytes");
        let error = prepare(
            &selection,
            &ManifestChoice::Explicit(path),
            &limits,
            None,
            diagnostics(),
        )
        .unwrap_err();
        assert_eq!(error.code(), etalink_core::ErrorCode::LimitExceeded);
    }

    #[test]
    fn only_png_and_jpeg_prefixes_pass_the_signature_check() {
        assert!(has_image_signature(&PNG_SIGNATURE));
        assert!(has_image_signature(&[0xFF, 0xD8, 0xFF]));
        assert!(has_image_signature(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10]));
        for rejected in [
            &b""[..],
            &[0xFF, 0xD8],
            &[0x89, b'P', b'N', b'G'],
            b"GIF89a",
            b"<svg xmlns=",
            b"<html>",
            b"RIFF....WEBP",
        ] {
            assert!(!has_image_signature(rejected), "{rejected:?}");
        }
    }

    #[test]
    fn a_preview_image_flag_is_checked_through_the_generated_path() {
        let (_directory, selection) = file("pic.png", &PNG_SIGNATURE);
        let choice = ManifestChoice::Generated {
            title: None,
            kind: None,
            description: Some("d".to_owned()),
            preview_image: Some("pic.png".to_owned()),
            mode: None,
        };
        let prepared = prepare(&selection, &choice, &limits(), None, diagnostics()).unwrap();
        assert_eq!(prepared.manifest.preview_image.as_deref(), Some("pic.png"));
        assert_eq!(prepared.manifest.description.as_deref(), Some("d"));

        let (_directory, selection) = file("pic.png", b"GIF89a");
        let error = prepare(&selection, &choice, &limits(), None, diagnostics()).unwrap_err();
        assert_eq!(error.code(), etalink_core::ErrorCode::InvalidManifest);
    }

    #[test]
    fn kinds_are_inferred_from_extensions_only() {
        assert_eq!(infer_kind("index.html"), ArtifactKind::Web);
        assert_eq!(infer_kind("index.HTM"), ArtifactKind::Web);
        assert_eq!(infer_kind("clip.MP4"), ArtifactKind::Media);
        assert_eq!(infer_kind("photo.jpeg"), ArtifactKind::Media);
        assert_eq!(infer_kind("notes.txt"), ArtifactKind::File);
        assert_eq!(infer_kind("no-extension"), ArtifactKind::File);
    }
}
