//! Whole-bundle validation for `POST /v1/uploads` (task B1).
//!
//! This module is the single validation entry point a request decoder must use.
//! It joins the pieces: the manifest document ([`validate_manifest_document`]),
//! the canonical path rules ([`crate::paths`]), and the manifest/file-set
//! relationship. Nothing here touches storage, metadata, or credentials, and
//! nothing here makes a client's local file selection safe: symlinks, special
//! files, and path-swap races between validation and reading belong to task C2
//! and are not solved by validating the declared bundle.
//!
//! ## Error codes
//!
//! | Situation | Code |
//! | --- | --- |
//! | body is not a JSON object, has an unknown member, or a member of the wrong type | `invalid_request` |
//! | a declared `sizeBytes` is negative or not an integer | `invalid_request` |
//! | unknown manifest member, missing required member, `schemaVersion` mismatch | `invalid_manifest` |
//! | `kind` outside `web`/`media`/`file` | `unsupported` |
//! | empty or control-bearing title, missing or forbidden entrypoint, empty file set, zero declared size, duplicate declared path, entrypoint outside the declared set | `invalid_manifest` |
//! | path fails the canonical rules, including the reserved namespace | `invalid_path` |
//! | manifest bytes, path bytes, entrypoint bytes, title characters, file count, per-file size, or total size exceed a configured limit | `limit_exceeded` |
//! | media type outside the per-kind allowlist (later, via [`crate::inventory`]) | `unsupported` |
//!
//! Unknown members of the request envelope are `invalid_request` per
//! `docs/API_CONTRACT.md` section 1; unknown members *inside* the manifest
//! document are `invalid_manifest`, so a future policy-affecting manifest key
//! cannot be accepted by an older server.
//!
//! ## Boundary
//!
//! Successful validation means the declared description is internally
//! consistent and inside the configured limits. It is not a security proof: the
//! bytes are still untrusted until streaming verifies the exact length and the
//! server-side digest (tasks B3 and C1), and the media allowlist is only as good
//! as the content inspection that feeds it.

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::dto::DeclaredFile;
use crate::error::Error;
use crate::ids::ArtifactId;
use crate::limits::Limits;
use crate::manifest::{ArtifactManifest, validate_manifest_document};
use crate::paths::{BundlePath, fold_ascii_case, sanitize_text};

/// One declared file that passed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedFile {
    path: BundlePath,
    size_bytes: u64,
}

impl ValidatedFile {
    /// Canonical bundle-relative path.
    pub fn path(&self) -> &BundlePath {
        &self.path
    }

    /// Exact declared length. Positive and within `maxFileBytes`.
    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }
}

/// A manifest and file set that passed bundle validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedBundle {
    target_artifact: Option<ArtifactId>,
    manifest: ArtifactManifest,
    files: Vec<ValidatedFile>,
    total_bytes: u64,
}

impl ValidatedBundle {
    /// The existing artifact the request adds a version to, when it names one.
    pub fn target_artifact(&self) -> Option<&ArtifactId> {
        self.target_artifact.as_ref()
    }

    /// The validated manifest; its entrypoint names one of [`Self::files`].
    pub fn manifest(&self) -> &ArtifactManifest {
        &self.manifest
    }

    /// Validated declared files, in declaration order.
    pub fn files(&self) -> &[ValidatedFile] {
        &self.files
    }

    /// Sum of the declared sizes; at most `maxUploadBytes`.
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
}

/// Validates a decoded manifest together with its declared file set.
///
/// Use this when the caller already decoded the request. A request decoder that
/// has only bytes must use [`validate_upload_request`] instead, because a
/// decoded [`ArtifactManifest`] has already accepted or rejected `kind` and can
/// no longer report an unsupported kind.
pub fn validate_bundle(
    manifest: &ArtifactManifest,
    files: &[DeclaredFile],
    limits: &Limits,
) -> Result<ValidatedBundle, Error> {
    manifest.validate_shape(limits)?;
    if files.is_empty() {
        return Err(Error::InvalidManifest(
            "bundle must declare at least one file".to_owned(),
        ));
    }
    if files.len() > limits.max_files as usize {
        return Err(Error::LimitExceeded(format!(
            "bundle declares {} files and exceeds maxFiles ({})",
            files.len(),
            limits.max_files
        )));
    }
    let mut validated = Vec::with_capacity(files.len());
    let mut seen_paths = BTreeSet::new();
    let mut total_bytes: u64 = 0;
    for file in files {
        let path = BundlePath::validate(&file.path, limits)?;
        if !seen_paths.insert(fold_ascii_case(path.as_str())) {
            return Err(Error::InvalidManifest(format!(
                "duplicate declared path {path}"
            )));
        }
        if file.size_bytes == 0 {
            return Err(Error::InvalidManifest(format!(
                "declared file {path} has no bytes; declared sizes must be exact and positive"
            )));
        }
        if file.size_bytes > limits.max_file_bytes {
            return Err(Error::LimitExceeded(format!(
                "declared file {path} exceeds maxFileBytes ({})",
                limits.max_file_bytes
            )));
        }
        total_bytes = total_bytes
            .checked_add(file.size_bytes)
            .filter(|total| *total <= limits.max_upload_bytes)
            .ok_or_else(|| {
                Error::LimitExceeded(format!(
                    "declared total exceeds maxUploadBytes ({})",
                    limits.max_upload_bytes
                ))
            })?;
        validated.push(ValidatedFile {
            path,
            size_bytes: file.size_bytes,
        });
    }
    if let Some(entrypoint) = &manifest.entrypoint
        && !validated
            .iter()
            .any(|file| file.path.as_str() == entrypoint)
    {
        return Err(Error::InvalidManifest(format!(
            "entrypoint {entrypoint} is not one of the declared files"
        )));
    }
    if let Some(preview_image) = &manifest.preview_image
        && !validated
            .iter()
            .any(|file| file.path.as_str() == preview_image)
    {
        return Err(Error::InvalidManifest(format!(
            "previewImage {preview_image} is not one of the declared files"
        )));
    }
    Ok(ValidatedBundle {
        target_artifact: None,
        manifest: manifest.clone(),
        files: validated,
        total_bytes,
    })
}

/// Validates a raw `POST /v1/uploads` request body.
///
/// The body is `{"manifest": {...}, "files": [{"path": ..., "sizeBytes": ...}]}`
/// (`docs/API_CONTRACT.md` section 5.1). The `manifest` member is validated as
/// the document it is, so `maxManifestBytes` applies to its exact bytes and an
/// unsupported `kind` is reported as `unsupported`. The `files` members are
/// decoded strictly: an unknown member, a missing member, a string or fractional
/// size, and a negative size are `invalid_request`; the remaining checks are the
/// ones [`validate_bundle`] documents.
pub fn validate_upload_request(body: &[u8], limits: &Limits) -> Result<ValidatedBundle, Error> {
    let raw: RawUploadRequest<'_> = serde_json::from_slice(body).map_err(|error| {
        Error::InvalidRequest(format!(
            "request body failed to decode: {}",
            sanitize_text(&error.to_string())
        ))
    })?;
    let manifest = validate_manifest_document(raw.manifest.get().as_bytes(), limits)?;
    let mut bundle = validate_bundle(&manifest, &raw.files, limits)?;
    bundle.target_artifact = raw.artifact_id;
    Ok(bundle)
}

/// Request envelope; unknown members are rejected.
///
/// The manifest member is kept as raw JSON so that the document size bound and
/// the manifest validation apply to the bytes the client actually sent.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawUploadRequest<'a> {
    #[serde(default)]
    artifact_id: Option<ArtifactId>,
    #[serde(borrow)]
    manifest: &'a RawValue,
    files: Vec<DeclaredFile>,
}
