//! Shared commit-visibility watermark and uncommitted-change overlay used by
//! both [`super::kept::Kept`] and [`super::revisits::RevisitTracker`] inside
//! the crawl's Run state (ADR 0142).
//!
//! Each uncommitted entry is tagged with the writer commit counter active when
//! its write was answered. As commits advance, entries answered at earlier
//! commits become visible to run-file readers and are pruned; stale-commit
//! re-insertions are rejected while pinned in-flight entries survive both
//! advancing commits and batch seals.

use std::borrow::Borrow;
use std::hash::Hash;

use super::ResidentMap;

/// Smallest overlay map capacity that triggers shrinking once occupancy falls
/// below a quarter, so an oversized batch does not pin its table.
const SHRINK_CAPACITY: usize = 1024;

/// Minimum capacity retained when shrinking the overlay map, avoiding
/// thrashing on routine per-batch writes.
const SHRINK_FLOOR: usize = 256;

/// One entry in a [`CommitOverlay`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum OverlayEntry<V> {
    /// Pinned until explicitly cleared or replaced (for example, an in-flight
    /// claim that must survive advancing commits and batch seals).
    Pinned,
    /// Uncommitted change answered once `committed` commits were acknowledged;
    /// readers starting after a later commit already see it.
    Uncommitted { value: V, committed: u64 },
}

/// Commit-visibility watermark and uncommitted-change overlay.
pub(super) struct CommitOverlay<K, V> {
    entries: ResidentMap<K, OverlayEntry<V>>,
    /// Highest acknowledged commit count observed so far: any non-pinned
    /// change answered before it is already visible to readers.
    seen_commits: u64,
}

impl<K, V> Default for CommitOverlay<K, V>
where
    K: Eq + Hash,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> CommitOverlay<K, V>
where
    K: Eq + Hash,
{
    /// An empty overlay starting at commit watermark `0`.
    pub(super) fn new() -> Self {
        Self {
            entries: ResidentMap::default(),
            seen_commits: 0,
        }
    }

    /// Advances the watermark monotonically to at least `committed`, pruning
    /// uncommitted entries that readers starting at the new watermark already
    /// observe while preserving pinned entries.
    pub(super) fn seen(&mut self, committed: u64) {
        self.seen_commits = self.seen_commits.max(committed);
        let seen = self.seen_commits;
        self.entries.retain(|_, entry| match entry {
            OverlayEntry::Pinned => true,
            OverlayEntry::Uncommitted { committed, .. } => *committed >= seen,
        });
        self.shrink();
    }

    /// Advances the watermark only when `committed` moves strictly forward.
    pub(super) fn advance_seen(&mut self, committed: u64) {
        if committed > self.seen_commits {
            self.seen(committed);
        }
    }

    /// Clears every uncommitted entry while keeping pinned entries: the open
    /// batch is now durable in the run file.
    pub(super) fn sealed(&mut self) {
        self.entries
            .retain(|_, entry| matches!(entry, OverlayEntry::Pinned));
        self.shrink();
    }

    /// Pins `key` until explicitly cleared or settled.
    pub(super) fn pin(&mut self, key: K) {
        self.entries.insert(key, OverlayEntry::Pinned);
    }

    /// Whether `key` is currently pinned.
    pub(super) fn is_pinned<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        matches!(self.entries.get(key), Some(OverlayEntry::Pinned))
    }

    /// Records an uncommitted `value` for `key` at `committed`, advancing the
    /// watermark first. Stale commits (`committed < seen_commits`) are
    /// rejected without modifying the overlay. Replaces the stored key on
    /// overwrite so shared allocations (`Arc<str>`) stay aligned with resident
    /// caches.
    pub(super) fn insert(&mut self, key: K, value: V, committed: u64) -> bool {
        self.advance_seen(committed);
        if committed < self.seen_commits {
            return false;
        }
        // Remove first so the new key allocation replaces the previous one.
        self.entries.remove(&key);
        self.entries
            .insert(key, OverlayEntry::Uncommitted { value, committed });
        true
    }

    /// Records an uncommitted `value` for `key` at `committed` unless `key` is
    /// pinned; on a stale commit (`committed < seen_commits`), removes any
    /// non-pinned entry for `key` without polluting the overlay.
    pub(super) fn insert_unless_pinned_or_clear_stale(&mut self, key: K, value: V, committed: u64) {
        self.advance_seen(committed);
        if self.is_pinned(&key) {
            return;
        }
        if committed >= self.seen_commits {
            self.entries.remove(&key);
            self.entries
                .insert(key, OverlayEntry::Uncommitted { value, committed });
        } else {
            self.entries.remove(&key);
        }
    }

    /// Settles `key` with `value` at `committed`: records the uncommitted
    /// entry when `committed >= seen_commits`; on a stale commit, clears a
    /// pinned entry while preserving any newer uncommitted entry.
    pub(super) fn settle(&mut self, key: K, value: V, committed: u64) {
        self.advance_seen(committed);
        if committed >= self.seen_commits {
            self.entries.remove(&key);
            self.entries
                .insert(key, OverlayEntry::Uncommitted { value, committed });
        } else if self.is_pinned(&key) {
            self.entries.remove(&key);
        }
    }

    /// Reads the entry stored for `key`, if any.
    pub(super) fn get<Q>(&self, key: &Q) -> Option<&OverlayEntry<V>>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.get(key)
    }

    /// Reads the uncommitted value stored for `key`, ignoring pinned entries.
    pub(super) fn get_uncommitted<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        match self.entries.get(key)? {
            OverlayEntry::Pinned => None,
            OverlayEntry::Uncommitted { value, .. } => Some(value),
        }
    }

    /// Whether `key` is present in the overlay.
    pub(super) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.contains_key(key)
    }

    /// Removes `key` from the overlay.
    pub(super) fn remove<Q>(&mut self, key: &Q) -> Option<OverlayEntry<V>>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.remove(key)
    }

    /// Retains entries matching `predicate` and shrinks excess capacity.
    pub(super) fn retain(&mut self, predicate: impl FnMut(&K, &mut OverlayEntry<V>) -> bool) {
        self.entries.retain(predicate);
        self.shrink();
    }

    /// Iterates all `(key, entry)` pairs in the overlay.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &OverlayEntry<V>)> {
        self.entries.iter()
    }

    /// Iterates all entries in the overlay.
    pub(super) fn values(&self) -> impl Iterator<Item = &OverlayEntry<V>> {
        self.entries.values()
    }

    /// Iterates uncommitted values in the overlay.
    pub(super) fn uncommitted_values(&self) -> impl Iterator<Item = &V> {
        self.entries.values().filter_map(|entry| match entry {
            OverlayEntry::Pinned => None,
            OverlayEntry::Uncommitted { value, .. } => Some(value),
        })
    }

    /// Heap allocation size of the underlying hash table.
    pub(super) fn table_bytes(&self) -> usize {
        self.entries.allocation_size()
    }

    /// Reclaims excess hash-table capacity after pruning when occupancy falls
    /// below a quarter of an oversized map.
    fn shrink(&mut self) {
        if self.entries.capacity() > SHRINK_CAPACITY
            && self.entries.len() < self.entries.capacity() / 4
        {
            self.entries.shrink_to(self.entries.len().max(SHRINK_FLOOR));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{CommitOverlay, OverlayEntry};

    #[test]
    fn watermark_advances_monotonically_prunes_older_tags_and_preserves_pins() {
        let mut overlay = CommitOverlay::<String, &'static str>::new();
        assert!(overlay.insert("c1".to_owned(), "v1", 1));
        overlay.pin("in-flight".to_owned());
        assert!(overlay.insert("c3".to_owned(), "v3", 3));

        // Advancing from 1 -> 3 already pruned c1 while keeping c3 and pin.
        assert_eq!(overlay.get_uncommitted("c1"), None);
        assert_eq!(overlay.get_uncommitted("c3"), Some(&"v3"));
        assert!(overlay.is_pinned("in-flight"));

        // Re-running seen(3) keeps entries tagged at 3; stale commit 2 is rejected.
        overlay.seen(3);
        assert_eq!(overlay.get_uncommitted("c3"), Some(&"v3"));
        assert!(!overlay.insert("stale".to_owned(), "old", 2));
        assert_eq!(overlay.get("stale"), None);

        // Advancing to 4 drops c3, keeps pinned entry; seal also keeps pin.
        overlay.seen(4);
        assert_eq!(overlay.get("c3"), None);
        assert!(overlay.is_pinned("in-flight"));
        assert!(overlay.insert("c4".to_owned(), "v4", 4));
        overlay.sealed();
        assert_eq!(overlay.get("c4"), None);
        assert!(matches!(
            overlay.get("in-flight"),
            Some(OverlayEntry::Pinned)
        ));
    }

    #[test]
    fn overwrite_replaces_arc_key_allocation_and_shrinks_after_oversized_batch() {
        let mut overlay = CommitOverlay::<Arc<str>, usize>::new();
        let first_key: Arc<str> = Arc::from("same");
        assert!(overlay.insert(Arc::clone(&first_key), 1, 1));
        let second_key: Arc<str> = Arc::from("same");
        assert!(overlay.insert(Arc::clone(&second_key), 2, 1));
        let stored_key = overlay.iter().next().unwrap().0;
        assert!(Arc::ptr_eq(stored_key, &second_key));

        for index in 0..2_048_usize {
            overlay.insert(Arc::from(format!("k-{index}")), index, 2);
        }
        let peak_table = overlay.table_bytes();
        overlay.sealed();
        assert!(
            overlay.table_bytes() * 4 < peak_table,
            "oversized overlay table did not shrink: peak={peak_table} after={}",
            overlay.table_bytes()
        );
    }
}
