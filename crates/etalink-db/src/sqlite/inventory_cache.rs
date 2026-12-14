//! A bounded in-memory copy of committed inventories.
//!
//! `versions` and `version_files` are append-only, so the inventory of a
//! committed version never changes. Every read of a version, including every
//! request the public viewer serves, needs that inventory; without this cache
//! each one reads and parses every file row again, and its cost grows with the
//! number of files in the bundle.
//!
//! The cache holds file metadata only. It makes no access decision: a caller
//! consults it after the query that decides whether the version may be read at
//! all (ownership, tombstone, publication state, expiry), and that query still
//! runs for every request.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use etalink_core::InventoryEntry;

/// The bytes of inventory metadata the cache may hold, by the estimate of
/// [`weight`]. An inventory larger than this on its own is never cached.
const BUDGET_BYTES: usize = 32 << 20;

/// Fixed bytes charged for one entry, beside its path and media type.
const ENTRY_OVERHEAD_BYTES: usize = 160;

/// Committed inventories by version identifier, least recently used evicted
/// first.
pub(crate) struct InventoryCache {
    inner: Mutex<Inner>,
    budget: usize,
}

#[derive(Default)]
struct Inner {
    versions: HashMap<String, Cached>,
    weight: usize,
    tick: u64,
}

struct Cached {
    entries: Arc<[InventoryEntry]>,
    weight: usize,
    last_used: u64,
}

impl InventoryCache {
    pub(crate) fn new() -> Self {
        Self::with_budget(BUDGET_BYTES)
    }

    fn with_budget(budget: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            budget,
        }
    }

    /// The cached inventory of `version_id`, if any.
    pub(crate) fn get(&self, version_id: &str) -> Option<Arc<[InventoryEntry]>> {
        // A poisoned lock only means another reader panicked; the cache is an
        // optimization, so answer "not cached" and let the caller read the rows.
        let mut inner = self.inner.lock().ok()?;
        inner.tick += 1;
        let tick = inner.tick;
        let cached = inner.versions.get_mut(version_id)?;
        cached.last_used = tick;
        Some(Arc::clone(&cached.entries))
    }

    /// Remembers the inventory of a committed version.
    pub(crate) fn insert(&self, version_id: &str, entries: Arc<[InventoryEntry]>) {
        let weight = weight(&entries);
        if weight > self.budget {
            return;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        inner.tick += 1;
        let cached = Cached {
            entries,
            weight,
            last_used: inner.tick,
        };
        if let Some(previous) = inner.versions.insert(version_id.to_owned(), cached) {
            inner.weight -= previous.weight;
        }
        inner.weight += weight;
        while inner.weight > self.budget {
            let Some(oldest) = inner
                .versions
                .iter()
                .min_by_key(|(_, cached)| cached.last_used)
                .map(|(version_id, _)| version_id.clone())
            else {
                break;
            };
            if let Some(evicted) = inner.versions.remove(&oldest) {
                inner.weight -= evicted.weight;
            }
        }
    }
}

/// An estimate of the memory one inventory occupies.
fn weight(entries: &[InventoryEntry]) -> usize {
    entries
        .iter()
        .map(|entry| ENTRY_OVERHEAD_BYTES + entry.path.len() + entry.media_type.as_str().len())
        .sum()
}

#[cfg(test)]
mod tests {
    use etalink_core::{FileId, MediaType, Sha256Digest};

    use super::*;

    fn inventory(files: usize) -> Arc<[InventoryEntry]> {
        (0..files)
            .map(|index| InventoryEntry {
                file_id: FileId::parse(&format!("fl_{index:032x}")).expect("file id"),
                path: format!("{index:04}.js"),
                size_bytes: 1,
                sha256: Sha256Digest::parse(&format!("sha256:{}", "0".repeat(64))).expect("digest"),
                media_type: MediaType::parse("text/javascript").expect("media type"),
            })
            .collect()
    }

    #[test]
    fn a_cached_inventory_is_returned_and_an_unknown_version_is_not() {
        let cache = InventoryCache::new();
        cache.insert("ver_a", inventory(3));
        assert_eq!(cache.get("ver_a").map(|entries| entries.len()), Some(3));
        assert!(cache.get("ver_b").is_none());
    }

    #[test]
    fn the_least_recently_used_inventory_is_evicted_at_the_budget() {
        let one = weight(&inventory(10));
        let cache = InventoryCache::with_budget(one * 2);
        cache.insert("ver_a", inventory(10));
        cache.insert("ver_b", inventory(10));
        assert!(cache.get("ver_a").is_some());
        cache.insert("ver_c", inventory(10));
        assert!(cache.get("ver_a").is_some());
        assert!(cache.get("ver_b").is_none());
        assert!(cache.get("ver_c").is_some());
    }

    #[test]
    fn an_inventory_above_the_budget_is_not_cached() {
        let cache = InventoryCache::with_budget(weight(&inventory(10)) - 1);
        cache.insert("ver_a", inventory(10));
        assert!(cache.get("ver_a").is_none());
    }
}
