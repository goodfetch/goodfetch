//! Analysis pending-byte budget policy owned by the crawl's Run state
//! (spec #2194; #3245, #3247, #3248).

use goodfetch_fetch_tier::{AttemptBytes, BudgetScope, PendingBytes};

/// Per-Run byte budget deciding whether the crawl's Run state may issue new
/// Leases given the Run's current pending analysis bytes.
#[derive(Clone, Debug)]
pub(crate) struct AnalysisBudget {
    scope: BudgetScope,
    max_pending_bytes: Option<u64>,
    max_body_size: u64,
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
            scope: BudgetScope::Waiting,
            max_pending_bytes: None,
            max_body_size: 0,
            pending: PendingBytes::untracked(),
        }
    }

    /// A `waiting`-scope budget capping pending bytes at `max_pending_bytes`,
    /// reading the Run's shared [`PendingBytes`] counter.
    #[cfg(test)]
    pub(crate) fn new(max_pending_bytes: Option<u64>, pending: PendingBytes) -> Self {
        Self::of(BudgetScope::Waiting, max_pending_bytes, 0, pending)
    }

    /// Budget configured with the Run's scope, byte cap, per-body limit, and
    /// shared [`PendingBytes`] counter.
    pub(crate) fn of(
        scope: BudgetScope,
        max_pending_bytes: Option<u64>,
        max_body_size: u64,
        pending: PendingBytes,
    ) -> Self {
        Self {
            scope,
            max_pending_bytes,
            max_body_size,
            pending,
        }
    }

    /// How many new Leases (each holding `bodies_per_lease` bodies together)
    /// the Run state may issue now, capped by `room`, given `in_flight`
    /// attempts currently running or awaiting Session draw.
    ///
    /// - Under `waiting`:
    ///   - Unset (`None`) allows all `room`.
    ///   - While `pending < budget`, allows all `room`.
    ///   - At or past `budget`, admits 1 when nothing is pending and nothing is
    ///     in flight (so a body larger than the budget still goes through), and
    ///     0 otherwise.
    /// - Under `all_bodies`:
    ///   - Issues a Lease only while `pending + bodies_per_lease * max_body_size <= budget`,
    ///     with no idle bypass (start validation already guarantees
    ///     `max_body_size <= budget`).
    pub(crate) fn max_leases(&self, in_flight: usize, room: usize, bodies_per_lease: u64) -> usize {
        let Some(budget) = self.max_pending_bytes else {
            return match self.scope {
                BudgetScope::Waiting => room,
                BudgetScope::AllBodies => 0,
            };
        };
        let pending = self.pending.read();
        match self.scope {
            BudgetScope::Waiting => {
                if pending < budget {
                    room
                } else if pending == 0 && in_flight == 0 {
                    room.min(1)
                } else {
                    0
                }
            }
            BudgetScope::AllBodies => {
                let per_lease = bodies_per_lease.saturating_mul(self.max_body_size);
                if per_lease == 0 {
                    return room;
                }
                let remaining = budget.saturating_sub(pending);
                let fit = usize::try_from(remaining / per_lease).unwrap_or(usize::MAX);
                room.min(fit)
            }
        }
    }

    /// Whether the Run state may issue a Lease for an attempt whose plan holds
    /// `bodies` together.
    pub(crate) fn allows_plan(&self, in_flight: usize, bodies: u64) -> bool {
        self.max_leases(in_flight, 1, bodies) > 0
    }

    /// Whether the Run state may issue at least one single-body Lease now.
    #[cfg(test)]
    pub(crate) fn allows_lease(&self, in_flight: usize) -> bool {
        self.allows_plan(in_flight, 1)
    }

    /// Atomically reserves `bodies * max_body_size` for one attempt under
    /// `all_bodies`, returning `None` if it does not fit in the budget. Under
    /// `waiting`, always returns an unreserved [`AttemptBytes`].
    pub(crate) fn try_reserve(&self, bodies: u64, keep_reservation: bool) -> Option<AttemptBytes> {
        self.pending.try_reserve_attempt(bodies, keep_reservation)
    }

    /// Whether `bodies * max_body_size` can ever fit in the configured budget
    /// (used to size admission batches when tier racing is enabled).
    pub(crate) fn fits_when_empty(&self, bodies: u64) -> bool {
        match (self.scope, self.max_pending_bytes) {
            (BudgetScope::AllBodies, Some(budget)) => bodies
                .checked_mul(self.max_body_size)
                .is_some_and(|need| need <= budget),
            _ => true,
        }
    }

    /// Arms the non-blocking wake before re-checking [`Self::allows_plan`]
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
