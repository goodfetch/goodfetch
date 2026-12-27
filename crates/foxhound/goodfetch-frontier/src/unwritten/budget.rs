//! The Run's memory budget, `run_state.memory.budget` (#2169), which the
//! Frontier's visits share with the Run state's pending work items: each
//! holder keeps what it holds within the budget less what the other holds
//! now, so the two together stay within it.

use std::sync::Arc;
use std::sync::atomic::Ordering;

/// The Run's memory budget, shared by the Frontier's visits and the Run
/// state's pending work items. Clones share the bytes the pending work
/// items hold and whether the Resource governor currently reports memory
/// pressure.
#[derive(Clone, Debug)]
#[expect(
    clippy::disallowed_types,
    reason = "relaxed memory-budget telemetry counters shared between Frontier and RunState without lock ordering, outside loom (ADR 0060)"
)]
pub struct SharedBudget {
    /// The budget's bytes.
    bytes: u64,
    /// The bytes the Run state's pending work items hold now.
    pending: Arc<std::sync::atomic::AtomicU64>,
    /// Whether memory pressure from the Resource governor currently caps
    /// retained committed state to 0 bytes (ADR 0142).
    pressure: Arc<std::sync::atomic::AtomicBool>,
}

impl SharedBudget {
    /// A budget of `bytes`, none of it held by pending work items yet.
    #[must_use]
    pub fn new(bytes: u64) -> Self {
        Self {
            bytes,
            pending: Arc::default(),
            pressure: Arc::default(),
        }
    }

    /// The budget's bytes.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Tells that the Run state's pending work items hold `bytes` now.
    pub fn pending_hold(&self, bytes: u64) {
        self.pending.store(bytes, Ordering::Relaxed);
    }

    /// The bytes the Run state's pending work items hold now.
    #[must_use]
    pub fn pending(&self) -> u64 {
        self.pending.load(Ordering::Relaxed)
    }

    /// Sets whether the Resource governor currently reports memory pressure:
    /// while true, committed state does not stay resident in memory (ADR 0142).
    pub fn set_pressure(&self, under_pressure: bool) {
        self.pressure.store(under_pressure, Ordering::Relaxed);
    }

    /// Whether the Resource governor currently reports memory pressure.
    #[must_use]
    pub fn under_pressure(&self) -> bool {
        self.pressure.load(Ordering::Relaxed)
    }

    /// The bytes the Frontier's visits may hold now: 0 under memory pressure,
    /// otherwise the budget less what the pending work items hold.
    pub(crate) fn room(&self) -> u64 {
        if self.under_pressure() {
            0
        } else {
            self.bytes.saturating_sub(self.pending())
        }
    }
}

/// Estimates the bytes a hash table with reported `capacity` for entries
/// of `T` holds. Both hashbrown and std use power-of-two bucket counts,
/// a slot and control byte per bucket and an extra group of control bytes.
/// Deletion can leave tombstones that reduce capacity without freeing
/// buckets. Round up to the smallest table that fits the reported capacity.
/// Capacity alone cannot reveal a larger table after enough deletions.
#[must_use]
pub const fn hash_table_bytes<T>(capacity: usize) -> usize {
    let buckets = match capacity {
        0 => return 0,
        1..=3 => 4,
        4..=7 => 8,
        // Larger tables keep one bucket in eight empty.
        _ => capacity.div_ceil(7).next_power_of_two() * 8,
    };
    buckets * (size_of::<T>() + 1) + CONTROL_GROUP
}

/// The control bytes a hash table holds past its buckets.
const CONTROL_GROUP: usize = 16;

#[cfg(test)]
mod tests {
    use super::hash_table_bytes;

    #[test]
    fn a_tombstone_in_a_sixteen_bucket_table_releases_no_room_in_the_budget() {
        // With eight-byte control groups, a deletion can lower capacity from 14 to 13.
        assert_eq!(hash_table_bytes::<u64>(13), hash_table_bytes::<u64>(14));
    }

    #[test]
    fn the_budget_covers_the_allocation_after_deleting_from_a_cluster() {
        let mut table = hashbrown::HashTable::with_capacity(28);
        for key in 0..28_u64 {
            table.insert_unique(0, key, |_| 0);
        }

        // The remaining 15 keys still need all 32 buckets at a 7/8 load factor.
        table.retain(|key| *key < 15);

        assert!(hash_table_bytes::<u64>(table.capacity()) >= table.allocation_size());
    }
}
