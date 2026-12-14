//! `check`: validate a bundle locally without uploading it.
//!
//! The check reuses the publish path up to the first request: the same input
//! selection, the same manifest validation, and the content inspection the
//! server runs on each upload ([`etalink_core::media`]). It then reports what
//! the server would refuse and what a browser would not find:
//!
//! - the Presentation Profile the manifest requests, and its kinds and data
//!   types;
//! - each file's inspected media type, and every type the kind and profile do
//!   not accept (with a hint when a profile would accept it);
//! - the Parquet container checks of [`etalink_core::parquet`] on each file
//!   inspected as Parquet;
//! - the entrypoint and preview image media rules;
//! - local references in HTML files (`src`, `href`, and import-map values,
//!   `imports` and `scopes`) that name no file of the bundle, or that leave
//!   it, and resources loaded from another host, which the published page's
//!   policy blocks. The page served at the version root (the entrypoint, or
//!   the only file) is resolved against that root, where a browser loads it;
//! - the file count and the total size, and with `--server`, how they and the
//!   path and manifest lengths compare with the connected server's limits.
//!
//! What the check cannot see: a script can compute a URL at run time
//! (`fetch`, `import()`, `new Worker`, `importScripts`, a WebAssembly loader),
//! so a missing runtime dependency can pass the check. The server inspects
//! every file again on upload; this report is advice, not admission.
//!
//! A report with problems is printed and then the command fails with
//! `invalid_request` (exit 4), so a script can rely on the exit code.

use std::collections::HashSet;

use etalink_core::{
    ArtifactKind, ErrorCode, MediaType, PresentationProfile, approve_entrypoint_media_type,
    approve_media_type_in_profile, approve_preview_image_media_type, media, parquet,
};
use serde::Serialize;

use crate::capabilities;
use crate::cli::CheckArgs;
use crate::client::ApiClient;
use crate::credential;
use crate::diagnostics::{Diagnostics, sanitize_text};
use crate::failure::{CliError, CliResult};
use crate::manifest;
use crate::report::{Executed, Failed, Report};
use crate::selection::{self, InputPolicy, SelectionOptions};
use crate::settings::Settings;

/// Leading bytes of an HTML file scanned for references: 64 MiB, far above
/// any page a person writes or a bundler inlines, while bounding the memory one
/// file can take.
const MAX_HTML_SCAN_BYTES: usize = 64 * 1024 * 1024;

/// Always part of the report: the limit of a static check.
const DYNAMIC_NOTE: &str = "static checks cannot discover URLs that scripts compute at run time \
     (fetch, import(), new Worker, importScripts, WebAssembly loaders); open the published page \
     to confirm every runtime dependency loads";

/// Runs `check`.
pub async fn execute(
    args: &CheckArgs,
    settings: Option<&Settings>,
    diagnostics: Diagnostics,
    policy: Option<&dyn InputPolicy>,
) -> Executed<CheckReport> {
    let limits = capabilities::local_limits();
    let options = SelectionOptions {
        directory: args.directory,
        allow_repository_layout: args.allow_repository_layout,
        policy,
    };
    let selection = selection::select(&args.path, &options, &limits, diagnostics)?;
    let choice = manifest::choose_from(&args.manifest_args())?;
    let prepared = manifest::prepare(&selection, &choice, &limits, policy, diagnostics)?;
    let manifest = &prepared.manifest;
    let profile = manifest.presentation_profile;

    let mut report = CheckReport {
        ok: true,
        title: manifest.title.clone(),
        kind: manifest.kind,
        entrypoint: manifest.entrypoint.clone(),
        presentation_profile: profile.map(|profile| ProfileRequirement {
            name: profile,
            kinds: profile.kinds().iter().map(|kind| kind.as_str()).collect(),
            data_media_types: profile.data_media_types().to_vec(),
        }),
        file_count: selection.files.len(),
        total_bytes: selection.files.iter().map(|file| file.size_bytes).sum(),
        files: Vec::new(),
        problems: Vec::new(),
        notes: vec![DYNAMIC_NOTE.to_owned()],
        server: None,
        problem_count: 0,
        note_count: 1,
        server_listed: 0,
        server_failed: false,
    };

    let mut html = Vec::new();
    for file in &selection.files {
        let path = file.bundle_path.as_str().to_owned();
        let head = file.read_prefix(media::inspection_bound(file.size_bytes), diagnostics)?;
        let mut inspected = media::inspect(&head);
        // A `file` artifact stores every file as opaque bytes.
        if manifest.kind == ArtifactKind::File {
            inspected = media::opaque();
        }
        let accepted = approve_media_type_in_profile(manifest.kind, profile, &inspected).is_ok();
        // As on the server: a `PARE` head is named only when the content is
        // refused anyway, so a text file that starts with "PARE" stays accepted.
        if !accepted && parquet::is_encrypted_footer_head(&head) {
            report.problem(format!(
                "{path}: encrypted-footer Parquet (PARE) is not supported"
            ));
        } else if !accepted {
            report.problem(unsupported_type(&path, &inspected, manifest.kind, profile));
        }
        if accepted && inspected.as_str() == parquet::MEDIA_TYPE {
            let tail = file.read_suffix(8, diagnostics)?;
            if let Err(error) = parquet::check_trailer(file.size_bytes, &tail) {
                report.problem(format!("{path}: {}", sanitize_text(&error.to_string())));
            }
        }
        if manifest.entrypoint.as_deref() == Some(path.as_str())
            && approve_entrypoint_media_type(manifest.kind, &inspected).is_err()
        {
            report.problem(format!(
                "{path}: the entrypoint is {inspected}, which kind {} does not accept as its \
                 entrypoint",
                manifest.kind.as_str()
            ));
        }
        if manifest.preview_image.as_deref() == Some(path.as_str())
            && approve_preview_image_media_type(&inspected).is_err()
        {
            report.problem(format!(
                "{path}: the preview image is {inspected}, not image/png or image/jpeg"
            ));
        }
        // Advice only; the name never decides a type. A file named `.svg` whose
        // root the inspection did not find is served as whatever it inspected
        // as, and a browser does not draw that as an image.
        if accepted
            && path.to_ascii_lowercase().ends_with(".svg")
            && inspected.as_str() != media::SVG_MEDIA_TYPE
        {
            report.note(format!(
                "{path}: named .svg but inspected as {inspected}, so it is not served as an \
                 image; the <svg> root must start within the first {} bytes, after at most an \
                 XML declaration, comments, and a DOCTYPE without an internal subset",
                media::inspection_bound(u64::MAX)
            ));
        }
        if inspected.as_str() == "text/html" {
            html.push((path.clone(), file));
        }
        let served = media::served_media_type(&inspected, &path);
        let served_media_type = (served != inspected.as_str()).then(|| served.to_owned());
        report.files.push(CheckedFile {
            path,
            size_bytes: file.size_bytes,
            media_type: inspected.as_str().to_owned(),
            served_media_type,
            accepted,
        });
    }

    let bundle: Vec<String> = report.files.iter().map(|file| file.path.clone()).collect();
    // Looked up once per reference: a set, so a page with many references in a
    // bundle with many files is not scanned file by file.
    let bundle_paths: HashSet<&str> = bundle.iter().map(String::as_str).collect();
    // The page the version root serves, as the public viewer chooses it: the
    // entrypoint, else the only file. A browser resolves its references
    // against the root, not against the file's own directory.
    let root_page = manifest
        .entrypoint
        .clone()
        .or_else(|| (bundle.len() == 1).then(|| bundle[0].clone()));
    for (path, file) in html {
        // The root page is served at the version root and at its own URL; a
        // browser resolves its references against whichever it loaded.
        let bases: Vec<(&str, &str)> = if root_page.as_deref() == Some(path.as_str()) {
            let mut bases = vec![("index.html", " (where the version root serves the page)")];
            if path != "index.html" {
                bases.push((path.as_str(), " (where the page's own URL serves it)"));
            }
            bases
        } else {
            vec![(path.as_str(), "")]
        };
        let text = file.read_prefix(MAX_HTML_SCAN_BYTES, diagnostics)?;
        if file.size_bytes > MAX_HTML_SCAN_BYTES as u64 {
            report.note(format!(
                "{path}: only the first {MAX_HTML_SCAN_BYTES} bytes were scanned for references"
            ));
        }
        for Reference {
            value: reference,
            loads,
            prefix,
            uncertain,
        } in local_references(&text)
        {
            if loads && is_other_host(&reference) {
                report.problem(format!(
                    "{path}: the resource {:?} is on another host; the published page's policy \
                     blocks it, so bundle it instead",
                    sanitize_text(&reference)
                ));
                continue;
            }
            for (base, location) in &bases {
                match resolve(base, &reference) {
                    Resolution::External => {}
                    Resolution::Leaves => report.problem(format!(
                        "{path}: the reference {:?} leaves the bundle{location}; a published \
                         page can load only its own files",
                        sanitize_text(&reference)
                    )),
                    Resolution::Bundle(target) => {
                        // An import-map prefix mapping (`"pkg/": "./vendor/"`)
                        // names a directory: some file must be under it.
                        let found = if prefix {
                            let directory = target.strip_suffix("index.html").unwrap_or(&target);
                            bundle.iter().any(|file| file.starts_with(directory))
                        } else {
                            bundle_paths.contains(target.as_str())
                        };
                        if !found && uncertain {
                            report.note(format!(
                                "{path}: the reference {:?} holds a character reference this \
                                 check does not decode; it was not checked{location}",
                                sanitize_text(&reference)
                            ));
                        } else if !found {
                            let what = if prefix {
                                let directory =
                                    target.strip_suffix("index.html").unwrap_or(&target);
                                format!("the directory {:?}", sanitize_text(directory))
                            } else {
                                sanitize_text(&target)
                            };
                            report.problem(format!(
                                "{path}: the reference {:?} names {what}, which is not in the \
                                 bundle{location}",
                                sanitize_text(&reference)
                            ));
                        }
                    }
                }
            }
        }
    }

    // More files than the default `maxFiles` is a problem only on a server
    // that kept the default, which the local check cannot know.
    let default_max_files = capabilities::default_max_files();
    if !args.server && report.file_count > default_max_files as usize {
        report.note(format!(
            "the bundle has {} files, more than the default maxFiles ({default_max_files}); a \
             server accepts it only when its operator raised the limit. Add --server to compare \
             with the connected server",
            report.file_count
        ));
    }

    if args.server {
        let settings = settings.ok_or_else(|| {
            CliError::reason(ErrorCode::InvalidRequest, "--server needs an endpoint")
        })?;
        let credential = credential::load(&settings.credential, diagnostics)?;
        let client = ApiClient::new(settings, credential)?;
        let manifest_bytes = serde_json::to_vec(manifest)
            .map_err(|error| CliError::local(etalink_core::Error::Internal(error.to_string())))?
            .len() as u64;
        match compare_with_server(&client, &mut report, profile, manifest_bytes).await {
            Ok(comparison) => report.server = Some(comparison),
            Err(error) => {
                // The local findings still count: print them, then fail with
                // the server's error.
                report.close();
                report.ok = false;
                report.server_failed = true;
                return Err(Failed::after(report, error));
            }
        }
    }

    report.close();
    let problems = report.problem_count;
    if problems > 0 {
        let error = CliError::reason(
            ErrorCode::InvalidRequest,
            format!("the bundle check found {problems} problem(s); nothing was uploaded"),
        );
        return Err(Failed::after(report, error));
    }
    Ok(report)
}

async fn compare_with_server(
    client: &ApiClient,
    report: &mut CheckReport,
    profile: Option<PresentationProfile>,
    manifest_bytes: u64,
) -> CliResult<ServerComparison> {
    let Some(capabilities) = client.capabilities().await? else {
        if let Some(profile) = profile {
            report.server_problem(format!(
                "the server predates capability reports, so it cannot accept \
                 presentationProfile \"{profile}\""
            ));
        }
        // Such a server cannot say it raised `maxFiles`, so `publish` holds
        // it to the default.
        let default = capabilities::default_max_files();
        if report.file_count > default as usize {
            report.server_problem(format!(
                "the bundle has {} files; the server predates capability reports, so publish \
                 holds it to the default maxFiles ({default})",
                report.file_count
            ));
        }
        return Ok(ServerComparison {
            reports_capabilities: false,
            profile_offered: None,
            public_viewer: None,
        });
    };
    let limits = &capabilities.limits;
    if report.file_count > limits.max_files as usize {
        report.server_problem(format!(
            "the bundle has {} files; the server accepts at most {}",
            report.file_count, limits.max_files
        ));
    }
    if report.total_bytes > limits.max_upload_bytes {
        report.server_problem(format!(
            "the bundle has {} bytes; the server accepts at most {} per upload",
            report.total_bytes, limits.max_upload_bytes
        ));
    }
    let files = std::mem::take(&mut report.files);
    for file in &files {
        if file.size_bytes > limits.max_file_bytes {
            report.server_problem(format!(
                "{}: {} bytes exceed the server's maxFileBytes {}",
                file.path, file.size_bytes, limits.max_file_bytes
            ));
        }
        if file.path.len() > limits.max_path_bytes as usize {
            report.server_problem(format!(
                "{}: the path has {} bytes; the server's maxPathBytes is {}",
                file.path,
                file.path.len(),
                limits.max_path_bytes
            ));
        }
    }
    report.files = files;
    if manifest_bytes > limits.max_manifest_bytes {
        report.server_problem(format!(
            "the manifest has {manifest_bytes} bytes as sent; the server's maxManifestBytes is {}",
            limits.max_manifest_bytes
        ));
    }
    let profile_offered = profile.map(|profile| capabilities.offers(profile));
    if let Some(profile) = profile
        && profile_offered == Some(false)
    {
        report.server_problem(capabilities::not_offered(profile).detail());
    }
    Ok(ServerComparison {
        reports_capabilities: true,
        profile_offered,
        public_viewer: Some(capabilities.public_viewer),
    })
}

fn unsupported_type(
    path: &str,
    inspected: &MediaType,
    kind: ArtifactKind,
    profile: Option<PresentationProfile>,
) -> String {
    let by_profile = PresentationProfile::ALL.into_iter().find(|candidate| {
        Some(*candidate) != profile
            && approve_media_type_in_profile(kind, Some(*candidate), inspected).is_ok()
    });
    match by_profile {
        Some(candidate) => {
            format!("{path}: {inspected} is accepted only with presentationProfile \"{candidate}\"")
        }
        None => format!(
            "{path}: {inspected} is not accepted in a kind {} bundle{}",
            kind.as_str(),
            match profile {
                Some(profile) => format!(" with presentationProfile \"{profile}\""),
                None => String::new(),
            }
        ),
    }
}

/// `check` output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckReport {
    /// True when no problem was found.
    pub ok: bool,
    /// Manifest title.
    pub title: String,
    /// Manifest kind.
    pub kind: ArtifactKind,
    /// Manifest entrypoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    /// The requested profile and what it requires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presentation_profile: Option<ProfileRequirement>,
    /// Number of files.
    pub file_count: usize,
    /// Sum of the file sizes.
    pub total_bytes: u64,
    /// Every file with its inspected type.
    pub files: Vec<CheckedFile>,
    /// What the server would refuse or a browser would not find.
    pub problems: Vec<String>,
    /// What the check could not establish.
    pub notes: Vec<String>,
    /// The comparison with the connected server, with `--server`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerComparison>,
    /// Every problem found, listed or not.
    #[serde(skip)]
    problem_count: usize,
    /// Every note made, listed or not.
    #[serde(skip)]
    note_count: usize,
    /// Listed problems that came from the server comparison.
    #[serde(skip)]
    server_listed: usize,
    /// The server comparison failed, so `ok` is false without a problem.
    #[serde(skip)]
    server_failed: bool,
}

/// At most this many problems and notes are listed, so a hostile bundle (up to
/// the file limit of HTML files full of references) cannot fill memory or the
/// terminal; the rest are counted.
const MAX_LISTED: usize = 200;

impl CheckReport {
    fn problem(&mut self, text: String) {
        self.problem_count += 1;
        if self.problems.len() - self.server_listed < MAX_LISTED {
            self.problems.push(text);
        }
    }

    /// A problem from the server comparison, with its own budget so that
    /// local problems never crowd it out.
    fn server_problem(&mut self, text: String) {
        self.problem_count += 1;
        if self.server_listed < MAX_LISTED {
            self.server_listed += 1;
            self.problems.push(text);
        }
    }

    fn note(&mut self, text: String) {
        self.note_count += 1;
        if self.notes.len() < MAX_LISTED {
            self.notes.push(text);
        }
    }

    /// Ends the lists with the number left out, and sets `ok`.
    fn close(&mut self) {
        let unlisted = self.problem_count.saturating_sub(self.problems.len());
        if unlisted > 0 {
            self.problems
                .push(format!("{unlisted} more problem(s) were not listed"));
        }
        let unlisted = self.note_count.saturating_sub(self.notes.len());
        if unlisted > 0 {
            self.notes
                .push(format!("{unlisted} more note(s) were not listed"));
        }
        self.ok = self.problem_count == 0;
    }
}

/// A requested profile.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRequirement {
    /// The profile.
    pub name: PresentationProfile,
    /// Kinds it allows.
    pub kinds: Vec<&'static str>,
    /// Types it adds.
    pub data_media_types: Vec<&'static str>,
}

/// One checked file.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckedFile {
    /// Bundle path.
    pub path: String,
    /// Size in bytes.
    pub size_bytes: u64,
    /// The type content inspection gives it, which the server records.
    pub media_type: String,
    /// The type the public viewer serves it under, when that differs from
    /// `media_type`: a `.js`, `.mjs`, or `.css` file recorded as text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served_media_type: Option<String>,
    /// Whether the kind and profile accept that type.
    pub accepted: bool,
}

/// The comparison with the server, from its capability report.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerComparison {
    /// False when the server predates `GET /v1/capabilities`.
    pub reports_capabilities: bool,
    /// Whether the server enables the requested profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_offered: Option<bool>,
    /// Whether the server has a public listener.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_viewer: Option<bool>,
}

impl Report for CheckReport {
    fn human(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "{}: kind {}, {} files, {} bytes",
            sanitize_text(&self.title),
            self.kind.as_str(),
            self.file_count,
            self.total_bytes
        )];
        if let Some(profile) = &self.presentation_profile {
            lines.push(format!(
                "presentation profile {} (kinds: {}; data types: {})",
                profile.name,
                profile.kinds.join(", "),
                profile.data_media_types.join(", ")
            ));
        }
        for file in &self.files {
            let served = file
                .served_media_type
                .as_ref()
                .map(|served| format!(" (served as {served})"))
                .unwrap_or_default();
            lines.push(format!(
                "  {} {}{} {} bytes{}",
                file.path,
                file.media_type,
                served,
                file.size_bytes,
                if file.accepted { "" } else { " (refused)" }
            ));
        }
        if let Some(server) = &self.server {
            lines.push(
                match (server.reports_capabilities, server.profile_offered) {
                    (false, _) => "server: does not report capabilities".to_owned(),
                    (true, Some(true)) => "server: enables the requested profile".to_owned(),
                    (true, Some(false)) => {
                        "server: does not enable the requested profile".to_owned()
                    }
                    (true, None) => "server: accepts the default profile".to_owned(),
                },
            );
        }
        for problem in &self.problems {
            lines.push(format!("problem: {problem}"));
        }
        for note in &self.notes {
            lines.push(format!("note: {note}"));
        }
        lines.push(if self.ok {
            "ok: no problems found".to_owned()
        } else if self.server_failed {
            format!(
                "{} problem(s); the comparison with the server failed",
                self.problem_count
            )
        } else {
            format!("{} problem(s)", self.problem_count)
        });
        lines
    }
}

/// A reference found in an HTML file.
#[derive(Debug, PartialEq, Eq)]
struct Reference {
    /// The URL as written.
    value: String,
    /// True when the browser loads it as a resource of the page (`src`, a
    /// `<link href>`, an import-map value); false for a navigation (`<a href>`).
    loads: bool,
    /// True for the target of an import-map prefix mapping (a key ending in
    /// `/`), which names a directory rather than a file.
    prefix: bool,
    /// True when the value holds a character reference the checker cannot
    /// decode, so a missing target is not reported.
    uncertain: bool,
}

/// Elements whose content is raw text: no tag inside them is markup.
const RAW_TEXT_ELEMENTS: [&str; 6] = ["script", "style", "textarea", "title", "xmp", "noscript"];

/// `src` and `href` attribute values, and the values of inline import maps, in
/// document order.
///
/// A small tokenizer, not a full HTML parser: it skips comments, doctypes, and
/// end tags; reads attributes with quoted or unquoted values, so a `>` inside a
/// quoted value does not end the tag; and treats the content of raw-text
/// elements as text. References computed by scripts are not seen (see the
/// module documentation).
fn local_references(html: &[u8]) -> Vec<Reference> {
    let text = String::from_utf8_lossy(html);
    // ASCII lowercasing keeps every byte offset.
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while let Some(offset) = text[index..].find('<') {
        index += offset;
        let rest = &text[index..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            index = comment
                .find("-->")
                .map_or(bytes.len(), |end| index + 4 + end + 3);
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") || rest.starts_with("</") {
            index = rest.find('>').map_or(bytes.len(), |end| index + end + 1);
            continue;
        }
        if !bytes
            .get(index + 1)
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        {
            index += 1;
            continue;
        }
        let (tag, attributes, end) = read_tag(&text, index + 1);
        index = end;
        let mut import_map = false;
        for (name, value, uncertain) in attributes {
            match name.as_str() {
                "src" => found.push(Reference {
                    value,
                    loads: true,
                    prefix: false,
                    uncertain,
                }),
                "href" => found.push(Reference {
                    value,
                    loads: tag == "link",
                    prefix: false,
                    uncertain,
                }),
                "type" if tag == "script" => {
                    import_map = value.trim().eq_ignore_ascii_case("importmap");
                }
                _ => {}
            }
        }
        if RAW_TEXT_ELEMENTS.contains(&tag.as_str()) {
            let body_end = if tag == "script" {
                script_end(&lower, index)
            } else {
                raw_text_end(&lower, index, &tag)
            };
            if import_map {
                found.extend(import_map_values(&text[index..body_end]).into_iter().map(
                    |(value, prefix)| Reference {
                        value,
                        loads: true,
                        prefix,
                        uncertain: false,
                    },
                ));
            }
            index = body_end;
        }
    }
    found
}

/// True when `lower[at..]` starts with `prefix` followed by whitespace, `/`, or
/// `>` (a tag-name boundary).
fn tag_at(lower: &str, at: usize, prefix: &str) -> bool {
    lower[at..].starts_with(prefix)
        && lower
            .as_bytes()
            .get(at + prefix.len())
            .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(byte, b'/' | b'>'))
}

/// Where a `script` element's content that starts at `from` ends, following
/// the HTML script data states: `<!--` enters the escaped state, where
/// `<script` enters the double-escaped state; there `</script` returns to the
/// escaped state instead of ending the element, and `-->` leaves either.
fn script_end(lower: &str, from: usize) -> usize {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Data,
        Escaped,
        DoubleEscaped,
    }
    let bytes = lower.as_bytes();
    let mut state = State::Data;
    let mut at = from;
    while at < bytes.len() {
        if bytes[at] != b'<' && bytes[at] != b'-' {
            at += 1;
            continue;
        }
        match state {
            State::Data if lower[at..].starts_with("<!--") => {
                state = State::Escaped;
                at += 4;
            }
            State::Data | State::Escaped if tag_at(lower, at, "</script") => return at,
            State::Escaped | State::DoubleEscaped if lower[at..].starts_with("-->") => {
                state = State::Data;
                at += 3;
            }
            State::Escaped if tag_at(lower, at, "<script") => {
                state = State::DoubleEscaped;
                at += 7;
            }
            State::DoubleEscaped if tag_at(lower, at, "</script") => {
                state = State::Escaped;
                at += 8;
            }
            _ => at += 1,
        }
    }
    bytes.len()
}

/// Where the raw text of element `tag` that starts at `from` ends: at the
/// first `</tag` followed by whitespace, `/`, or `>` (so `</scripture` does not
/// close a script), else at the end of the input.
fn raw_text_end(lower: &str, from: usize, tag: &str) -> usize {
    let close = format!("</{tag}");
    let mut at = from;
    while let Some(offset) = lower[at..].find(&close) {
        let end = at + offset;
        match lower.as_bytes().get(end + close.len()) {
            None => return end,
            Some(byte) if byte.is_ascii_whitespace() || matches!(byte, b'/' | b'>') => {
                return end;
            }
            Some(_) => at = end + close.len(),
        }
    }
    lower.len()
}

/// Decodes the character references of an attribute value, as a browser does
/// before it uses the value: decimal and hexadecimal references (with or
/// without the closing `;`), and the named references that spell URL and type
/// characters. Returns the value and whether it holds a named reference this
/// table does not know, in which case the decoded value is not certain.
///
/// One forward pass; each reference looks ahead a bounded number of bytes.
fn decode_references(value: &str) -> (String, bool) {
    const NAMED: [(&str, char); 10] = [
        ("amp", '&'),
        ("lt", '<'),
        ("gt", '>'),
        ("quot", '"'),
        ("apos", '\''),
        ("sol", '/'),
        ("period", '.'),
        ("colon", ':'),
        ("num", '#'),
        ("lowbar", '_'),
    ];
    /// Longest named reference this table can match, plus its `;`.
    const MAX_NAME: usize = 8;
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut uncertain = false;
    let mut copied = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'&' {
            index += 1;
            continue;
        }
        out.push_str(&value[copied..index]);
        copied = index;
        let after = index + 1;
        if bytes.get(after) == Some(&b'#') {
            let hex = matches!(bytes.get(after + 1), Some(b'x' | b'X'));
            let digits_start = after + 1 + usize::from(hex);
            // Every digit is consumed; a value out of range is U+FFFD, as in
            // a browser.
            let radix = if hex { 16 } else { 10 };
            let mut digits_end = digits_start;
            let mut code = Some(0u32);
            while let Some(digit) = bytes
                .get(digits_end)
                .and_then(|byte| (*byte as char).to_digit(radix))
            {
                code = code
                    .and_then(|code| code.checked_mul(radix))
                    .and_then(|code| code.checked_add(digit));
                digits_end += 1;
            }
            let code = (digits_end > digits_start).then(|| {
                code.and_then(char::from_u32)
                    .filter(|character| *character != '\0')
                    .unwrap_or(char::REPLACEMENT_CHARACTER)
            });
            if let Some(character) = code {
                out.push(character);
                index = digits_end + usize::from(bytes.get(digits_end) == Some(&b';'));
                copied = index;
                continue;
            }
        } else {
            let mut name_end = after;
            while name_end < bytes.len()
                && name_end - after <= MAX_NAME
                && bytes[name_end].is_ascii_alphanumeric()
            {
                name_end += 1;
            }
            if name_end > after && bytes.get(name_end) == Some(&b';') {
                let name = &value[after..name_end];
                match NAMED.iter().find(|(known, _)| *known == name) {
                    Some((_, character)) => {
                        out.push(*character);
                        index = name_end + 1;
                        copied = index;
                        continue;
                    }
                    None => uncertain = true,
                }
            } else if name_end > after {
                // A named reference without `;` may still be one of the
                // legacy references a browser decodes.
                uncertain = true;
            }
        }
        index += 1;
    }
    out.push_str(&value[copied..]);
    (out, uncertain)
}

/// Decodes `%XX` escapes of a URL path segment, as the server does before it
/// looks the path up. A segment that does not decode to UTF-8 is kept as sent.
fn percent_decode(segment: &str) -> String {
    if !segment.contains('%') {
        return segment.to_owned();
    }
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|byte| (*byte as char).to_digit(16));
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (hex(index + 1), hex(index + 2))
        {
            out.push(u8::try_from(high * 16 + low).unwrap_or_default());
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| segment.to_owned())
}

/// Reads a start tag from `start` (after `<`): its lowercase name, its
/// attributes (lowercase names, decoded values, and whether the decoding is
/// uncertain), and the offset after its `>`.
fn read_tag(text: &str, start: usize) -> (String, Vec<(String, String, bool)>, usize) {
    let bytes = text.as_bytes();
    let is_space = |byte: u8| byte.is_ascii_whitespace() || byte == b'/';
    let mut index = start;
    while index < bytes.len() && !is_space(bytes[index]) && bytes[index] != b'>' {
        index += 1;
    }
    let tag = text[start..index].to_ascii_lowercase();
    let mut attributes = Vec::new();
    loop {
        while index < bytes.len() && is_space(bytes[index]) {
            index += 1;
        }
        if index >= bytes.len() {
            return (tag, attributes, bytes.len());
        }
        if bytes[index] == b'>' {
            return (tag, attributes, index + 1);
        }
        let name_start = index;
        while index < bytes.len() && !is_space(bytes[index]) && !matches!(bytes[index], b'>' | b'=')
        {
            index += 1;
        }
        let name = text[name_start..index].to_ascii_lowercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            attributes.push((name, String::new(), false));
            continue;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let value = match bytes.get(index) {
            Some(&quote @ (b'"' | b'\'')) => {
                let value_start = index + 1;
                let value_end = text[value_start..]
                    .find(quote as char)
                    .map_or(bytes.len(), |end| value_start + end);
                index = (value_end + 1).min(bytes.len());
                &text[value_start..value_end]
            }
            _ => {
                let value_start = index;
                while index < bytes.len()
                    && !bytes[index].is_ascii_whitespace()
                    && bytes[index] != b'>'
                {
                    index += 1;
                }
                &text[value_start..index]
            }
        };
        let (value, uncertain) = decode_references(value);
        attributes.push((name, value, uncertain));
    }
}

/// The address values of an import map: every value of `imports`, and every
/// value of each mapping in `scopes`, each with whether its key is a prefix.
/// Keys are specifiers and scope prefixes, not resources.
fn import_map_values(body: &str) -> Vec<(String, bool)> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    // Each value, and whether its key is a prefix (ends with `/`).
    let strings = |mapping: &serde_json::Value| -> Vec<(String, bool)> {
        mapping
            .as_object()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|(key, value)| {
                        value
                            .as_str()
                            .map(|url| (url.to_owned(), key.ends_with('/')))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut values = map.get("imports").map(strings).unwrap_or_default();
    if let Some(serde_json::Value::Object(scopes)) = map.get("scopes") {
        for mapping in scopes.values() {
            values.extend(strings(mapping));
        }
    }
    values
}

/// True for a URL on another host, which the page's policy never loads.
fn is_other_host(reference: &str) -> bool {
    let lower = reference.trim().to_ascii_lowercase();
    lower.starts_with("http:") || lower.starts_with("https:")
}

/// Where a reference points.
#[derive(Debug, PartialEq, Eq)]
enum Resolution {
    /// A URL with a scheme, a fragment-only link, or an empty value.
    External,
    /// A path that leaves the bundle: absolute, protocol-relative, or above
    /// its root.
    Leaves,
    /// A bundle path.
    Bundle(String),
}

/// Resolves `reference` against the directory of the HTML file at `page`.
fn resolve(page: &str, reference: &str) -> Resolution {
    let reference = reference.trim();
    let reference = reference.split(['#', '?']).next().unwrap_or_default();
    if reference.is_empty() {
        return Resolution::External;
    }
    if reference.starts_with('/') || reference.starts_with('\\') {
        return Resolution::Leaves;
    }
    if let Some(colon) = reference.find(':')
        && !reference[..colon].contains('/')
    {
        // `https:`, `data:`, `blob:`, `mailto:`: not a bundle path.
        return Resolution::External;
    }
    let mut segments: Vec<&str> = page.split('/').collect();
    segments.pop();
    let mut segments: Vec<String> = segments.into_iter().map(str::to_owned).collect();
    for segment in reference.split('/') {
        // The server decodes the path before it looks a file up, and a browser
        // treats `%2e` like `.`.
        let segment = percent_decode(segment);
        match segment.as_str() {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Resolution::Leaves;
                }
            }
            _ => segments.push(segment),
        }
    }
    let mut target = segments.join("/");
    if percent_decode(reference).ends_with('/') || target.is_empty() {
        if !target.is_empty() && !target.ends_with('/') {
            target.push('/');
        }
        target.push_str("index.html");
    }
    Resolution::Bundle(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_are_found_in_attributes_and_import_maps() {
        let html = br##"<!doctype html><html><head>
<script type="importmap">{"imports":{"apache-arrow":"./vendor/arrow-shim.mjs"}}</script>
<link rel=stylesheet href=style.css>
<SCRIPT SRC='app.mjs' type="module"></SCRIPT>
<a href="#top">top</a> <img src = "img/a.png" alt="src=fake.png">
<p>src="not-a-tag.js" outside a tag</p>
</head></html>"##;
        assert_eq!(
            values(html),
            [
                "./vendor/arrow-shim.mjs",
                "style.css",
                "app.mjs",
                "#top",
                "img/a.png"
            ]
        );
    }

    fn values(html: &[u8]) -> Vec<String> {
        local_references(html)
            .into_iter()
            .map(|reference| reference.value)
            .collect()
    }

    #[test]
    fn quoted_angle_brackets_comments_and_raw_text_are_not_markup() {
        let html = br##"<img alt="a > b" src="missing.png">
<!-- <script src="old.js"></script> -->
<script>let s = '<img src="in-script.png">';</script>
<textarea><img src="in-textarea.png"></textarea>
<img data-src="lazy.png" src=after.png>"##;
        assert_eq!(values(html), ["missing.png", "after.png"]);
    }

    #[test]
    fn import_map_scopes_are_traversed_and_keys_ignored() {
        let html = br##"<script type=importmap>
{"imports":{"a":"./a.mjs"},"scopes":{"./vendor/":{"dep":"./missing.mjs"}}}
</script>"##;
        assert_eq!(values(html), ["./a.mjs", "./missing.mjs"]);
    }

    #[test]
    fn a_raw_text_element_ends_only_at_its_own_end_tag() {
        let html = br##"<script>const s = "</scripture><textarea>";</script>
<img src="missing.png"><style>a{}</STYLE ><img src=b.png>"##;
        assert_eq!(values(html), ["missing.png", "b.png"]);
    }

    #[test]
    fn character_references_in_attributes_are_decoded() {
        let html = br##"<script type="import&#109;ap">{"imports":{"d":"./dep.mjs"}}</script>
<script src="app&#46;js"></script><img src="a&amp;b&#x2E;png"><img src="&unknown;x&">"##;
        assert_eq!(
            values(html),
            ["./dep.mjs", "app.js", "a&b.png", "&unknown;x&"]
        );
    }

    #[test]
    fn numeric_references_need_no_semicolon_and_unknown_names_are_uncertain() {
        assert_eq!(
            decode_references("import&#109ap"),
            ("importmap".to_owned(), false)
        );
        assert_eq!(
            decode_references("app&lowbar;main.js"),
            ("app_main.js".to_owned(), false)
        );
        assert_eq!(decode_references("a&#x2e;b"), ("a.b".to_owned(), false));
        assert!(decode_references("x&unknown;y").1);
        assert!(decode_references("x&copy y").1);
        assert_eq!(decode_references("a & b&"), ("a & b&".to_owned(), false));
        assert_eq!(decode_references("é&#233;"), ("éé".to_owned(), false));
        assert_eq!(
            decode_references("app&#000000046;js"),
            ("app.js".to_owned(), false)
        );
        assert_eq!(
            decode_references("&#99999999999;&#0;&#;"),
            ("\u{fffd}\u{fffd}&#;".to_owned(), false)
        );
    }

    #[test]
    fn decoding_is_linear_on_hostile_input() {
        let value = "&".repeat(1 << 20);
        let started = std::time::Instant::now();
        assert_eq!(decode_references(&value).0.len(), 1 << 20);
        let html = format!("<img src=\"{}\">", "&a".repeat(1 << 19));
        assert_eq!(values(html.as_bytes()).len(), 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn script_escape_states_follow_html() {
        let html = br##"<script>
const s = "<!--<script></script><textarea>";
</script>
<img src="missing.png">
<script><!-- a --></script><img src=b.png>"##;
        assert_eq!(values(html), ["missing.png", "b.png"]);
    }

    #[test]
    fn percent_encoded_paths_resolve_like_the_server() {
        assert_eq!(
            resolve("index.html", "app%2Ejs"),
            Resolution::Bundle("app.js".to_owned())
        );
        assert_eq!(
            resolve("docs/a.html", "%2e%2e/app.js"),
            Resolution::Bundle("app.js".to_owned())
        );
        assert_eq!(resolve("index.html", "%2E%2E/x.js"), Resolution::Leaves);
        assert_eq!(
            resolve("index.html", "docs%2F"),
            Resolution::Bundle("docs/index.html".to_owned())
        );
        assert_eq!(
            resolve("index.html", "caf%C3%A9.png"),
            Resolution::Bundle("café.png".to_owned())
        );
        assert_eq!(
            resolve("index.html", "bad%FF.png"),
            Resolution::Bundle("bad%FF.png".to_owned())
        );
    }

    #[test]
    fn import_map_prefix_mappings_are_marked() {
        let html = br##"<script type=importmap>
{"imports":{"pkg/":"./vendor/","a":"./a.mjs"},"scopes":{"./x/":{"lib/":"./lib/"}}}
</script>"##;
        let found: Vec<(String, bool)> = local_references(html)
            .into_iter()
            .map(|reference| (reference.value, reference.prefix))
            .collect();
        assert_eq!(
            found,
            [
                ("./a.mjs".to_owned(), false),
                ("./vendor/".to_owned(), true),
                ("./lib/".to_owned(), true)
            ]
        );
    }

    #[test]
    fn only_resource_references_load() {
        let html = br##"<a href="https://example.com/">x</a><link href="https://cdn.example/x.css">
<script src="https://cdn.example/x.js"></script>"##;
        let loads: Vec<bool> = local_references(html)
            .iter()
            .map(|reference| reference.loads)
            .collect();
        assert_eq!(loads, [false, true, true]);
        assert!(is_other_host("HTTPS://cdn.example/x.js"));
        assert!(!is_other_host("data:text/plain,hi"));
    }

    #[test]
    fn an_unterminated_tag_or_comment_ends_the_scan() {
        assert_eq!(values(b"<img src=\"a.png"), ["a.png"]);
        assert!(values(b"<!-- <img src=x.png>").is_empty());
        assert!(values(b"<").is_empty());
    }

    #[test]
    fn references_resolve_against_the_page_directory() {
        for (page, reference, expected) in [
            (
                "index.html",
                "app.js",
                Resolution::Bundle("app.js".to_owned()),
            ),
            (
                "index.html",
                "./vendor/a.js?v=1#x",
                Resolution::Bundle("vendor/a.js".to_owned()),
            ),
            (
                "docs/page.html",
                "../app.js",
                Resolution::Bundle("app.js".to_owned()),
            ),
            (
                "docs/page.html",
                "img/",
                Resolution::Bundle("docs/img/index.html".to_owned()),
            ),
            (
                "index.html",
                "./",
                Resolution::Bundle("index.html".to_owned()),
            ),
            ("index.html", "../escape.js", Resolution::Leaves),
            ("index.html", "/absolute.js", Resolution::Leaves),
            ("index.html", "//cdn.example.com/x.js", Resolution::Leaves),
            (
                "index.html",
                "https://cdn.example.com/x.js",
                Resolution::External,
            ),
            ("index.html", "data:text/plain,hi", Resolution::External),
            ("index.html", "#section", Resolution::External),
            ("index.html", "", Resolution::External),
        ] {
            assert_eq!(resolve(page, reference), expected, "{page} {reference}");
        }
    }
}
