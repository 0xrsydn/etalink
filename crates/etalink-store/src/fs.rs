//! Filesystem-backed storage for disposable local tests.
//!
//! This adapter exists so that the server, the CLI, and the test suite can run
//! without a Garage or S3 endpoint. It is intentionally boring: one directory
//! tree, atomic publication by rename, no cache, no replication.
//!
//! Boundaries that callers must respect:
//!
//! - **Disposable local storage only.** [`FilesystemObjectStore::new`] accepts an
//!   absolute, private directory that either is empty or holds a previous
//!   instance's layout; it refuses a symlinked root and any foreign content, so a
//!   shared or system directory cannot be adopted accidentally. The adapter makes
//!   no durability, backup, or multi-writer claim: it flushes but does not
//!   `fsync`, and it assumes the process is the only writer of the tree. It does
//!   not defend against a local attacker who can create symlinks inside an
//!   already-prepared layout.
//! - **Bounded streaming.** Bodies are written straight to a staging file and
//!   read back in [`STREAM_CHUNK_BYTES`] chunks. No object or part is buffered in
//!   memory.
//! - **Publication by rename.** A staging file is owned by a guard that unlinks
//!   it on drop, so a failed, cancelled, or panicking `put`, `upload_part`, or
//!   `complete_multipart` removes its staging file: an object is either complete
//!   and readable or absent. The publication step itself is a synchronous,
//!   await-free critical section around one local `rename`, so a cancelled caller
//!   cannot leave a rename in flight that publishes after it returned, and a
//!   failed rename removes the staging file through the same guard. A staging
//!   file left by a process that died without unwinding is removed when the store
//!   is opened again.
//! - **Bounded listings.** `list` and `list_multipart_uploads` retain at most one
//!   page plus one entry of candidate objects while they build their reply,
//!   however many entries the prefix holds, plus one directory iterator per tree
//!   level. The walk itself may still examine the whole prefix to find the
//!   smallest keys; the bound is on retained state, not on traversal work.
//!
//! Passing these tests says nothing about Garage or S3 compatibility; see
//! [`crate::s3`] for that adapter's (also unqualified) status.

use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use bytes::BytesMut;
use futures_util::StreamExt;
use tokio::fs::{self, File, ReadDir};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use etalink_core::{Error, Sha256Digest, Timestamp};

use crate::digest::DigestWriter;
use crate::limits::StoreLimits;
use crate::object::{
    ByteRange, ByteStream, MAX_LIST_LIMIT, MAX_PART_NUMBER, MultipartListing, MultipartUploadId,
    MultipartUploadSummary, ObjectExpectation, ObjectKey, ObjectKeyPrefix, ObjectListing,
    ObjectMetadata, ObjectSummary, PartRef, STREAM_CHUNK_BYTES, StoredObject,
};
use crate::store::ObjectStore;

/// Directory that holds committed objects, laid out by object key.
const OBJECTS: &str = "objects";
/// Directory that holds staging files for in-flight writes.
const TEMPORARY: &str = "temporary";
/// Directory that holds per-upload multipart staging.
const MULTIPART: &str = "multipart";
/// File inside a multipart directory that records the target key.
const UPLOAD_KEY_FILE: &str = "key";

/// Largest number of staging-directory entries examined during open recovery.
///
/// Recovery is bounded so that opening a store can never scan an unbounded
/// directory; staging files beyond the bound are removed when the store is
/// opened again.
const STAGING_RECOVERY_LIMIT: usize = MAX_LIST_LIMIT as usize;

/// Sequence number that keeps staging names unique inside one process.
static STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Object storage backed by one directory tree.
#[derive(Debug)]
pub struct FilesystemObjectStore {
    root: PathBuf,
    objects: PathBuf,
    temporary: PathBuf,
    multipart: PathBuf,
    limits: StoreLimits,
}

impl FilesystemObjectStore {
    /// Opens storage rooted at `root`, creating the layout when needed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unavailable`] when `root` is not absolute, is a symlink,
    /// holds foreign content, cannot be created, or when a layout directory
    /// cannot be created.
    pub fn new(root: impl Into<PathBuf>, limits: StoreLimits) -> Result<Self, Error> {
        let root = root.into();
        if !root.is_absolute() {
            return Err(config_error("the storage root must be an absolute path"));
        }
        let store = Self {
            objects: root.join(OBJECTS),
            temporary: root.join(TEMPORARY),
            multipart: root.join(MULTIPART),
            root,
            limits,
        };
        store.prepare()?;
        Ok(store)
    }

    /// The configured streaming bounds.
    pub const fn limits(&self) -> StoreLimits {
        self.limits
    }

    fn prepare(&self) -> Result<(), Error> {
        match std::fs::symlink_metadata(&self.root) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(config_error("the storage root must not be a symlink"));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(config_error("the storage root must be a directory"));
            }
            Ok(_) => self.require_owned_layout()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&self.root)
                    .map_err(|error| storage_error("creating the storage root", error))?;
            }
            Err(error) => return Err(storage_error("inspecting the storage root", error)),
        }
        for directory in [&self.objects, &self.temporary, &self.multipart] {
            std::fs::create_dir_all(directory)
                .map_err(|error| storage_error("creating a storage directory", error))?;
        }
        self.recover_staging()
    }

    /// Removes staging files abandoned by a process that is no longer running.
    ///
    /// This runs from [`FilesystemObjectStore::prepare`], before any write can
    /// start: under the single-writer assumption every staging file present at
    /// open time belongs to a dead instance and can be removed. Only regular
    /// files whose names match this adapter's staging pattern are touched;
    /// anything else in `temporary/` was not written by this adapter and is left
    /// alone. At most [`STAGING_RECOVERY_LIMIT`] directory entries are examined
    /// per open, so a directory full of leftovers cannot make an open unbounded;
    /// leftovers beyond the bound are removed on a later open.
    fn recover_staging(&self) -> Result<(), Error> {
        let entries = match std::fs::read_dir(&self.temporary) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(storage_error("listing staging files", error)),
        };
        for (examined, entry) in entries.enumerate() {
            if examined >= STAGING_RECOVERY_LIMIT {
                break;
            }
            let entry = entry.map_err(|error| storage_error("listing staging files", error))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !is_staging_name(name) {
                continue;
            }
            let file_type = entry
                .file_type()
                .map_err(|error| storage_error("inspecting a staging file", error))?;
            if !file_type.is_file() {
                continue;
            }
            match std::fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(storage_error("removing an abandoned staging file", error));
                }
            }
        }
        Ok(())
    }

    /// Refuses a root directory that holds anything but this adapter's layout.
    fn require_owned_layout(&self) -> Result<(), Error> {
        let entries = std::fs::read_dir(&self.root)
            .map_err(|error| storage_error("listing the storage root", error))?;
        for entry in entries {
            let entry = entry.map_err(|error| storage_error("listing the storage root", error))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !matches!(name.as_ref(), OBJECTS | TEMPORARY | MULTIPART) {
                return Err(config_error(
                    "the storage root must be an empty directory or a previous storage layout",
                ));
            }
        }
        Ok(())
    }

    fn ensure_within_limits(&self, size: u64) -> Result<(), Error> {
        if size > self.limits.max_object_bytes() {
            return Err(Error::LimitExceeded(format!(
                "declared size {size} exceeds the configured maximum of {} bytes",
                self.limits.max_object_bytes()
            )));
        }
        Ok(())
    }

    /// Maps a key to a path under `objects/`.
    ///
    /// [`ObjectKey`] already rejects `.`, `..`, empty components, and any byte
    /// outside `[a-z0-9/_-]`; the checks here are a second line of defence so a
    /// future key constructor cannot silently widen the layout.
    fn object_path(&self, key: &ObjectKey) -> Result<PathBuf, Error> {
        let mut path = self.objects.clone();
        for component in key.as_str().split('/') {
            if component.is_empty() || component == "." || component == ".." {
                return Err(Error::Internal(
                    "storage key contains an unusable path component".to_owned(),
                ));
            }
            path.push(component);
        }
        Ok(path)
    }

    /// Maps a directory prefix to a path under `objects/`.
    fn prefix_path(&self, prefix: &ObjectKeyPrefix) -> Result<PathBuf, Error> {
        let mut path = self.objects.clone();
        for component in prefix.as_str().trim_end_matches('/').split('/') {
            if component.is_empty() || component == "." || component == ".." {
                return Err(Error::Internal(
                    "storage prefix contains an unusable path component".to_owned(),
                ));
            }
            path.push(component);
        }
        Ok(path)
    }

    /// Reserves a fresh staging path.
    fn reserve_staging_path(&self) -> Result<PathBuf, Error> {
        let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| {
                Error::Internal(format!("system clock is before the Unix epoch: {error}"))
            })?
            .as_nanos();
        Ok(self.temporary.join(format!(
            "s{:016x}{:08x}{:08x}",
            nanos as u64,
            sequence as u32,
            std::process::id()
        )))
    }

    /// Generates a multipart upload identifier that is safe as a path component.
    fn generate_upload_id(&self) -> Result<MultipartUploadId, Error> {
        let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| {
                Error::Internal(format!("system clock is before the Unix epoch: {error}"))
            })?
            .as_nanos();
        MultipartUploadId::new(format!(
            "u{:016x}{:08x}{:08x}",
            nanos as u64,
            sequence as u32,
            std::process::id()
        ))
    }

    /// Maps an upload identifier to its staging directory.
    ///
    /// Identifiers are storage-native and must never be able to escape the
    /// layout, so anything outside the generated alphabet is reported as an
    /// unknown upload.
    fn upload_directory(&self, upload: &MultipartUploadId) -> Result<PathBuf, Error> {
        let name = upload.as_str();
        let generated = (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if !generated {
            return Err(Error::NotFound);
        }
        Ok(self.multipart.join(name))
    }

    /// Returns the staging directory of an open upload of `key`.
    async fn open_upload_directory(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
    ) -> Result<PathBuf, Error> {
        let directory = self.upload_directory(upload)?;
        let recorded = self.read_upload_key(&directory).await?;
        match recorded {
            Some(recorded) if &recorded == key => Ok(directory),
            _ => Err(Error::NotFound),
        }
    }

    /// Reads the key recorded in an upload directory.
    ///
    /// Returns `Ok(None)` when the directory or its key file is absent.
    async fn read_upload_key(&self, directory: &Path) -> Result<Option<ObjectKey>, Error> {
        match fs::read_to_string(directory.join(UPLOAD_KEY_FILE)).await {
            Ok(text) => Ok(Some(ObjectKey::parse(text.trim()).map_err(|_| {
                Error::Internal("multipart staging holds an unusable key".to_owned())
            })?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(storage_error("reading multipart staging", error)),
        }
    }

    /// Streams `body` into `file`, enforcing the declared size and returning the
    /// digest of what was actually written.
    async fn stream_into(
        &self,
        key: &ObjectKey,
        file: &mut File,
        mut body: ByteStream,
        expected: ObjectExpectation,
    ) -> Result<StoredObject, Error> {
        let declared = expected.size_bytes();
        let mut digest = DigestWriter::new();
        while let Some(item) = body.next().await {
            let chunk = item?;
            let arrived = digest
                .bytes_written()
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| Error::Internal("byte counter overflowed".to_owned()))?;
            if arrived > declared {
                return Err(Error::LimitExceeded(format!(
                    "transfer exceeded the declared size of {declared} bytes"
                )));
            }
            digest.write(&chunk)?;
            file.write_all(&chunk)
                .await
                .map_err(|error| storage_error("writing a stored object", error))?;
        }
        let (size_bytes, sha256) = digest.finish();
        verify_completed(size_bytes, sha256, expected)?;
        Ok(StoredObject {
            key: key.clone(),
            size_bytes,
            sha256,
        })
    }

    /// Removes empty directories left behind after a delete, up to `objects/`.
    async fn prune_empty_directories(&self, deleted: &Path) {
        let mut current = deleted.parent().map(Path::to_path_buf);
        while let Some(directory) = current {
            if directory == self.objects || !directory.starts_with(&self.objects) {
                return;
            }
            if fs::remove_dir(&directory).await.is_err() {
                return;
            }
            current = directory.parent().map(Path::to_path_buf);
        }
    }

    /// Lists up to `keep` committed objects under `base` in ascending key order.
    ///
    /// At most `keep` entries are retained: the smallest keys seen so far live in
    /// a bounded heap, so a prefix holding millions of objects does not
    /// materialize a matching vector. The traversal itself keeps one open
    /// directory iterator per level of the tree. `start_after` excludes keys at
    /// or before the cursor, matching the exclusive cursor of
    /// [`ObjectStore::list`].
    ///
    /// The walk itself may examine every entry under `base`, because the
    /// smallest keys after the cursor cannot be identified without looking;
    /// directories whose smallest possible key cannot enter the retained page
    /// are skipped, which bounds the common case but is not a work bound for the
    /// prefix as a whole.
    async fn walk_objects(
        &self,
        base: &Path,
        start_after: Option<&ObjectKey>,
        keep: usize,
    ) -> Result<Vec<(ObjectKey, u64, Timestamp)>, Error> {
        let mut smallest: Smallest<(ObjectKey, u64, Timestamp)> = Smallest::new(keep);
        let mut pending: Vec<ReadDir> = self.open_directory(base).await?.into_iter().collect();
        while !pending.is_empty() {
            let entry = {
                let Some(entries) = pending.last_mut() else {
                    break;
                };
                entries
                    .next_entry()
                    .await
                    .map_err(|error| storage_error("listing stored objects", error))?
            };
            let Some(entry) = entry else {
                pending.pop();
                continue;
            };
            let file_type = entry
                .file_type()
                .await
                .map_err(|error| storage_error("inspecting a stored object", error))?;
            let path = entry.path();
            if file_type.is_dir() {
                if smallest.is_full() {
                    // Every key below a directory starts with the directory's
                    // text plus `/`, and `-` is the smallest allowed key
                    // character, so `<text>/-` is a lower bound for the whole
                    // subtree. A subtree that cannot beat the largest retained
                    // key cannot contribute to the page.
                    let mut lower_bound = self.key_text_of_path(&path)?;
                    lower_bound.push_str("/-");
                    if smallest
                        .largest()
                        .is_some_and(|largest| lower_bound.as_str() > largest.0.as_str())
                    {
                        continue;
                    }
                }
                if let Some(entries) = self.open_directory(&path).await? {
                    pending.push(entries);
                }
                continue;
            }
            if !file_type.is_file() {
                // Symlinks and special files are never created by this
                // adapter; reads fail closed on them, and listings ignore
                // them rather than looping on a local oddity.
                continue;
            }
            let key = self.key_of_path(&path)?;
            if start_after.is_some_and(|after| key <= *after) {
                continue;
            }
            if smallest
                .largest()
                .is_some_and(|largest| smallest.is_full() && key > largest.0)
            {
                // The retained page is already smaller than this key, so its
                // metadata cannot change the outcome.
                continue;
            }
            let metadata = entry
                .metadata()
                .await
                .map_err(|error| storage_error("inspecting a stored object", error))?;
            let created_at =
                timestamp_from(metadata.modified().map_err(|error| {
                    storage_error("reading a stored object's timestamp", error)
                })?)?;
            smallest.offer((key, metadata.len(), created_at));
        }
        Ok(smallest.into_sorted_vec())
    }

    /// Opens a directory for streaming iteration.
    ///
    /// Returns `None` when the directory no longer exists, because a delete may
    /// have removed it after its parent entry was listed.
    async fn open_directory(&self, path: &Path) -> Result<Option<ReadDir>, Error> {
        match fs::read_dir(path).await {
            Ok(entries) => Ok(Some(entries)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(storage_error("listing stored objects", error)),
        }
    }

    /// Rebuilds the key text of a path below `objects/`.
    fn key_text_of_path(&self, path: &Path) -> Result<String, Error> {
        let relative = path.strip_prefix(&self.objects).map_err(|_| {
            Error::Internal("stored object lies outside the storage layout".to_owned())
        })?;
        let mut text = String::new();
        for component in relative.components() {
            let std::path::Component::Normal(component) = component else {
                return Err(Error::Internal(
                    "stored object lies outside the storage layout".to_owned(),
                ));
            };
            let component = component.to_str().ok_or_else(|| {
                Error::Internal("stored object name is not valid UTF-8".to_owned())
            })?;
            if !text.is_empty() {
                text.push('/');
            }
            text.push_str(component);
        }
        Ok(text)
    }

    /// Rebuilds an object key from a path below `objects/`.
    fn key_of_path(&self, path: &Path) -> Result<ObjectKey, Error> {
        ObjectKey::parse(&self.key_text_of_path(path)?)
            .map_err(|_| Error::Internal("stored object key is outside the key space".to_owned()))
    }
}

/// Keeps the smallest `capacity` candidates offered to it.
///
/// A bounded listing uses this instead of collecting every match: retained state
/// is one page plus the single extra entry that reports truncation, however many
/// entries the traversal examines.
struct Smallest<K: Ord> {
    capacity: usize,
    heap: BinaryHeap<K>,
}

impl<K: Ord> Smallest<K> {
    /// Builds a collector that retains at most `capacity` candidates.
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            heap: BinaryHeap::with_capacity(capacity),
        }
    }

    /// True when one page plus the truncation entry is already retained.
    fn is_full(&self) -> bool {
        self.heap.len() >= self.capacity
    }

    /// The largest retained candidate.
    fn largest(&self) -> Option<&K> {
        self.heap.peek()
    }

    /// Retains `candidate` only while it belongs to the smallest `capacity`.
    fn offer(&mut self, candidate: K) {
        self.heap.push(candidate);
        if self.heap.len() > self.capacity {
            self.heap.pop();
        }
    }

    /// The retained candidates in ascending order.
    fn into_sorted_vec(self) -> Vec<K> {
        self.heap.into_sorted_vec()
    }
}

/// One open staging file that unlinks itself unless it is published.
///
/// `put`, `upload_part`, and `complete_multipart` stream into a staging file and
/// publish it with a rename. The staging path is owned by this guard rather than
/// by explicit error branches, so every exit path — a returned error, a
/// cancelled future whose locals are dropped without running to completion, or a
/// panic — removes the staging file. `Drop` cannot await, so it unlinks
/// directly; a file that even that misses is removed by
/// [`FilesystemObjectStore::recover_staging`] when the store is opened again.
struct StagingFile {
    /// The staging path while the guard is armed.
    path: Option<PathBuf>,
    /// The open file, present until the write is flushed and published.
    file: Option<File>,
}

impl StagingFile {
    /// Creates a staging file and arms the guard before returning.
    ///
    /// The open is synchronous on purpose. An asynchronous open is not
    /// cancellation-safe: a future dropped while the blocking open is in flight
    /// leaves the created file unowned, because the open itself cannot be
    /// cancelled. One short local syscall keeps creation and ownership atomic
    /// with respect to a dropped future.
    fn create(path: PathBuf) -> Result<Self, Error> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| storage_error("creating a staging file", error))?;
        Ok(Self {
            path: Some(path),
            file: Some(File::from_std(file)),
        })
    }

    /// The open file to stream into.
    fn file(&mut self) -> &mut File {
        self.file
            .as_mut()
            .expect("a staging file is open until it is published or dropped")
    }

    /// Flushes the staged bytes before publication.
    async fn flush(&mut self, context: &'static str) -> Result<(), Error> {
        self.file()
            .flush()
            .await
            .map_err(|error| storage_error(context, error))
    }

    /// Closes the staging file and renames it onto `destination`.
    ///
    /// The rename runs as a synchronous local syscall inside one critical section
    /// that contains no await point: a caller whose future is cancelled either
    /// cancels before this section starts — the guard is still armed, so the drop
    /// that follows removes the staging file — or not at all. An asynchronous
    /// rename could outlive the Rust future that started it, publishing an object
    /// after the caller had released whatever serialized its replacement, or
    /// leaving the staging path owned by nobody if it failed afterwards.
    ///
    /// The guard is consumed: on success the staging file is now the destination
    /// and nothing remains to remove, and on failure the guard drops armed and
    /// unlinks the staging file, so a failed publication never leaves one behind.
    fn publish(mut self, destination: &Path, context: &'static str) -> Result<(), Error> {
        // Closing before the rename keeps the unlink in `Drop` portable and makes
        // the order of the two syscalls explicit rather than incidental.
        drop(self.file.take());
        let path = self
            .path
            .take()
            .expect("a staging guard owns its path until it is published or dropped");
        match std::fs::rename(&path, destination) {
            Ok(()) => Ok(()),
            Err(error) => {
                // Keep the guard armed so dropping it removes the staging file.
                self.path = Some(path);
                Err(storage_error(context, error))
            }
        }
    }
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        // Closing first keeps the unlink portable; a leftover that even this
        // misses is removed by restart recovery on the next open.
        drop(self.file.take());
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[async_trait]
impl ObjectStore for FilesystemObjectStore {
    async fn put(
        &self,
        key: &ObjectKey,
        body: ByteStream,
        expected: ObjectExpectation,
    ) -> Result<StoredObject, Error> {
        self.ensure_within_limits(expected.size_bytes())?;
        let destination = self.object_path(key)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|error| storage_error("creating an object directory", error))?;
        }
        let mut staging = StagingFile::create(self.reserve_staging_path()?)?;
        let stored = self
            .stream_into(key, staging.file(), body, expected)
            .await?;
        staging.flush("flushing a stored object").await?;
        staging.publish(&destination, "publishing a stored object")?;
        Ok(stored)
    }

    async fn get_range(&self, key: &ObjectKey, range: ByteRange) -> Result<ByteStream, Error> {
        if !range.is_within(self.limits.max_range_bytes()) {
            return Err(Error::LimitExceeded(format!(
                "range of {} bytes exceeds the configured maximum of {} bytes",
                range.len(),
                self.limits.max_range_bytes()
            )));
        }
        let size_bytes = self.head(key).await?.size_bytes;
        if range.start() >= size_bytes || range.end_inclusive() >= size_bytes {
            return Err(Error::InvalidRequest(format!(
                "byte range {}-{} is outside an object of {size_bytes} bytes",
                range.start(),
                range.end_inclusive()
            )));
        }
        let path = self.object_path(key)?;
        let mut file = File::open(&path)
            .await
            .map_err(|error| map_open_error("opening a stored object", error))?;
        file.seek(std::io::SeekFrom::Start(range.start()))
            .await
            .map_err(|error| storage_error("seeking in a stored object", error))?;
        let stream =
            futures_util::stream::unfold((file, range.len()), |(mut file, remaining)| async move {
                if remaining == 0 {
                    return None;
                }
                let wanted = remaining.min(STREAM_CHUNK_BYTES as u64) as usize;
                let mut buffer = BytesMut::with_capacity(wanted);
                match file.read_buf(&mut buffer).await {
                    // The file shrank after the length check: fail rather than
                    // deliver a short range that the caller would treat as data.
                    Ok(0) => Some((
                        Err(Error::Internal(
                            "stored object is shorter than its recorded length".to_owned(),
                        )),
                        (file, 0),
                    )),
                    Ok(read) => {
                        let chunk = buffer.split().freeze();
                        Some((Ok(chunk), (file, remaining - read as u64)))
                    }
                    Err(error) => Some((
                        Err(storage_error("reading a stored object", error)),
                        (file, 0),
                    )),
                }
            });
        Ok(Box::pin(stream))
    }

    async fn head(&self, key: &ObjectKey) -> Result<ObjectMetadata, Error> {
        let path = self.object_path(key)?;
        let metadata = fs::symlink_metadata(&path)
            .await
            .map_err(|error| map_open_error("inspecting a stored object", error))?;
        if !metadata.is_file() {
            return Err(Error::Internal(
                "stored object is not a regular file".to_owned(),
            ));
        }
        Ok(ObjectMetadata {
            size_bytes: metadata.len(),
        })
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), Error> {
        let path = self.object_path(key)?;
        match fs::remove_file(&path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(storage_error("deleting a stored object", error)),
        }
        self.prune_empty_directories(&path).await;
        Ok(())
    }

    async fn create_multipart(&self, key: &ObjectKey) -> Result<MultipartUploadId, Error> {
        let upload = self.generate_upload_id()?;
        let directory = self.upload_directory(&upload)?;
        fs::create_dir_all(&directory)
            .await
            .map_err(|error| storage_error("creating multipart staging", error))?;
        fs::write(directory.join(UPLOAD_KEY_FILE), key.as_str())
            .await
            .map_err(|error| storage_error("recording a multipart upload", error))?;
        Ok(upload)
    }

    async fn upload_part(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
        part_number: u32,
        body: ByteStream,
        expected: ObjectExpectation,
    ) -> Result<PartRef, Error> {
        if part_number == 0 || part_number > MAX_PART_NUMBER {
            return Err(Error::InvalidRequest(format!(
                "part number must be between 1 and {MAX_PART_NUMBER}"
            )));
        }
        self.ensure_within_limits(expected.size_bytes())?;
        let directory = self.open_upload_directory(key, upload).await?;
        let mut staging = StagingFile::create(self.reserve_staging_path()?)?;
        let stored = self
            .stream_into(key, staging.file(), body, expected)
            .await?;
        staging.flush("flushing a stored part").await?;
        staging.publish(
            &directory.join(part_file_name(part_number)),
            "publishing a stored part",
        )?;
        Ok(PartRef {
            part_number,
            tag: part_tag(stored.size_bytes, stored.sha256),
            size_bytes: stored.size_bytes,
            sha256: stored.sha256,
        })
    }

    async fn complete_multipart(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
        parts: &[PartRef],
        expected: ObjectExpectation,
    ) -> Result<StoredObject, Error> {
        if parts.is_empty() {
            return Err(Error::InvalidRequest(
                "a multipart upload needs at least one part".to_owned(),
            ));
        }
        let mut previous = 0;
        for part in parts {
            if part.part_number == 0
                || part.part_number > MAX_PART_NUMBER
                || part.part_number <= previous
            {
                return Err(Error::InvalidRequest(
                    "part numbers must be ascending, distinct, and between 1 and \
                     10,000"
                        .to_owned(),
                ));
            }
            previous = part.part_number;
        }
        let declared = expected.size_bytes();
        self.ensure_within_limits(declared)?;
        let supplied: u64 = parts.iter().try_fold(0u64, |total, part| {
            total.checked_add(part.size_bytes).ok_or_else(|| {
                Error::InvalidRequest("part sizes overflow the declared size".to_owned())
            })
        })?;
        if supplied != declared {
            return Err(Error::InvalidRequest(format!(
                "supplied parts hold {supplied} bytes but the declared size is {declared}"
            )));
        }
        let directory = self.open_upload_directory(key, upload).await?;
        let destination = self.object_path(key)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|error| storage_error("creating an object directory", error))?;
        }
        let staging_path = self.reserve_staging_path()?;
        let mut staging = StagingFile::create(staging_path)?;
        let mut digest = DigestWriter::new();
        for part in parts {
            let path = directory.join(part_file_name(part.part_number));
            let metadata = match fs::symlink_metadata(&path).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(Error::NotFound);
                }
                Err(error) => return Err(storage_error("inspecting a stored part", error)),
            };
            if !metadata.is_file() {
                return Err(Error::Internal(
                    "stored part is not a regular file".to_owned(),
                ));
            }
            let mut source = File::open(&path)
                .await
                .map_err(|error| map_open_error("opening a stored part", error))?;
            let mut part_digest = DigestWriter::new();
            let mut buffer = BytesMut::with_capacity(STREAM_CHUNK_BYTES);
            loop {
                buffer.clear();
                let read = source
                    .read_buf(&mut buffer)
                    .await
                    .map_err(|error| storage_error("reading a stored part", error))?;
                if read == 0 {
                    break;
                }
                let arrived = digest.bytes_written() + read as u64;
                if arrived > declared {
                    return Err(Error::LimitExceeded(format!(
                        "assembled object exceeds the declared size of {declared} bytes"
                    )));
                }
                part_digest.write(&buffer)?;
                digest.write(&buffer)?;
                staging
                    .file()
                    .write_all(&buffer)
                    .await
                    .map_err(|error| storage_error("assembling a stored object", error))?;
            }
            let (part_size, part_sha256) = part_digest.finish();
            if part_size != part.size_bytes
                || part_sha256 != part.sha256
                || part_tag(part_size, part_sha256) != part.tag
            {
                return Err(Error::InvalidRequest(format!(
                    "stored part {} does not match the supplied reference",
                    part.part_number
                )));
            }
        }
        let (size_bytes, sha256) = digest.finish();
        verify_completed(size_bytes, sha256, expected)?;
        staging.flush("flushing an assembled object").await?;
        staging.publish(&destination, "publishing an assembled object")?;
        // The object is committed; leftover parts are staging, and cleanup will
        // abort the upload directory later if this removal does not happen.
        let _ = fs::remove_dir_all(&directory).await;
        Ok(StoredObject {
            key: key.clone(),
            size_bytes,
            sha256,
        })
    }

    async fn abort_multipart(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
    ) -> Result<(), Error> {
        let directory = match self.upload_directory(upload) {
            Ok(directory) => directory,
            Err(_) => return Ok(()),
        };
        match self.read_upload_key(&directory).await? {
            Some(recorded) if &recorded == key => {}
            _ => return Ok(()),
        }
        match fs::remove_dir_all(&directory).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(storage_error("aborting a multipart upload", error)),
        }
    }

    async fn list(
        &self,
        prefix: &ObjectKeyPrefix,
        start_after: Option<&ObjectKey>,
        limit: u32,
    ) -> Result<ObjectListing, Error> {
        let limit = check_list_limit(limit)?;
        let base = self.prefix_path(prefix)?;
        // Keep one entry beyond the page so truncation is detectable without
        // retaining the rest of the prefix.
        let mut found = self
            .walk_objects(&base, start_after, limit as usize + 1)
            .await?;
        found.retain(|(key, _, _)| prefix.contains(key));
        let truncated = found.len() > limit as usize;
        found.truncate(limit as usize);
        let objects = found
            .into_iter()
            .map(|(key, size_bytes, created_at)| ObjectSummary {
                key,
                size_bytes,
                created_at,
            })
            .collect();
        Ok(ObjectListing { objects, truncated })
    }

    async fn list_multipart_uploads(
        &self,
        prefix: &ObjectKeyPrefix,
        start_after: Option<(&ObjectKey, &MultipartUploadId)>,
        limit: u32,
    ) -> Result<MultipartListing, Error> {
        let limit = check_list_limit(limit)?;
        // One entry beyond the page lets the reply report truncation without
        // retaining every upload the directory holds.
        let mut smallest: Smallest<(ObjectKey, String, Timestamp)> =
            Smallest::new(limit as usize + 1);
        let mut entries = match fs::read_dir(&self.multipart).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(MultipartListing {
                    uploads: Vec::new(),
                    next_cursor: None,
                });
            }
            Err(error) => return Err(storage_error("listing multipart staging", error)),
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| storage_error("listing multipart staging", error))?
        {
            let file_type = entry
                .file_type()
                .await
                .map_err(|error| storage_error("inspecting multipart staging", error))?;
            if !file_type.is_dir() {
                continue;
            }
            let directory = entry.path();
            let Some(key) = self.read_upload_key(&directory).await? else {
                continue;
            };
            if !prefix.contains(&key) {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy().into_owned();
            let upload = MultipartUploadId::new(name.clone())?;
            if let Some((after_key, after_upload)) = start_after
                && (&key, upload.as_str()) <= (after_key, after_upload.as_str())
            {
                continue;
            }
            if smallest.largest().is_some_and(|largest| {
                smallest.is_full() && (&key, name.as_str()) > (&largest.0, largest.1.as_str())
            }) {
                // The retained page is already smaller than this entry, so its
                // timestamp cannot change the outcome.
                continue;
            }
            let metadata = fs::symlink_metadata(directory.join(UPLOAD_KEY_FILE))
                .await
                .map_err(|error| storage_error("inspecting multipart staging", error))?;
            let created_at = timestamp_from(
                metadata
                    .modified()
                    .map_err(|error| storage_error("reading an upload timestamp", error))?,
            )?;
            smallest.offer((key, name, created_at));
        }
        let found = smallest.into_sorted_vec();
        let truncated = found.len() > limit as usize;
        let mut uploads = Vec::with_capacity(found.len().min(limit as usize));
        for (key, upload, created_at) in found.into_iter().take(limit as usize) {
            uploads.push(MultipartUploadSummary {
                key,
                upload: MultipartUploadId::new(upload)?,
                created_at,
            });
        }
        let next_cursor = if truncated {
            uploads
                .last()
                .map(|upload| (upload.key.clone(), upload.upload.clone()))
        } else {
            None
        };
        Ok(MultipartListing {
            uploads,
            next_cursor,
        })
    }
}

/// Checks a completed transfer against the caller's expectation.
fn verify_completed(
    size_bytes: u64,
    sha256: Sha256Digest,
    expected: ObjectExpectation,
) -> Result<(), Error> {
    if size_bytes != expected.size_bytes() {
        return Err(Error::InvalidRequest(format!(
            "transfer ended after {size_bytes} of {} declared bytes",
            expected.size_bytes()
        )));
    }
    if let Some(want) = expected.sha256()
        && sha256 != want
    {
        return Err(Error::InvalidRequest(
            "streamed content does not match the expected digest".to_owned(),
        ));
    }
    Ok(())
}

/// The storage-native part tag of a stored part.
fn part_tag(size_bytes: u64, sha256: Sha256Digest) -> String {
    format!("fs-{size_bytes}-{}", sha256.to_hex())
}

/// The file name of one stored part.
fn part_file_name(part_number: u32) -> String {
    format!("part-{part_number:05}")
}

fn check_list_limit(limit: u32) -> Result<u32, Error> {
    if limit == 0 || limit > MAX_LIST_LIMIT {
        return Err(Error::InvalidRequest(format!(
            "list limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    Ok(limit)
}

/// True when `name` is a staging file name generated by this adapter.
///
/// Staging names are `s` followed by 32 lowercase hexadecimal digits (see
/// [`FilesystemObjectStore::reserve_staging_path`]) and are unique within one
/// process. Anything else inside `temporary/` was not written by this adapter
/// and is left untouched by recovery.
fn is_staging_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 33
        && bytes[0] == b's'
        && bytes[1..]
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn timestamp_from(time: std::time::SystemTime) -> Result<Timestamp, Error> {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::Internal(format!("storage timestamp predates the epoch: {error}")))?
        .as_secs();
    let seconds = i64::try_from(seconds)
        .map_err(|_| Error::Internal("storage timestamp is out of range".to_owned()))?;
    Timestamp::from_unix_seconds(seconds)
}

fn map_open_error(context: &str, error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        Error::NotFound
    } else {
        storage_error(context, error)
    }
}

fn storage_error(context: &str, error: std::io::Error) -> Error {
    Error::Unavailable(format!("{context}: {error}"))
}

fn config_error(message: &str) -> Error {
    Error::Unavailable(format!("invalid storage configuration: {message}"))
}
