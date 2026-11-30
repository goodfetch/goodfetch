//! Analysis pending-byte budget policy owned by the crawl's Run state
//! (spec #2194; #3245, #3247, #3248).

use goodfetch_fetch_tier::PendingBytes;

/// Per-Run byte budget deciding whether the crawl's Run state may issue new
/// Leases given the Run's current pending analysis bytes.
#[derive(Clone, Debug)]
pub(crate) struct AnalysisBudget {
    max_pending_bytes: Option<u64>,
    pending: PendingBytes,
}

impl Default for AnalysisBudget {
    fn default() -> Self {
        Self::unlimited()
    }
}

impl AnalysisBudget {
    /// An unbounded budget (as when `crawl.analysis.max_pending_bytes` is unset).
    pub(crate) fn unlimited() -> Self {
        Self {
            max_pending_bytes: None,
            pending: PendingBytes::untracked(),
        }
    }

    /// A `waiting`-scope budget capping pending bytes at `max_pending_bytes`,
    /// reading the Run's shared [`PendingBytes`] counter.
    pub(crate) fn new(max_pending_bytes: Option<u64>, pending: PendingBytes) -> Self {
        Self {
            max_pending_bytes,
            pending,
        }
    }

    /// How many new Leases the Run state may issue now, capped by `room`,
    /// given `in_flight` attempts currently running or awaiting Session draw.
    ///
    /// Under `waiting`:
    /// - Unset (`None`) allows all `room`.
    /// - While `pending < budget`, allows all `room`.
    /// - At or past `budget`, admits 1 when nothing is pending and nothing is
    ///   in flight (so a body larger than the budget still goes through), and
    ///   0 otherwise.
    pub(crate) fn max_leases(&self, in_flight: usize, room: usize) -> usize {
        let Some(budget) = self.max_pending_bytes else {
            return room;
        };
        let pending = self.pending.read();
        if pending < budget {
            room
        } else if pending == 0 && in_flight == 0 {
            room.min(1)
        } else {
            0
        }
    }

    /// Whether the Run state may issue at least one new Lease now.
    pub(crate) fn allows_lease(&self, in_flight: usize) -> bool {
        self.max_leases(in_flight, 1) > 0
    }

    /// Arms the non-blocking wake before re-checking [`Self::allows_lease`]
    /// (Dekker store-load ordering).
    pub(crate) fn arm_wake(&self) {
        self.pending.arm_wake();
    }

    /// Clears the wake flag when the actor is no longer held by the budget.
    pub(crate) fn disarm_wake(&self) {
        self.pending.disarm_wake();
    }

    /// Resolves when pending bytes decrease after [`Self::arm_wake`].
    pub(crate) async fn notified(&self) {
        self.pending.notified().await;
    }
}
