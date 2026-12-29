//! The Run's memory budget, `run_state.memory.budget` (#2169), shared across
//! Frontier visits, pending work items, and Continuous crawl scheduled
//! revisits. Each holder tracks its resident bytes in its own atomic counter
//! through an RAII [`BudgetGuard`] that writes only its own slot and resets
//! it to `0` on drop.

use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};

/// Which resident cache holds a share of [`SharedBudget`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetHolder {
    /// Frontier's `UnwrittenVisits` cache (visits, learned identities, seeds,
    /// and learned rules).
    FrontierVisits,
    /// Crawl Run state's complete in-memory pending work items cache.
    PendingWorkItems,
    /// Continuous crawl's complete in-memory scheduled revisits cache.
    ScheduledRevisits,
}

type FrontierPruner = Weak<dyn Fn() + Send + Sync>;

#[expect(
    clippy::disallowed_types,
    reason = "relaxed memory-budget telemetry counters shared between Frontier and RunState without lock ordering, outside loom (ADR 0060)"
)]
#[derive(Default)]
struct BudgetCounters {
    frontier_visits: std::sync::atomic::AtomicU64,
    pending_work_items: std::sync::atomic::AtomicU64,
    scheduled_revisits: std::sync::atomic::AtomicU64,
    pressure: std::sync::atomic::AtomicBool,
    frontier_pruner: OnceLock<FrontierPruner>,
}

impl BudgetCounters {
    fn load(&self, holder: BudgetHolder) -> u64 {
        match holder {
            BudgetHolder::FrontierVisits => self.frontier_visits.load(Ordering::Relaxed),
            BudgetHolder::PendingWorkItems => self.pending_work_items.load(Ordering::Relaxed),
            BudgetHolder::ScheduledRevisits => self.scheduled_revisits.load(Ordering::Relaxed),
        }
    }

    fn store(&self, holder: BudgetHolder, bytes: u64) {
        match holder {
            BudgetHolder::FrontierVisits => self.frontier_visits.store(bytes, Ordering::Relaxed),
            BudgetHolder::PendingWorkItems => {
                self.pending_work_items.store(bytes, Ordering::Relaxed);
            }
            BudgetHolder::ScheduledRevisits => {
                self.scheduled_revisits.store(bytes, Ordering::Relaxed);
            }
        }
    }
}

impl fmt::Debug for BudgetCounters {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BudgetCounters")
            .field(
                "frontier_visits",
                &self.frontier_visits.load(Ordering::Relaxed),
            )
            .field(
                "pending_work_items",
                &self.pending_work_items.load(Ordering::Relaxed),
            )
            .field(
                "scheduled_revisits",
                &self.scheduled_revisits.load(Ordering::Relaxed),
            )
            .field("pressure", &self.pressure.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// The Run's memory budget, shared by Frontier visits, pending work items, and
/// Continuous crawl scheduled revisits. Clones share the per-holder atomic
/// counters and whether the Resource governor currently reports memory
/// pressure.
#[derive(Clone, Debug)]
pub struct SharedBudget {
    /// The budget's bytes.
    bytes: u64,
    /// Dedicated per-holder atomic counters, memory-pressure flag, and
    /// slow-path Frontier pruner.
    counters: Arc<BudgetCounters>,
}

impl SharedBudget {
    /// A budget of `bytes`, none of it held yet.
    #[must_use]
    pub fn new(bytes: u64) -> Self {
        Self {
            bytes,
            counters: Arc::default(),
        }
    }

    /// The budget's configured capacity in bytes.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Acquires an RAII guard that writes only `holder`'s atomic counter and
    /// resets it to `0` on drop.
    #[must_use]
    pub fn holder(&self, holder: BudgetHolder) -> BudgetGuard {
        BudgetGuard {
            budget: self.clone(),
            holder,
            bytes: 0,
        }
    }

    /// The resident bytes currently recorded for `holder`.
    #[must_use]
    pub fn held(&self, holder: BudgetHolder) -> u64 {
        self.counters.load(holder)
    }

    /// Combined resident bytes across all holders.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.held(BudgetHolder::FrontierVisits)
            .saturating_add(self.held(BudgetHolder::PendingWorkItems))
            .saturating_add(self.held(BudgetHolder::ScheduledRevisits))
    }

    /// Remaining room for `holder`: `0` under memory pressure, otherwise the
    /// budget less what the other holders currently hold.
    #[must_use]
    pub fn room_for(&self, holder: BudgetHolder) -> u64 {
        if self.under_pressure() {
            return 0;
        }
        let other = match holder {
            BudgetHolder::FrontierVisits => self
                .held(BudgetHolder::PendingWorkItems)
                .saturating_add(self.held(BudgetHolder::ScheduledRevisits)),
            BudgetHolder::PendingWorkItems => self
                .held(BudgetHolder::FrontierVisits)
                .saturating_add(self.held(BudgetHolder::ScheduledRevisits)),
            BudgetHolder::ScheduledRevisits => self
                .held(BudgetHolder::FrontierVisits)
                .saturating_add(self.held(BudgetHolder::PendingWorkItems)),
        };
        self.bytes.saturating_sub(other)
    }

    /// Whether all holders currently fit within a non-zero budget with no
    /// active memory pressure (lock-free fast path).
    #[must_use]
    pub fn fits(&self) -> bool {
        self.bytes > 0 && !self.under_pressure() && self.total() <= self.bytes
    }

    /// Checks whether all holders fit within the budget. On the in-budget fast
    /// path, reads only relaxed atomic counters without locking the Frontier.
    /// On the over-budget slow path (when the budget is non-zero and not under
    /// memory pressure), prunes the Frontier once before re-checking fit.
    #[must_use]
    pub fn fits_or_prune(&self) -> bool {
        if self.fits() {
            return true;
        }
        if self.bytes == 0 || self.under_pressure() {
            return false;
        }
        if let Some(prune) = self.counters.frontier_pruner.get().and_then(Weak::upgrade) {
            prune();
        }
        self.fits()
    }

    /// Sets whether the Resource governor currently reports memory pressure:
    /// while true, committed state does not stay resident in memory (ADR 0142).
    pub fn set_pressure(&self, under_pressure: bool) {
        self.counters
            .pressure
            .store(under_pressure, Ordering::Relaxed);
    }

    /// Whether the Resource governor currently reports memory pressure.
    #[must_use]
    pub fn under_pressure(&self) -> bool {
        self.counters.pressure.load(Ordering::Relaxed)
    }

    /// The bytes the Frontier's visits may hold now: `0` under memory pressure,
    /// otherwise the budget less what pending work items and scheduled revisits
    /// hold.
    pub(crate) fn room(&self) -> u64 {
        self.room_for(BudgetHolder::FrontierVisits)
    }

    /// Registers a weak Frontier prune callback invoked once on the over-budget
    /// slow path of [`Self::fits_or_prune`].
    pub(crate) fn register_frontier_pruner(&self, pruner: FrontierPruner) {
        drop(self.counters.frontier_pruner.set(pruner));
    }
}

/// RAII handle for one holder's resident-byte share of a [`SharedBudget`].
/// Updates only its own holder's counter and zeroes it automatically on drop.
#[derive(Debug)]
pub struct BudgetGuard {
    budget: SharedBudget,
    holder: BudgetHolder,
    bytes: u64,
}

impl BudgetGuard {
    /// Updates this holder's recorded resident bytes.
    pub fn set(&mut self, bytes: u64) {
        self.bytes = bytes;
        self.budget.counters.store(self.holder, bytes);
    }

    /// The resident bytes last recorded through this guard.
    #[must_use]
    pub const fn held(&self) -> u64 {
        self.bytes
    }

    /// Whether all holders currently fit within the budget (lock-free fast
    /// path).
    #[must_use]
    pub fn fits(&self) -> bool {
        self.budget.fits()
    }

    /// Checks whether all holders fit within the budget, pruning the Frontier
    /// once on the over-budget slow path before returning `false`.
    #[must_use]
    pub fn fits_or_prune(&self) -> bool {
        self.budget.fits_or_prune()
    }

    /// The shared budget this guard reports into.
    #[must_use]
    pub const fn budget(&self) -> &SharedBudget {
        &self.budget
    }
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        self.budget.counters.store(self.holder, 0);
    }
}

/// Projects the bytes for a new hashbrown table requested to hold `capacity`
/// entries of `T`. Each bucket needs a slot and a control byte, plus one
/// extra group of control bytes per table. For existing tables use
/// `allocation_size()` because tombstones can hide allocated buckets.
#[must_use]
pub(super) const fn hash_table_bytes<T>(capacity: usize) -> usize {
    let buckets = match capacity {
        0 => return 0,
        1..=3 => 4,
        4..=7 => 8,
        // Larger tables keep one bucket in eight empty.
        _ => capacity.div_ceil(7).next_power_of_two() * 8,
    };
    buckets * (size_of::<T>() + 1) + CONTROL_GROUP
}

/// The largest group of control bytes across supported targets.
const CONTROL_GROUP: usize = 16;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};

    use super::{BudgetHolder, SharedBudget, hash_table_bytes};
    use crate::sync::Mutex;

    #[rstest::rstest]
    #[case::first_allocation(1)]
    #[case::past_four_buckets(4)]
    #[case::past_eight_buckets(8)]
    #[case::past_sixteen_buckets(15)]
    fn projected_bytes_cover_the_requested_table(#[case] capacity: usize) {
        let table = hashbrown::HashTable::<u32>::with_capacity(capacity);
        assert!(hash_table_bytes::<u32>(capacity) >= table.allocation_size());
    }

    #[test]
    fn multi_holder_budget_tracks_concurrent_updates_and_zeroes_on_drop() {
        let runtime = goodfetch_runtime::current_thread().build().unwrap();
        runtime.block_on(async {
            let budget = SharedBudget::new(10_000);
            let owner = TaskOwner::root(BlockingPolicy::Threads);

            let holders = [
                (BudgetHolder::FrontierVisits, 1_500_u64),
                (BudgetHolder::PendingWorkItems, 2_500_u64),
                (BudgetHolder::ScheduledRevisits, 3_500_u64),
            ];
            let mut guards = Vec::new();
            let mut tasks = Vec::new();
            for (holder, final_bytes) in holders {
                let mut guard = budget.holder(holder);
                tasks.push(owner.blocking(move || {
                    for step in 1..=200_u64 {
                        guard.set(step * 10);
                    }
                    guard.set(final_bytes);
                    guard
                }));
            }
            for task in tasks {
                guards.push(task.await);
            }

            assert_eq!(budget.held(BudgetHolder::FrontierVisits), 1_500);
            assert_eq!(budget.held(BudgetHolder::PendingWorkItems), 2_500);
            assert_eq!(budget.held(BudgetHolder::ScheduledRevisits), 3_500);
            assert_eq!(budget.total(), 7_500);
            assert_eq!(budget.room_for(BudgetHolder::FrontierVisits), 4_000);
            assert_eq!(budget.room_for(BudgetHolder::PendingWorkItems), 5_000);
            assert_eq!(budget.room_for(BudgetHolder::ScheduledRevisits), 6_000);
            assert!(budget.fits());

            // Dropping one guard zeroes only its own holder counter.
            let revisits = guards.pop().unwrap();
            assert_eq!(revisits.held(), 3_500);
            drop(revisits);
            assert_eq!(budget.held(BudgetHolder::ScheduledRevisits), 0);
            assert_eq!(budget.held(BudgetHolder::FrontierVisits), 1_500);
            assert_eq!(budget.held(BudgetHolder::PendingWorkItems), 2_500);
            assert_eq!(budget.total(), 4_000);

            drop(guards);
            assert_eq!(budget.total(), 0);
            owner.wait().await;
        });
    }

    #[test]
    fn fits_or_prune_skips_pruner_on_fast_path_and_prunes_once_on_slow_path() {
        let budget = SharedBudget::new(1_000);
        let frontier = Arc::new(Mutex::new(budget.holder(BudgetHolder::FrontierVisits)));
        frontier.lock().set(600);
        let mut pending = budget.holder(BudgetHolder::PendingWorkItems);
        pending.set(300);

        let prune_calls = Arc::new(Mutex::new(0_usize));
        let prune_frontier = Arc::clone(&frontier);
        let prune_count = Arc::clone(&prune_calls);
        let pruner: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            *prune_count.lock() += 1;
            prune_frontier.lock().set(200);
        });
        budget.register_frontier_pruner(Arc::downgrade(&pruner));

        // In-budget fast path: zero pruner calls.
        assert!(pending.fits_or_prune());
        assert_eq!(*prune_calls.lock(), 0);

        // Over-budget slow path: prunes Frontier once, then fits.
        pending.set(700);
        assert!(pending.fits_or_prune());
        assert_eq!(*prune_calls.lock(), 1);
        assert_eq!(budget.held(BudgetHolder::FrontierVisits), 200);

        // Still over budget after pruning: invokes pruner once and returns false.
        pending.set(900);
        assert!(!pending.fits_or_prune());
        assert_eq!(*prune_calls.lock(), 2);

        // Under memory pressure: never fits and does not invoke pruner.
        budget.set_pressure(true);
        assert!(!pending.fits_or_prune());
        assert_eq!(*prune_calls.lock(), 2);

        // Zero budget: never fits even with 0 held bytes.
        let zero = SharedBudget::new(0);
        assert!(!zero.fits());
        assert!(!zero.fits_or_prune());
    }
}
