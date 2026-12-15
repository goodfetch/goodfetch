//! The places a link's engine gives the Connection in `hello`.

use std::collections::BTreeSet;
use std::num::NonZeroU64;

/// Only a negotiated cap needs to remember a sent call after its caller
/// leaves. An uncapped peer could otherwise collect ids without bound.
pub(super) enum InFlight {
    Holding,
    Uncapped,
    Capped {
        limit: usize,
        unanswered: BTreeSet<i64>,
    },
}

impl InFlight {
    pub(super) fn on_link(cap: Option<NonZeroU64>) -> Self {
        match cap {
            None => Self::Uncapped,
            Some(cap) => Self::Capped {
                limit: usize::try_from(cap.get()).unwrap_or(usize::MAX),
                unanswered: BTreeSet::new(),
            },
        }
    }

    pub(super) fn holding(&self) -> bool {
        matches!(self, Self::Holding)
    }

    pub(super) fn has_place(&self) -> bool {
        match self {
            Self::Holding => false,
            Self::Uncapped => true,
            Self::Capped { limit, unanswered } => unanswered.len() < *limit,
        }
    }

    pub(super) fn sent(&mut self, id: i64) {
        if let Self::Capped { unanswered, .. } = self {
            unanswered.insert(id);
        }
    }

    /// Only an engine reply frees a place, even after cancellation or timeout.
    pub(super) fn answered(&mut self, id: i64) -> bool {
        match self {
            Self::Capped { unanswered, .. } => unanswered.remove(&id),
            Self::Uncapped | Self::Holding => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::InFlight;

    #[test]
    fn an_uncapped_link_does_not_accumulate_abandoned_request_ids() {
        let mut calls = InFlight::on_link(None);
        calls.sent(1);
        calls.sent(2);
        calls.sent(3);

        // A late reply can only free a place the link kept for its id.
        assert!(!calls.answered(1));
        assert!(!calls.answered(2));
        assert!(!calls.answered(3));
    }
}
