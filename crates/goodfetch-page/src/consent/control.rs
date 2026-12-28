//! Unified per-page Live view control state machine for the Consent prompt
//! runner (ADR 0048). Pure, so monotonic command sequencing, watch-coalesced
//! ABA invalidation, bounded baseline history, and fail-closed `person_answer`
//! resolution are verified without a browser.

use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::watch;

use crate::cdp::carried::Carried;
use crate::navigation_provenance::NavigationKey;

/// Bounded per-navigation history of committed control-session baselines
/// (`STYLE.md`: every load-growing collection has a fixed bound).
pub(super) const MAX_CONTROL_HISTORY: usize = 32;

/// Bounded capture attempts when a control release/retake races with
/// `bounded_snapshot_consent_state()` (1 initial + up to 2 ABA retries).
pub(super) const MAX_CONTROL_CAPTURE_ATTEMPTS: usize = 3;

/// Immutable baseline captured for one Live view control session on one
/// main-frame document load (ADR 0048).
///
/// Wrapped in `Arc` inside [`ControlState`] so committed `holder` and `state`
/// cannot be mutated in place and sharing between `active` and `history` never
/// deep-clones [`Carried`].
#[derive(Debug)]
pub(super) struct ControlBaseline {
    /// Monotonic command sequence assigned to this committed control session.
    pub(super) seq: u64,
    /// Control holder identity (`person` or `grant:<id>`) owning this session.
    pub(super) holder: String,
    /// `None` records a failed/timed-out baseline capture or exhausted ABA
    /// retries, preventing re-snapshotting of post-accept state and failing
    /// closed via `mark_scope_unconfirmed` while preserving `holder`.
    pub(super) state: Option<Carried>,
}

/// Resolution result for `Message::PersonAnswer`.
#[derive(Debug)]
pub(super) struct ResolvedPersonAnswer {
    /// Person identity owning the answered control session, if resolvable.
    pub(super) person: Option<String>,
    /// Pre-acceptance cookies and `localStorage` baseline, if available and
    /// requested.
    pub(super) before: Option<Carried>,
}

/// Result of advancing a bounded baseline capture for one main-frame load.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum BaselineStep {
    /// An active baseline is committed for the load under this monotonic `seq`.
    Ready(u64),
    /// A fresh bounded snapshot must be captured outside the `control_state`
    /// lock and re-validated against `capture_epoch`.
    Capture { capture_epoch: u64 },
}

/// Unified per-page Live view control state machine, owned by
/// `Shared::control_state` under strict acyclic lock order
/// `control_state -> frames`.
pub(super) struct ControlState {
    /// Strictly monotonic command sequence across the page's lifetime (starts
    /// at 0; first issued command is 1; never resets on navigation).
    seq: u64,
    /// Strictly monotonic epoch bumped on every watch transition or control
    /// release, guarding baseline captures against release-then-retake ABA
    /// (including `watch`-coalesced `Some -> None -> Some` cycles).
    release_epoch: u64,
    /// Main-frame [`NavigationKey`] owning `active` and `history`.
    navigation: Option<NavigationKey>,
    /// Active control session on `navigation`, if control is held and a
    /// baseline attempt has been committed (`Arc`-shared with `history.back()`).
    active: Option<Arc<ControlBaseline>>,
    /// Bounded FIFO history (`len <= MAX_CONTROL_HISTORY`) of committed
    /// sessions on `navigation`, ordered by strictly increasing `seq`.
    history: VecDeque<Arc<ControlBaseline>>,
    /// Private `watch::Receiver` cloned from `RunPowers::control_holder`,
    /// synchronized inside the `control_state` lock so every `send_replace`
    /// (even `Some("alice") -> None -> Some("alice")` coalesced before
    /// `drive_control_watch` polls) is observed exactly once and bumps
    /// `release_epoch`.
    holder_watch: watch::Receiver<Option<String>>,
}

impl ControlState {
    /// Creates an empty control state machine synchronized to `holder_watch`.
    pub(super) fn new(mut holder_watch: watch::Receiver<Option<String>>) -> Self {
        let _ = holder_watch.borrow_and_update();
        Self {
            seq: 0,
            release_epoch: 0,
            navigation: None,
            active: None,
            history: VecDeque::new(),
            holder_watch,
        }
    }

    /// Allocates and returns the next strictly monotonic command sequence.
    pub(super) fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    /// Current release/transition epoch used to detect ABA across awaits.
    pub(super) fn release_epoch(&self) -> u64 {
        self.release_epoch
    }

    /// Whether no control transition occurred since `capture_epoch`.
    pub(super) fn epoch_matches(&self, capture_epoch: u64) -> bool {
        self.release_epoch == capture_epoch
    }

    /// Synchronizes against any `watch::Sender::send_replace` since last lock.
    /// Safe when sender is dropped (`has_changed()` returns `Err`, treated as
    /// no new transition so tests that drop `control_tx` never spin).
    pub(super) fn observe_holder(&mut self) -> Option<String> {
        let changed = matches!(self.holder_watch.has_changed(), Ok(true));
        let current = self.holder_watch.borrow_and_update().clone();
        if changed || (current.is_none() && self.active.is_some()) {
            self.active = None;
            self.release_epoch = self.release_epoch.saturating_add(1);
        }
        current
    }

    /// Idempotently ends any active session without touching `history`.
    pub(super) fn mark_released(&mut self) {
        if self.active.take().is_some() {
            self.release_epoch = self.release_epoch.saturating_add(1);
        }
    }

    /// Atomic main-frame navigation reset: clears `active` and `history` for
    /// the replaced document while preserving monotonic `seq`,
    /// `release_epoch`, and `holder_watch`.
    pub(super) fn reset_for_navigation(&mut self, navigation: NavigationKey) {
        self.navigation = Some(navigation);
        self.active = None;
        self.history.clear();
    }

    /// Active control session's `seq` if already committed for `navigation`.
    pub(super) fn active_seq_for(&self, navigation: &NavigationKey) -> Option<u64> {
        if self.navigation.as_ref() != Some(navigation) {
            return None;
        }
        self.active.as_ref().map(|entry| entry.seq)
    }

    /// Commits a new immutable active baseline for `navigation` and pushes it
    /// onto bounded `history`, returning its newly allocated `seq`.
    pub(super) fn commit_active(
        &mut self,
        navigation: NavigationKey,
        holder: String,
        state: Option<Carried>,
    ) -> u64 {
        if self.navigation.as_ref() != Some(&navigation) {
            self.navigation = Some(navigation);
            self.history.clear();
            self.active = None;
        }
        let seq = self.next_seq();
        let entry = Arc::new(ControlBaseline { seq, holder, state });
        if self.history.len() >= MAX_CONTROL_HISTORY {
            let _ = self.history.pop_front();
        }
        self.history.push_back(Arc::clone(&entry));
        self.active = Some(entry);
        seq
    }

    /// Advances a bounded baseline-capture loop for `navigation` and `holder`:
    /// reuses an active baseline, commits a valid `pending` capture, fails
    /// closed once `attempts >= MAX_CONTROL_CAPTURE_ATTEMPTS`, or requests a
    /// new snapshot pinned to the current `release_epoch`.
    pub(super) fn advance_baseline(
        &mut self,
        navigation: NavigationKey,
        holder: String,
        pending: Option<(NavigationKey, u64, Option<Carried>)>,
        attempts: usize,
    ) -> BaselineStep {
        if let Some(seq) = self.active_seq_for(&navigation) {
            return BaselineStep::Ready(seq);
        }
        if let Some((captured_nav, capture_epoch, before)) = pending
            && captured_nav == navigation
            && self.epoch_matches(capture_epoch)
        {
            return BaselineStep::Ready(self.commit_active(navigation, holder, before));
        }
        if attempts >= MAX_CONTROL_CAPTURE_ATTEMPTS {
            return BaselineStep::Ready(self.commit_active(navigation, holder, None));
        }
        BaselineStep::Capture {
            capture_epoch: self.release_epoch(),
        }
    }

    /// Pure read resolving `(person, before)` for `Message::PersonAnswer`,
    /// preserving exact `control_seq` attribution and legacy unsequenced
    /// fallback.
    pub(super) fn resolve_person_answer(
        &self,
        navigation: &NavigationKey,
        control_seq: Option<u64>,
        current_holder: Option<String>,
        include_state: bool,
    ) -> ResolvedPersonAnswer {
        if let Some(seq) = control_seq.filter(|&seq| seq > 0) {
            if self.navigation.as_ref() == Some(navigation)
                && let Some(entry) = self.history.iter().rev().find(|entry| entry.seq == seq)
            {
                return ResolvedPersonAnswer {
                    person: Some(entry.holder.clone()),
                    before: include_state.then(|| entry.state.clone()).flatten(),
                };
            }
            // Evicted or navigation-mismatched positive `control_seq`: fail
            // closed (`before: None`, zero cross-person attribution).
            return ResolvedPersonAnswer {
                person: None,
                before: None,
            };
        }
        // Legacy/unsequenced payload (`None` or `Some(0)`): prefer active
        // entry, else most recent released entry on `navigation` (preserving
        // attribution across release-then-retake while retake capture is in
        // flight), else `current_holder` with `before: None`.
        if self.navigation.as_ref() == Some(navigation)
            && let Some(entry) = self.active.as_ref().or_else(|| self.history.back())
        {
            return ResolvedPersonAnswer {
                person: Some(entry.holder.clone()),
                before: include_state.then(|| entry.state.clone()).flatten(),
            };
        }
        ResolvedPersonAnswer {
            person: current_holder,
            before: None,
        }
    }
}

#[cfg(test)]
mod tests;
