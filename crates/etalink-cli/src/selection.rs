//! Local input selection.
//!
//! Uploading is a disclosure, so the local input is chosen explicitly and
//! checked before any bytes leave the machine:
//!
//! - A single explicit file is accepted. A directory is accepted only when the
//!   operator passes `--directory`, which states that the directory is an
//!   explicit build output; a working directory is never uploaded by default.
//! - A directory that looks like a source checkout or repository (it contains
//!   `.git`, `.jj`, `.hg`, `.svn`, `target`, or `node_modules`), or that is a
//!   whole home directory or a filesystem root, is refused unless the operator
//!   passes `--allow-repository-layout`.
//! - Every file is opened with `O_NOFOLLOW` and `fstat`ed; symlinks, FIFOs,
//!   sockets, devices, and directories are refused by name of their kind.
//! - Device, inode number, length, and modification and change times are
//!   recorded at selection time and re-checked when the file is opened for
//!   transfer, so a file swapped after validation (for example replaced by a
//!   symlink) is refused instead of read. The declared length is the opened
//!   handle's length, and the transfer reads exactly that many bytes or fails.
//! - The SHA-256 digest of the validated content is recorded at selection time
//!   and compared against the digest of the bytes that are actually sent, which
//!   is the check that decides: an inode number can be recycled as soon as the
//!   old file is unlinked, and a kernel with a coarse clock can report the same
//!   modification time for both files, so identity and timestamps can agree for
//!   two different files while their content does not.
//! - A bundle path is built only from `file_name` components of the selected
//!   directory, so it can never escape the selected root, and every path is
//!   still validated by `etalink-core`'s canonical rules. An entry whose
//!   canonical path cannot be represented is refused unless it is a hidden
//!   entry, which is skipped with a warning (a build output may legitimately
//!   contain `.DS_Store` or `.gitignore`).
//! - Hidden files and names that look like secrets are reported as warnings.
//!   These checks are name-based: they do not prove that a bundle is free of
//!   secrets, and nothing here claims otherwise.
//!
//! Residual risk, stated rather than hidden: the directory walk itself uses
//! path-based reads, so a hostile process that can rewrite the selected tree
//! concurrently could substitute one *regular file* for another between the walk
//! and the open. The handle checks turn that into a read of a different regular
//! file in a directory the same user already chose to publish, never into a read
//! of an arbitrary path such as `/etc/shadow`; and the content digest recorded at
//! selection refuses such a substitute, because the bytes sent would not be the
//! bytes that were validated. Nothing here prevents a same-user process from
//! reading the selected files itself, or from writing a secret into one of them
//! before it is selected.

use std::fs::Metadata;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tokio::fs::File as AsyncFile;

use etalink_core::{BundlePath, Error, Limits, Sha256Digest};

use crate::diagnostics::{Diagnostics, sanitize_text};
use crate::failure::{CliError, CliResult};
use crate::safe_fs;

/// Deepest directory nesting accepted in a directory selection.
const MAX_DEPTH: usize = 32;

/// Bytes read per chunk while recording the content digest of a selected file.
const DIGEST_CHUNK_BYTES: usize = 64 << 10;

/// Names that make a directory look like a source checkout or repository.
const REPOSITORY_MARKERS: [&str; 6] = [".git", ".jj", ".hg", ".svn", "target", "node_modules"];

/// File name of the manifest inside a directory selection.
pub const MANIFEST_FILE_NAME: &str = "artifact.json";

/// How many individual warnings of one category are printed before only a count
/// is reported.
const MAX_LISTED_WARNINGS: usize = 10;

/// How the operator described the input.
#[derive(Debug, Clone, Copy)]
pub struct SelectionOptions<'a> {
    /// `--directory`: the path is an explicit build output.
    pub directory: bool,
    /// `--allow-repository-layout`: accept a directory that contains repository
    /// markers.
    pub allow_repository_layout: bool,
    /// A further rule for every local object the selection opens. The CLI has
    /// none; the MCP adapter confines reads to its configured roots.
    pub policy: Option<&'a dyn InputPolicy>,
}

/// A rule that every opened local input must satisfy before it is used.
///
/// [`InputPolicy::admit`] is called with the `fstat` record of each handle the
/// selection opens (the selected file or directory, every nested directory and
/// file, and the manifest document) right after it is opened: before a byte of
/// it is read and before a directory is listed. A refusal ends the selection.
/// The path-swap defenses of [`SelectedFile`] then tie every later read to the
/// admitted handle.
pub trait InputPolicy: std::fmt::Debug + Sync {
    /// Admits `path`, whose opened handle has `opened` as its `fstat` record,
    /// or refuses it. A refusal never repeats `path` unless `diagnostics` is
    /// verbose.
    fn admit(&self, path: &Path, opened: &Metadata, diagnostics: Diagnostics) -> CliResult<()>;
}

/// Applies `policy`, when there is one, to an opened handle.
pub fn admit(
    policy: Option<&dyn InputPolicy>,
    path: &Path,
    opened: &Metadata,
    diagnostics: Diagnostics,
) -> CliResult<()> {
    match policy {
        Some(policy) => policy.admit(path, opened, diagnostics),
        None => Ok(()),
    }
}

/// One selected file, paired with the bundle path it will be published under.
#[derive(Debug, Clone)]
pub struct SelectedFile {
    /// Canonical bundle-relative path.
    pub bundle_path: BundlePath,
    /// Local path the file was selected from.
    pub local_path: PathBuf,
    /// Exact length of the opened handle at selection time.
    pub size_bytes: u64,
    /// `fstat` record of the opened handle: device, inode, length, and
    /// modification time, as they were at selection time.
    metadata: Metadata,
    /// Digest of the bytes that were read through the validated handle.
    digest: Sha256Digest,
}

impl SelectedFile {
    /// Re-opens the file for transfer, refusing a path that changed since
    /// selection.
    ///
    /// This is the first half of the path-swap defense: the identity recorded
    /// on the opened handle at selection time must still match the handle
    /// opened now, and the length and timestamps must be unchanged, because the
    /// declared length was computed from it. [`Self::verify_sent_content`] is
    /// the half that a substitution of the same length cannot pass.
    pub fn open_for_transfer(&self, diagnostics: Diagnostics) -> CliResult<AsyncFile> {
        let (file, metadata) = safe_fs::open_regular(&self.local_path, diagnostics)?;
        // The path must still name the handle that was just opened...
        safe_fs::require_unchanged(&self.local_path, &metadata, diagnostics)?;
        // ...and that handle must be the object, with the same length and
        // modification time, that was validated at selection time.
        if !safe_fs::same_file(&metadata, &self.metadata) {
            return Err(CliError::local(Error::InvalidPath(format!(
                "the selected path is no longer the file that was validated; refusing to read it{}",
                diagnostics.path_suffix(&self.local_path)
            ))));
        }
        if metadata.len() != self.size_bytes {
            return Err(CliError::local(Error::InvalidPath(format!(
                "the selected file changed size after it was validated; refusing to send a declared \
                 length that is no longer exact{}",
                diagnostics.path_suffix(&self.local_path)
            ))));
        }
        if metadata.mtime() != self.metadata.mtime()
            || metadata.mtime_nsec() != self.metadata.mtime_nsec()
            || metadata.ctime() != self.metadata.ctime()
            || metadata.ctime_nsec() != self.metadata.ctime_nsec()
        {
            return Err(CliError::local(Error::InvalidPath(format!(
                "the selected file was modified after it was validated; upload refused because the \
                 bytes to send are no longer the ones that were selected{}",
                diagnostics.path_suffix(&self.local_path)
            ))));
        }
        Ok(AsyncFile::from_std(file))
    }

    /// Reads at most `count` leading bytes of the file, refusing a path that
    /// changed since selection.
    ///
    /// The file is opened without following a symlink and must still be the
    /// object, with the length, that selection validated. The result is a
    /// local inspection aid only; [`Self::open_for_transfer`] and the digest
    /// checks still guard the upload itself.
    pub fn read_prefix(&self, count: usize, diagnostics: Diagnostics) -> CliResult<Vec<u8>> {
        let (file, metadata) = safe_fs::open_regular(&self.local_path, diagnostics)?;
        safe_fs::require_unchanged(&self.local_path, &metadata, diagnostics)?;
        if !safe_fs::same_file(&metadata, &self.metadata) || metadata.len() != self.size_bytes {
            return Err(CliError::local(Error::InvalidPath(format!(
                "the selected path is no longer the file that was validated; refusing to read \
                 it{}",
                diagnostics.path_suffix(&self.local_path)
            ))));
        }
        let mut prefix = Vec::with_capacity(count);
        file.take(count as u64)
            .read_to_end(&mut prefix)
            .map_err(|error| {
                CliError::local(Error::InvalidPath(format!(
                    "the selected file could not be read: {}{}",
                    sanitize_text(&error.to_string()),
                    diagnostics.path_suffix(&self.local_path)
                )))
            })?;
        Ok(prefix)
    }

    /// Reads at most `count` trailing bytes of the file, with the same
    /// checks as [`Self::read_prefix`]. Also a local inspection aid only.
    pub fn read_suffix(&self, count: usize, diagnostics: Diagnostics) -> CliResult<Vec<u8>> {
        use std::io::{Seek, SeekFrom};
        let (mut file, metadata) = safe_fs::open_regular(&self.local_path, diagnostics)?;
        safe_fs::require_unchanged(&self.local_path, &metadata, diagnostics)?;
        if !safe_fs::same_file(&metadata, &self.metadata) || metadata.len() != self.size_bytes {
            return Err(CliError::local(Error::InvalidPath(format!(
                "the selected path is no longer the file that was validated; refusing to read \
                 it{}",
                diagnostics.path_suffix(&self.local_path)
            ))));
        }
        let unreadable = |error: std::io::Error| {
            CliError::local(Error::InvalidPath(format!(
                "the selected file could not be read: {}{}",
                sanitize_text(&error.to_string()),
                diagnostics.path_suffix(&self.local_path)
            )))
        };
        let start = self.size_bytes.saturating_sub(count as u64);
        file.seek(SeekFrom::Start(start)).map_err(unreadable)?;
        let mut suffix = Vec::with_capacity(count);
        file.take(count as u64)
            .read_to_end(&mut suffix)
            .map_err(unreadable)?;
        Ok(suffix)
    }

    /// Compares the digest of the bytes that were sent against the digest of
    /// the bytes that were validated at selection.
    ///
    /// This is the content anchor of the swap defense. Identity and timestamps
    /// can agree for two different files — an inode number can be recycled and a
    /// coarse clock can report the same modification time — so this check is the
    /// one a substituted file cannot pass: the stored bytes are only trusted
    /// when they are the bytes that were read and hashed at selection time.
    pub fn verify_sent_content(
        &self,
        sent: Sha256Digest,
        diagnostics: Diagnostics,
    ) -> CliResult<()> {
        if sent != self.digest {
            return Err(CliError::local(Error::InvalidPath(format!(
                "the bytes that were sent are not the bytes that were validated at selection; the \
                 selected file changed after it was validated, so the upload was not finalized{}",
                diagnostics.path_suffix(&self.local_path)
            ))));
        }
        Ok(())
    }

    /// Re-verifies the file after its bytes were sent.
    ///
    /// A writer that modifies the file while it is being read can produce an
    /// uploaded version that matches neither the old nor the new content, so the
    /// upload is refused instead of finalized.
    pub fn verify_unchanged(&self, diagnostics: Diagnostics) -> CliResult<()> {
        self.open_for_transfer(diagnostics).map(|_| ())
    }
}

/// The selected input.
#[derive(Debug, Clone)]
pub struct Selection {
    /// Declared files in commit order.
    pub files: Vec<SelectedFile>,
    /// The selected root, for a directory selection.
    pub root: Option<PathBuf>,
    /// `artifact.json` in the selected root, when it exists.
    pub manifest_path: Option<PathBuf>,
}

/// Selects and validates the local input.
pub fn select(
    path: &Path,
    options: &SelectionOptions,
    limits: &Limits,
    diagnostics: Diagnostics,
) -> CliResult<Selection> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        CliError::local(Error::InvalidPath(format!(
            "the selected path could not be inspected: {}{}",
            sanitize_text(&error.to_string()),
            diagnostics.path_suffix(path)
        )))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(never_follow(path, diagnostics));
    }
    if metadata.is_dir() {
        if !options.directory {
            return Err(CliError::local(Error::InvalidRequest(
                "refusing to upload a directory: pass --directory to confirm that the path is an \
                 explicit build output"
                    .to_owned(),
            )));
        }
        select_directory(path, options, limits, diagnostics)
    } else if metadata.is_file() {
        if options.directory {
            return Err(CliError::local(Error::InvalidRequest(
                "--directory was given but the selected path is a regular file".to_owned(),
            )));
        }
        select_file(path, options.policy, limits, diagnostics)
    } else {
        Err(CliError::local(Error::InvalidPath(format!(
            "refusing a {} input; uploaded inputs must be regular files{}",
            safe_fs::kind_of(&metadata),
            diagnostics.path_suffix(path)
        ))))
    }
}

/// Selects one explicit file.
fn select_file(
    path: &Path,
    policy: Option<&dyn InputPolicy>,
    limits: &Limits,
    diagnostics: Diagnostics,
) -> CliResult<Selection> {
    let name = file_name_of(path, diagnostics)?;
    if name.starts_with('.') {
        return Err(CliError::local(Error::InvalidPath(format!(
            "refusing a hidden file: a canonical bundle path must not start with a dot, because \
             that namespace is reserved for server routes{}",
            diagnostics.path_suffix(path)
        ))));
    }
    if looks_like_secret(&name) {
        diagnostics.warn(format!(
            "the file name looks like a secret: {} (name-based check only; it does not prove the \
             file is safe to publish)",
            sanitize_text(&name)
        ));
    }
    let (mut file, metadata) = safe_fs::open_regular(path, diagnostics)?;
    admit(policy, path, &metadata, diagnostics)?;
    let digest = digest_handle(&mut file, metadata.len(), path, diagnostics)?;
    if metadata.nlink() > 1 {
        diagnostics.warn(format!(
            "the selected file has {} hard links; its content is shared with other paths",
            metadata.nlink()
        ));
    }
    let bundle_path = BundlePath::validate(&name, limits)
        .map_err(|error| CliError::local(with_suffix(error, path, diagnostics)))?;
    drop(file);
    Ok(Selection {
        files: vec![SelectedFile {
            bundle_path,
            local_path: path.to_path_buf(),
            size_bytes: metadata.len(),
            metadata,
            digest,
        }],
        root: None,
        manifest_path: None,
    })
}

/// Selects a directory the operator confirmed as an explicit build output.
fn select_directory(
    root: &Path,
    options: &SelectionOptions,
    limits: &Limits,
    diagnostics: Diagnostics,
) -> CliResult<Selection> {
    let (_handle, metadata) = safe_fs::open_directory(root, diagnostics)?;
    admit(options.policy, root, &metadata, diagnostics)?;
    let entries = read_sorted(root, diagnostics)?;
    let reasons = layout_reasons(root, &entries);
    if !reasons.is_empty() {
        if !options.allow_repository_layout {
            return Err(CliError::local(Error::InvalidRequest(format!(
                "refusing to upload this directory ({}); pass --allow-repository-layout to upload \
                 it anyway",
                reasons.join("; ")
            ))));
        }
        diagnostics.warn(format!(
            "uploading a directory that would normally be refused ({})",
            reasons.join("; ")
        ));
    }
    let manifest_path = entries
        .iter()
        .find(|(name, _)| name == MANIFEST_FILE_NAME)
        .map(|_| root.join(MANIFEST_FILE_NAME));

    let mut walk = Walk {
        limits,
        policy: options.policy,
        diagnostics,
        warnings: Warnings::new(diagnostics),
        files: Vec::new(),
    };
    for (name, metadata) in &entries {
        walk.entry(root, name, "", 0, metadata)?;
    }
    walk.warnings.finish();
    // Confirm the root is still the directory that was opened before reporting
    // the walk as complete.
    safe_fs::require_unchanged_directory(root, &metadata, diagnostics)?;
    Ok(Selection {
        files: walk.files,
        root: Some(root.to_path_buf()),
        manifest_path,
    })
}

/// Reasons a directory is refused without `--allow-repository-layout`.
///
/// The documented check is a repository marker. A directory that is the
/// operator's home directory or a filesystem root is refused by the same
/// override: those are the trees an accidental recursive upload would sweep up,
/// and the reason is reported so the operator can see what was refused and why.
fn layout_reasons(root: &Path, entries: &[(String, Metadata)]) -> Vec<String> {
    let mut reasons = Vec::new();
    let markers: Vec<&str> = entries
        .iter()
        .filter_map(|(name, _)| {
            REPOSITORY_MARKERS
                .iter()
                .find(|marker| name == **marker)
                .copied()
        })
        .collect();
    if !markers.is_empty() {
        reasons.push(format!(
            "repository markers present: {}",
            markers.join(", ")
        ));
    }
    if let Some(broad) = broad_root_reason(root) {
        reasons.push(broad);
    }
    reasons
}

/// Why `root` is too broad to upload, when it is.
///
/// `HOME` is read from the environment rather than from a passwd lookup: this is
/// a guard against an accident, not an authorization decision, and the operator's
/// own shell already defines which directory that is.
fn broad_root_reason(root: &Path) -> Option<String> {
    let resolved = std::fs::canonicalize(root).ok()?;
    if resolved.parent().is_none() {
        return Some("it is a filesystem root".to_owned());
    }
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    if std::fs::canonicalize(home).ok()? == resolved {
        return Some("it is the operator's home directory".to_owned());
    }
    None
}

/// Depth-first, name-ordered walk with bounded depth and file count.
struct Walk<'a> {
    limits: &'a Limits,
    policy: Option<&'a dyn InputPolicy>,
    diagnostics: Diagnostics,
    warnings: Warnings,
    files: Vec<SelectedFile>,
}

impl Walk<'_> {
    /// Considers one directory entry.
    fn entry(
        &mut self,
        parent: &Path,
        name: &str,
        relative: &str,
        depth: usize,
        metadata: &Metadata,
    ) -> CliResult<()> {
        let path = parent.join(name);
        let bundle_path = if relative.is_empty() {
            name.to_owned()
        } else {
            format!("{relative}/{name}")
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(never_follow(&path, self.diagnostics));
        }
        if file_type.is_dir() {
            if depth >= MAX_DEPTH {
                return Err(CliError::local(Error::LimitExceeded(format!(
                    "the selected directory is nested more than {MAX_DEPTH} levels deep"
                ))));
            }
            if self.representable(&bundle_path, name, &path)?.is_none() {
                return Ok(());
            }
            let (_handle, nested) = safe_fs::open_directory(&path, self.diagnostics)?;
            admit(self.policy, &path, &nested, self.diagnostics)?;
            let entries = read_sorted(&path, self.diagnostics)?;
            for (child, child_metadata) in &entries {
                self.entry(&path, child, &bundle_path, depth + 1, child_metadata)?;
            }
            safe_fs::require_unchanged_directory(&path, &nested, self.diagnostics)?;
            return Ok(());
        }
        if !file_type.is_file() {
            return Err(CliError::local(Error::InvalidPath(format!(
                "refusing a {} in the selected directory; uploaded files must be regular files{}",
                safe_fs::kind_of(metadata),
                self.diagnostics.path_suffix(&path)
            ))));
        }
        if relative.is_empty() && name == MANIFEST_FILE_NAME {
            self.diagnostics
                .note("artifact.json in the selected root is the manifest, not a bundle file");
            return Ok(());
        }
        let Some(bundle_path) = self.representable(&bundle_path, name, &path)? else {
            return Ok(());
        };
        if self.files.len() >= self.limits.max_files as usize {
            return Err(CliError::local(Error::LimitExceeded(format!(
                "the selected directory holds more than {} files, the most this client accepts",
                self.limits.max_files
            ))));
        }
        let (mut file, metadata) = safe_fs::open_regular(&path, self.diagnostics)?;
        admit(self.policy, &path, &metadata, self.diagnostics)?;
        let digest = digest_handle(&mut file, metadata.len(), &path, self.diagnostics)?;
        drop(file);
        if name.starts_with('.') {
            self.warnings.hidden(bundle_path.as_str());
        }
        if looks_like_secret(name) {
            self.warnings.secret(bundle_path.as_str());
        }
        self.files.push(SelectedFile {
            bundle_path,
            local_path: path,
            size_bytes: metadata.len(),
            metadata,
            digest,
        });
        Ok(())
    }

    /// Validates a bundle path.
    ///
    /// Returns `Ok(None)` for an unrepresentable *hidden* entry, which is
    /// skipped with a warning. Every other unrepresentable name is refused,
    /// because silently dropping it would publish a bundle that differs from the
    /// selected directory without saying so.
    fn representable(
        &mut self,
        bundle_path: &str,
        name: &str,
        path: &Path,
    ) -> CliResult<Option<BundlePath>> {
        match BundlePath::validate(bundle_path, self.limits) {
            Ok(path) => Ok(Some(path)),
            Err(error) => {
                if name.starts_with('.') {
                    self.warnings.skipped(bundle_path);
                    Ok(None)
                } else {
                    Err(CliError::local(with_suffix(error, path, self.diagnostics)))
                }
            }
        }
    }
}

/// Citations of the warnings an operator must see, with per-category listing
/// bounded so that a directory full of dotfiles cannot flood stderr.
struct Warnings {
    diagnostics: Diagnostics,
    hidden: Vec<String>,
    secrets: Vec<String>,
    skipped: Vec<String>,
}

impl Warnings {
    fn new(diagnostics: Diagnostics) -> Self {
        Self {
            diagnostics,
            hidden: Vec::new(),
            secrets: Vec::new(),
            skipped: Vec::new(),
        }
    }

    fn hidden(&mut self, bundle_path: &str) {
        let message = format!("including a hidden file: {bundle_path}");
        Self::record(self.diagnostics, &message, &mut self.hidden);
    }

    fn secret(&mut self, bundle_path: &str) {
        let message = format!(
            "a name in the bundle looks like a secret: {bundle_path} (name-based check only)"
        );
        Self::record(self.diagnostics, &message, &mut self.secrets);
    }

    fn skipped(&mut self, bundle_path: &str) {
        // This entry failed canonical validation, so its name is not known to be
        // free of control bytes: sanitize it before it reaches stderr.
        let message = format!(
            "skipping a hidden entry whose canonical bundle path cannot be represented: {}",
            sanitize_text(bundle_path)
        );
        Self::record(self.diagnostics, &message, &mut self.skipped);
    }

    fn record(diagnostics: Diagnostics, message: &str, seen: &mut Vec<String>) {
        if seen.len() < MAX_LISTED_WARNINGS {
            diagnostics.warn(message);
        }
        seen.push(message.to_owned());
    }

    /// Reports the totals, including the checks that prove nothing.
    fn finish(self) {
        if self.hidden.len() + self.secrets.len() > 0 {
            let extra = self.hidden.len().saturating_sub(MAX_LISTED_WARNINGS)
                + self.secrets.len().saturating_sub(MAX_LISTED_WARNINGS);
            self.diagnostics.warn(format!(
                "{} hidden file(s) and {} name(s) that look like secrets are included{}; these are \
                 name-based checks and do not prove the bundle contains no secrets",
                self.hidden.len(),
                self.secrets.len(),
                if extra > 0 {
                    format!(" ({extra} not listed above)")
                } else {
                    String::new()
                }
            ));
        }
        if !self.skipped.is_empty() {
            self.diagnostics.warn(format!(
                "{} hidden entr{} were skipped because a canonical bundle path must not start with \
                 a dot",
                self.skipped.len(),
                if self.skipped.len() == 1 { "y" } else { "ies" }
            ));
        }
    }
}

/// Reads a validated handle through SHA-256, exactly `size_bytes` bytes.
///
/// The caller has already opened the file with `O_NOFOLLOW` and recorded its
/// `fstat` metadata, so the digest is taken from the object that was validated
/// rather than from the path. The buffer is bounded by [`DIGEST_CHUNK_BYTES`]
/// and by the declared length, so neither this file nor the bundle is ever held
/// in memory.
fn digest_handle(
    file: &mut std::fs::File,
    size_bytes: u64,
    path: &Path,
    diagnostics: Diagnostics,
) -> CliResult<Sha256Digest> {
    let capacity = (size_bytes.min(DIGEST_CHUNK_BYTES as u64) as usize).max(1);
    let mut buffer = vec![0u8; capacity];
    let mut hasher = Sha256::new();
    let mut remaining = size_bytes;
    while remaining > 0 {
        let wanted = remaining.min(buffer.len() as u64) as usize;
        let read = file.read(&mut buffer[..wanted]).map_err(|error| {
            CliError::local(Error::InvalidPath(format!(
                "the selected file could not be read: {}{}",
                sanitize_text(&error.to_string()),
                diagnostics.path_suffix(path)
            )))
        })?;
        if read == 0 {
            return Err(CliError::local(Error::InvalidPath(format!(
                "the selected file is shorter than the length that was validated for it{}",
                diagnostics.path_suffix(path)
            ))));
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(Sha256Digest::from_bytes(digest))
}

/// Reads a directory in deterministic (name-ordered) order.
fn read_sorted(directory: &Path, diagnostics: Diagnostics) -> CliResult<Vec<(String, Metadata)>> {
    let entries = std::fs::read_dir(directory).map_err(|error| {
        CliError::local(Error::InvalidPath(format!(
            "the selected directory could not be read: {}{}",
            sanitize_text(&error.to_string()),
            diagnostics.path_suffix(directory)
        )))
    })?;
    let mut collected: Vec<(String, Metadata)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            CliError::local(Error::InvalidPath(format!(
                "the selected directory could not be read: {}{}",
                sanitize_text(&error.to_string()),
                diagnostics.path_suffix(directory)
            )))
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str().map(str::to_owned) else {
            return Err(CliError::local(Error::InvalidPath(format!(
                "a name in the selected directory is not valid UTF-8 and cannot appear in a \
                 bundle path: {}{}",
                sanitize_text(&String::from_utf8_lossy(name.as_encoded_bytes())),
                diagnostics.path_suffix(&entry.path())
            ))));
        };
        let metadata = entry.metadata().map_err(|error| {
            CliError::local(Error::InvalidPath(format!(
                "a directory entry could not be inspected: {}{}",
                sanitize_text(&error.to_string()),
                diagnostics.path_suffix(&entry.path())
            )))
        })?;
        collected.push((name, metadata));
    }
    collected.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(collected)
}

/// The single file name of a selected path.
fn file_name_of(path: &Path, diagnostics: Diagnostics) -> CliResult<String> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some(name) if !name.is_empty() => Ok(name.to_owned()),
        _ => Err(CliError::local(Error::InvalidPath(format!(
            "the selected path has no usable file name{}",
            diagnostics.path_suffix(path)
        )))),
    }
}

/// The refusal for a symlinked input.
fn never_follow(path: &Path, diagnostics: Diagnostics) -> CliError {
    CliError::local(Error::InvalidPath(format!(
        "refusing a symlink input; uploaded inputs must be regular files reached without following \
         links{}",
        diagnostics.path_suffix(path)
    )))
}

/// Appends a local path to an invalid-path message under `--verbose`.
fn with_suffix(error: Error, path: &Path, diagnostics: Diagnostics) -> Error {
    let suffix = diagnostics.path_suffix(path);
    match error {
        Error::InvalidPath(message) => Error::InvalidPath(format!("{message}{suffix}")),
        other => other,
    }
}

/// Whether a file name looks like a secret.
///
/// A name-based heuristic only. It exists to make an operator look twice; it
/// proves nothing, and a hostile agent can name a secret `logo.png`.
fn looks_like_secret(name: &str) -> bool {
    const NAMES: [&str; 14] = [
        ".env",
        ".netrc",
        ".npmrc",
        ".pypirc",
        "credentials",
        "credentials.json",
        "secrets.json",
        "secrets.yaml",
        "secrets.yml",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
        "keystore.json",
    ];
    const EXTENSIONS: [&str; 8] = ["pem", "key", "p12", "pfx", "jks", "keystore", "asc", "gpg"];

    let lower = name.to_ascii_lowercase();
    NAMES.contains(&lower.as_str())
        || lower.starts_with(".env.")
        || lower.starts_with("secrets.")
        || EXTENSIONS
            .iter()
            .any(|extension| lower.ends_with(&format!(".{extension}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostics() -> Diagnostics {
        Diagnostics::new(false, false)
    }

    fn limits() -> Limits {
        Limits::conservative_defaults()
    }

    fn file_options() -> SelectionOptions<'static> {
        SelectionOptions {
            directory: false,
            allow_repository_layout: false,
            policy: None,
        }
    }

    fn directory_options() -> SelectionOptions<'static> {
        SelectionOptions {
            directory: true,
            allow_repository_layout: false,
            policy: None,
        }
    }

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn the_file_count_limit_is_enforced_while_walking() {
        let directory = tempfile::tempdir().unwrap();
        for index in 0..4 {
            write(&directory.path().join(format!("file{index}.txt")), b"x");
        }
        let limits = Limits {
            max_files: 2,
            ..limits()
        };
        let error = select(
            directory.path(),
            &directory_options(),
            &limits,
            diagnostics(),
        )
        .unwrap_err();
        assert_eq!(error.code(), etalink_core::ErrorCode::LimitExceeded);
    }

    #[test]
    fn a_swapped_path_is_refused_before_reading() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("report.html");
        write(&path, b"<html>original</html>");
        let selection = select(&path, &file_options(), &limits(), diagnostics()).unwrap();
        let selected = selection.files.first().unwrap().clone();

        // The classic swap: the validated file is replaced by a symlink to a
        // file the operator did not select.
        let secret = directory.path().join("secret.txt");
        write(&secret, b"token=0123456789abcdef");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&secret, &path).unwrap();

        let error = selected
            .open_for_transfer(diagnostics())
            .expect_err("a swapped path was opened");
        assert_eq!(error.code(), etalink_core::ErrorCode::InvalidPath);
        assert!(
            error.detail().contains("symlink") || error.detail().contains("no longer the file"),
            "{}",
            error.detail()
        );
    }

    #[test]
    fn a_file_replaced_by_a_different_length_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("report.html");
        write(&path, b"<html>first</html>");
        let selection = select(&path, &file_options(), &limits(), diagnostics()).unwrap();
        let selected = selection.files.first().unwrap().clone();
        std::fs::remove_file(&path).unwrap();
        write(&path, b"<html>a much longer second version</html>");
        let error = selected
            .open_for_transfer(diagnostics())
            .expect_err("a replaced file was opened");
        assert_eq!(error.code(), etalink_core::ErrorCode::InvalidPath);
        assert!(
            error.detail().contains("was validated"),
            "{}",
            error.detail()
        );
    }

    #[test]
    fn the_recorded_digest_covers_the_whole_selected_content() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("payload.bin");
        // More than one digest chunk, so every chunk is covered by the anchor.
        let bytes: Vec<u8> = (0..DIGEST_CHUNK_BYTES * 2 + 17)
            .map(|index| (index % 251) as u8)
            .collect();
        write(&path, &bytes);
        let selection = select(&path, &file_options(), &limits(), diagnostics()).unwrap();
        assert_eq!(selection.files[0].size_bytes, bytes.len() as u64);

        let whole: [u8; 32] = Sha256::digest(&bytes).into();
        selection.files[0]
            .verify_sent_content(Sha256Digest::from_bytes(whole), diagnostics())
            .unwrap();

        // A digest of the same bytes without the last one is refused, so the
        // anchor covers the whole content rather than only a prefix of it.
        let truncated: [u8; 32] = Sha256::digest(&bytes[..bytes.len() - 1]).into();
        selection.files[0]
            .verify_sent_content(Sha256Digest::from_bytes(truncated), diagnostics())
            .expect_err("a digest of truncated content was accepted");
    }
}
