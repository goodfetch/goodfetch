//! Engine `max_calls_in_flight` concurrency cap tracker shared by Rust Clients
//! (ADR 0038).

use std::collections::BTreeSet;
use std::num::NonZeroU64;

/// Tracks active requests occupying the engine's `max_calls_in_flight` slots.
///
/// Only a negotiated cap remembers sent request IDs after cancellation or
/// timeout so an uncapped peer cannot accumulate IDs without bound.
#[derive(Debug)]
pub enum InFlightCap {
    /// Remote Daemon link dropped and is reconnecting; no calls may dispatch.
    Holding,
    /// Engine omitted `max_calls_in_flight`.
    Uncapped,
    /// Engine announced a positive cap `limit`.
    Capped {
        /// Maximum simultaneous calls allowed in flight.
        limit: usize,
        /// Sent request IDs that have not yet received an engine reply.
        unanswered: BTreeSet<i64>,
    },
}

impl InFlightCap {
    /// Constructs the tracker from `HelloResult.max_calls_in_flight`.
    #[must_use]
    pub fn on_link(cap: Option<NonZeroU64>) -> Self {
        match cap {
            None => Self::Uncapped,
            Some(cap) => Self::Capped {
                limit: usize::try_from(cap.get()).unwrap_or(usize::MAX),
                unanswered: BTreeSet::new(),
            },
        }
    }

    /// Returns `true` while the Connection is holding calls across a reconnect.
    #[must_use]
    pub const fn holding(&self) -> bool {
        matches!(self, Self::Holding)
    }

    /// Returns `true` when the engine announced exactly one in-flight slot.
    #[must_use]
    pub const fn is_single_slot(&self) -> bool {
        matches!(self, Self::Capped { limit: 1, .. })
    }

    /// Returns `true` when at least one in-flight slot is currently available.
    #[must_use]
    pub fn has_place(&self) -> bool {
        self.has_places(1)
    }

    /// Returns `true` when at least `count` in-flight slots are currently
    /// available (used to ensure opening an auxiliary `events.subscribe` never
    /// starves the call waiting at the front of the queue).
    #[must_use]
    pub fn has_places(&self, count: usize) -> bool {
        match self {
            Self::Holding => false,
            Self::Uncapped => true,
            Self::Capped { limit, unanswered } => limit.saturating_sub(unanswered.len()) >= count,
        }
    }

    /// Claims one in-flight slot for request `id`.
    pub fn sent(&mut self, id: i64) {
        if let Self::Capped { unanswered, .. } = self {
            unanswered.insert(id);
        }
    }

    /// Releases the in-flight slot held by request `id`, returning `true` if a
    /// tracked slot was freed. Only an engine reply frees a slot even after
    /// local cancellation or timeout.
    pub fn answered(&mut self, id: i64) -> bool {
        match self {
            Self::Capped { unanswered, .. } => unanswered.remove(&id),
            Self::Uncapped | Self::Holding => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use super::InFlightCap;

    #[test]
    fn uncapped_link_does_not_accumulate_abandoned_request_ids() {
        let mut cap = InFlightCap::on_link(None);
        assert!(cap.has_place());
        assert!(!cap.holding());
        assert!(!cap.is_single_slot());
        cap.sent(1);
        cap.sent(2);
        assert!(!cap.answered(1));
        assert!(!cap.answered(2));
    }

    #[test]
    fn capped_and_holding_enforce_slots_until_answered() {
        let mut single = InFlightCap::on_link(NonZeroU64::new(1));
        assert!(single.is_single_slot());
        assert!(single.has_place());
        single.sent(10);
        assert!(!single.has_place());
        assert!(!single.answered(99));
        assert!(single.answered(10));
        assert!(single.has_place());

        let holding = InFlightCap::Holding;
        assert!(holding.holding());
        assert!(!holding.has_place());
        assert!(!holding.is_single_slot());
    }
}
