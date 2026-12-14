//! Handle-based filesystem checks used for every local input and output.
//!
//! A path is not an object: it can be replaced between the moment it is checked
//! and the moment it is read. Every rule here therefore validates the *opened
//! handle* with `fstat`, and the caller re-verifies that the path still names
//! that handle before it reads:
//!
//! - Inputs are opened with `O_NOFOLLOW`, so a final-component symlink is never
//!   followed, even if it appears between the pre-check and the open.
//! - Only regular files are accepted. FIFOs, sockets, devices, and directories
//!   are refused by name of their kind.
//! - [`open_regular`] returns the `fstat` metadata; [`require_unchanged`]
//!   compares device and inode number against that metadata, so a swap to a
//!   different file (or to a symlink) is refused instead of read.
//! - Downloads are written to an exclusively created temporary file that is
//!   removed on every failure path and published only after the transfer
//!   verified the expected length and digest.
//! - A download destination is resolved relative to a pinned [`DestinationRoot`]
//!   handle. Every component is opened with `O_NOFOLLOW`, and the temporary file
//!   is created, published, and removed relative to a directory handle, so a
//!   directory swapped for a symlink between the check and the write is refused
//!   rather than followed. The deepest existing ancestor is opened before the
//!   response is awaited and held across the wait, so a component replaced by a
//!   *different ordinary directory* is refused by identity comparison before
//!   anything is written, and any missing descendant is later created relative
//!   to that held handle rather than by re-resolving a covered component by
//!   path. Publication without `--force` uses no-replace semantics, so a
//!   destination created during the transfer is preserved.
//!
//! Local paths appear in messages only under `--verbose`; see
//! [`Diagnostics`].

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use tokio::fs::File as AsyncFile;

use etalink_core::Error;

use crate::diagnostics::Diagnostics;

/// Opens an existing regular file without following a symlink.
///
/// Returns the open handle and its `fstat` metadata: the handle is the object
/// the caller selected, and the path is only a name for it.
pub fn open_regular(path: &Path, diagnostics: Diagnostics) -> Result<(File, Metadata), Error> {
    // A pre-check gives a precise message for the common case (the path is a
    // symlink or a special file right now); the `fstat` check on the handle
    // after the open is what makes the rule race-safe. Opening a FIFO or a
    // device can itself fail with a confusing errno, so the kind is reported
    // from the pre-check when it is already known.
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && !metadata.is_file()
    {
        return Err(refuse(kind_of(&metadata), diagnostics.path_suffix(path)));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| open_error(path, error, diagnostics))?;
    let metadata = file
        .metadata()
        .map_err(|error| describe(error, diagnostics.path_suffix(path)))?;
    if !metadata.is_file() {
        return Err(refuse(kind_of(&metadata), diagnostics.path_suffix(path)));
    }
    Ok((file, metadata))
}

/// Opens an existing directory without following a symlink.
pub fn open_directory(path: &Path, diagnostics: Diagnostics) -> Result<(File, Metadata), Error> {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(refuse(kind_of(&metadata), diagnostics.path_suffix(path)));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
        .map_err(|error| open_error(path, error, diagnostics))?;
    let metadata = file
        .metadata()
        .map_err(|error| describe(error, diagnostics.path_suffix(path)))?;
    if !metadata.is_dir() {
        return Err(Error::InvalidPath(format!(
            "refusing a {} input where a directory was required{}",
            kind_of(&metadata),
            diagnostics.path_suffix(path)
        )));
    }
    Ok((file, metadata))
}

/// True when both metadata values describe the same filesystem object.
pub fn same_file(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

/// Confirms that `path` still names the object `expected` was taken from.
///
/// Call this immediately before reading a file that was validated earlier: a
/// replacement (including a replacement by a symlink or a directory) is refused
/// rather than read.
pub fn require_unchanged(
    path: &Path,
    expected: &Metadata,
    diagnostics: Diagnostics,
) -> Result<(), Error> {
    let current = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Err(describe(error, diagnostics.path_suffix(path)));
        }
    };
    if !current.is_file() || !same_file(&current, expected) {
        return Err(Error::InvalidPath(format!(
            "the selected path is no longer the file that was validated; refusing to read it{}",
            diagnostics.path_suffix(path)
        )));
    }
    Ok(())
}

/// Confirms that `path` still names the directory `expected` was taken from.
pub fn require_unchanged_directory(
    path: &Path,
    expected: &Metadata,
    diagnostics: Diagnostics,
) -> Result<(), Error> {
    let current = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Err(describe(error, diagnostics.path_suffix(path)));
        }
    };
    if !current.is_dir() || !same_file(&current, expected) {
        return Err(Error::InvalidPath(format!(
            "the selected directory is no longer the one that was validated; refusing to upload \
             it{}",
            diagnostics.path_suffix(path)
        )));
    }
    Ok(())
}

/// The kind of a filesystem object, for a refusal message.
pub fn kind_of(metadata: &Metadata) -> &'static str {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        "symlink"
    } else if file_type.is_dir() {
        "directory"
    } else if file_type.is_fifo() {
        "FIFO"
    } else if file_type.is_socket() {
        "socket"
    } else if file_type.is_block_device() {
        "block device"
    } else if file_type.is_char_device() {
        "character device"
    } else {
        "special file"
    }
}

/// A pinned destination root directory.
///
/// The directory is opened once, before the first transfer, and every later
/// lookup, creation, and publication is a `*at` operation relative to that
/// handle or to a handle opened from it. Each path component is opened with
/// `O_NOFOLLOW`, so a directory that is replaced by a symlink after it was
/// checked cannot redirect a write outside the pinned root: the relative open
/// fails instead of following the new link. This is why the download paths no
/// longer resolve a parent by absolute path after checking it.
#[derive(Debug)]
pub struct DestinationRoot {
    handle: OwnedFd,
    display: PathBuf,
}

impl DestinationRoot {
    /// Opens `path` as the destination root.
    ///
    /// When `create` is true the directory and its parents are created when
    /// absent, as a multi-file destination requires. The final component is
    /// never followed through a symlink.
    pub fn open(path: &Path, create: bool, diagnostics: Diagnostics) -> Result<Self, Error> {
        if create && std::fs::symlink_metadata(path).is_err() {
            std::fs::create_dir_all(path).map_err(|error| {
                Error::InvalidPath(format!(
                    "the output directory could not be created: {}{}",
                    crate::diagnostics::sanitize_text(&error.to_string()),
                    diagnostics.path_suffix(path)
                ))
            })?;
        }
        let handle = rustix::fs::openat(
            rustix::fs::CWD,
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| root_error(path, error, create, diagnostics))?;
        Ok(Self {
            handle,
            display: path.to_path_buf(),
        })
    }

    /// The operator-supplied path of this root, for diagnostics only.
    pub fn display(&self) -> &Path {
        &self.display
    }

    /// Resolves the directory that holds one destination, relative to this root.
    ///
    /// `components` are the directory components between the root and the file
    /// name. With `create`, missing intermediate directories are created; with
    /// `create` false a missing component yields `Ok(None)`. Every component is
    /// opened without following a symlink, so a component that was swapped for a
    /// symlink is refused rather than followed.
    pub fn resolve_parent(
        &self,
        components: &[OsString],
        create: bool,
        diagnostics: Diagnostics,
    ) -> Result<Option<OwnedFd>, Error> {
        self.resolve_under(&self.handle, components, create, diagnostics)
    }

    /// Resolves `components` relative to an already-open ancestor directory.
    ///
    /// `ancestor` is a directory handle the caller has already verified and
    /// pinned; it is never re-resolved by path, so a component above it that was
    /// replaced after the verification cannot redirect this walk. With `create`,
    /// missing intermediate directories are created relative to that handle;
    /// with `create` false a missing component yields `Ok(None)`. Every
    /// component is opened without following a symlink.
    pub fn resolve_under(
        &self,
        ancestor: &OwnedFd,
        components: &[OsString],
        create: bool,
        diagnostics: Diagnostics,
    ) -> Result<Option<OwnedFd>, Error> {
        let mut current = duplicate(ancestor)?;
        for component in components {
            if create {
                match rustix::fs::mkdirat(&current, component, Mode::from_bits_truncate(0o755)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(self.component_error(component, error, diagnostics)),
                }
            }
            match rustix::fs::openat(
                &current,
                component,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(opened) => current = opened,
                Err(Errno::NOENT) if !create => return Ok(None),
                Err(error) => return Err(self.component_error(component, error, diagnostics)),
            }
        }
        Ok(Some(current))
    }

    /// Opens the longest existing prefix of `components`, relative to this root.
    ///
    /// Returns the handle of the deepest existing ancestor and the number of
    /// leading components it covers. Nothing is created and a missing component
    /// ends the walk, so a caller can hold this handle across a network wait and
    /// confirm afterwards that no covered component was replaced. Every
    /// component is opened without following a symlink, so a component that is
    /// already a symlink is refused rather than followed.
    pub fn resolve_existing_ancestor(
        &self,
        components: &[OsString],
        diagnostics: Diagnostics,
    ) -> Result<(OwnedFd, usize), Error> {
        let mut current = duplicate(&self.handle)?;
        let mut depth = 0;
        for component in components {
            match rustix::fs::openat(
                &current,
                component,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(opened) => {
                    current = opened;
                    depth += 1;
                }
                Err(Errno::NOENT) => break,
                Err(error) => return Err(self.component_error(component, error, diagnostics)),
            }
        }
        Ok((current, depth))
    }

    /// Builds the refusal for a destination component that could not be used.
    fn component_error(&self, component: &OsStr, error: Errno, diagnostics: Diagnostics) -> Error {
        let path = self.display.join(component);
        let suffix = diagnostics.path_suffix(&path);
        match error {
            Errno::LOOP => Error::InvalidPath(format!(
                "refusing a symlinked destination directory{suffix}"
            )),
            Errno::NOTDIR => Error::InvalidPath(format!(
                "a destination path component is not a directory{suffix}"
            )),
            _ => Error::InvalidPath(format!(
                "the destination directory could not be opened: {}{suffix}",
                crate::diagnostics::sanitize_text(&error.to_string())
            )),
        }
    }
}

/// Refuses a destination that already exists, unless `force` allows replacing it.
///
/// The check is `fstatat` relative to the pinned `parent`, so a destination
/// swapped for a symlink after this check cannot be followed.
pub fn refuse_existing_destination(
    parent: &OwnedFd,
    destination: &OsStr,
    force: bool,
    diagnostics: Diagnostics,
) -> Result<(), Error> {
    match rustix::fs::statat(parent, destination, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(Error::InvalidPath(format!(
            "the destination could not be inspected: {}{}",
            crate::diagnostics::sanitize_text(&error.to_string()),
            diagnostics.path_suffix(Path::new(destination))
        ))),
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::Symlink => Err(Error::InvalidPath(format!(
                "refusing to replace a symlink destination{}",
                diagnostics.path_suffix(Path::new(destination))
            ))),
            FileType::Directory => Err(Error::InvalidRequest(format!(
                "the destination is a directory{}",
                diagnostics.path_suffix(Path::new(destination))
            ))),
            _ if force => Ok(()),
            _ => Err(existing_refusal(destination, diagnostics)),
        },
    }
}

/// True when both directory handles name the same filesystem object.
///
/// Used to confirm that a parent directory resolved before a transfer is still
/// the directory the temporary file was written through after it.
pub fn same_directory(left: &OwnedFd, right: &OwnedFd) -> Result<bool, Error> {
    let left = fstat(left)?;
    let right = fstat(right)?;
    Ok(left.st_dev == right.st_dev && left.st_ino == right.st_ino)
}

/// A download in progress, created relative to a pinned parent directory.
///
/// The file is created exclusively with owner-only permissions, is removed on
/// every failure path, and is published under its final name only after the
/// transfer verified the committed length and digest.
#[derive(Debug)]
pub struct TemporaryDownload {
    parent: OwnedFd,
    name: OsString,
    file: Option<AsyncFile>,
    persisted: bool,
}

impl TemporaryDownload {
    /// Creates a temporary file named `name` inside the pinned `parent`.
    pub fn create(
        parent: OwnedFd,
        name: OsString,
        diagnostics: Diagnostics,
    ) -> Result<Self, Error> {
        let handle = rustix::fs::openat(
            &parent,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|error| {
            Error::InvalidPath(format!(
                "the temporary file could not be created: {}{}",
                crate::diagnostics::sanitize_text(&error.to_string()),
                diagnostics.path_suffix(Path::new(&name))
            ))
        })?;
        Ok(Self {
            parent,
            name,
            file: Some(AsyncFile::from_std(std::fs::File::from(handle))),
            persisted: false,
        })
    }

    /// Writes one chunk.
    pub async fn write_all(&mut self, chunk: &[u8], diagnostics: Diagnostics) -> Result<(), Error> {
        use tokio::io::AsyncWriteExt;

        match self.file.as_mut() {
            Some(file) => file
                .write_all(chunk)
                .await
                .map_err(|error| describe(error, diagnostics.path_suffix(Path::new(&self.name)))),
            None => Err(Error::Internal(
                "the temporary file was already published".to_owned(),
            )),
        }
    }

    /// Flushes the contents and publishes the temporary file as `destination`.
    ///
    /// Without `force` the publication has no-replace semantics, so a
    /// destination created after the transfer started is preserved and refused;
    /// with `force` the destination is replaced atomically. The publication is
    /// relative to the pinned parent, so it cannot be redirected by a swap.
    pub async fn persist_into(
        mut self,
        destination: &OsStr,
        force: bool,
        diagnostics: Diagnostics,
    ) -> Result<(), Error> {
        if let Some(file) = self.file.take() {
            file.sync_all().await.map_err(|error| {
                describe(error, diagnostics.path_suffix(Path::new(destination)))
            })?;
            drop(file);
        }
        commit(&self.parent, &self.name, destination, force, diagnostics)?;
        self.persisted = true;
        Ok(())
    }
}

impl Drop for TemporaryDownload {
    fn drop(&mut self) {
        if self.persisted {
            return;
        }
        drop(self.file.take());
        let _ = rustix::fs::unlinkat(&self.parent, &self.name, AtFlags::empty());
    }
}

/// Publishes `temporary` as `destination` relative to the pinned `parent`.
///
/// Without `force` nothing is replaced: an existing destination is refused.
pub fn commit(
    parent: &OwnedFd,
    temporary: &OsStr,
    destination: &OsStr,
    force: bool,
    diagnostics: Diagnostics,
) -> Result<(), Error> {
    if force {
        return rustix::fs::renameat(parent, temporary, parent, destination)
            .map_err(|error| commit_error(destination, error, diagnostics));
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        match rustix::fs::renameat_with(
            parent,
            temporary,
            parent,
            destination,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => return Ok(()),
            Err(Errno::EXIST) => return Err(existing_refusal(destination, diagnostics)),
            // A filesystem that cannot express `RENAME_NOREPLACE` falls through
            // to the atomic hard-link commit below.
            Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {}
            Err(error) => return Err(commit_error(destination, error, diagnostics)),
        }
    }
    #[cfg(target_os = "macos")]
    {
        match rustix::fs::renameat_with(
            parent,
            temporary,
            parent,
            destination,
            rustix::fs::RenameFlags::EXCL,
        ) {
            Ok(()) => return Ok(()),
            Err(Errno::EXIST) => return Err(existing_refusal(destination, diagnostics)),
            // A filesystem that cannot express `RENAME_EXCL` falls through to
            // the atomic hard-link commit below.
            Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {}
            Err(error) => return Err(commit_error(destination, error, diagnostics)),
        }
    }
    link_no_replace(parent, temporary, destination, diagnostics)
}

/// Publishes with a hard link, which fails when the destination already exists.
fn link_no_replace(
    parent: &OwnedFd,
    temporary: &OsStr,
    destination: &OsStr,
    diagnostics: Diagnostics,
) -> Result<(), Error> {
    match rustix::fs::linkat(parent, temporary, parent, destination, AtFlags::empty()) {
        Ok(()) => {
            let _ = rustix::fs::unlinkat(parent, temporary, AtFlags::empty());
            Ok(())
        }
        Err(Errno::EXIST) => Err(existing_refusal(destination, diagnostics)),
        Err(error) => Err(commit_error(destination, error, diagnostics)),
    }
}

/// The refusal for a destination that exists and must not be replaced.
fn existing_refusal(destination: &OsStr, diagnostics: Diagnostics) -> Error {
    Error::InvalidRequest(format!(
        "refusing to replace an existing file; pass --force to replace it{}",
        diagnostics.path_suffix(Path::new(destination))
    ))
}

/// Builds the refusal for a publication that failed for an I/O reason.
fn commit_error(destination: &OsStr, error: Errno, diagnostics: Diagnostics) -> Error {
    Error::InvalidPath(format!(
        "the destination could not be written: {}{}",
        crate::diagnostics::sanitize_text(&error.to_string()),
        diagnostics.path_suffix(Path::new(destination))
    ))
}

/// Builds the refusal for a destination root that could not be opened.
fn root_error(path: &Path, error: Errno, create: bool, diagnostics: Diagnostics) -> Error {
    let suffix = diagnostics.path_suffix(path);
    match error {
        Errno::LOOP => {
            Error::InvalidPath(format!("refusing a symlink destination directory{suffix}"))
        }
        Errno::NOENT => {
            Error::InvalidPath(format!("the destination directory does not exist{suffix}"))
        }
        Errno::NOTDIR if create => Error::InvalidRequest(format!(
            "the output path must be a directory for a version with several files{suffix}"
        )),
        Errno::NOTDIR => Error::InvalidPath(format!("the destination is not a directory{suffix}")),
        _ => Error::InvalidPath(format!(
            "the destination directory could not be opened: {}{suffix}",
            crate::diagnostics::sanitize_text(&error.to_string())
        )),
    }
}

/// Duplicates an open directory handle, without echoing any path.
fn duplicate(handle: &OwnedFd) -> Result<OwnedFd, Error> {
    handle.try_clone().map_err(|error| {
        Error::Internal(format!(
            "the destination directory could not be duplicated: {}",
            crate::diagnostics::sanitize_text(&error.to_string())
        ))
    })
}

/// `fstat` on an open directory handle, without echoing the path.
fn fstat(handle: &OwnedFd) -> Result<rustix::fs::Stat, Error> {
    rustix::fs::fstat(handle).map_err(|error| {
        Error::InvalidPath(format!(
            "the destination directory could not be inspected: {}",
            crate::diagnostics::sanitize_text(&error.to_string())
        ))
    })
}

/// Builds the refusal for a non-regular input.
fn refuse(kind: &str, suffix: String) -> Error {
    Error::InvalidPath(format!(
        "refusing a {kind} input; uploaded inputs must be regular files reached without following links{suffix}"
    ))
}

/// Maps an open failure onto a typed error without echoing the path unless the
/// operator asked for it.
fn open_error(path: &Path, error: io::Error, diagnostics: Diagnostics) -> Error {
    let suffix = diagnostics.path_suffix(path);
    // `O_NOFOLLOW` on a symlink fails with `ELOOP`; the stable `ErrorKind` for
    // it is still unstable, so the constant is compared directly.
    if error.raw_os_error() == Some(libc::ELOOP) {
        return Error::InvalidPath(format!(
            "refusing a symlink input; uploaded inputs must be regular files reached without following links{suffix}"
        ));
    }
    if error.kind() == io::ErrorKind::NotFound {
        return Error::InvalidPath(format!("the selected path does not exist{suffix}"));
    }
    describe(error, suffix)
}

/// Builds an [`Error::InvalidPath`] from an I/O failure.
fn describe(error: io::Error, suffix: String) -> Error {
    let kind = error.kind();
    if kind == io::ErrorKind::NotFound {
        return Error::InvalidPath(format!("the selected path does not exist{suffix}"));
    }
    Error::InvalidPath(format!(
        "the selected path could not be used: {}{suffix}",
        crate::diagnostics::sanitize_text(&error.to_string())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostics() -> Diagnostics {
        Diagnostics::new(false, false)
    }

    #[test]
    fn temporary_creation_never_replaces_an_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("taken.tmp"), b"keep me").unwrap();
        let root = DestinationRoot::open(directory.path(), false, diagnostics()).unwrap();
        let parent = root
            .resolve_parent(&[], false, diagnostics())
            .unwrap()
            .unwrap();
        let error = TemporaryDownload::create(parent, OsString::from("taken.tmp"), diagnostics())
            .unwrap_err();
        assert_eq!(
            std::fs::read(directory.path().join("taken.tmp")).unwrap(),
            b"keep me"
        );
        assert!(
            error.to_string().contains("could not be created"),
            "{error}"
        );
    }
}
