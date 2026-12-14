//! Bounded generic cleanup of abandoned objects and multipart uploads.
//!
//! This adapter-level helper has no metadata authority. The server's offline
//! cleanup command instead uses explicit metadata-selected keys and must not use
//! an incomplete reference snapshot to scan-delete committed objects.
//!
//! Two rules protect data:
//!
//! 1. An object is removed only when the caller's [`ReferenceCheck`] says no
//!    committed version references its key **and** its recorded creation time is
//!    at or before `expired_before`.
//! 2. An upload is aborted only when its recorded creation time is at or before
//!    `abandoned_multipart_before`; staging state never holds a committed object.
//!
//! Failures are reported per target ([`CleanupFailure`]) instead of aborting the
//! pass, so one unavailable object cannot block the rest; the caller retries in
//! a fresh scan started without a continuation cursor.

use std::collections::BTreeSet;

use etalink_core::{Error, Timestamp};

use crate::object::{MAX_LIST_LIMIT, MultipartUploadId, ObjectKey, ObjectKeyPrefix, ObjectSummary};
use crate::store::ObjectStore;

/// Answers whether a committed version still references a storage key.
///
/// The implementation must be authoritative for the moment of the delete: a
/// key reported as unreferenced while a finalize is committing the same version
/// would delete a live object. Callers run cleanup against metadata state where
/// unexpired uploads cannot finalize concurrently.
pub trait ReferenceCheck: Send + Sync {
    /// True when some committed version or open reservation references `key`.
    fn is_referenced(&self, key: &ObjectKey) -> bool;
}

impl<F> ReferenceCheck for F
where
    F: Fn(&ObjectKey) -> bool + Send + Sync,
{
    fn is_referenced(&self, key: &ObjectKey) -> bool {
        self(key)
    }
}

/// A referenced-key set for callers that can load references up front.
#[derive(Debug, Default, Clone)]
pub struct ReferencedObjects {
    keys: BTreeSet<ObjectKey>,
}

impl ReferencedObjects {
    /// Creates an empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `key` as referenced.
    pub fn insert(&mut self, key: ObjectKey) {
        self.keys.insert(key);
    }
}

impl ReferenceCheck for ReferencedObjects {
    fn is_referenced(&self, key: &ObjectKey) -> bool {
        self.keys.contains(key)
    }
}

/// What one cleanup pass may remove.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupPolicy {
    /// Objects created at or before this time are expired.
    pub expired_before: Timestamp,
    /// Multipart uploads created at or before this time are abandoned.
    pub abandoned_multipart_before: Timestamp,
    /// Largest number of objects, and of uploads, one pass examines.
    ///
    /// Must be between 1 and [`MAX_LIST_LIMIT`].
    pub batch_limit: u32,
}

/// Where the next pass continues.
///
/// Both cursors are exclusive. Multipart continuation uses the provider's
/// marker, which need not equal the last listed upload identifier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupCursor {
    /// Continue object listing after this key.
    pub objects_after: Option<ObjectKey>,
    /// Continue upload listing with the provider's `(key, upload-marker)` cursor.
    pub uploads_after: Option<(ObjectKey, MultipartUploadId)>,
    /// Skip object listing after it has reached the end of the prefix.
    pub objects_complete: bool,
    /// Skip multipart listing after it has reached the end of the prefix.
    pub uploads_complete: bool,
}

/// One target a cleanup pass could not remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupTarget {
    /// A committed object.
    Object(ObjectKey),
    /// An in-progress multipart upload.
    MultipartUpload {
        /// Key the upload would complete under.
        key: ObjectKey,
        /// Storage-native upload identifier.
        upload: MultipartUploadId,
    },
}

impl CleanupTarget {
    /// The key this target belongs to.
    pub fn key(&self) -> &ObjectKey {
        match self {
            Self::Object(key) => key,
            Self::MultipartUpload { key, .. } => key,
        }
    }
}

/// A target that could not be removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupFailure {
    /// What cleanup tried to remove.
    pub target: CleanupTarget,
    /// Why it failed; the caller retries in a fresh scan.
    pub error: Error,
}

/// What one cleanup pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupOutcome {
    /// Objects removed during this pass, in examination order.
    pub removed: Vec<ObjectKey>,
    /// Total bytes of those objects, as recorded at listing time.
    pub removed_bytes: u64,
    /// Objects skipped because a committed version references them.
    pub skipped_referenced: u32,
    /// Objects skipped because they have not expired.
    pub skipped_unexpired: u32,
    /// Multipart uploads aborted during this pass.
    pub aborted: Vec<MultipartUploadId>,
    /// Multipart uploads skipped because they are not abandoned yet.
    pub skipped_multipart_unexpired: u32,
    /// Targets that failed; the pass continued past each of them.
    pub failures: Vec<CleanupFailure>,
    /// Where to continue when the listings were truncated.
    pub cursor: Option<CleanupCursor>,
}

impl CleanupOutcome {
    /// True when the pass examined fewer entries than exist.
    pub const fn truncated(&self) -> bool {
        self.cursor.is_some()
    }
}

/// Removes expired, unreferenced objects and aborts abandoned multipart uploads.
///
/// One pass examines at most `policy.batch_limit` objects and as many uploads,
/// then reports [`CleanupOutcome::cursor`] when more remain. Callers repeat with
/// that cursor until it is `None`.
///
/// # Errors
///
/// Returns an error only when a whole listing fails; per-target failures are
/// reported in [`CleanupOutcome::failures`]. Invalid policies (a zero or
/// oversized `batch_limit`) are [`Error::InvalidRequest`].
pub async fn cleanup(
    store: &dyn ObjectStore,
    references: &dyn ReferenceCheck,
    policy: &CleanupPolicy,
    cursor: Option<&CleanupCursor>,
) -> Result<CleanupOutcome, Error> {
    if policy.batch_limit == 0 || policy.batch_limit > MAX_LIST_LIMIT {
        return Err(Error::InvalidRequest(format!(
            "cleanup batch limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    let prefix = ObjectKeyPrefix::versions();
    let mut outcome = CleanupOutcome {
        removed: Vec::new(),
        removed_bytes: 0,
        skipped_referenced: 0,
        skipped_unexpired: 0,
        aborted: Vec::new(),
        skipped_multipart_unexpired: 0,
        failures: Vec::new(),
        cursor: None,
    };

    // Multipart staging first: it can only hold uncommitted data, and aborting it
    // frees space that the object pass cannot reclaim.
    let uploads = if cursor.is_some_and(|cursor| cursor.uploads_complete) {
        crate::object::MultipartListing {
            uploads: Vec::new(),
            next_cursor: None,
        }
    } else {
        let uploads_after = cursor.and_then(|cursor| {
            cursor
                .uploads_after
                .as_ref()
                .map(|(key, upload)| (key, upload))
        });
        store
            .list_multipart_uploads(&prefix, uploads_after, policy.batch_limit)
            .await?
    };
    let uploads_after = uploads.next_cursor;
    let uploads_complete = uploads_after.is_none();
    for upload in uploads.uploads {
        if upload.created_at > policy.abandoned_multipart_before {
            outcome.skipped_multipart_unexpired += 1;
            continue;
        }
        match store.abort_multipart(&upload.key, &upload.upload).await {
            Ok(()) => outcome.aborted.push(upload.upload),
            Err(error) => outcome.failures.push(CleanupFailure {
                target: CleanupTarget::MultipartUpload {
                    key: upload.key,
                    upload: upload.upload,
                },
                error,
            }),
        }
    }

    // Committed objects second.
    let (objects_after, objects_complete) = if cursor.is_some_and(|cursor| cursor.objects_complete)
    {
        (None, true)
    } else {
        let objects_after = cursor.and_then(|cursor| cursor.objects_after.as_ref());
        let listing = store
            .list(&prefix, objects_after, policy.batch_limit)
            .await?;
        let mut last_object = None;
        for ObjectSummary {
            key,
            size_bytes,
            created_at,
        } in listing.objects
        {
            last_object = Some(key.clone());
            if references.is_referenced(&key) {
                outcome.skipped_referenced += 1;
                continue;
            }
            if created_at > policy.expired_before {
                outcome.skipped_unexpired += 1;
                continue;
            }
            match store.delete(&key).await {
                Ok(()) => {
                    outcome.removed_bytes = outcome.removed_bytes.saturating_add(size_bytes);
                    outcome.removed.push(key);
                }
                Err(error) => outcome.failures.push(CleanupFailure {
                    target: CleanupTarget::Object(key),
                    error,
                }),
            }
        }
        (last_object, !listing.truncated)
    };

    if !uploads_complete || !objects_complete {
        outcome.cursor = Some(CleanupCursor {
            objects_after,
            uploads_after,
            objects_complete,
            uploads_complete,
        });
    }
    Ok(outcome)
}
