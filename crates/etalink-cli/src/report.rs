//! Command results: the machine-readable JSON on stdout and the human view.
//!
//! A report is a `Serialize` value plus the lines that describe it to a person.
//! Both come from the same value, so the two views cannot drift.
//!
//! Machine-readable output is one JSON object per run on stdout. Warnings and
//! notes still go to stderr in JSON mode: they are diagnostics, not results, and
//! a script that ignores stderr must not silently lose a warning about a hidden
//! file.
//!
//! Values that a server supplies reach the human view without raw control bytes:
//! an artifact title is printed through [`crate::diagnostics::sanitize_text`],
//! and an inventory path has already been validated against the canonical
//! bundle-path alphabet (ASCII graphics only, no control bytes) before it is
//! used. The JSON view keeps the exact value: the serializer escapes control
//! characters rather than emitting them.

use etalink_core::{
    AccessState, ArtifactDetail, ArtifactId, ArtifactKind, DeleteResponse, Error, LifecycleState,
    Timestamp, VersionId, ViewTotals,
};
use serde::Serialize;

use crate::duration::format_utc;
use crate::failure::{CliError, CliResult};

/// A command result with a JSON and a human rendering.
pub trait Report: Serialize {
    /// Human-readable lines, printed in order.
    fn human(&self) -> Vec<String>;
}

/// What a command's `execute` returns: its report, or a failure that may
/// still carry a report of the work done before it.
///
/// Every front end renders this one value: the CLI prints it ([`finish`]), and
/// another caller (an MCP tool call) serializes the same report. Commands do
/// not print.
pub type Executed<T> = Result<T, Failed<T>>;

/// A command failure, with the partial report when the command produced one.
///
/// `check` reports its findings and then fails; `delete` with several
/// identifiers reports what it deleted before the failure.
#[derive(Debug)]
pub struct Failed<T> {
    /// The report of the work done before the failure, when there is one.
    pub report: Option<T>,
    /// The failure.
    pub error: CliError,
}

impl<T> Failed<T> {
    /// A failure that follows a report.
    pub fn after(report: T, error: CliError) -> Self {
        Self {
            report: Some(report),
            error,
        }
    }
}

impl<T> From<CliError> for Failed<T> {
    fn from(error: CliError) -> Self {
        Self {
            report: None,
            error,
        }
    }
}

impl<T> From<Error> for Failed<T> {
    fn from(error: Error) -> Self {
        CliError::from(error).into()
    }
}

/// Prints an executed command's report to stdout, the partial one included,
/// and returns its failure.
pub fn finish<T: Report>(json: bool, executed: Executed<T>) -> CliResult<()> {
    match executed {
        Ok(report) => emit(json, &report),
        Err(Failed { report, error }) => {
            if let Some(report) = report {
                emit(json, &report)?;
            }
            Err(error)
        }
    }
}

/// Prints a report to stdout.
pub fn emit<T: Report>(json: bool, report: &T) -> CliResult<()> {
    if json {
        let text = serde_json::to_string(report).map_err(|error| {
            CliError::local(Error::Internal(format!(
                "the result could not be serialized: {error}"
            )))
        })?;
        println!("{text}");
    } else {
        for line in report.human() {
            println!("{line}");
        }
    }
    Ok(())
}

/// `version` output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionInfo {
    /// Binary name.
    pub name: &'static str,
    /// Build version.
    pub version: &'static str,
    /// Wire schema version this client speaks.
    pub api_schema_version: u32,
}

impl Report for VersionInfo {
    fn human(&self) -> Vec<String> {
        vec![format!("{} {}", self.name, self.version)]
    }
}

/// `publish` output.
///
/// A private publish has no URL. A public publish adds the URL the server
/// returned, after the client checked it; no other value is promised to a
/// script.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishReport {
    /// Artifact identifier committed by the server.
    pub artifact_id: ArtifactId,
    /// Immutable version identifier.
    pub version_id: VersionId,
    /// Disclosure state: `private`, or `public` with `url`.
    pub access_state: AccessState,
    /// Public read-only URL, present only for a public publish.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Link preview image URL, present only when the server named one and it
    /// passed the same check as `url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_image_url: Option<String>,
    /// When the link stops working, present only for an expiring link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// When the artifact is deleted, present only when a deletion is
    /// scheduled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete_after: Option<Timestamp>,
    /// True when an update could not read the artifact's schedule: a
    /// deletion may be scheduled although `deleteAfter` is absent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub delete_after_unknown: bool,
    /// True for a `--trial` publish: this artifact is a separate copy.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub trial: bool,
    /// The artifact `--update` named on a `--trial` publish. It was not
    /// changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_of: Option<ArtifactId>,
}

impl Report for PublishReport {
    fn human(&self) -> Vec<String> {
        let mut lines = vec![
            format!("artifactId: {}", self.artifact_id),
            format!("versionId: {}", self.version_id),
            format!("accessState: {}", access_state_text(self.access_state)),
        ];
        link_lines(
            &mut lines,
            self.url.as_deref(),
            self.preview_image_url.as_deref(),
            self.expires_at,
        );
        deletion_line(&mut lines, self.delete_after);
        if self.delete_after_unknown {
            lines.push("deleteAfter: unknown (the schedule could not be read)".to_owned());
        }
        if self.trial {
            lines.push(match &self.trial_of {
                Some(artifact_id) => format!(
                    "trial: a separate copy; {artifact_id} is unchanged. To go live, run the \
                     command again without --trial"
                ),
                None => "trial: a separate copy. To go live, run the command again without \
                         --trial"
                    .to_owned(),
            });
        }
        lines
    }
}

/// The `deleteAfter` line of a scheduled deletion.
fn deletion_line(lines: &mut Vec<String>, delete_after: Option<Timestamp>) {
    if let Some(delete_after) = delete_after {
        lines.push(format!("deleteAfter: {}", format_utc(delete_after)));
    }
}

/// `retain` output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionReport {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// When the artifact is deleted; absent after `--keep`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete_after: Option<Timestamp>,
}

impl Report for RetentionReport {
    fn human(&self) -> Vec<String> {
        let mut lines = vec![format!("artifactId: {}", self.artifact_id)];
        match self.delete_after {
            Some(_) => deletion_line(&mut lines, self.delete_after),
            None => lines.push("deleteAfter: none (kept until deleted)".to_owned()),
        }
        lines
    }
}

/// The `url` and `expiresAt` lines of a public link.
fn link_lines(
    lines: &mut Vec<String>,
    url: Option<&str>,
    preview_image_url: Option<&str>,
    expires_at: Option<Timestamp>,
) {
    if let Some(url) = url {
        lines.push(format!("url: {url}"));
    }
    if let Some(preview_image_url) = preview_image_url {
        lines.push(format!("previewImageUrl: {preview_image_url}"));
    }
    if let Some(expires_at) = expires_at {
        lines.push(format!("expiresAt: {}", format_utc(expires_at)));
    }
}

/// `list` output: the server's listing, with every server-supplied text value
/// sanitized for the human view and every URL checked.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListReport {
    /// Listed artifacts, newest first.
    pub artifacts: Vec<etalink_core::ArtifactListEntry>,
}

impl Report for ListReport {
    fn human(&self) -> Vec<String> {
        if self.artifacts.is_empty() {
            return vec!["no artifacts".to_owned()];
        }
        let mut lines = Vec::new();
        for entry in &self.artifacts {
            lines.push(format!(
                "{}  {:<7}  {:<5}  {}",
                entry.artifact_id,
                access_state_text(entry.access_state),
                kind_text(entry.kind),
                crate::diagnostics::sanitize_text(&entry.title)
            ));
            match (&entry.url, entry.expires_at) {
                (Some(url), Some(expires_at)) => {
                    lines.push(format!("    {url}  (expires {})", format_utc(expires_at)));
                }
                (Some(url), None) => lines.push(format!("    {url}")),
                _ => {}
            }
            if let Some(delete_after) = entry.delete_after {
                lines.push(format!("    deletes {}", format_utc(delete_after)));
            }
            // Counts appear only from a server that counts, and only for an
            // artifact that is public or was opened before.
            if let Some(views) = &entry.views
                && (entry.url.is_some() || views.views > 0 || views.previews > 0)
            {
                lines.push(format!("    {}", views_text(views)));
            }
        }
        lines
    }
}

/// `12 views · ~7 visitors · 3 previews · last viewed …`.
fn views_text(views: &ViewTotals) -> String {
    let mut text = format!(
        "{} {} · ~{} {} · {} {}",
        views.views,
        plural(views.views, "view", "views"),
        views.visitors,
        plural(views.visitors, "visitor", "visitors"),
        views.previews,
        plural(views.previews, "preview", "previews"),
    );
    if let Some(last) = views.last_viewed_at {
        text.push_str(&format!(" · last viewed {}", format_utc(last)));
    }
    text
}

const fn plural(count: u64, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}

/// `views` output: the server's report as is.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct ViewsReport(pub etalink_core::ArtifactViews);

impl Report for ViewsReport {
    fn human(&self) -> Vec<String> {
        let views = &self.0;
        let mut lines = vec![
            format!("artifactId: {}", views.artifact_id),
            format!("total: {}", views_text(&views.totals)),
        ];
        if views.days.is_empty() {
            lines.push("no views yet".to_owned());
        }
        for day in &views.days {
            let date = format_utc(day.day);
            lines.push(format!(
                "{}  {} {} · ~{} {} · {} {}",
                date.split('T').next().unwrap_or(&date),
                day.views,
                plural(day.views, "view", "views"),
                day.visitors,
                plural(day.visitors, "visitor", "visitors"),
                day.previews,
                plural(day.previews, "preview", "previews"),
            ));
        }
        lines
    }
}

/// The wire spelling of an artifact kind.
fn kind_text(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Web => "web",
        ArtifactKind::Media => "media",
        ArtifactKind::File => "file",
    }
}

/// `make-public` and `make-private` output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VisibilityReport {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// The version whose visibility changed.
    pub version_id: VersionId,
    /// Disclosure state after the change.
    pub access_state: AccessState,
    /// Public read-only URL, present only while the version is public.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Link preview image URL, present only when the server named one and it
    /// passed the same check as `url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_image_url: Option<String>,
    /// When the link stops working, present only for an expiring link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
}

impl Report for VisibilityReport {
    fn human(&self) -> Vec<String> {
        let mut lines = vec![
            format!("artifactId: {}", self.artifact_id),
            format!("versionId: {}", self.version_id),
            format!("accessState: {}", access_state_text(self.access_state)),
        ];
        link_lines(
            &mut lines,
            self.url.as_deref(),
            self.preview_image_url.as_deref(),
            self.expires_at,
        );
        lines
    }
}

/// `inspect` output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectReport {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Title of the newest committed version.
    pub title: String,
    /// Artifact kind.
    pub kind: ArtifactKind,
    /// Lifecycle state.
    pub state: LifecycleState,
    /// Disclosure state of the newest version.
    pub access_state: AccessState,
    /// When the artifact was first created, in Unix seconds.
    pub created_at: Timestamp,
    /// Number of committed versions.
    pub version_count: u64,
    /// When the artifact is deleted, present only when a deletion is
    /// scheduled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete_after: Option<Timestamp>,
}

impl From<ArtifactDetail> for InspectReport {
    fn from(detail: ArtifactDetail) -> Self {
        Self {
            artifact_id: detail.artifact_id,
            title: detail.title,
            kind: detail.kind,
            state: detail.state,
            access_state: detail.access_state,
            created_at: detail.created_at,
            version_count: detail.version_count,
            delete_after: detail.delete_after,
        }
    }
}

impl Report for InspectReport {
    fn human(&self) -> Vec<String> {
        let mut lines = vec![
            format!("artifactId: {}", self.artifact_id),
            // The title is server-reported text: it must not carry control
            // bytes or terminal escape sequences into the operator's terminal.
            // The JSON view keeps the exact value, where the serializer escapes
            // control characters instead of emitting them.
            format!("title: {}", crate::diagnostics::sanitize_text(&self.title)),
            format!("kind: {}", self.kind.as_str()),
            format!("state: {}", state_text(self.state)),
            format!("accessState: {}", access_state_text(self.access_state)),
            format!("createdAt: {}", self.created_at.unix_seconds()),
            format!("versionCount: {}", self.version_count),
        ];
        deletion_line(&mut lines, self.delete_after);
        lines
    }
}

/// `download` output.
///
/// Only bundle-relative paths appear here: a local path in a result could be
/// captured into a log or a transcript, so the machine-readable form stays free
/// of them.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadReport {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Version identifier that was downloaded.
    pub version_id: VersionId,
    /// Number of files written.
    pub file_count: u32,
    /// Total bytes written.
    pub bytes_written: u64,
    /// Bundle-relative paths that were written, in commit order.
    pub paths: Vec<String>,
}

impl Report for DownloadReport {
    fn human(&self) -> Vec<String> {
        let mut lines = vec![
            format!("artifactId: {}", self.artifact_id),
            format!("versionId: {}", self.version_id),
            format!("files: {}", self.file_count),
            format!("bytesWritten: {}", self.bytes_written),
        ];
        for path in &self.paths {
            lines.push(format!("path: {path}"));
        }
        lines
    }
}

/// `delete` output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteReport {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Lifecycle state. Always `tombstoned` on success.
    pub state: LifecycleState,
    /// When the tombstone was committed, in Unix seconds.
    pub deleted_at: Timestamp,
}

impl From<DeleteResponse> for DeleteReport {
    fn from(response: DeleteResponse) -> Self {
        Self {
            artifact_id: response.artifact_id,
            state: response.state,
            deleted_at: response.deleted_at,
        }
    }
}

impl Report for DeleteReport {
    fn human(&self) -> Vec<String> {
        vec![
            format!("artifactId: {}", self.artifact_id),
            format!("state: {}", state_text(self.state)),
            format!("deletedAt: {}", self.deleted_at.unix_seconds()),
        ]
    }
}

/// `delete` output for several artifacts.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteManyReport {
    /// Tombstones, in the order the artifacts were deleted.
    pub deleted: Vec<DeleteReport>,
}

impl Report for DeleteManyReport {
    fn human(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .deleted
            .iter()
            .map(|report| format!("deleted {}", report.artifact_id))
            .collect();
        lines.push(format!("{} artifact(s) deleted", self.deleted.len()));
        lines
    }
}

/// `delete` output: one tombstone for one identifier, the list for several.
///
/// Untagged, so each shape serializes exactly as its own report.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum DeleteOutcome {
    /// One identifier was given.
    One(DeleteReport),
    /// Several identifiers were given.
    Many(DeleteManyReport),
}

impl Report for DeleteOutcome {
    fn human(&self) -> Vec<String> {
        match self {
            Self::One(report) => report.human(),
            Self::Many(report) => report.human(),
        }
    }
}

/// The wire spelling of a disclosure state.
fn access_state_text(state: AccessState) -> &'static str {
    match state {
        AccessState::Private => "private",
        AccessState::Link => "link",
        AccessState::Public => "public",
    }
}

/// The wire spelling of a lifecycle state.
fn state_text(state: LifecycleState) -> &'static str {
    match state {
        LifecycleState::Active => "active",
        LifecycleState::Tombstoned => "tombstoned",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use etalink_core::{ArtifactListEntry, ArtifactViews, DailyViews};

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_unix_seconds(seconds).unwrap()
    }

    fn entry(url: Option<&str>, views: Option<ViewTotals>) -> ArtifactListEntry {
        ArtifactListEntry {
            artifact_id: ArtifactId::parse("art_0123456789abcdef0123456789abcdef").unwrap(),
            title: "Demo".to_owned(),
            kind: ArtifactKind::Web,
            access_state: if url.is_some() {
                AccessState::Public
            } else {
                AccessState::Private
            },
            latest_version_id: VersionId::parse("ver_0123456789abcdef0123456789abcdef").unwrap(),
            version_count: 1,
            created_at: at(1_800_000_000),
            updated_at: at(1_800_000_000),
            url: url.map(str::to_owned),
            expires_at: None,
            delete_after: None,
            views,
        }
    }

    #[test]
    fn the_listing_shows_counts_only_when_they_say_something() {
        let url = "https://share.example.com/p/demo-pub_0123456789abcdef0123456789abcdef/";
        let counted = ViewTotals {
            views: 12,
            visitors: 1,
            previews: 3,
            last_viewed_at: Some(at(1_800_000_000)),
        };
        let report = ListReport {
            artifacts: vec![
                entry(Some(url), Some(counted)),
                entry(Some(url), Some(ViewTotals::default())),
                entry(None, Some(ViewTotals::default())),
                entry(Some(url), None),
            ],
        };
        let lines = report.human();
        assert_eq!(
            lines[2],
            "    12 views · ~1 visitor · 3 previews · last viewed 2027-01-15T08:00:00Z"
        );
        assert_eq!(lines[5], "    0 views · ~0 visitors · 0 previews");
        // A private artifact never opened, and a server that does not count:
        // no counts line.
        assert_eq!(lines.len(), 9);
    }

    #[test]
    fn the_views_report_lists_days() {
        let report = ViewsReport(ArtifactViews {
            artifact_id: ArtifactId::parse("art_0123456789abcdef0123456789abcdef").unwrap(),
            totals: ViewTotals {
                views: 1,
                visitors: 1,
                previews: 0,
                last_viewed_at: Some(at(1_799_971_210)),
            },
            days: vec![DailyViews {
                day: at(1_799_971_200),
                views: 1,
                visitors: 1,
                previews: 0,
            }],
        });
        assert_eq!(
            report.human(),
            vec![
                "artifactId: art_0123456789abcdef0123456789abcdef".to_owned(),
                "total: 1 view · ~1 visitor · 0 previews · last viewed 2027-01-15T00:00:10Z"
                    .to_owned(),
                "2027-01-15  1 view · ~1 visitor · 0 previews".to_owned(),
            ]
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["totals"]["views"], 1);
        assert_eq!(json["days"][0]["day"], 1_799_971_200);
    }
}
