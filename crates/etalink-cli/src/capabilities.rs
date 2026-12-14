//! `capabilities`, and the profile negotiation `publish` runs before it
//! reserves anything.
//!
//! The capability report is advisory: the server enforces every rule at
//! admission whatever the client concluded. The client asks for it only when a
//! manifest requests a Presentation Profile or the bundle has more files than
//! the default `maxFiles`, so any other bundle publishes to any server exactly
//! as before, including one that predates the route.

use etalink_core::{
    ArtifactManifest, CapabilitiesResponse, Error, ErrorCode, Limits, PresentationProfile,
};
use serde::Serialize;

use crate::client::{ApiClient, MAX_CLIENT_FILES};
use crate::credential;
use crate::diagnostics::{Diagnostics, sanitize_text};
use crate::failure::{CliError, CliResult};
use crate::report::{Executed, Report};
use crate::settings::Settings;

/// Runs `capabilities`.
pub async fn execute(
    settings: &Settings,
    diagnostics: Diagnostics,
) -> Executed<CapabilitiesReport> {
    let credential = credential::load(&settings.credential, diagnostics)?;
    let client = ApiClient::new(settings, credential)?;
    let report = client.capabilities().await?.ok_or_else(|| {
        CliError::reason(
            ErrorCode::Unsupported,
            "the server does not report its capabilities; it predates GET /v1/capabilities",
        )
    })?;
    Ok(CapabilitiesReport(report))
}

/// The limits this client applies before it has asked a server for its own.
///
/// Every limit is the conservative default except `maxFiles`, which is the
/// client's own bound, [`MAX_CLIENT_FILES`]: an operator may raise the
/// server's `maxFiles` above the default, so the default file count is not a
/// reason to refuse a bundle locally. The client bound is below the server's
/// ceiling because the client buffers responses that list every file. It
/// bounds the directory walk. `publish` compares the count with the server's
/// limit ([`require_admissible`]); the server enforces every limit at
/// admission whatever this client concluded.
pub fn local_limits() -> Limits {
    Limits {
        max_files: MAX_CLIENT_FILES.min(Limits::ABSOLUTE_CEILING.max_files),
        ..Limits::conservative_defaults()
    }
}

/// The file count every server accepts unless its operator lowered it.
pub fn default_max_files() -> u32 {
    Limits::conservative_defaults().max_files
}

/// Stops `publish` before the reservation when the server cannot accept the
/// manifest's Presentation Profile or the bundle's file count.
///
/// A manifest without a profile and with no more files than the default
/// `maxFiles` needs nothing from the server and makes no request. Otherwise
/// the capability report is read once:
///
/// - a profile on a server that predates the capability route, or one that
///   does not enable the profile, is `unsupported` (exit 3);
/// - more files than the server's `maxFiles` is `limit_exceeded` (exit 4). A
///   server that predates the route is held to the default.
///
/// Either way nothing is reserved or uploaded.
pub async fn require_admissible(
    client: &ApiClient,
    manifest: &ArtifactManifest,
    file_count: usize,
) -> CliResult<()> {
    let profile = manifest.presentation_profile;
    let many_files = file_count > default_max_files() as usize;
    if profile.is_none() && !many_files {
        return Ok(());
    }
    let report = client.capabilities().await?;
    if let Some(profile) = profile {
        match &report {
            None => {
                return Err(CliError::reason(
                    ErrorCode::Unsupported,
                    format!(
                        "the server does not report its capabilities, so it predates \
                         presentation profiles; presentationProfile \"{profile}\" cannot be \
                         published there. Nothing was uploaded"
                    ),
                ));
            }
            Some(report) if !report.offers(profile) => return Err(not_offered(profile)),
            Some(_) => {}
        }
    }
    let max_files = report
        .as_ref()
        .map_or_else(default_max_files, |report| report.limits.max_files);
    if file_count > max_files as usize {
        return Err(CliError::local(Error::LimitExceeded(format!(
            "the bundle has {file_count} files; the server accepts at most {max_files} \
             (maxFiles, see `etalink capabilities`). Nothing was uploaded"
        ))));
    }
    Ok(())
}

/// The refusal of a profile the server does not enable.
pub fn not_offered(profile: PresentationProfile) -> CliError {
    CliError::reason(
        ErrorCode::Unsupported,
        format!(
            "the server does not enable presentationProfile \"{profile}\" (see `artifact \
             capabilities`); nothing was uploaded"
        ),
    )
}

/// `capabilities` output: the server's report, unchanged in JSON.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct CapabilitiesReport(pub CapabilitiesResponse);

impl Report for CapabilitiesReport {
    fn human(&self) -> Vec<String> {
        let report = &self.0;
        let numbers = |values: &[u32]| {
            values
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let revision = report
            .build
            .revision
            .as_deref()
            .map_or_else(|| "not recorded".to_owned(), sanitize_text);
        let mut lines = vec![
            format!(
                "server: {} {} (revision {revision})",
                sanitize_text(&report.build.name),
                sanitize_text(&report.build.version)
            ),
            format!(
                "wire schema versions: {}",
                numbers(&report.wire_schema_versions)
            ),
            format!(
                "manifest schema versions: {}",
                numbers(&report.manifest_schema_versions)
            ),
            format!(
                "public viewer: {}",
                if report.public_viewer { "yes" } else { "no" }
            ),
        ];
        if report.presentation_profiles.is_empty() {
            lines.push("presentation profiles: none enabled".to_owned());
        }
        for profile in &report.presentation_profiles {
            lines.push(format!(
                "presentation profile: {} (kinds: {}; data types: {})",
                sanitize_text(&profile.name),
                profile
                    .kinds
                    .iter()
                    .map(|kind| sanitize_text(kind))
                    .collect::<Vec<_>>()
                    .join(", "),
                profile
                    .data_media_types
                    .iter()
                    .map(|media_type| sanitize_text(media_type))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let limits = &report.limits;
        lines.push(format!(
            "limits: maxUploadBytes {}, maxFileBytes {}, maxFiles {}, maxPathBytes {}, \
             maxManifestBytes {}, maxRangeBytes {}, maxUploadDurationSeconds {}",
            limits.max_upload_bytes,
            limits.max_file_bytes,
            limits.max_files,
            limits.max_path_bytes,
            limits.max_manifest_bytes,
            limits.max_range_bytes,
            limits.max_upload_duration_seconds
        ));
        lines
    }
}
