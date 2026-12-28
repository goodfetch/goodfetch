//! The latest values kept by key, at most `LIMIT`: one past it lets the
//! oldest go (STYLE.md: every buffer is bounded).

use std::collections::{BTreeMap, VecDeque};

/// The latest `LIMIT` values, by key; keeping one again replaces it.
pub(super) struct Latest<V, const LIMIT: usize> {
    values: BTreeMap<String, V>,
    /// The keys, oldest first.
    order: VecDeque<String>,
}

impl<V, const LIMIT: usize> Default for Latest<V, LIMIT> {
    fn default() -> Self {
        Self {
            values: BTreeMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<V, const LIMIT: usize> Latest<V, LIMIT> {
    /// Keeps `value` under `key`; past the limit, the oldest goes.
    pub(super) fn keep(&mut self, key: String, value: V) {
        if self.values.insert(key.clone(), value).is_some() {
            return;
        }
        self.order.push_back(key);
        while self.order.len() > LIMIT {
            if let Some(oldest) = self.order.pop_front() {
                self.values.remove(&oldest);
            }
        }
    }

    /// The value under `key`, while it is kept.
    pub(super) fn get(&self, key: &str) -> Option<&V> {
        self.values.get(key)
    }

    /// The value under `key`, while it is kept, to change.
    pub(super) fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        self.values.get_mut(key)
    }

    /// Removes and returns the value under `key`, if kept.
    pub(super) fn remove(&mut self, key: &str) -> Option<V> {
        let removed = self.values.remove(key)?;
        if let Some(position) = self.order.iter().position(|kept| kept == key) {
            self.order.remove(position);
        }
        Some(removed)
    }
}

/// The latest values kept by key, bounded both by entry count (`LIMIT`) and
/// by total byte weight (`byte_limit`): keeping one past either bound lets
/// the oldest go, and a single entry whose weight exceeds `byte_limit` is
/// dropped rather than stored (STYLE.md: every buffer is bounded).
pub(super) struct BoundedBytes<V, const LIMIT: usize> {
    values: BTreeMap<String, (V, usize)>,
    /// The keys, oldest first.
    order: VecDeque<String>,
    /// Sum of byte weights currently stored.
    bytes: usize,
    /// Maximum total byte weight kept.
    byte_limit: usize,
}

impl<V, const LIMIT: usize> BoundedBytes<V, LIMIT> {
    /// Creates an empty buffer holding at most `LIMIT` entries and
    /// `byte_limit` total bytes.
    pub(super) fn new(byte_limit: usize) -> Self {
        Self {
            values: BTreeMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            byte_limit,
        }
    }

    /// Keeps `value` of `weight` bytes under `key`; evicts oldest entries
    /// until both count and byte limits hold, or drops an entry whose own
    /// weight exceeds `byte_limit`.
    pub(super) fn keep(&mut self, key: String, value: V, weight: usize) {
        if let Some((_, previous)) = self.values.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous);
            if let Some(position) = self.order.iter().position(|kept| kept == &key) {
                self.order.remove(position);
            }
        }
        if weight > self.byte_limit {
            return;
        }
        self.values.insert(key.clone(), (value, weight));
        self.order.push_back(key);
        self.bytes = self.bytes.saturating_add(weight);
        while self.order.len() > LIMIT || self.bytes > self.byte_limit {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, removed_weight)) = self.values.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed_weight);
            }
        }
    }

    /// The value under `key`, while it is kept.
    pub(super) fn get(&self, key: &str) -> Option<&V> {
        self.values.get(key).map(|(value, _)| value)
    }

    /// Removes and returns the value under `key`, reclaiming its byte weight.
    pub(super) fn remove(&mut self, key: &str) -> Option<V> {
        let (removed, weight) = self.values.remove(key)?;
        self.bytes = self.bytes.saturating_sub(weight);
        if let Some(position) = self.order.iter().position(|kept| kept == key) {
            self.order.remove(position);
        }
        Some(removed)
    }

    /// Keeps only the entries whose keys `keep` accepts, reclaiming evicted
    /// byte weight.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.order.retain(|key| {
            if keep(key) {
                true
            } else {
                if let Some((_, weight)) = self.values.remove(key) {
                    self.bytes = self.bytes.saturating_sub(weight);
                }
                false
            }
        });
    }

    /// Drops every entry, preserving `byte_limit`.
    pub(super) fn clear(&mut self) {
        self.values.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

impl<V, const LIMIT: usize> Default for BoundedBytes<V, LIMIT> {
    fn default() -> Self {
        Self::new(
            usize::try_from(goodfetch_engine::response_limits::Limits::default().max_body_size)
                .unwrap_or(usize::MAX),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{BoundedBytes, Latest};

    impl<V, const LIMIT: usize> BoundedBytes<V, LIMIT> {
        /// Current total byte weight stored.
        fn total_bytes(&self) -> usize {
            self.bytes
        }
    }

    /// Past its limit, the oldest value goes and the latest stay; keeping
    /// one again replaces it in place.
    #[test]
    fn past_its_limit_the_oldest_goes() {
        let mut latest = Latest::<u32, 2>::default();
        latest.keep("a".to_owned(), 1);
        latest.keep("b".to_owned(), 2);
        latest.keep("b".to_owned(), 3);
        latest.keep("c".to_owned(), 4);

        assert_eq!(
            (latest.get("a"), latest.get("b"), latest.get("c")),
            (None, Some(&3), Some(&4))
        );
        assert_eq!(latest.remove("b"), Some(3));
        assert_eq!(latest.remove("b"), None);
        assert_eq!(latest.get("c"), Some(&4));
    }

    #[test]
    fn bounded_bytes_evicts_oldest_past_byte_or_count_limit_and_reclaims() {
        let mut staged = BoundedBytes::<u32, 4>::new(10);
        staged.keep("a".to_owned(), 1, 6);
        staged.keep("b".to_owned(), 2, 4);
        assert_eq!(staged.total_bytes(), 10);
        // Adding 5 bytes evicts "a" (6 bytes), leaving "b" (4) + "c" (5) = 9.
        staged.keep("c".to_owned(), 3, 5);
        assert_eq!(
            (staged.get("a"), staged.get("b"), staged.get("c")),
            (None, Some(&2), Some(&3))
        );
        assert_eq!(staged.total_bytes(), 9);

        // Single entry above byte_limit is dropped and removes any prior entry.
        staged.keep("b".to_owned(), 99, 11);
        assert_eq!(staged.get("b"), None);
        assert_eq!(staged.total_bytes(), 5);

        // Zero-weight entries do not evict bytes, and remove/retain/clear reclaim.
        staged.keep("d".to_owned(), 4, 0);
        assert_eq!(staged.total_bytes(), 5);
        assert_eq!(staged.remove("c"), Some(3));
        assert_eq!(staged.total_bytes(), 0);

        staged.keep("e".to_owned(), 5, 4);
        staged.keep("f".to_owned(), 6, 4);
        staged.retain(|key| key == "f");
        assert_eq!((staged.get("e"), staged.get("f")), (None, Some(&6)));
        assert_eq!(staged.total_bytes(), 4);

        staged.clear();
        assert_eq!(staged.get("f"), None);
        assert_eq!(staged.total_bytes(), 0);
        // Clearing preserves byte_limit (10).
        staged.keep("g".to_owned(), 7, 10);
        assert_eq!(staged.get("g"), Some(&7));
    }
}
