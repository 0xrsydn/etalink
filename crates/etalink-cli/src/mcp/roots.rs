//! Confinement of model-supplied paths to the operator's `--root` directories.
//!
//! A path from a tool call is untrusted. It is accepted only when it is
//! absolute, already in normal form, and inside a root, and when resolving it
//! under that root's pinned handle without following any symbolic link succeeds:
//! on Linux via `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
//! RESOLVE_NO_MAGICLINKS)`, and on other Unix systems (such as macOS) by
//! walking each component relative to the pinned root handle with `openat` and
//! `O_NOFOLLOW`. A path that would need normalizing is refused, never
//! normalized into a permitted one.
//!
//! [`Roots`] is also the [`InputPolicy`] of every selection the adapter runs:
//! each handle the selection opens must be the object that the confined
//! resolution of its path names (same device and inode). Selection opens by
//! path; this ties what it read to a path that is inside a root and passes no
//! symbolic link, at the moment it was read.
//!
//! This confines what the adapter reads. It does not isolate an agent that also
//! has a shell as the same Unix user (`docs/reference-design/SECURITY.md`
//! section 6).

use std::fs::Metadata;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use etalink_core::Error;
#[cfg(target_os = "linux")]
use rustix::fs::ResolveFlags;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::diagnostics::{Diagnostics, sanitize_text};
use crate::failure::{CliError, CliResult};
use crate::selection::InputPolicy;

/// One configured root.
#[derive(Debug)]
struct Root {
    /// The root as configured: absolute and in normal form.
    path: String,
    /// The directory, opened once at startup (`O_PATH`).
    handle: OwnedFd,
}

/// The configured roots.
#[derive(Debug)]
pub struct Roots {
    roots: Vec<Root>,
}

impl Roots {
    /// Opens every root. Each must be absolute, in normal form, an existing
    /// directory, and not the filesystem root. On Linux, the kernel must also
    /// support `openat2`: a server that cannot confine paths does not start.
    pub fn open(paths: &[PathBuf]) -> CliResult<Self> {
        let mut roots = Vec::with_capacity(paths.len());
        for path in paths {
            let text = path
                .to_str()
                .ok_or_else(|| startup("a --root is not valid UTF-8"))?;
            if let Err(reason) = normal_form(text) {
                return Err(startup(&format!("a --root {reason}")));
            }
            if text == "/" {
                return Err(startup("a --root must not be the filesystem root"));
            }
            // The operator's own path may pass through a symbolic link (a home
            // directory on another volume, say); it is trusted configuration.
            // Model paths are resolved under this handle without links.
            let handle = open_root_handle(text)
                .map_err(|_| startup("a --root is not an existing directory"))?;
            match beneath(&handle, ".") {
                Ok(_) => {}
                Err(Errno::NOSYS) => {
                    return Err(startup(
                        "this kernel has no openat2 (Linux 5.6 or later), so tool paths cannot be \
                         confined; the server does not start with --root",
                    ));
                }
                Err(_) => return Err(startup("a --root could not be opened for confinement")),
            }
            roots.push(Root {
                path: text.to_owned(),
                handle,
            });
        }
        Ok(Self { roots })
    }

    /// Whether no root is configured.
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// The configured roots, as the operator wrote them.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.roots.iter().map(|root| root.path.as_str())
    }

    /// Checks a path from a tool call before any command sees it: the lexical
    /// rules, then a confined resolution. Returns the path to hand to the
    /// command.
    pub fn check(&self, raw: &str, diagnostics: Diagnostics) -> CliResult<PathBuf> {
        let path = Path::new(raw);
        self.resolve(path, diagnostics)?;
        Ok(path.to_path_buf())
    }

    /// Resolves `path` under its root and returns the `fstat` record of what
    /// it names.
    fn resolve(&self, path: &Path, diagnostics: Diagnostics) -> CliResult<rustix::fs::Stat> {
        let refuse = |reason: &str| {
            CliError::local(Error::InvalidPath(format!(
                "{reason}{}",
                diagnostics.path_suffix(path)
            )))
        };
        let text = path
            .to_str()
            .ok_or_else(|| refuse("the path is not valid UTF-8"))?;
        normal_form(text).map_err(|reason| refuse(&format!("the path {reason}")))?;
        let (root, rest) = self
            .root_of(text)
            .ok_or_else(|| refuse("the path is outside every --root of this server"))?;
        let handle = beneath(&root.handle, rest).map_err(|errno| {
            refuse(match errno {
                Errno::LOOP => "the path passes through a symbolic link",
                Errno::XDEV => "the path leaves its --root",
                Errno::NOENT => "the path does not exist",
                Errno::NOTDIR => "a component of the path is not a directory",
                Errno::ACCESS => "the path is not accessible",
                Errno::AGAIN => "the directory tree changed while the path was resolved",
                _ => "the path could not be resolved under its --root",
            })
        })?;
        rustix::fs::fstat(&handle).map_err(|errno| {
            refuse(&format!(
                "the path could not be inspected: {}",
                sanitize_text(&errno.to_string())
            ))
        })
    }

    /// The most specific root that contains `path`, with the rest of the path
    /// relative to it (`.` for the root itself).
    fn root_of<'a>(&self, path: &'a str) -> Option<(&Root, &'a str)> {
        self.roots
            .iter()
            .filter_map(|root| {
                if path == root.path {
                    Some((root, "."))
                } else {
                    path.strip_prefix(root.path.as_str())
                        .and_then(|rest| rest.strip_prefix('/'))
                        .map(|rest| (root, rest))
                }
            })
            .max_by_key(|(root, _)| root.path.len())
    }
}

impl InputPolicy for Roots {
    fn admit(&self, path: &Path, opened: &Metadata, diagnostics: Diagnostics) -> CliResult<()> {
        let confined = self.resolve(path, diagnostics)?;
        // `st_dev` is signed (`i32`) on macOS and unsigned (`u64`) on Linux;
        // widen both sides to `i128` for a lossless cross-platform comparison.
        if i128::from(confined.st_dev) != i128::from(opened.dev())
            || i128::from(confined.st_ino) != i128::from(opened.ino())
        {
            return Err(CliError::local(Error::InvalidPath(format!(
                "the path no longer names the object that was opened; it changed while it was \
                 read{}",
                diagnostics.path_suffix(path)
            ))));
        }
        Ok(())
    }
}

/// Opens a configured root directory handle.
#[cfg(target_os = "linux")]
fn open_root_handle(path: &str) -> Result<OwnedFd, Errno> {
    rustix::fs::open(
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Opens a configured root directory handle on non-Linux Unix systems (macOS).
#[cfg(not(target_os = "linux"))]
fn open_root_handle(path: &str) -> Result<OwnedFd, Errno> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Opens `rest` under `root` without leaving it and without following any
/// symbolic link. `O_PATH` opens nothing for reading; the handle only names
/// the object.
#[cfg(target_os = "linux")]
fn beneath(root: &OwnedFd, rest: &str) -> Result<OwnedFd, Errno> {
    rustix::fs::openat2(
        root,
        rest,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
}

/// Opens `rest` under `root` on non-Linux Unix systems (such as macOS) by
/// walking each path component relative to the pinned root handle with
/// `O_NOFOLLOW`.
///
/// Callers pass `rest` after [`normal_form`], so `rest` is either `"."` or
/// `/`-separated non-empty components containing neither `"."` nor `".."`.
#[cfg(not(target_os = "linux"))]
fn beneath(root: &OwnedFd, rest: &str) -> Result<OwnedFd, Errno> {
    if rest == "." {
        return root.try_clone().map_err(|_| Errno::IO);
    }
    let mut current = root.try_clone().map_err(|_| Errno::IO)?;
    let mut components = rest.split('/').peekable();
    while let Some(component) = components.next() {
        let is_last = components.peek().is_none();
        let flags = if is_last {
            // `O_NONBLOCK` prevents blocking if the final component is a FIFO.
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
        } else {
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
        };
        match rustix::fs::openat(&current, component, flags, Mode::empty()) {
            Ok(next) => current = next,
            Err(Errno::NOTDIR)
                if rustix::fs::statat(
                    &current,
                    component,
                    rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
                )
                .is_ok_and(|stat| {
                    rustix::fs::FileType::from_raw_mode(stat.st_mode)
                        == rustix::fs::FileType::Symlink
                }) =>
            {
                return Err(Errno::LOOP);
            }
            Err(errno) => return Err(errno),
        }
    }
    Ok(current)
}

/// Checks that `path` is absolute and already in normal form. The error
/// completes the sentence "the path …".
fn normal_form(path: &str) -> Result<(), &'static str> {
    if !path.starts_with('/') {
        return Err("must be absolute");
    }
    if path.chars().any(char::is_control) {
        return Err("must not contain control characters");
    }
    if path.len() > 1 && path.ends_with('/') {
        return Err("must not end with a separator");
    }
    if path.contains("//") {
        return Err("must not repeat a separator");
    }
    if path.split('/').any(|part| part == "." || part == "..") {
        return Err("must not contain a . or .. component");
    }
    Ok(())
}

fn startup(message: &str) -> CliError {
    CliError::local(Error::InvalidRequest(message.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A swap between the open and the check: the path now names another
    /// object than the handle that selection opened. No public boundary can
    /// time this, so the comparison is driven directly.
    #[test]
    fn a_handle_that_is_not_the_confined_object_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let root = base.join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        std::fs::write(base.join("outside.txt"), "o").unwrap();
        let roots = Roots::open(std::slice::from_ref(&root)).unwrap();
        let diagnostics = Diagnostics::new(false, false);
        let opened = |name: &Path| std::fs::metadata(name).unwrap();

        // The object the path names: admitted.
        let a = root.join("a.txt");
        roots.admit(&a, &opened(&a), diagnostics).unwrap();
        roots.admit(&root, &opened(&root), diagnostics).unwrap();

        // Another object inside the root, or one outside it: refused.
        for other in [root.join("b.txt"), base.join("outside.txt")] {
            let error = roots.admit(&a, &opened(&other), diagnostics).unwrap_err();
            assert_eq!(error.code(), etalink_core::ErrorCode::InvalidPath);
            assert!(
                error.detail().contains("changed while it was read"),
                "{}",
                error.detail()
            );
            assert!(!error.detail().contains(base.to_str().unwrap()));
        }

        // The path became a link to the object that was opened: refused,
        // although the identity would match.
        std::fs::remove_file(&a).unwrap();
        std::os::unix::fs::symlink(base.join("outside.txt"), &a).unwrap();
        let error = roots
            .admit(&a, &opened(&base.join("outside.txt")), diagnostics)
            .unwrap_err();
        assert!(
            error.detail().contains("symbolic link"),
            "{}",
            error.detail()
        );
    }

    #[test]
    fn only_absolute_paths_in_normal_form_pass_the_lexical_rules() {
        for accepted in ["/", "/out", "/out/site", "/out/a.b/..c/c.."] {
            assert_eq!(normal_form(accepted), Ok(()), "{accepted}");
        }
        for (refused, reason) in [
            ("out/site", "must be absolute"),
            ("", "must be absolute"),
            ("./out", "must be absolute"),
            ("/out/", "must not end with a separator"),
            ("/out//site", "must not repeat a separator"),
            ("//out", "must not repeat a separator"),
            ("/out/./site", "must not contain a . or .. component"),
            ("/out/..", "must not contain a . or .. component"),
            ("/out/../etc", "must not contain a . or .. component"),
            ("/out/.", "must not contain a . or .. component"),
            ("/out/\0x", "must not contain control characters"),
            ("/out/\nx", "must not contain control characters"),
        ] {
            assert_eq!(normal_form(refused), Err(reason), "{refused:?}");
        }
    }
}
