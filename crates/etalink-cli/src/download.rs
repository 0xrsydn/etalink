//! `download`: stream the newest version of an artifact into a destination.
//!
//! Each file is streamed straight into a temporary file inside the destination
//! directory and published only after both the committed length and the
//! committed digest verified, so:
//!
//! - a whole file is never held in memory;
//! - an interrupted or oversized transfer leaves no destination file, and the
//!   temporary file is removed on every failure path;
//! - a destination is never replaced unless the operator passed `--force`.
//!
//! A version whose inventory holds one file is written to `--output` itself;
//! several files are written under `--output`, which is then a directory. The
//! inventory is validated as a whole before anything is written — canonical
//! paths, unique paths and file identifiers, positive and bounded sizes — and
//! the destination root is opened once as a capability handle.
//!
//! Every later lookup, creation, and publication is relative to that handle:
//! each directory component is opened with `O_NOFOLLOW`, so a component swapped
//! for a symlink is refused instead of followed.
//!
//! The destination parent is pinned across the network wait. Before the request
//! the deepest existing ancestor of the destination is opened and held; after
//! the response arrives that prefix is re-resolved from the pinned root and must
//! name the same directory, so a component replaced by a *different ordinary
//! directory* while the response was awaited is refused as `invalid_path`
//! instead of silently accepted. Missing descendant directories are created only
//! after the response has arrived and the held ancestor has been verified,
//! relative to that held handle — never by re-resolving a covered component by
//! path. The resolved final parent is kept through the transfer and the
//! post-transfer re-resolution check, and publication happens through it.
//!
//! Publication without `--force` uses no-replace semantics, so a destination
//! created during the transfer is preserved and refused rather than silently
//! replaced.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use etalink_core::{ArtifactId, Error, InventoryEntry, VersionId};

use crate::cli::DownloadArgs;
use crate::client::ApiClient;
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::failure::{CliError, CliResult};
use crate::report::{DownloadReport, Executed};
use crate::safe_fs::{
    DestinationRoot, TemporaryDownload, refuse_existing_destination, same_directory,
};
use crate::settings::Settings;

/// Runs `download`.
pub async fn execute(
    args: &DownloadArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
) -> Executed<DownloadReport> {
    // A server may allow more files than the default `maxFiles`.
    let limits = crate::capabilities::local_limits();
    let artifact_id = ArtifactId::parse(&args.artifact_id).map_err(CliError::local)?;
    let credential = credential::load(&settings.credential, diagnostics)?;
    let client = ApiClient::new(settings, credential)?;

    let version = client.newest_version(&artifact_id).await?;
    let detail = client
        .version_detail(&artifact_id, &version.version_id)
        .await?;
    // Everything the server sends is validated before it is used: every path
    // against the canonical bundle rules, and the inventory as a whole so that a
    // duplicate path cannot make the same destination be written twice, a
    // zero-length entry cannot make the length check vacuous, and an entry
    // beyond this client's documented limits is refused rather than streamed.
    detail.inventory.validate(&limits)?;
    let entries = detail.inventory.entries();

    let single = entries.len() == 1;
    // The root is opened once and pinned. A single file is written to
    // `--output`, so its parent directory is the root; a bundle is written under
    // `--output`, which is the root. Every write below is relative to this
    // handle, so replacing a path afterwards cannot redirect it.
    let root = if single {
        let parent = output_parent(&args.output, diagnostics)?;
        DestinationRoot::open(&parent, false, diagnostics)?
    } else {
        DestinationRoot::open(&args.output, true, diagnostics)?
    };

    let mut report = DownloadReport {
        artifact_id: detail.artifact_id.clone(),
        version_id: detail.version_id.clone(),
        file_count: 0,
        bytes_written: 0,
        paths: Vec::new(),
    };
    for entry in entries {
        let (parents, name) = destination_parts(&args.output, single, entry, diagnostics)?;
        let written = download_one(
            &client,
            &detail.artifact_id,
            &detail.version_id,
            entry,
            &root,
            &parents,
            &name,
            args.force,
            diagnostics,
        )
        .await?;
        report.file_count += 1;
        report.bytes_written = report.bytes_written.saturating_add(written);
        report.paths.push(entry.path.clone());
    }
    Ok(report)
}

/// The directory that holds a single-file destination.
fn output_parent(output: &Path, diagnostics: Diagnostics) -> CliResult<PathBuf> {
    match output.parent() {
        // A bare file name has the current directory as its parent.
        Some(parent) if parent.as_os_str().is_empty() => Ok(PathBuf::from(".")),
        Some(parent) => Ok(parent.to_path_buf()),
        None => Err(CliError::local(Error::InvalidPath(format!(
            "the output path has no parent directory{}",
            diagnostics.path_suffix(output)
        )))),
    }
}

/// The directory components and the file name of one destination.
///
/// A single-file version writes to `--output` itself; a bundle writes each
/// inventory path under the output root. The inventory path is already
/// canonical, so its `/`-separated segments are non-empty names.
fn destination_parts(
    output: &Path,
    single: bool,
    entry: &InventoryEntry,
    diagnostics: Diagnostics,
) -> CliResult<(Vec<OsString>, OsString)> {
    if single {
        let name = output.file_name().ok_or_else(|| {
            CliError::local(Error::InvalidPath(format!(
                "the output path has no file name{}",
                diagnostics.path_suffix(output)
            )))
        })?;
        return Ok((Vec::new(), name.to_os_string()));
    }
    let mut components: Vec<OsString> = entry.path.split('/').map(OsString::from).collect();
    let name = components.pop().ok_or_else(|| {
        CliError::local(Error::Internal(
            "a validated inventory path had no final segment".to_owned(),
        ))
    })?;
    Ok((components, name))
}

/// The operator-visible path of one destination, for diagnostics only.
fn destination_path(root: &DestinationRoot, parents: &[OsString], name: &OsStr) -> PathBuf {
    let mut path = root.display().to_path_buf();
    for component in parents {
        path.push(component);
    }
    path.push(name);
    path
}

/// Downloads one inventory entry to the destination under the pinned root.
#[allow(clippy::too_many_arguments)]
async fn download_one(
    client: &ApiClient,
    artifact_id: &ArtifactId,
    version_id: &VersionId,
    entry: &InventoryEntry,
    root: &DestinationRoot,
    parents: &[OsString],
    name: &OsStr,
    force: bool,
    diagnostics: Diagnostics,
) -> CliResult<u64> {
    let display = destination_path(root, parents, name);
    // Establish the destination parent before the transfer and keep the handle
    // of the deepest existing ancestor. That handle is held across the network
    // wait, so a component replaced while the response is awaited is detected
    // afterwards by identity instead of being re-accepted by path. Nothing is
    // created here: missing descendant directories are created only after the
    // response arrives and the held ancestor has been verified unchanged. When
    // the whole parent chain already exists, a destination that is present is
    // refused before any bytes move.
    let (established, established_depth) = root.resolve_existing_ancestor(parents, diagnostics)?;
    if established_depth == parents.len() {
        refuse_existing_destination(&established, name, force, diagnostics)?;
    }

    let mut stream = client
        .open_file_download(artifact_id, version_id, &entry.file_id)
        .await?;
    if let Some(length) = stream.content_length()
        && length != entry.size_bytes
    {
        return Err(CliError::local(Error::Unavailable(format!(
            "the server announced {length} bytes for {} but the committed length is {}",
            entry.path, entry.size_bytes
        ))));
    }

    // Re-resolve the prefix that existed before the response, this time from the
    // pinned root, and require it to name the same directory as the handle held
    // across the wait. A component swapped for a symlink is refused by the
    // relative open; a component replaced by a different ordinary directory is
    // refused by the identity comparison. Missing descendants are then created
    // relative to the verified handle, never by re-resolving a covered component
    // by path.
    let current = root
        .resolve_parent(&parents[..established_depth], false, diagnostics)?
        .ok_or_else(|| {
            CliError::local(Error::InvalidPath(format!(
                "the destination directory disappeared during the transfer{}",
                diagnostics.path_suffix(&display)
            )))
        })?;
    if !same_directory(&established, &current).map_err(CliError::local)? {
        return Err(CliError::local(Error::InvalidPath(format!(
            "the destination directory changed during the transfer; refusing to write the download{}",
            diagnostics.path_suffix(&display)
        ))));
    }
    let parent = root
        .resolve_under(
            &established,
            &parents[established_depth..],
            true,
            diagnostics,
        )?
        .ok_or_else(|| {
            CliError::local(Error::Internal(
                "the destination directory could not be resolved".to_owned(),
            ))
        })?;
    let written_through = parent.try_clone().map_err(|error| {
        CliError::local(Error::Internal(format!(
            "the destination directory could not be duplicated: {}",
            crate::diagnostics::sanitize_text(&error.to_string())
        )))
    })?;

    let temporary_name = format!(
        ".artifact-download-{}-{}.tmp",
        entry.file_id,
        std::process::id()
    );
    let mut temporary =
        TemporaryDownload::create(parent, OsString::from(temporary_name), diagnostics)?;
    let mut written: u64 = 0;
    while let Some(count) = stream.write_next(&mut temporary, diagnostics).await? {
        written = written.saturating_add(count as u64);
        if written > entry.size_bytes {
            return Err(CliError::local(Error::Unavailable(format!(
                "the server sent more than the committed {} bytes for {}",
                entry.size_bytes, entry.path
            ))));
        }
    }
    if written != entry.size_bytes {
        return Err(CliError::local(Error::Unavailable(format!(
            "the server sent {written} bytes for {} but the committed length is {}",
            entry.path, entry.size_bytes
        ))));
    }
    if stream.digest() != entry.sha256 {
        return Err(CliError::local(Error::Unavailable(format!(
            "the bytes received for {} do not match the committed digest",
            entry.path
        ))));
    }

    // Re-resolve the parent chain and require it to be the directory the
    // temporary file was written through. A component swapped during the
    // transfer is refused before publication.
    let rechecked = root
        .resolve_parent(parents, false, diagnostics)?
        .ok_or_else(|| {
            CliError::local(Error::InvalidPath(format!(
                "the destination directory disappeared during the transfer{}",
                diagnostics.path_suffix(&display)
            )))
        })?;
    if !same_directory(&written_through, &rechecked).map_err(CliError::local)? {
        return Err(CliError::local(Error::InvalidPath(format!(
            "the destination directory changed during the transfer; refusing to publish the download{}",
            diagnostics.path_suffix(&display)
        ))));
    }

    temporary
        .persist_into(name, force, diagnostics)
        .await
        .map_err(CliError::local)?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use etalink_core::{FileId, InventoryEntry, MediaType, Sha256Digest};

    fn diagnostics() -> Diagnostics {
        Diagnostics::new(false, false)
    }

    fn entry(path: &str, size_bytes: u64) -> InventoryEntry {
        InventoryEntry {
            file_id: FileId::parse("fl_00000000000000000000000000000021").unwrap(),
            path: path.to_owned(),
            size_bytes,
            sha256: Sha256Digest::from_bytes([0x11; 32]),
            media_type: MediaType::parse("application/octet-stream").unwrap(),
        }
    }

    #[test]
    fn an_output_without_a_name_or_parent_is_refused() {
        assert!(output_parent(Path::new("/"), diagnostics()).is_err());
        assert!(
            destination_parts(
                Path::new(".."),
                true,
                &entry("index.html", 7),
                diagnostics()
            )
            .is_err()
        );
    }
}
