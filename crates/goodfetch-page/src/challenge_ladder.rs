//! The Challenge ladder (ADRs 0035, 0047, 0079, 0080, 0088, 0092, 0093 and 0128;
//! spec #599, ticket #1058): one state machine per Challenge, bounded by
//! `timeout.challenge` (excluding Human pauses) with step 2 bounded by
//! `timeout.challenge_wait`, recording each step in the Run trace and raising
//! `challenge_unsolved` with its steps when the ladder ends without passing.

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

/// Whether two URLs match ignoring any `#fragment` suffix (HTTP responses strip
/// fragments while `Page.getFrameTree` preserves them).
pub(crate) fn urls_match_ignoring_fragment(left: &str, right: &str) -> bool {
    left.split('#').next() == right.split('#').next()
}

/// Structural and visible-content fingerprint of a challenged document captured
/// in the guard's isolated world immediately before Step 4 invokes
/// `challenge.solve`, and re-checked before opening a Human pause (ADR 0033;
/// story:8-86).
///
/// Catches in-place DOM tampering (body replacement, phishing password/form
/// injection, spoofed headings/links/iframes, hiding challenge elements) on
/// both DOM-marker rules and header-only rules (`cloudflare_challenge`,
/// `aws_waf_challenge`, `kasada_challenge`, `datadome_captcha`,
/// `aws_waf_captcha`) where replaying stale HTTP headers would otherwise match
/// without inspecting the live DOM.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct ChallengeDomFingerprint {
    /// Normalized `document.title`.
    pub(crate) title: String,
    /// Count of `<input type="password">` elements (checked via DOM `.type`
    /// and attribute).
    pub(crate) password_inputs: u32,
    /// Ordered `<form>` signatures (`method|action`).
    pub(crate) forms: Vec<String>,
    /// Ordered non-hidden editable control signatures (`tag|type|name|id`).
    pub(crate) editable_inputs: Vec<String>,
    /// Normalized text of `<h1>`–`<h3>` headings.
    pub(crate) headings: Vec<String>,
    /// Ordered `<iframe>` signatures (`src|srcdoc_tag`).
    pub(crate) iframes: Vec<String>,
    /// Ordered `<a href>` targets.
    pub(crate) links: Vec<String>,
    /// Ordered direct child landmarks of `document.body`.
    pub(crate) body_landmarks: Vec<String>,
    /// Normalized visible text of `document.body`.
    pub(crate) body_text: String,
    /// Whether `document.documentElement`, `document.body`, and every initial
    /// direct child element stayed connected (and visible if initially
    /// visible) under this snapshot's guard-world token.
    pub(crate) root_preserved: bool,
}

impl ChallengeDomFingerprint {
    /// Strict same-document verification: root/body node preservation and
    /// every structural and visible-text signal must match the pre-Step-4
    /// snapshot.
    pub(crate) fn matches_same_document(&self, observed: &Self) -> bool {
        observed.root_preserved
            && observed.password_inputs <= self.password_inputs
            && observed.title == self.title
            && observed.forms == self.forms
            && observed.editable_inputs == self.editable_inputs
            && observed.headings == self.headings
            && observed.iframes == self.iframes
            && observed.links == self.links
            && observed.body_landmarks == self.body_landmarks
            && observed.body_text == self.body_text
    }

    /// Structural verification after an engine-initiated reload of the fixed
    /// original URL: tolerates a new DOM tree and server-generated dynamic
    /// text (such as a fresh Ray ID or nonce) while still refusing injected
    /// password fields, forms, editable inputs, links, iframes, or spoofed
    /// title/headings (for example via `page.add_init_script`).
    pub(crate) fn matches_after_engine_reload(&self, observed: &Self) -> bool {
        observed.password_inputs <= self.password_inputs
            && observed.title == self.title
            && observed.forms == self.forms
            && observed.editable_inputs == self.editable_inputs
            && observed.headings == self.headings
            && iframes_match_ignoring_query(&self.iframes, &observed.iframes)
            && observed.links == self.links
            && observed.body_landmarks == self.body_landmarks
    }
}

fn iframe_without_query(signature: &str) -> (&str, &str) {
    let (src, doc_tag) = signature.split_once('|').unwrap_or((signature, ""));
    let base_src = src.split(['?', '#']).next().unwrap_or(src);
    (base_src, doc_tag)
}

fn iframes_match_ignoring_query(expected: &[String], observed: &[String]) -> bool {
    expected.len() == observed.len()
        && expected
            .iter()
            .zip(observed.iter())
            .all(|(left, right)| iframe_without_query(left) == iframe_without_query(right))
}

/// How [`ChallengedPageIdentity::verify_with_mode`] checks a live page before
/// opening Step 6 (`HumanPaused`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecheckMode {
    /// Must still be the exact same document (URL, events URL, generation,
    /// `loaderId`, challenge cause, and live DOM snapshot).
    StrictSameDocument,
    /// The engine itself reloaded the fixed original `Destination::Url` after
    /// `solved: true` with no solver-triggered navigation and received a fresh
    /// still-challenged response.
    AfterEngineReload,
}

/// Snapshot of the challenged page's identity captured immediately before Step
/// 4 invokes `challenge.solve`, used to re-verify page integrity before
/// opening a Human pause (ADR 0033; story:8-86).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChallengedPageIdentity {
    /// Exact main-frame URL (including any `#fragment`) reported by the browser.
    pub(crate) url: String,
    /// Main-frame document `loaderId`, when reported by the browser.
    pub(crate) loader: Option<String>,
    /// Main-frame document generation counter in `PageEvents`.
    pub(crate) generation: u64,
    /// Challenge Block cause (`challenge` or `captcha`).
    pub(crate) block_cause: BlockCause,
    /// Monotonic guard-world token stamped when capturing `dom`.
    pub(crate) dom_token: u64,
    /// Live DOM structural and content fingerprint captured before Step 4.
    pub(crate) dom: ChallengeDomFingerprint,
}

/// Live page state observed after Step 4 before opening a Human pause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReCheckedPage {
    /// Current main-frame URL (including any `#fragment`) from `Page.getFrameTree`.
    pub(crate) live_url: String,
    /// Current main-frame `loaderId` from `Page.getFrameTree`.
    pub(crate) live_loader: Option<String>,
    /// Current `PageEvents` document generation counter.
    pub(crate) generation: u64,
    /// Current URL observed by `PageEvents`, if any.
    pub(crate) events_url: Option<String>,
    /// Challenge Block cause currently detected on the live page (`None` if no
    /// longer classified as a challenge).
    pub(crate) detected_cause: Option<BlockCause>,
    /// Live DOM structural and content fingerprint read during re-check.
    pub(crate) dom: ChallengeDomFingerprint,
}

/// Outcome of re-checking page identity and challenge context before opening a
/// Human pause after Step 4 (ADR 0033; story:8-86).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NeedsHumanCheck {
    /// Page identity, URL, document, DOM, and challenge context all still match.
    Confirmed,
    /// Page moved, reloaded, was tampered with, or is no longer the challenged page.
    Refused(&'static str),
}

impl ChallengedPageIdentity {
    /// Verifies that `observed` still represents this challenged document and
    /// challenge context under `mode` (`StrictSameDocument` or
    /// `AfterEngineReload`), refusing handover on any URL, document, DOM, or
    /// challenge context drift.
    pub(crate) fn verify(&self, observed: &ReCheckedPage, mode: RecheckMode) -> NeedsHumanCheck {
        match mode {
            RecheckMode::StrictSameDocument => {
                if observed.live_url != self.url {
                    return NeedsHumanCheck::Refused("page_url_changed");
                }
                if observed
                    .events_url
                    .as_deref()
                    .is_some_and(|url| url != self.url)
                {
                    return NeedsHumanCheck::Refused("page_url_changed");
                }
                if observed.generation != self.generation {
                    return NeedsHumanCheck::Refused("page_document_changed");
                }
                if observed.live_loader != self.loader {
                    return NeedsHumanCheck::Refused("page_document_changed");
                }
            }
            RecheckMode::AfterEngineReload => {
                if !urls_match_ignoring_fragment(&observed.live_url, &self.url) {
                    return NeedsHumanCheck::Refused("page_url_changed");
                }
                if observed
                    .events_url
                    .as_deref()
                    .is_some_and(|url| !urls_match_ignoring_fragment(url, &self.url))
                {
                    return NeedsHumanCheck::Refused("page_url_changed");
                }
            }
        }
        match observed.detected_cause.as_ref() {
            Some(cause) if *cause == self.block_cause => {}
            Some(_) => return NeedsHumanCheck::Refused("challenge_context_changed"),
            None => return NeedsHumanCheck::Refused("page_no_longer_challenged"),
        }
        let dom_ok = match mode {
            RecheckMode::StrictSameDocument => self.dom.matches_same_document(&observed.dom),
            RecheckMode::AfterEngineReload => self.dom.matches_after_engine_reload(&observed.dom),
        };
        if !dom_ok {
            return NeedsHumanCheck::Refused("page_dom_tampered");
        }
        NeedsHumanCheck::Confirmed
    }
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
