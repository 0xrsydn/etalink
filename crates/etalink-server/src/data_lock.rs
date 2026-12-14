//! Non-blocking, process-lifetime ownership of one local data directory.
//!
//! The lock file is intentionally persistent: ownership is the kernel advisory
//! lock, not the existence or contents of the file. A crash releases the lock.

use std::fs::File;
use std::path::Path;

use etalink_core::Error;
use rustix::fs::{FileType, FlockOperation, Mode, OFlags};

/// Process-lifetime exclusive ownership of one server data directory.
///
/// Dropping the guard releases the kernel advisory lock. The persistent lock
/// file carries no ownership state and can be reused after a clean exit or
/// process death.
pub struct DataDirectoryLock {
    _file: File,
}

impl DataDirectoryLock {
    /// Acquires a non-blocking exclusive lock at `data_dir/.etalink-server.lock`.
    ///
    /// The caller must create `data_dir` first and retain this guard for the
    /// complete operation that reads or changes state.
    pub fn acquire(data_dir: &Path) -> Result<Self, Error> {
        let path = data_dir.join(".etalink-server.lock");
        let fd = rustix::fs::open(
            &path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|_| lock_error("cannot open the data-directory lock file"))?;
        let stat = rustix::fs::fstat(&fd)
            .map_err(|_| lock_error("cannot inspect the data-directory lock file"))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_mode & 0o077 != 0
            || stat.st_mode & 0o600 != 0o600
            || stat.st_nlink != 1
        {
            return Err(lock_error(
                "data-directory lock file must be a private regular file",
            ));
        }
        rustix::fs::flock(&fd, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| lock_error("data directory is already in use or cannot be locked"))?;
        Ok(Self {
            _file: File::from(fd),
        })
    }
}

fn lock_error(message: &str) -> Error {
    Error::Unavailable(message.to_owned())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::DataDirectoryLock;

    #[test]
    fn rejects_symlinks_and_non_regular_paths() {
        let directory = tempdir().expect("tempdir");
        let target = directory.path().join("target");
        fs::write(&target, []).expect("target");
        let lock_path = directory.path().join(".etalink-server.lock");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &lock_path).expect("symlink");
        assert!(DataDirectoryLock::acquire(directory.path()).is_err());
        fs::remove_file(lock_path).expect("remove symlink");
        fs::create_dir(directory.path().join(".etalink-server.lock")).expect("directory");
        assert!(DataDirectoryLock::acquire(directory.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_lock_file_with_group_or_other_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().expect("tempdir");
        drop(DataDirectoryLock::acquire(directory.path()).expect("create lock"));
        let path = directory.path().join(".etalink-server.lock");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("permissions");
        assert!(DataDirectoryLock::acquire(directory.path()).is_err());
    }
}
