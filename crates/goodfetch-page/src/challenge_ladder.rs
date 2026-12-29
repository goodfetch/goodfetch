//! The Challenge ladder (ADRs 0035, 0047, 0079, 0080, 0088, 0092, 0093 and 0128;
//! spec #599, ticket #1058): one state machine per Challenge, bounded by
//! `timeout.challenge` (excluding Human pauses) with step 2 bounded by
//! `timeout.challenge_wait`, recording each step in the Run trace and raising
//! `challenge_unsolved` with its steps when the ladder ends without passing.

mod identity;
mod table;

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::settings::{Resolved, RunSettings, Values};
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::live_view::ENABLED as LIVE_VIEW_ENABLED;
use goodfetch_protocol::notifications::NOTIFICATIONS_CHANNELS;
use goodfetch_protocol::page::challenge::{
    ChallengeStep, ChallengeStepOutcome, ChallengeStepRecord, ChallengeUnsolvedDetails,
};
use goodfetch_protocol::page::{CHALLENGE_UNSOLVED, PageId, SessionId};
use goodfetch_protocol::plugin::kinds::CHALLENGE_SOLVER;
use goodfetch_protocol::settings::{
    SESSION_RECOVERY_HUMAN_PAUSE, TIMEOUT_CHALLENGE, TIMEOUT_CHALLENGE_WAIT,
};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::errors::invalid_transition;

pub(crate) use self::identity::{
    ChallengeGuardDom, ChallengedPageIdentity, ChildFrameIdentity, FrameGuardDom, NeedsHumanCheck,
    PageMutatorEpochs, PiercedDomIdentity, PiercedReloadIdentity, ReCheckedMetadata, ReCheckedPage,
    RecheckMode, urls_match_ignoring_fragment,
};
pub(crate) use self::table::{LadderEvent, LadderState, PresentSteps, TransitionOutcome};

/// The object name reported in `internal` on an invalid transition.
const OBJECT: &str = "challenge_ladder";

/// The Provenance action name recorded in the Run trace for each ladder step.
pub(crate) const TRACE_ACTION: &str = "challenge_ladder";

/// Default `timeout.challenge_wait` when absent from settings (15 s).
const DEFAULT_WAIT: Duration = Duration::from_secs(15);

/// Default `timeout.challenge` when absent from settings (3 min).
const DEFAULT_LADDER: Duration = Duration::from_secs(180);

/// Resolved Challenge ladder timeouts for a Session (Session layer over Run layer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChallengeTimeouts {
    /// Step 2 timed wait (`timeout.challenge_wait`, default 15 s).
    pub(crate) wait: Duration,
    /// Whole-ladder deadline excluding Human pauses (`timeout.challenge`, default 3 min).
    pub(crate) ladder: Duration,
}

impl ChallengeTimeouts {
    /// Resolves `timeout.challenge_wait` and `timeout.challenge` from
    /// `session_own`, falling back to `run_settings`, then catalog defaults.
    pub(crate) fn resolve(run_settings: Option<&RunSettings>, session_own: &Values) -> Self {
        let resolved = run_settings.map(RunSettings::resolved);
        let wait = read_duration(session_own, resolved, &TIMEOUT_CHALLENGE_WAIT, DEFAULT_WAIT);
        let ladder = read_duration(session_own, resolved, &TIMEOUT_CHALLENGE, DEFAULT_LADDER);
        Self { wait, ladder }
    }
}

fn read_duration(
    session_own: &Values,
    run_resolved: Option<&goodfetch_engine::settings::Resolved>,
    setting: &goodfetch_protocol::catalog::Setting,
    default: Duration,
) -> Duration {
    session_own
        .get(setting.name)
        .and_then(Value::as_u64)
        .or_else(|| {
            run_resolved
                .and_then(|r| r.effective(setting))
                .and_then(|e| e.value.as_u64())
        })
        .map_or(default, Duration::from_millis)
}

/// Which human channels can reach a person for a Challenge Human pause
/// (ADRs 0006, 0035 and 0092; spec #599, ticket #1067).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HumanChannels {
    /// Headful browser window (or Borrowed browser) directly visible to a person.
    pub(crate) headful: bool,
    /// Daemon Live view listener is active and `live_view.enabled` is on.
    pub(crate) live_view_active: bool,
    /// At least one `notifications.channels` entry is configured.
    pub(crate) notifications_configured: bool,
}

impl HumanChannels {
    /// Whether at least one channel can reach a person.
    pub(crate) const fn any(self) -> bool {
        self.headful || self.live_view_active || self.notifications_configured
    }
}

/// Whether the Challenge ladder's Human pause step is present given the
/// resolved `session.recovery.human_pause` flag and whether any human channel
/// is configured (ADRs 0006, 0035 and 0092; spec #599, ticket #1067).
pub(crate) const fn human_pause_present(
    human_pause_enabled: bool,
    channels: HumanChannels,
) -> bool {
    human_pause_enabled && channels.any()
}

/// Resolves whether the Challenge ladder's Human pause step is present for a
/// Session from `session_own`, `run_settings`, whether the Session runs
/// headful, and whether the engine serves Live view (ticket #1067).
pub(crate) fn resolve_human_pause_present(
    run_settings: Option<&RunSettings>,
    session_own: &Values,
    headful: bool,
    has_live_view: bool,
) -> bool {
    let run_resolved = run_settings.map(RunSettings::resolved);
    let human_pause_enabled = session_own
        .get(SESSION_RECOVERY_HUMAN_PAUSE.name)
        .and_then(Value::as_bool)
        .or_else(|| {
            run_resolved
                .and_then(|r| r.effective(&SESSION_RECOVERY_HUMAN_PAUSE))
                .and_then(|e| e.value.as_bool())
        })
        .unwrap_or(true);
    if !human_pause_enabled {
        return false;
    }
    let live_view_enabled = run_resolved
        .and_then(|r| r.effective(&LIVE_VIEW_ENABLED))
        .and_then(|e| e.value.as_bool())
        .unwrap_or(true);
    let notifications_configured = run_resolved
        .and_then(|r| r.effective(&NOTIFICATIONS_CHANNELS))
        .and_then(|e| e.value.as_object())
        .is_some_and(|channels| !channels.is_empty());
    human_pause_present(
        human_pause_enabled,
        HumanChannels {
            headful,
            live_view_active: has_live_view && live_view_enabled,
            notifications_configured,
        },
    )
}

/// Resolves `challenge.solver` for a Session (`session_own` over
/// `run_settings`): returns `Some(name)` when one solver Plugin or SDK handler
/// is configured, or `None` when unset or explicitly cleared with `null`
/// (ADRs 0033, 0104 and 0150; ticket #4400).
pub(crate) fn resolve_challenge_solver(
    run_settings: Option<&RunSettings>,
    session_own: &Values,
) -> Option<String> {
    resolve_challenge_solver_resolved(run_settings.map(RunSettings::resolved), session_own)
}

/// Resolves `challenge.solver` from an already-resolved Run settings view and
/// Session-own overrides.
pub(crate) fn resolve_challenge_solver_resolved(
    run_resolved: Option<&Resolved>,
    session_own: &Values,
) -> Option<String> {
    if let Some(value) = session_own.get(CHALLENGE_SOLVER.name) {
        return value
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned);
    }
    run_resolved
        .and_then(|r| r.effective(&CHALLENGE_SOLVER))
        .and_then(|e| e.value.as_str())
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
}

/// Which timeout bounds the next non-Human-pause wait window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoundedWindow {
    /// The step's own timeout (`step_limit`) expires before `timeout.challenge`.
    Step(Duration),
    /// `timeout.challenge` expires first (or at the same instant).
    Ladder(Duration),
}

impl BoundedWindow {
    /// The duration to sleep for this window.
    pub(crate) const fn duration(self) -> Duration {
        match self {
            Self::Step(duration) | Self::Ladder(duration) => duration,
        }
    }
}

/// One Challenge's ladder state machine, budget tracker, and recorded steps.
#[derive(Debug)]
pub(crate) struct ChallengeLadder {
    state: LadderState,
    present: PresentSteps,
    block_cause: BlockCause,
    url: String,
    status: u16,
    steps: Vec<ChallengeStepRecord>,
    clock: Clock,
    timeouts: ChallengeTimeouts,
    remaining_budget: Duration,
    active_since: Option<Instant>,
}

impl ChallengeLadder {
    /// Starts a new Challenge ladder in [`LadderState::Detected`] on `clock`.
    pub(crate) fn new(
        block_cause: BlockCause,
        url: String,
        status: u16,
        present: PresentSteps,
        timeouts: ChallengeTimeouts,
        clock: Clock,
    ) -> Self {
        Self {
            state: LadderState::Detected,
            present,
            block_cause,
            url,
            status,
            steps: Vec::new(),
            clock,
            timeouts,
            remaining_budget: timeouts.ladder,
            active_since: Some(clock.now()),
        }
    }

    /// Current state of the ladder.
    pub(crate) const fn state(&self) -> LadderState {
        self.state
    }

    /// The Block cause (`challenge` or `captcha`).
    pub(crate) const fn block_cause(&self) -> &BlockCause {
        &self.block_cause
    }

    /// The challenged page's current URL.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// The challenged page's current HTTP status.
    pub(crate) const fn status(&self) -> u16 {
        self.status
    }

    /// Updates the challenged page's latest URL and status after a retry or
    /// navigation that is still challenged.
    pub(crate) fn update_document(&mut self, block_cause: BlockCause, url: String, status: u16) {
        self.block_cause = block_cause;
        self.url = url;
        self.status = status;
    }

    /// Charges elapsed non-Human-pause time against `timeout.challenge` and
    /// returns the remaining ladder budget.
    pub(crate) fn remaining_budget(&mut self) -> Duration {
        if let Some(started) = self.active_since {
            let now = self.clock.now();
            let elapsed = now.saturating_duration_since(started);
            self.remaining_budget = self.remaining_budget.saturating_sub(elapsed);
            self.active_since = Some(now);
        }
        self.remaining_budget
    }

    /// Whether the Human pause step is available for this Challenge ladder.
    pub(crate) const fn human_pause_present(&self) -> bool {
        self.present.human_paused
    }

    /// Disallows transitioning to [`LadderState::HumanPaused`] for the rest of
    /// this ladder after a solver's `needs_human` handover failed the page
    /// identity re-check (`needs_human_refused`, ADR 0033; story:8-86).
    pub(crate) fn refuse_human_pause(&mut self) {
        self.present.human_paused = false;
    }

    /// The bounded window for step 4 (`timeout.plugin` capped by the remaining
    /// `timeout.challenge` budget).
    pub(crate) fn solver_window(&mut self, plugin_timeout: Duration) -> BoundedWindow {
        self.bounded_window(plugin_timeout)
    }

    /// The bounded sleep window for step 2 (`timeout.challenge_wait` capped by
    /// the remaining `timeout.challenge` budget).
    pub(crate) fn wait_window(&mut self) -> BoundedWindow {
        self.bounded_window(self.timeouts.wait)
    }

    /// Caps `step_limit` by the remaining `timeout.challenge` budget.
    pub(crate) fn bounded_window(&mut self, step_limit: Duration) -> BoundedWindow {
        let remaining = self.remaining_budget();
        if remaining <= step_limit {
            BoundedWindow::Ladder(remaining)
        } else {
            BoundedWindow::Step(step_limit)
        }
    }

    /// Applies `event` through the transition table, updating the ladder clock
    /// suspension on entry to or exit from [`LadderState::HumanPaused`].
    ///
    /// # Errors
    ///
    /// Returns `internal` naming `challenge_ladder`, the state and the event
    /// when the pair is one of the 19 refused pairs.
    pub(crate) fn apply(&mut self, event: LadderEvent) -> Result<TransitionOutcome, CallError> {
        let outcome = table::apply(self.state, event, self.present).map_err(|invalid| {
            invalid_transition(OBJECT, invalid.state.as_str(), invalid.event.as_str())
        })?;
        if let TransitionOutcome::Changed { next } = outcome {
            let was_paused = self.state == LadderState::HumanPaused;
            let now_paused = next == LadderState::HumanPaused;
            if !was_paused && (now_paused || next.is_final()) {
                let _ = self.remaining_budget();
                self.active_since = None;
            } else if was_paused && !now_paused && !next.is_final() {
                self.active_since = Some(self.clock.now());
            }
            self.state = next;
        }
        Ok(outcome)
    }

    /// Appends one step record to the ladder's history and returns a clone for
    /// Run trace reporting.
    pub(crate) fn record_step(
        &mut self,
        step: ChallengeStep,
        outcome: ChallengeStepOutcome,
        reason: impl Into<String>,
    ) -> ChallengeStepRecord {
        let record = ChallengeStepRecord {
            step,
            outcome,
            reason: reason.into(),
        };
        self.steps.push(record.clone());
        record
    }

    /// Formats one step record as a Run trace Provenance entry.
    pub(crate) fn trace_entry(
        &self,
        page_id: &PageId,
        session_id: &SessionId,
        record: &ChallengeStepRecord,
    ) -> Value {
        json!({
            "action": TRACE_ACTION,
            "page_id": page_id,
            "session_id": session_id,
            "url": self.url,
            "status": self.status,
            "block_cause": self.block_cause.as_str(),
            "state": self.state.as_str(),
            "step": record.step.as_str(),
            "outcome": record.outcome.as_str(),
            "reason": record.reason,
        })
    }

    /// Builds `challenge_unsolved` with this ladder's cause, URL, status and
    /// recorded steps (ADRs 0035, 0038, 0079 and 0092).
    pub(crate) fn unsolved_error(&self) -> CallError {
        let summary = self
            .steps
            .iter()
            .map(|step| {
                format!(
                    "{}={} ({})",
                    step.step.as_str(),
                    step.outcome.as_str(),
                    step.reason
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        CallError::new(
            &CHALLENGE_UNSOLVED,
            format!(
                "The page `{}`, answered with {}, met a `{}` that the Challenge ladder did not clear ({summary}). The Session stays open with its cookies.",
                self.url,
                self.status,
                self.block_cause.as_str(),
            ),
            &ChallengeUnsolvedDetails {
                block_cause: self.block_cause.clone(),
                url: self.url.clone(),
                status: self.status,
                steps: self.steps.clone(),
            },
        )
    }
}

#[cfg(test)]
mod tests;
