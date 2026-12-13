//! Run-state batch seal classification counters (ADR 0140, ADR 0142).

use crate::sync::Count;

/// Why the run-state writer sealed one physical open batch transaction
/// (ADR 0140, ADR 0142).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BatchSeal {
    /// Reached a planned trigger (`run_state.batch.pages`,
    /// `run_state.batch.bytes`, `run_state.batch.interval`, or a scheduled
    /// `run_state.commit_interval` sync). Simultaneous planned triggers on the
    /// same commit count once.
    Planned,
    /// Triggered solely by one or more explicit program-level one-off calls
    /// (`Syncing::OneOff`) with no unrelated early barrier and no planned
    /// trigger reached.
    OneOff,
    /// Sealed early before any planned trigger by an unrelated barrier, a
    /// control or spill seal, or the run's end (`F2.batches`).
    Early,
}

/// Counts of physical batched commits by [`BatchSeal`] reason on one engine's
/// [`crate::CountedWork`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchSealCounts {
    /// Batches sealed at a planned trigger (`pages`, `bytes`, `interval`, or
    /// scheduled `commit_interval` sync).
    pub planned: u64,
    /// Batches sealed solely by explicit program-level one-off calls.
    pub one_off: u64,
    /// Batches sealed early (`F2.batches`, always equal to
    /// `CountedWork::read(Row::RunBatches)`).
    pub early: u64,
}

impl BatchSealCounts {
    /// Total physical batched commits classified across all reasons.
    #[must_use]
    pub const fn total(self) -> u64 {
        self.planned
            .saturating_add(self.one_off)
            .saturating_add(self.early)
    }
}

/// Non-early batch seal counts stored alongside [`crate::Row::RunBatches`] so
/// `early` stays single-sourced on `Row::RunBatches`.
#[derive(Debug, Default)]
pub(crate) struct BatchSeals {
    planned: Count,
    one_off: Count,
}

impl BatchSeals {
    pub(crate) fn record_planned(&self) {
        self.planned.add_one();
    }

    pub(crate) fn record_one_off(&self) {
        self.one_off.add_one();
    }

    pub(crate) fn snapshot(&self, early: u64) -> BatchSealCounts {
        BatchSealCounts {
            planned: self.planned.read(),
            one_off: self.one_off.read(),
            early,
        }
    }
}
