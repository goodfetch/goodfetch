//! The one atomic of this crate (ADR 0060), delegated to [`goodfetch_sync`].
//! A count is a relaxed `fetch_add` nothing synchronizes on, so it stays a
//! `StaticAtomicU64` even under `goodfetch_loom` (agent decision of #1840,
//! ADR 0140's notes).

use goodfetch_sync::{Ordering, StaticAtomicU64};

/// A count one thread may add to while another reads.
#[derive(Debug, Default)]
pub(crate) struct Count(StaticAtomicU64);

impl Count {
    /// Adds one.
    pub(crate) fn add_one(&self) {
        self.add(1);
    }

    /// Adds `units`.
    pub(crate) fn add(&self, units: u64) {
        self.0.fetch_add(units, Ordering::Relaxed);
    }

    /// What it holds: some count that was true.
    pub(crate) fn read(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}
