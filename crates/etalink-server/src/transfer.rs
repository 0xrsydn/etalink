//! Copying, verifying, and probing object stores.
//!
//! Object keys are identical in every backend, and stored objects never change
//! after upload. So a copy can run while the server serves requests, a rerun
//! copies missing or different objects, and a backend switch changes no metadata
//! and no link.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use serde::Serialize;

use etalink_core::{Error, FileId, Sha256Digest, VersionId};
use etalink_store::{
    ByteRange, DigestWriter, ObjectExpectation, ObjectKey, ObjectKeyPrefix, ObjectStore,
};

/// What one synchronization pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct SyncCounts {
    /// Copied.
    pub copied: u64,
    /// Skipped.
    pub skipped: u64,
    /// Removed.
    pub removed: u64,
    /// Bytes.
    pub bytes: u64,
}

/// Copies every object under `versions/` from `source` to `target`, skipping
/// objects whose length and SHA-256 digest match. With `prune`, target objects
/// that the source does not hold are deleted afterwards.
pub async fn sync_objects(
    source: Arc<dyn ObjectStore>,
    target: &dyn ObjectStore,
    prune: bool,
    chunk: u64,
) -> Result<SyncCounts, Error> {
    let prefix = ObjectKeyPrefix::versions();
    let mut counts = SyncCounts::default();
    let mut present = std::collections::HashSet::new();
    let mut after: Option<ObjectKey> = None;
    loop {
        let page = source.list(&prefix, after.as_ref(), 1000).await?;
        for object in &page.objects {
            if prune {
                present.insert(object.key.clone());
            }
            let identical = match target.head(&object.key).await {
                Ok(existing) if existing.size_bytes == object.size_bytes => {
                    let source_digest =
                        digest_object(source.as_ref(), &object.key, object.size_bytes, chunk)
                            .await?;
                    let target_digest =
                        digest_object(target, &object.key, object.size_bytes, chunk).await?;
                    source_digest.0 == object.size_bytes
                        && target_digest.0 == object.size_bytes
                        && source_digest.1 == target_digest.1
                }
                Ok(_) | Err(Error::NotFound) => false,
                Err(error) => return Err(error),
            };
            if identical {
                counts.skipped += 1;
                continue;
            }
            let body = ranged_stream(
                Arc::clone(&source),
                object.key.clone(),
                object.size_bytes,
                chunk,
            );
            target
                .put(
                    &object.key,
                    body,
                    ObjectExpectation::of_size(object.size_bytes),
                )
                .await?;
            counts.copied += 1;
            counts.bytes += object.size_bytes;
        }
        match (page.truncated, page.objects.last()) {
            (true, Some(last)) => after = Some(last.key.clone()),
            _ => break,
        }
    }
    if prune {
        let mut stale = Vec::new();
        let mut after: Option<ObjectKey> = None;
        loop {
            let page = target.list(&prefix, after.as_ref(), 1000).await?;
            stale.extend(
                page.objects
                    .iter()
                    .filter(|object| !present.contains(&object.key))
                    .map(|object| object.key.clone()),
            );
            match (page.truncated, page.objects.last()) {
                (true, Some(last)) => after = Some(last.key.clone()),
                _ => break,
            }
        }
        for key in stale {
            target.delete(&key).await?;
            counts.removed += 1;
        }
    }
    Ok(counts)
}

/// Streams a whole object as a sequence of bounded range reads.
pub fn ranged_stream(
    store: Arc<dyn ObjectStore>,
    key: ObjectKey,
    size: u64,
    chunk: u64,
) -> etalink_store::ByteStream {
    use futures_util::StreamExt as _;
    let ranges =
        futures_util::stream::unfold((0, size, chunk.max(1)), |(start, size, chunk)| async move {
            if start >= size {
                return None;
            }
            let end_exclusive = start.saturating_add(chunk).min(size);
            Some(((start, end_exclusive - 1), (end_exclusive, size, chunk)))
        });
    Box::pin(
        ranges
            .then(move |(start, end)| {
                let store = Arc::clone(&store);
                let key = key.clone();
                async move {
                    match ByteRange::new(start, end) {
                        Ok(range) => store.get_range(&key, range).await,
                        Err(error) => Err(error),
                    }
                }
            })
            .map(|result| match result {
                Ok(stream) => stream.left_stream(),
                Err(error) => futures_util::stream::once(async move { Err(error) }).right_stream(),
            })
            .flatten(),
    )
}

/// Hashes an object using bounded range reads without buffering its contents.
async fn digest_object(
    store: &dyn ObjectStore,
    key: &ObjectKey,
    size: u64,
    chunk: u64,
) -> Result<(u64, Sha256Digest), Error> {
    use futures_util::StreamExt as _;

    let mut digest = DigestWriter::new();
    let mut start = 0;
    while start < size {
        let end_exclusive = start.saturating_add(chunk.max(1)).min(size);
        let range = ByteRange::new(start, end_exclusive - 1)?;
        let mut stream = store.get_range(key, range).await?;
        while let Some(bytes) = stream.next().await {
            digest.write(&bytes?)?;
        }
        start = end_exclusive;
    }
    Ok(digest.finish())
}

/// Totals of every object under `versions/` in a store.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Inventory {
    /// Number of objects.
    pub objects: u64,
    /// Total bytes.
    pub bytes: u64,
}

/// Lists every object under `versions/` with its size.
pub async fn list_all(store: &dyn ObjectStore) -> Result<HashMap<ObjectKey, u64>, Error> {
    let prefix = ObjectKeyPrefix::versions();
    let mut objects = HashMap::new();
    let mut after: Option<ObjectKey> = None;
    loop {
        let page = store.list(&prefix, after.as_ref(), 1000).await?;
        for object in &page.objects {
            objects.insert(object.key.clone(), object.size_bytes);
        }
        match (page.truncated, page.objects.last()) {
            (true, Some(last)) => after = Some(last.key.clone()),
            _ => break,
        }
    }
    Ok(objects)
}

/// Counts the objects and bytes under `versions/`.
pub async fn inventory(store: &dyn ObjectStore) -> Result<Inventory, Error> {
    let objects = list_all(store).await?;
    Ok(Inventory {
        objects: objects.len() as u64,
        bytes: objects.values().sum(),
    })
}

/// The result of comparing a target with its source.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Verification {
    /// Source objects checked.
    pub checked: u64,
    /// Source objects absent from the target.
    pub missing: u64,
    /// Source objects whose length or contents differ.
    pub mismatched: u64,
}

impl Verification {
    /// True when the target holds every source object with identical length
    /// and contents.
    pub fn complete(&self) -> bool {
        self.missing == 0 && self.mismatched == 0
    }
}

/// Checks that `target` holds every object of `source` with identical length
/// and SHA-256 digest. Each range read is bounded by `chunk` bytes.
pub async fn verify(
    source: &dyn ObjectStore,
    target: &dyn ObjectStore,
    chunk: u64,
) -> Result<Verification, Error> {
    let wanted = list_all(source).await?;
    let present = list_all(target).await?;
    let mut result = Verification::default();
    for (key, size) in &wanted {
        result.checked += 1;
        match present.get(key) {
            None => result.missing += 1,
            Some(found) if found != size => result.mismatched += 1,
            Some(found) => {
                let source_digest = digest_object(source, key, *size, chunk).await?;
                let target_digest = digest_object(target, key, *found, chunk).await?;
                if source_digest.0 != *size
                    || target_digest.0 != *found
                    || source_digest.1 != target_digest.1
                {
                    result.mismatched += 1;
                }
            }
        }
    }
    Ok(result)
}

/// One step of a storage probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeStep {
    /// `list`, `write`, `read`, or `delete`.
    pub name: &'static str,
    /// Whether the step succeeded.
    pub ok: bool,
    /// The error, when it failed. Never contains credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Checks that a store answers: lists, and unless `read_only`, writes, reads
/// back, and deletes a small probe object under a fresh random key.
pub async fn probe(store: &dyn ObjectStore, read_only: bool) -> Vec<ProbeStep> {
    let step = |name, result: Result<(), Error>| ProbeStep {
        name,
        ok: result.is_ok(),
        error: result.err().map(|error| error.to_string()),
    };
    let mut steps = vec![step(
        "list",
        store
            .list(&ObjectKeyPrefix::versions(), None, 1)
            .await
            .map(|_| ()),
    )];
    if read_only || !steps[0].ok {
        return steps;
    }
    let key = match (VersionId::generate(), FileId::generate()) {
        (Ok(version), Ok(file)) => ObjectKey::for_version_file(&version, &file),
        _ => {
            steps.push(step(
                "write",
                Err(Error::Internal("no randomness".to_owned())),
            ));
            return steps;
        }
    };
    let payload = Bytes::from_static(b"etalink storage probe\n");
    let body: etalink_store::ByteStream =
        Box::pin(futures_util::stream::iter([Ok(payload.clone())]));
    let written = store
        .put(&key, body, ObjectExpectation::of_size(payload.len() as u64))
        .await
        .map(|_| ());
    let wrote = written.is_ok();
    steps.push(step("write", written));
    if !wrote {
        return steps;
    }
    let read = async {
        let range = ByteRange::new(0, payload.len() as u64 - 1)?;
        let mut stream = store.get_range(&key, range).await?;
        let mut received = Vec::new();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            received.extend_from_slice(&chunk?);
        }
        if received == payload.as_ref() {
            Ok(())
        } else {
            Err(Error::Unavailable(
                "the probe object came back different".to_owned(),
            ))
        }
    }
    .await;
    steps.push(step("read", read));
    let deleted = async {
        store.delete(&key).await?;
        match store.head(&key).await {
            Err(error) if error.code() == etalink_core::ErrorCode::NotFound => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(Error::Unavailable(
                "the probe object is still present".to_owned(),
            )),
        }
    }
    .await;
    steps.push(step("delete", deleted));
    steps
}
