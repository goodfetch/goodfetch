//! The guard (ADRs 0019, 0023 and 0085): a locator action waits until its
//! target is unique and actionable, acts with trusted input, and replays a
//! gesture that landed elsewhere, until its window, `timeout.action`,
//! passes. Wrong-kind targets fail at once with `target_unsupported` after
//! following a `<label>` to its control where the action follows it. `force`
//! (`action.force`) skips actionability checks and interception replay while
//! keeping uniqueness and target-kind checks, and Provenance marks the action
//! unguarded. A scroll collection's scroll (`locator.scroll_collect`, #807) is
//! a gesture of its own: its check scrolls the last of the locator's matches
//! to the top of the view once it is visible, with no uniqueness to wait for.
//! A click or a key press that starts a navigation of the page answers once
//! that navigation's document committed, or once it ended without one
//! (ADR 0085), within `timeout.navigation`, the page's turn, and the pointer
//! with it, let go of meanwhile. Each check and the arming of the interception
//! listener are one round trip into the guard's isolated world, and stability
//! is waited for only while an animation or a transition runs. The locator is
//! resolved again at every check, so a re-render that replaces its element
//! changes nothing. A target live hiding hid has its rule lifted for the
//! Session, and is looked at again at once (ADR 0047). At the deadline the
//! last observation decides: still ambiguous raises `target_not_unique` with
//! every match, anything else `deadline_exceeded` naming the step it waited
//! for. The same check and arm serve the Consent prompt runner's clicks on the
//! elements it hands the guard ([`Element`]), in any frame, and the same
//! check, arming nothing, the locator waits (ADR 0080) and non-waiting strict
//! questions (`is_visible`, `is_hidden`).
//!
//! Size: one concern — actionability checking, trusted input dispatch,
//! unpaused deadline tracking, and locator wait polling sharing the guard's
//! isolated-world protocol and error builders.

mod check;
mod drag;
mod human;
#[cfg(test)]
mod tests;

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::runs::{PauseWatcher, Progress, RunSendWindow};
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails, Form};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::actions::{InputFile, SelectOption};
use goodfetch_protocol::page::input::MouseButton;
use goodfetch_protocol::page::waits::{Count, ElementState};
use goodfetch_protocol::page::{
    Locator, TARGET_NOT_UNIQUE, TARGET_UNSUPPORTED, TargetMatch, TargetNotUniqueDetails,
    TargetUnsupportedDetails,
};
use goodfetch_protocol::settings::SettingLimit;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use self::check::{
    CALL_CHECK, CHECK, CLICK_EVENTS, CheckExtras, DISARM, GUARD_BUNDLE, GuardReply, HOVER_EVENTS,
    Seen, Step, TAP_EVENTS, Target,
};
pub(crate) use self::check::{CALL_DROP_EVAL_TARGET, CALL_GET_EVAL_ITEM, CALL_TAKE_EVAL_TARGET};
use crate::cdp::driver::PageDriver;
use crate::cdp::{
    CdpPage, ClosedRootsSync, ExecutionContextId, KeyPress, Press, TargetSession, keys,
};
use crate::errors::{Call, Unanswered};
use crate::hiding::Hidden;
use crate::human_input::{PageHumanInput, Point, Viewport};
use crate::locator::{self, LocatorRef};
use crate::page_owner::PageOwner;
use crate::page_reads::{CapturedAll, Reads, Turn};
use crate::placeholders::{BoundSecret, PendingCodePause, ResolvedSecret};

/// Standalone check function used strictly on fallback isolated-frame probes
/// (closed shadow roots / child frames / OOPIFs).
static CHECK_SCRIPT: LazyLock<String> = LazyLock::new(|| {
    let resolve = locator::RESOLVE_JS;
    format!(
        "async function(arg) {{ {resolve}\n{CHECK}\nreturn await check(arg, resolveLocator); }}"
    )
});

/// Short invocation stubs called on the kept guard bundle handle (`objectId`).
const CALL_DISARM: &str = "function(){return this.disarm()}";
const CALL_SET_VALUE: &str = "function(value){return this.setValue(value)}";
const CALL_SETTLED: &str = "function(){return this.settled()}";

/// The longest one check waits in the page before it answers, so that a
/// navigation that replaced the document, or the call's cancellation, is
/// seen within it.
const SLICE: Duration = Duration::from_secs(1);

/// Maximum duration of the first check slice when a fallback closed-root or
/// child-frame probe has not yet run on this call, leaving headroom inside
/// short timeouts (`<= SLICE`) for the fallback probe and recheck.
const FIRST_PROBE_SLICE: Duration = Duration::from_millis(250);

/// Computes the `check.js` wait slice for `remaining`, capping the first
/// unprobed check so short timeouts (`<= SLICE`) do not burn 100% of their
/// budget before a fallback closed-root or child-frame probe can run.
pub(super) fn check_slice(remaining: Duration, needs_probe_headroom: bool) -> Duration {
    let slice = remaining.min(SLICE);
    if needs_probe_headroom {
        slice.min(FIRST_PROBE_SLICE).min(remaining / 2)
    } else {
        slice
    }
}

/// How long a check after the first may finish past the deadline before a hung
/// page falls back to the last observation; strictly less than [`SLICE`] so it
/// beats [`act`]'s outer timer.
const CHECK_GRACE: Duration = Duration::from_millis(500);

/// Pointer click options for `locator.click` and `locator.dblclick`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClickOptions {
    /// Mouse button to press.
    pub(crate) button: MouseButton,
    /// Number of clicks (1 for `click`, 2 for `dblclick`, up to 10).
    pub(crate) click_count: u32,
    /// Delay between down and up (and between clicks).
    pub(crate) delay: Duration,
}

impl Default for ClickOptions {
    fn default() -> Self {
        Self {
            button: MouseButton::Left,
            click_count: 1,
            delay: Duration::ZERO,
        }
    }
}

/// What an action does once its target is ready.
pub(crate) enum Action {
    /// Clicks or double-clicks its target.
    Click(ClickOptions),
    /// Taps its target with one finger.
    Tap,
    /// Moves the pointer over its target.
    Hover,
    /// Ensures its checkable target is checked (`true`) or unchecked (`false`).
    Check(bool),
    /// Drags its target and drops it onto the destination locator.
    DragTo(Locator),
    /// Replaces its text with this text.
    Fill(String),
    /// Replaces its text with a Secret placeholder's value, resolved only
    /// after checking the target frame's origin and browser trust (ADR 0092).
    FillSecret(Box<BoundSecret>),
    /// Clears an editable field.
    Clear,
    /// Sends this key press to it, holding keys for `delay`.
    Press {
        keys: Vec<keys::Key>,
        events: KeyPress,
        delay: Duration,
    },
    /// Types text one character at a time with optional per-key `delay`.
    PressSequentially { text: String, delay: Duration },
    /// Types a bound Secret placeholder one character at a time (ADR 0092).
    PressSequentiallySecret {
        bound: Box<BoundSecret>,
        delay: Duration,
    },
    /// Selects `<option>` elements on a `<select>`.
    SelectOption(Vec<SelectOption>),
    /// Selects the text of its target (or its `<label>`'s control).
    SelectText,
    /// Sets files on an `<input type="file">`.
    SetInputFiles(Vec<InputFile>),
    /// Focuses its target once attached and unique.
    Focus,
    /// Blurs its target once attached and unique.
    Blur,
    /// Scrolls its target into view if not already fully inside the viewport.
    ScrollIntoViewIfNeeded,
    /// Presses and holds its centre with the left button for this duration.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "wired for Challenge solvers in #1090; human::press_and_hold is exercised in guard::tests"
        )
    )]
    PressAndHold(Duration),
    /// Scrolls the last of its matches into view, as a scroll collection
    /// steps through a list: its matches need not be unique, only the last
    /// one visible.
    Scroll,
}

impl Action {
    /// A press of `key`, by Playwright's key names, with optional `delay`.
    ///
    /// # Errors
    ///
    /// `invalid_params` for a key the keyboard has no key for.
    pub(crate) fn press(key: &str, delay: Duration) -> Result<Self, CallError> {
        let parsed = keys::keys(key).map_err(|unknown| {
            CallError::protocol(ProtocolFailure::InvalidParams, unknown.to_string())
        })?;
        let events = keys::events(key).map_err(|unknown| {
            CallError::protocol(ProtocolFailure::InvalidParams, unknown.to_string())
        })?;
        Ok(Self::Press {
            keys: parsed,
            events,
            delay,
        })
    }

    /// The kind the check takes: which conditions apply.
    fn kind(&self) -> &'static str {
        match self {
            Self::Click(_) | Self::PressAndHold(_) => "pointer",
            Self::Tap => "tap",
            Self::Hover => "hover",
            Self::Check(true) => "check",
            Self::Check(false) => "uncheck",
            Self::DragTo(_) => "drag_source",
            Self::Fill(_) | Self::FillSecret(_) => "fill",
            Self::Clear => "clear",
            Self::Press { .. } => "text",
            Self::PressSequentially { .. } | Self::PressSequentiallySecret { .. } => {
                "press_sequentially"
            }
            Self::SelectOption(_) => "select_option",
            Self::SelectText => "select_text",
            Self::SetInputFiles(_) => "set_input_files",
            Self::Focus => "focus",
            Self::Blur => "blur",
            Self::ScrollIntoViewIfNeeded => "scroll_into_view_if_needed",
            Self::Scroll => "scroll",
        }
    }

    /// Events the interception listener watches for this action.
    const fn events(&self) -> &'static [&'static str] {
        match self {
            Self::Tap => &TAP_EVENTS,
            Self::Hover => &HOVER_EVENTS,
            _ => &CLICK_EVENTS,
        }
    }

    /// Whether `action.force` / per-call `force` affects this action.
    /// `focus` and `blur` take no `force` argument and run immediately without
    /// actionability checks, so page-level `action.force` never marks them as
    /// unguarded forced actions (ADR 0085).
    pub(crate) const fn supports_force(&self) -> bool {
        !matches!(self, Self::Focus | Self::Blur)
    }

    /// Whether `check.js` itself mutates the page when the target is ready,
    /// so `sent.mark` must run before the first check.
    const fn mutates_in_check(&self) -> bool {
        matches!(
            self,
            Self::Scroll
                | Self::SelectOption(_)
                | Self::SelectText
                | Self::SetInputFiles(_)
                | Self::Focus
                | Self::Blur
                | Self::ScrollIntoViewIfNeeded
        )
    }

    /// The row its attempt's commands count on: `C3.commands` of its kind
    /// (ADR 0140), with human-like gestures (`Click`, `Fill`, `PressAndHold`)
    /// counted on their own action kind while direct actions keep their
    /// standard rows.
    const fn commands(&self, human_input: bool) -> Row {
        if human_input
            && matches!(
                self,
                Self::Click(_) | Self::Fill(_) | Self::FillSecret(_) | Self::PressAndHold(_)
            )
        {
            return Row::ActionHumanInputCommands;
        }
        match self {
            Self::Click(_)
            | Self::Tap
            | Self::Hover
            | Self::Check(_)
            | Self::DragTo(_)
            | Self::PressAndHold(_) => Row::ActionClickCommands,
            Self::Fill(_)
            | Self::FillSecret(_)
            | Self::Clear
            | Self::SelectOption(_)
            | Self::SelectText
            | Self::SetInputFiles(_) => Row::ActionFillCommands,
            Self::Press { .. }
            | Self::PressSequentially { .. }
            | Self::PressSequentiallySecret { .. }
            | Self::Focus
            | Self::Blur => Row::ActionPressCommands,
            Self::Scroll | Self::ScrollIntoViewIfNeeded => Row::ActionScrollCollectCommands,
        }
    }
}

/// How long an action may wait: `timeout.action`'s value and where it was
/// set.
pub(crate) struct Window {
    /// The setting, its value and its layer.
    pub(crate) limit: SettingLimit,
    /// Its duration.
    pub(crate) duration: Duration,
    /// What the call spent of it before its work began, waiting for its
    /// page's `Runtime` (ADR 0019).
    pub(crate) spent: Duration,
    /// The Run's progress, so active Human pauses suspend this window's clock
    /// (ADRs 0080 and 0092); `None` for probes running inside a pause itself.
    pub(crate) progress: Option<Progress>,
}

impl Window {
    /// What is left of it for the call's work.
    fn left(&self) -> Duration {
        self.duration.saturating_sub(self.spent)
    }
}

/// One locator action: what it acts on, and for whom.
pub(crate) struct Request<'a> {
    /// The operation, such as `locator.click`.
    pub(crate) operation: &'static str,
    /// The locator (root CSS selector and optional composed steps).
    pub(crate) locator: LocatorRef<'a>,
    /// Optional target handle in the guard world's registry; when set, `check.js`
    /// acts on that handle instead of querying `locator` (issue 1087).
    pub(crate) handle: Option<u64>,
    /// What it does.
    pub(crate) action: Action,
    /// Whether `force` (`action.force`) skips actionability checks and
    /// interception replay while keeping uniqueness and target-kind checks.
    pub(crate) force: bool,
    /// How long it may wait.
    pub(crate) window: Window,
    /// The Client's form, in which its errors show targets.
    pub(crate) form: Form,
    /// What hides elements on the page, which the guard lifts from the
    /// target: its live hiding and the Consent prompt runner's rules.
    pub(crate) hiding: Hidden<'a>,
    /// The page's owner, which grants the action its turn (ADR 0146).
    pub(crate) owner: &'a PageOwner,
    /// The page's send window, which the action's first input marks before
    /// it goes out (ADR 0106).
    pub(crate) sent: SentMark<'a>,
    /// The page's human-like input model when the Session is `stealth` with
    /// `stealth.human_input` on; `None` for direct input.
    pub(crate) human_input: Option<PageHumanInput>,
    /// The page's resolved `locator.test_id_attribute`.
    pub(crate) test_id_attribute: &'a str,
}

/// ADR 0106's send window of one page's commands: its Run, and the lease
/// naming the attempt when a handler's page, whose bodies the first command
/// that may change the page marks sent.
pub(crate) struct SentMark<'a> {
    /// The send window of the page's Run.
    pub(crate) window: &'a RunSendWindow,
    /// The page's lease, when a handler's page.
    pub(crate) lease: Option<Arc<dyn LeaseCheck>>,
}

impl SentMark<'_> {
    /// Marks sent each body of the window that nothing was sent for yet,
    /// before `command` goes out.
    ///
    /// # Errors
    ///
    /// `run_state_unavailable` when the mark could not be written:
    /// `command` must not go out.
    pub(crate) async fn mark(&self, command: &str) -> Result<(), CallError> {
        self.window.sending(self.lease.as_deref(), command).await
    }
}

/// Where a gesture landed.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Landed {
    Landed,
    Intercepted { observed: String },
}

/// What an action completed through the guard observed of its target.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Acted {
    /// Whether `fill` or `press_sequentially` wrote into a password input
    /// (`<input type="password">`), so the Session learns when a later
    /// document outside a login path gives it a login (ADR 0006, ticket #2447).
    pub(crate) password_filled: bool,
    /// When a `code_source`-bound `fill` / `press_sequentially` received no
    /// code within its window and `session.recovery.human_pause` is enabled,
    /// the details for the Human pause to raise after releasing the guard's
    /// turn (ADR 0092, ticket #734).
    pub(crate) needs_human_pause: Option<PendingCodePause>,
    /// For `locator.select_option`, the values of every `<option>` selected
    /// after the call.
    pub(crate) selected_values: Vec<String>,
}

async fn sleep_window(clock: &Clock, progress: Option<&Progress>, duration: Duration) {
    match progress {
        Some(progress) => progress.sleep_unpaused(clock, duration).await,
        None => clock.sleep(duration).await,
    }
}

/// Tracks remaining unpaused time in an action's window (ADRs 0080 and 0092).
pub(super) struct ActionBudget {
    clock: Clock,
    remaining: Duration,
    spent: Duration,
    watcher: Option<PauseWatcher>,
    paused: bool,
    since: Instant,
}

impl ActionBudget {
    fn new(clock: Clock, remaining: Duration, progress: Option<&Progress>) -> Self {
        let mut watcher = progress.map(Progress::pause_watcher);
        let paused = watcher.as_mut().is_some_and(PauseWatcher::is_paused);
        Self {
            since: clock.now(),
            clock,
            remaining,
            spent: Duration::ZERO,
            watcher,
            paused,
        }
    }

    fn sync(&mut self) {
        let now = self.clock.now();
        let delta = now.saturating_duration_since(self.since);
        self.since = now;
        if !self.paused {
            self.spent = self.spent.saturating_add(delta);
            self.remaining = self.remaining.saturating_sub(delta);
        }
        if let Some(watcher) = &mut self.watcher {
            self.paused = watcher.is_paused();
        }
    }

    pub(super) fn remaining(&mut self) -> Duration {
        self.sync();
        self.remaining
    }

    pub(super) fn spent(&mut self) -> Duration {
        self.sync();
        self.spent
    }

    /// Awaits `future` while deducting only unpaused time from the budget.
    pub(super) async fn track<F: Future>(&mut self, future: F) -> F::Output {
        self.sync();
        let mut future = std::pin::pin!(future);
        loop {
            match &mut self.watcher {
                None => {
                    let out = future.await;
                    self.sync();
                    return out;
                }
                Some(watcher) => {
                    tokio::select! {
                        biased;
                        out = &mut future => {
                            self.sync();
                            return out;
                        }
                        alive = watcher.changed() => {
                            self.sync();
                            if !alive {
                                self.watcher = None;
                                self.paused = false;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Awaits `future` until it completes or the unpaused budget runs out.
    pub(super) async fn run_before_deadline<F: Future>(&mut self, future: F) -> Option<F::Output> {
        self.sync();
        if self.remaining.is_zero() {
            return None;
        }
        let mut future = std::pin::pin!(future);
        loop {
            if self.paused {
                let Some(watcher) = &mut self.watcher else {
                    self.paused = false;
                    continue;
                };
                tokio::select! {
                    biased;
                    out = &mut future => {
                        self.sync();
                        return Some(out);
                    }
                    alive = watcher.changed() => {
                        self.sync();
                        if !alive {
                            self.watcher = None;
                            self.paused = false;
                        }
                    }
                }
                continue;
            }
            if self.remaining.is_zero() {
                return None;
            }
            let sleep = self.clock.sleep(self.remaining);
            match &mut self.watcher {
                None => {
                    tokio::select! {
                        biased;
                        out = &mut future => {
                            self.sync();
                            return Some(out);
                        }
                        () = sleep => {
                            self.sync();
                            return None;
                        }
                    }
                }
                Some(watcher) => {
                    tokio::select! {
                        biased;
                        out = &mut future => {
                            self.sync();
                            return Some(out);
                        }
                        () = sleep => {
                            self.sync();
                            return None;
                        }
                        alive = watcher.changed() => {
                            self.sync();
                            if !alive {
                                self.watcher = None;
                                self.paused = false;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Performs `request` on `page`, through the guard, timed by `clock`. The
/// deadline holds however long the page takes to answer: an action whose
/// page answers none of its checks, its main thread busy, or that never
/// gets its turn, ends one check's slice after it (ADR 0080).
///
/// # Errors
///
/// `target_unsupported` immediately on an element of the wrong kind,
/// `target_not_unique` or `deadline_exceeded` at the deadline,
/// `selector_invalid` or `invalid_params` for an invalid selector, and the
/// browser's failures as their codes.
///
/// # Cancel safety
///
/// Dropping the future stops sending further input. Direct clicks without
/// `delay`, direct key presses without `delay`, and the press-and-release
/// burst of a human-like click are sent as one atomic CDP burst, leaving no
/// key and no button down. Multi-step human-like moves, wheel scrolling,
/// `PressSequentially`, delayed `Click` and `Press`, `PressAndHold`, and
/// `DragTo` `.await` between CDP steps (including between Down and Up
/// events); dropping the future mid-gesture stops after the last acknowledged
/// step and may leave a typed prefix in the field or a key/button held down
/// until the caller or page resets it. An interception listener armed for a
/// gesture never sent removes itself at the next check, or after 10 s.
pub(crate) async fn act(
    page: &PageDriver,
    request: Request<'_>,
    clock: &Clock,
) -> Result<Acted, CallError> {
    locator::validate(request.locator)?;
    if let Action::DragTo(ref target) = request.action {
        locator::validate(LocatorRef::of(target))?;
    }
    let asked = Asked {
        locator: request.locator,
        form: request.form,
        limit: request.window.limit.clone(),
    };
    // A check answers within its slice of the deadline, so the guard's own
    // loop reports what it saw last; past that, the page is not answering.
    let left = request.window.left();
    let total = request.window.duration;
    let progress = request.window.progress.clone();
    tokio::select! {
        biased;
        acted = Box::pin(attempt(page, request, clock)) => acted,
        () = sleep_window(clock, progress.as_ref(), left + SLICE) => Err(at_deadline(
            asked,
            Seen::Waiting {
                step: Step::Attached,
                observed: "the page answered none of the action's checks in time: its main thread is busy, or another action holds its turn".to_owned(),
                matches: Vec::new(),
            },
            total + SLICE,
        )),
    }
}

/// Performs `request` on `page` through the guard, as [`act`] does, until
/// it lands, fails or its deadline passes between two checks.
#[expect(
    clippy::too_many_lines,
    reason = "actionability check-and-act state loop across scroll, armed, focused, unsupported, and waiting states"
)]
async fn attempt(
    raw_page: &PageDriver,
    request: Request<'_>,
    clock: &Clock,
) -> Result<Acted, CallError> {
    // Every command the attempt sends counts on its kind's row: its checks,
    // its input, its disarm and its wait for a navigation it started alike.
    let page = &raw_page.counting(request.action.commands(request.human_input.is_some()));
    let left = request.window.left();
    let progress = request.window.progress.clone();
    let mut budget = ActionBudget::new(*clock, left, progress.as_ref());
    let mut last = Seen::waiting(Step::Attached, "the action waited its turn on the page");
    let Some(turn_guard) = budget.run_before_deadline(request.owner.turn()).await else {
        return Err(deadline_error(&request, last, budget.spent()));
    };
    let turn_guard = turn_guard?;
    let mut turn = Turn::granted(
        CdpPage::of(page),
        request.owner.worlds().clone(),
        request.operation,
        turn_guard,
    );
    if let Action::DragTo(ref target) = request.action {
        return drag::run(page, &request, target, turn, &mut budget, clock).await;
    }
    let mut human_scrolled = false;
    let mut answered_any = false;
    let mut probed_isolated = false;
    // Actions whose `check.js` mutates the page directly mark the send window
    // before the first check can mutate it.
    if request.action.mutates_in_check() {
        request.sent.mark(request.operation).await?;
    }
    let cdp = CdpPage::of(page);
    let sync_closed = request.handle.is_none() && !locator::is_pure_xpath(request.locator);
    loop {
        // The pointer is the turn's from the check that arms the listener
        // to the disarm, and lent between two checks to the Consent prompt
        // runner's clicks.
        if budget
            .run_before_deadline(turn.lend_pointer())
            .await
            .is_none()
        {
            return Err(deadline_error(&request, last, budget.spent()));
        }
        let remaining = budget.remaining();
        if remaining.is_zero() {
            return Err(deadline_error(&request, last, budget.spent()));
        }
        let target = request.handle.map_or_else(
            || {
                Target::Locator(
                    request.locator.selector,
                    request.locator.by,
                    request.locator.steps,
                )
            },
            Target::Handle,
        );
        let human_scroll = request.human_input.is_some()
            && !human_scrolled
            && !request.force
            && !request.action.mutates_in_check();
        let extras = CheckExtras {
            force: request.force,
            events: request.action.events(),
            options: match &request.action {
                Action::SelectOption(options) => Some(options.as_slice()),
                _ => None,
            },
            files: match &request.action {
                Action::SetInputFiles(files) => Some(files.as_slice()),
                _ => None,
            },
        };
        let sync = if sync_closed && let Ok(main_ctx) = turn.main_guard_world().await {
            cdp.sync_main_closed_shadow_roots(main_ctx, false).await
        } else {
            ClosedRootsSync::SkippedNone
        };
        let needs_headroom = request.handle.is_none()
            && !probed_isolated
            && ((sync_closed && !sync.probed()) || cdp.has_known_child_frames());
        let slice = check_slice(remaining, needs_headroom);
        let argument = check::argument(
            target,
            request.action.kind(),
            slice,
            human_scroll,
            request.test_id_attribute,
            extras,
        );
        let reply = match check_once(
            &mut turn,
            &argument,
            &mut budget,
            (clock, progress.as_ref(), remaining),
            &mut answered_any,
        )
        .await?
        {
            CheckOutcome::Seen(reply) => reply,
            CheckOutcome::WorldGone => continue,
            CheckOutcome::TimedOut => {
                return Err(deadline_error(&request, last, budget.spent()));
            }
        };
        let mut seen = reply.seen;
        if request.handle.is_none() {
            let missing = matches!(
                seen,
                Seen::Waiting {
                    step: Step::Attached,
                    ..
                }
            );
            let mutated_recheck = reply.dom_mutated
                && sync_closed
                && !sync.probed()
                && !request.action.mutates_in_check();
            if missing || mutated_recheck {
                if missing {
                    probed_isolated = true;
                }
                let main_only_recheck = !missing && mutated_recheck;
                let Some(isolated) = budget
                    .run_before_deadline(Box::pin(probe_isolated_action(
                        page,
                        &mut turn,
                        &request,
                        human_scroll,
                        extras,
                        sync.probed(),
                        main_only_recheck,
                    )))
                    .await
                else {
                    return Err(deadline_error(&request, seen, budget.spent()));
                };
                if let Some(isolated) = isolated {
                    seen = isolated;
                }
            }
        }
        match seen {
            Seen::Unsupported { accepts, found } => {
                return Err(target_unsupported(request.operation, accepts, found));
            }
            Seen::Done => return Ok(Acted::default()),
            Seen::Selected { values } => {
                return Ok(Acted {
                    selected_values: values,
                    ..Acted::default()
                });
            }
            Seen::Scroll {
                dx,
                dy,
                width,
                height,
            } => {
                let remaining_after = budget.remaining();
                if remaining_after.is_zero() {
                    return Err(deadline_error(&request, last, budget.spent()));
                }
                let step_end = clock.now() + remaining_after;
                human_scrolled = true;
                if let Some(input) = &request.human_input {
                    request.sent.mark(request.operation).await?;
                    budget
                        .track(human::scroll(
                            &turn,
                            input,
                            (dx, dy),
                            Viewport { width, height },
                            (clock, step_end),
                        ))
                        .await?;
                }
            }
            Seen::Armed {
                x,
                y,
                width,
                height,
                forced,
            } => {
                let remaining_after = budget.remaining();
                if remaining_after.is_zero() {
                    return Err(deadline_error(&request, last, budget.spent()));
                }
                let step_end = clock.now() + remaining_after;
                let (target, viewport) = (Point { x, y }, Viewport { width, height });
                match budget
                    .track(perform_pointer(
                        page,
                        &mut turn,
                        &request,
                        (target, viewport, forced),
                        (clock, step_end),
                    ))
                    .await?
                {
                    PointerOutcome::Landed(watch) => {
                        drop(turn);
                        if request.handle.is_none()
                            && let Some(watch) = watch
                        {
                            Box::pin(page.settle_gesture(*watch)).await;
                        }
                        return Ok(Acted::default());
                    }
                    PointerOutcome::Intercepted(observed) => {
                        last = Seen::waiting(Step::ReceivesEvents, observed);
                    }
                }
            }
            Seen::Focused {
                set_value,
                password,
                ref frame_url,
            } => {
                let remaining_after = budget.remaining();
                if remaining_after.is_zero() {
                    return Err(deadline_error(&request, last, budget.spent()));
                }
                let step_end = clock.now() + remaining_after;
                match budget
                    .track(Box::pin(perform_focused(
                        page,
                        &mut turn,
                        &request,
                        (set_value, password),
                        frame_url,
                        (clock, step_end),
                    )))
                    .await?
                {
                    FocusedOutcome::Done(acted) => return Ok(acted),
                    FocusedOutcome::Retry => {}
                    FocusedOutcome::Settle(watch) => {
                        drop(turn);
                        Box::pin(page.settle_gesture(*watch)).await;
                        return Ok(Acted::default());
                    }
                }
            }
            Seen::Scrolled if matches!(request.action, Action::Scroll) => {
                return Ok(Acted::default());
            }
            Seen::Ready { .. }
            | Seen::Answer { .. }
            | Seen::Count { .. }
            | Seen::Captured { .. }
            | Seen::CapturedAll { .. }
            | Seen::Scrolled => {
                return Err(mismatched(&seen));
            }
            Seen::Invalid { selector, message } => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            Seen::Waiting {
                step: Step::Visible,
                ..
            } => {
                last = seen;
                if budget.remaining().is_zero() {
                    return Err(deadline_error(&request, last, budget.spent()));
                }
                budget.track(lift_hiding(&request, &mut turn)).await?;
            }
            waiting @ Seen::Waiting { .. } => {
                last = waiting;
                if budget.remaining().is_zero() {
                    return Err(deadline_error(&request, last, budget.spent()));
                }
            }
        }
    }
}

/// Builds `target_unsupported` immediately when an action matched an element
/// of the wrong kind (ADR 0085).
fn target_unsupported(action: &'static str, accepts: String, found: String) -> CallError {
    CallError::new(
        &TARGET_UNSUPPORTED,
        format!("{action} accepts {accepts}, but matched {found}."),
        &TargetUnsupportedDetails {
            action: action.to_owned(),
            accepts,
            found,
        },
    )
}

/// Outcome of one guard `check.js` round trip with optional grace timeout.
pub(super) enum CheckOutcome {
    /// The check answered with a parsed [`GuardReply`].
    Seen(GuardReply),
    /// The execution context was destroyed (navigation); retry the loop.
    WorldGone,
    /// The grace timer expired before `check.js` answered.
    TimedOut,
}

/// Runs one `check.js` check against `turn`, enforcing the grace timer once
/// `answered` is `true` so a hanging follow-up check preserves the last seen
/// waiting step.
pub(super) async fn check_once<A: Serialize + Sync>(
    turn: &mut Turn,
    argument: &A,
    budget: &mut ActionBudget,
    (clock, progress, remaining): (&Clock, Option<&Progress>, Duration),
    answered: &mut bool,
) -> Result<CheckOutcome, CallError> {
    let check_result = if *answered {
        let grace = remaining.saturating_add(CHECK_GRACE);
        tokio::select! {
            biased;
            res = budget.track(turn.check::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, argument)) => Some(res),
            () = sleep_window(clock, progress, grace) => None,
        }
    } else {
        Some(
            budget
                .track(turn.check::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, argument))
                .await,
        )
    };
    let Some(check_result) = check_result else {
        return Ok(CheckOutcome::TimedOut);
    };
    match check_result {
        Ok(Some(reply)) => {
            *answered = true;
            Ok(CheckOutcome::Seen(reply))
        }
        Ok(None) => Err(no_value()),
        Err(Unanswered::WorldGone) => Ok(CheckOutcome::WorldGone),
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

/// Builds the deadline-exceeded error for `request` once its window expires.
fn deadline_error(request: &Request<'_>, last: Seen, spent: Duration) -> CallError {
    let asked = Asked {
        locator: request.locator,
        form: request.form,
        limit: request.window.limit.clone(),
    };
    at_deadline(asked, last, spent + request.window.spent)
}

/// Lifts a live hiding rule hiding `request`'s target, ignoring a gone world.
async fn lift_hiding(request: &Request<'_>, turn: &mut Turn) -> Result<(), CallError> {
    lift_hiding_for(request, request.locator, turn).await
}

/// Lifts a live hiding rule hiding `locator`, ignoring a gone world.
async fn lift_hiding_for(
    request: &Request<'_>,
    locator: LocatorRef<'_>,
    turn: &mut Turn,
) -> Result<(), CallError> {
    match request
        .hiding
        .lift(
            turn,
            locator,
            request.test_id_attribute,
            request.form,
            request.operation,
        )
        .await
    {
        Ok(_) | Err(Unanswered::WorldGone) => Ok(()),
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

/// What a focused keyboard/fill action produced before settling any navigation.
enum FocusedOutcome {
    Done(Acted),
    Retry,
    Settle(Box<crate::cdp::driver::GestureWatch>),
}

/// Runs a ready `Fill`, `FillSecret`, `Clear`, `Press`, `PressSequentially`,
/// or `PressSequentiallySecret` action on a focused field.
async fn perform_focused(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    (set_value, password): (bool, bool),
    frame_url: &str,
    timing: (&Clock, tokio::time::Instant),
) -> Result<FocusedOutcome, CallError> {
    match &request.action {
        Action::Fill(value) => {
            perform_fill(turn, request, value, (set_value, password), timing).await
        }
        Action::Clear => perform_fill(turn, request, "", (set_value, password), timing).await,
        Action::FillSecret(bound) => {
            bound.admit(page, frame_url)?;
            match bound.resolve(frame_url).await? {
                ResolvedSecret::Value(value) => {
                    perform_fill(
                        turn,
                        request,
                        value.expose_secret(),
                        (set_value, password),
                        timing,
                    )
                    .await
                }
                ResolvedSecret::NeedsHumanPause(pending) => Ok(FocusedOutcome::Done(Acted {
                    password_filled: false,
                    needs_human_pause: Some(pending),
                    selected_values: Vec::new(),
                })),
            }
        }
        Action::Press {
            keys,
            events,
            delay,
        } => {
            request.sent.mark(request.operation).await?;
            let mut watch = page.watch_gesture();
            let call = Call::Action {
                operation: request.operation,
            };
            Box::pin(watch.during(async {
                if delay.is_zero() {
                    turn.press_keys(events).await?;
                } else {
                    let cdp = CdpPage::of(page);
                    cdp.keys_going((Press::Down, keys), turn.devices(), &call)
                        .await?;
                    timing.0.sleep(*delay).await;
                    let mut reversed = keys.clone();
                    reversed.reverse();
                    cdp.keys_going((Press::Up, &reversed), turn.devices(), &call)
                        .await?;
                }
                settled(turn).await
            }))
            .await?;
            Ok(FocusedOutcome::Settle(Box::new(watch)))
        }
        Action::PressSequentially { text, delay } => {
            type_sequentially(page, turn, request, text, *delay, password, timing.0).await
        }
        Action::PressSequentiallySecret { bound, delay } => {
            bound.admit(page, frame_url)?;
            match bound.resolve(frame_url).await? {
                ResolvedSecret::Value(value) => {
                    type_sequentially(
                        page,
                        turn,
                        request,
                        value.expose_secret(),
                        *delay,
                        password,
                        timing.0,
                    )
                    .await
                }
                ResolvedSecret::NeedsHumanPause(pending) => Ok(FocusedOutcome::Done(Acted {
                    password_filled: false,
                    needs_human_pause: Some(pending),
                    selected_values: Vec::new(),
                })),
            }
        }
        _ => Err(mismatched(&"focused")),
    }
}

/// Types `text` character by character as trusted keyboard input with optional
/// per-key `delay`.
async fn type_sequentially(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    text: &str,
    delay: Duration,
    password: bool,
    clock: &Clock,
) -> Result<FocusedOutcome, CallError> {
    request.sent.mark(request.operation).await?;
    let cdp = CdpPage::of(page);
    let call = Call::Action {
        operation: request.operation,
    };
    if delay.is_zero() {
        let mut run = Vec::new();
        for character in text.chars() {
            if let Some(key) = keys::typed(character) {
                run.push(key);
                continue;
            }
            if !run.is_empty() {
                cdp.press_each(&run, turn.devices(), &call).await?;
                run.clear();
            }
            cdp.insert_text(character.encode_utf8(&mut [0; 4]), &call)
                .await?;
        }
        if !run.is_empty() {
            cdp.press_each(&run, turn.devices(), &call).await?;
        }
    } else {
        for character in text.chars() {
            if let Some(key) = keys::typed(character) {
                let single = std::slice::from_ref(&key);
                cdp.keys_going((Press::Down, single), turn.devices(), &call)
                    .await?;
                clock.sleep(delay).await;
                cdp.keys_going((Press::Up, single), turn.devices(), &call)
                    .await?;
            } else {
                clock.sleep(delay).await;
                cdp.insert_text(character.encode_utf8(&mut [0; 4]), &call)
                    .await?;
            }
        }
    }
    Ok(FocusedOutcome::Done(Acted {
        password_filled: password,
        needs_human_pause: None,
        selected_values: Vec::new(),
    }))
}

/// Completes a focused fill; returns `Retry` when setting a picked control's
/// value needs another check.
async fn perform_fill(
    turn: &mut Turn,
    request: &Request<'_>,
    value: &str,
    (set_value, password): (bool, bool),
    timing: (&Clock, tokio::time::Instant),
) -> Result<FocusedOutcome, CallError> {
    request.sent.mark(request.operation).await?;
    if set_value {
        if set_picked(turn, value).await? {
            return Ok(FocusedOutcome::Done(Acted::default()));
        }
        return Ok(FocusedOutcome::Retry);
    }
    match &request.human_input {
        Some(input) if !value.is_empty() && !request.force => {
            human::fill(turn, input, value, timing).await?;
        }
        _ => fill(turn, value).await?,
    }
    Ok(FocusedOutcome::Done(Acted {
        password_filled: password,
        needs_human_pause: None,
        selected_values: Vec::new(),
    }))
}

/// What a pointer action produced before settling any navigation it started.
enum PointerOutcome {
    Landed(Option<Box<crate::cdp::driver::GestureWatch>>),
    Intercepted(String),
}

/// Runs a ready pointer action (`Click`, `Tap`, `Hover`, `Check`, or
/// `PressAndHold`) inside a navigation watch when it can navigate. Returns
/// `Landed(watch)` so the caller drops `turn` before settling any navigation
/// (ADR 0085), or `Intercepted(observed)` so the guard retries.
#[expect(
    clippy::too_many_lines,
    reason = "dispatches all guarded pointer action variants (Click, Check, Tap, Hover, PressAndHold) inside navigation watch"
)]
async fn perform_pointer(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    (target, viewport, forced): (Point, Viewport, bool),
    timing: (&Clock, tokio::time::Instant),
) -> Result<PointerOutcome, CallError> {
    let call = Call::Action {
        operation: request.operation,
    };
    match &request.action {
        Action::Click(opts) => {
            request.sent.mark(request.operation).await?;
            let mut watch = page.watch_gesture();
            let plain_left =
                opts.button == MouseButton::Left && opts.click_count == 1 && opts.delay.is_zero();
            let landed = if plain_left
                && !forced
                && let Some(input) = &request.human_input
            {
                let clicked = human::click(turn, input, (target, viewport), timing);
                Box::pin(watch.during(clicked)).await?
            } else {
                let clicked = dispatch_click(
                    page,
                    turn,
                    (target.x, target.y),
                    *opts,
                    forced,
                    timing.0,
                    &call,
                );
                Box::pin(watch.during(clicked)).await?
            };
            Ok(match landed {
                Landed::Landed => PointerOutcome::Landed(Some(Box::new(watch))),
                Landed::Intercepted { observed } => PointerOutcome::Intercepted(observed),
            })
        }
        Action::Check(_) => {
            request.sent.mark(request.operation).await?;
            let mut watch = page.watch_gesture();
            let clicked = dispatch_click(
                page,
                turn,
                (target.x, target.y),
                ClickOptions::default(),
                forced,
                timing.0,
                &call,
            );
            let landed = Box::pin(watch.during(clicked)).await?;
            Ok(match landed {
                Landed::Landed => PointerOutcome::Landed(Some(Box::new(watch))),
                Landed::Intercepted { observed } => PointerOutcome::Intercepted(observed),
            })
        }
        Action::Tap => {
            request.sent.mark(request.operation).await?;
            let mut watch = page.watch_gesture();
            let tapped = async {
                CdpPage::of(page)
                    .touch_tap((target.x, target.y), turn.devices(), &call)
                    .await?;
                if forced {
                    settled(turn).await?;
                    Ok(Landed::Landed)
                } else {
                    landed(turn).await
                }
            };
            let outcome = Box::pin(watch.during(tapped)).await?;
            Ok(match outcome {
                Landed::Landed => PointerOutcome::Landed(Some(Box::new(watch))),
                Landed::Intercepted { observed } => PointerOutcome::Intercepted(observed),
            })
        }
        Action::Hover => {
            request.sent.mark(request.operation).await?;
            CdpPage::of(page)
                .mouse_move(((target.x, target.y), 1), turn.devices(), &call)
                .await?;
            let outcome = if forced {
                settled(turn).await?;
                Landed::Landed
            } else {
                landed(turn).await?
            };
            Ok(match outcome {
                Landed::Landed => PointerOutcome::Landed(None),
                Landed::Intercepted { observed } => PointerOutcome::Intercepted(observed),
            })
        }
        Action::PressAndHold(hold) => {
            request.sent.mark(request.operation).await?;
            let mut watch = page.watch_gesture();
            let action = human::press_and_hold(
                turn,
                request.human_input.as_ref(),
                (target, viewport, *hold),
                timing,
            );
            let landed = Box::pin(watch.during(action)).await?;
            Ok(match landed {
                Landed::Landed => PointerOutcome::Landed(Some(Box::new(watch))),
                Landed::Intercepted { observed } => PointerOutcome::Intercepted(observed),
            })
        }
        _ => Err(mismatched(&"armed")),
    }
}

/// Dispatches a pointer click with `opts` at `(x, y)` and reads where it
/// landed (or settles without disarming when `forced`).
async fn dispatch_click(
    page: &PageDriver,
    turn: &mut Turn,
    (x, y): (f64, f64),
    opts: ClickOptions,
    forced: bool,
    clock: &Clock,
    call: &Call,
) -> Result<Landed, CallError> {
    if opts.button == MouseButton::Left && opts.click_count == 1 && opts.delay.is_zero() {
        turn.pointer_click(x, y).await?;
    } else if opts.delay.is_zero() {
        CdpPage::of(page)
            .mouse_click(
                ((x, y), opts.button, opts.click_count),
                turn.devices(),
                call,
            )
            .await?;
    } else {
        let cdp = CdpPage::of(page);
        cdp.mouse_move(((x, y), 1), turn.devices(), call).await?;
        for count in 1..=opts.click_count {
            if count > 1 {
                clock.sleep(opts.delay).await;
            }
            cdp.mouse_button((Press::Down, opts.button, count), turn.devices(), call)
                .await?;
            clock.sleep(opts.delay).await;
            cdp.mouse_button((Press::Up, opts.button, count), turn.devices(), call)
                .await?;
        }
    }
    if forced {
        settled(turn).await?;
        Ok(Landed::Landed)
    } else {
        landed(turn).await
    }
}

/// An element another engine script handed the guard, by its handle in the
/// registry of guard targets of the world whose context is `context` on
/// `session`: the Consent prompt runner's click targets, in any frame.
pub(crate) struct Element<'a> {
    /// The session of the frame's target.
    pub(crate) session: &'a TargetSession,
    /// The frame's ID on `session`.
    pub(crate) frame: &'a str,
    /// The context of the guard's world in the frame's document.
    pub(crate) context: ExecutionContextId,
    /// Its handle.
    pub(crate) handle: u64,
}

/// What one check of an [`Element`] saw.
pub(crate) enum Readiness {
    /// It is unique, visible, enabled, stable and receives the event at
    /// (`x`, `y`) of its frame's viewport, the listener armed there.
    Ready {
        /// The point's distance from the frame viewport's left.
        x: f64,
        /// Its distance from the frame viewport's top.
        y: f64,
    },
    /// It is not yet.
    Waiting,
    /// Its document or the element went away, or the check could not run.
    Gone,
}

/// Returns the kept guard bundle handle for `element`'s guard world context,
/// installing it once via `Runtime.evaluate` (`returnByValue: false`) if not
/// yet kept in [`crate::page_worlds::PageWorlds`].
async fn element_bundle(page: &PageDriver, element: &Element<'_>) -> Result<Arc<str>, Unanswered> {
    let worlds = page.worlds();
    let (kept, generation) =
        worlds.guard_bundle_for_context(&element.session.0, element.frame, element.context);
    if let Some(bundle) = kept {
        return Ok(bundle);
    }
    let object_id = page
        .evaluate_handle_in(element.session, element.context, &GUARD_BUNDLE)
        .await?;
    let handle: Arc<str> = Arc::from(object_id);
    if worlds.keep_guard_bundle_for_context(
        &element.session.0,
        element.frame,
        element.context,
        Arc::clone(&handle),
        generation,
    ) {
        page.work().count(Row::ActionScriptSends);
    }
    Ok(handle)
}

/// Checks `element` for a click, waiting in the page for at most `slice`;
/// a ready element has the guard's listener armed. The caller holds the
/// page's lent pointer from this check to [`landed_on`].
pub(crate) async fn check_element(
    page: &PageDriver,
    element: &Element<'_>,
    slice: Duration,
) -> Readiness {
    let argument = check::argument(
        Target::Handle(element.handle),
        "pointer",
        slice,
        false,
        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        CheckExtras::default(),
    );
    let Ok(bundle) = element_bundle(page, element).await else {
        return Readiness::Gone;
    };
    let Ok(Some(seen)) = page
        .counting(Row::ActionCheckCommands)
        .call_handle_in_typed::<_, Seen>(element.session, &bundle, CALL_CHECK, &argument, true)
        .await
    else {
        page.worlds()
            .forget_guard(&element.session.0, element.frame, element.context);
        return Readiness::Gone;
    };
    match seen {
        Seen::Armed { x, y, .. } => Readiness::Ready { x, y },
        Seen::Waiting { .. } => Readiness::Waiting,
        _ => Readiness::Gone,
    }
}

/// Whether the click just sent at a ready [`Element`] landed on it: the
/// guard's listener disarmed; a document gone with the click means it
/// landed, since nothing was left to cancel it.
pub(crate) async fn landed_on(page: &PageDriver, element: &Element<'_>) -> bool {
    let bundle = match element_bundle(page, element).await {
        Ok(bundle) => bundle,
        Err(Unanswered::WorldGone) => return true,
        Err(Unanswered::Failed(_)) => return false,
    };
    match page
        .call_handle_no_args_in_typed::<Landed>(element.session, &bundle, CALL_DISARM, false)
        .await
    {
        Ok(Some(Landed::Landed)) => true,
        Err(Unanswered::WorldGone) => {
            page.worlds()
                .forget_guard(&element.session.0, element.frame, element.context);
            true
        }
        Ok(_) | Err(Unanswered::Failed(_)) => false,
    }
}

/// Waits for one round trip into the page's renderer once a key press's
/// input was sent, as the click's disarm does: the browser acknowledges
/// input before the events its handling sent, such as the main frame's
/// request to navigate, so those arrive before this answer (Playwright's
/// input epilogue). A document gone with the input sent them already.
async fn settled(turn: &mut Turn) -> Result<(), CallError> {
    match turn
        .call_guard_no_args::<serde::de::IgnoredAny>(&GUARD_BUNDLE, CALL_SETTLED, false)
        .await
    {
        Ok(_) | Err(Unanswered::WorldGone) => Ok(()),
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

/// Where the gesture just sent landed; a document gone with it means it
/// landed, since nothing was left to cancel it.
async fn landed(turn: &mut Turn) -> Result<Landed, CallError> {
    match turn
        .call_guard_no_args::<Landed>(&GUARD_BUNDLE, CALL_DISARM, false)
        .await
    {
        Ok(Some(landed)) => Ok(landed),
        Ok(None) => Err(no_value()),
        Err(Unanswered::WorldGone) => Ok(Landed::Landed),
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

/// Replaces the selected text of the focused field with `value`, as typed
/// text arrives; an empty value deletes it.
async fn fill(turn: &mut Turn, value: &str) -> Result<(), CallError> {
    if !value.is_empty() {
        return turn.insert_text(value).await;
    }
    let delete = keys::events("Delete").map_err(|unknown| {
        CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
    })?;
    turn.press_keys(&delete).await
}

/// What the guard's fill of a picked value answered.
#[derive(Deserialize)]
struct ValueSet {
    set: bool,
    gone: bool,
}

/// Sets `value` on the input the check made ready, as a person picks it,
/// firing `input` and `change`; answers whether it was set, or `false`
/// when the input went with its document or a re-render, so the guard
/// checks again.
///
/// # Errors
///
/// `invalid_params` for a value the input does not take, which keeps its
/// own.
async fn set_picked(turn: &mut Turn, value: &str) -> Result<bool, CallError> {
    let answer = match turn
        .call_guard::<_, ValueSet>(&GUARD_BUNDLE, CALL_SET_VALUE, &value, false)
        .await
    {
        Ok(Some(answer)) => answer,
        Ok(None) => return Err(no_value()),
        Err(Unanswered::WorldGone) => return Ok(false),
        Err(Unanswered::Failed(error)) => return Err(error),
    };
    match answer {
        ValueSet { set: true, .. } => Ok(true),
        ValueSet { gone: true, .. } => Ok(false),
        ValueSet { .. } => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("`{value}` is not a value the input takes, so it keeps its own"),
        )),
    }
}

/// The guard's script answered `seen`, which is not an answer to the
/// check it was asked: a pointer action's answer for a text action, or an
/// action's for a locator wait.
fn mismatched(seen: &impl std::fmt::Debug) -> CallError {
    CallError::protocol(
        ProtocolFailure::InternalError,
        format!("the guard's script answered {seen:?}, which is not the check it was asked"),
    )
}

/// The guard's script answered no value where it always returns one.
fn no_value() -> CallError {
    CallError::protocol(
        ProtocolFailure::InternalError,
        "the guard's script answered no value",
    )
}

/// What a locator wait reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Waited {
    /// Its element's state.
    State,
    /// A count its matches' number is within: that number.
    Count(u64),
}

/// What a locator wait waits for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Awaited {
    /// Its one element, or none, in this state.
    State(ElementState),
    /// Its matches, as many as this count allows.
    Count(Count),
}

/// One locator wait: what it waits for, and for whom.
pub(crate) struct Wait<'a> {
    /// The operation, such as `locator.wait_for`.
    pub(crate) operation: &'static str,
    /// The locator (root CSS selector and optional composed steps).
    pub(crate) locator: LocatorRef<'a>,
    /// What it waits for.
    pub(crate) awaited: Awaited,
    /// How long it may wait: its call's own `timeout`, else
    /// `timeout.wait`; none for a call whose `timeout` is `null`.
    pub(crate) window: Option<Window>,
    /// The Client's form, in which its errors show targets.
    pub(crate) form: Form,
    /// The owner of its Page, which grants its reads.
    pub(crate) owner: &'a PageOwner,
    /// The page's resolved `locator.test_id_attribute`.
    pub(crate) test_id_attribute: &'a str,
}

/// Waits on `page` until the matches of `wait`'s locator are as it waits
/// for, checking them in the guard's world once a frame, outside any
/// gesture's turn, timed by `clock`; answers what it reached, for a count
/// how many matched.
///
/// # Errors
///
/// `target_not_unique` or `deadline_exceeded` at the deadline,
/// `invalid_params` for a selector the page does not parse, and the
/// browser's failures as their codes.
///
/// # Cancel safety
///
/// Dropping the future leaves nothing behind in the page.
pub(crate) async fn wait(
    page: &PageDriver,
    wait: Wait<'_>,
    clock: &Clock,
) -> Result<Waited, CallError> {
    locator::validate(wait.locator)?;
    let window_left = wait.window.as_ref().map(Window::left);
    let window_progress = wait.window.as_ref().and_then(|w| w.progress.clone());
    let mut expired = std::pin::pin!(async {
        match window_left {
            Some(left) => sleep_window(clock, window_progress.as_ref(), left).await,
            None => std::future::pending::<()>().await,
        }
    });
    let (step, bounds) = match wait.awaited {
        Awaited::State(state) => (Step::waiting_for(state), (None, None)),
        Awaited::Count(count) => (Step::Count, (count.min, count.max)),
    };
    let mut last = Seen::Waiting {
        step,
        observed: "the page was not checked yet".to_owned(),
        matches: Vec::new(),
    };
    // One ask of the Page's owner grants every check of the wait.
    let cdp = CdpPage::of(page);
    let reads = wait.owner.reads(cdp.clone()).await?;
    let checking = reads.counting(Row::ActionCheckCommands);
    let sync_closed = !locator::is_pure_xpath(wait.locator);
    let mut probed_isolated = false;
    loop {
        if window_left.is_some_and(|left| left.is_zero()) {
            return Err(wait_deadline_error(&wait, last));
        }
        let sync = if sync_closed {
            tokio::select! {
                biased;
                res = sync_main_closed_roots_for_reads(&cdp, &reads, wait.operation) => res?,
                () = &mut expired => return Err(wait_deadline_error(&wait, last)),
            }
        } else {
            ClosedRootsSync::SkippedNone
        };
        let needs_headroom =
            !probed_isolated && ((sync_closed && !sync.probed()) || cdp.has_known_child_frames());
        let slice = check_slice(window_left.unwrap_or(SLICE), needs_headroom);
        let argument = check::wait_argument(
            (wait.locator.selector, wait.locator.by, wait.locator.steps),
            step.as_str(),
            bounds,
            slice,
            wait.test_id_attribute,
        );
        // Each wait check invokes the guard bundle kept once per document in
        // the guard's isolated world, sending no script source (ADR 0140's C3,
        // #1893, C3-2).
        let checked = tokio::select! {
            biased;
            res = checking.call_guard::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &argument, wait.operation) => res?,
            () = &mut expired => return Err(wait_deadline_error(&wait, last)),
        };
        let Some(reply) = checked else {
            // The document went, or is not yet: checked again in the next.
            tokio::select! {
                biased;
                () = clock.sleep(slice.min(RECHECK)) => {}
                () = &mut expired => return Err(wait_deadline_error(&wait, last)),
            }
            continue;
        };
        let mut seen = reply.seen;
        if should_probe_isolated_wait(
            &seen,
            step,
            WaitProbeFlags {
                can_reprobe_main: sync_closed && !sync.probed(),
                dom_mutated: reply.dom_mutated,
                may_have_children: cdp.may_have_child_frames(),
            },
        ) {
            probed_isolated = true;
            if let Some(isolated) = tokio::select! {
                biased;
                res = Box::pin(probe_isolated_wait(
                    page,
                    &reads,
                    &wait,
                    step,
                    bounds,
                    &seen,
                    sync.probed(),
                    reply.dom_mutated,
                )) => res,
                () = &mut expired => return Err(wait_deadline_error(&wait, last)),
            } {
                seen = isolated;
            }
        }
        match interpret_wait_seen(wait.awaited, seen)? {
            WaitStepOutcome::Ready(waited) => return Ok(waited),
            WaitStepOutcome::Waiting(waiting) => last = waiting,
        }
    }
}

#[derive(Clone, Copy)]
struct WaitProbeFlags {
    can_reprobe_main: bool,
    dom_mutated: bool,
    may_have_children: bool,
}

enum WaitStepOutcome {
    Ready(Waited),
    Waiting(Seen),
}

fn interpret_wait_seen(awaited: Awaited, seen: Seen) -> Result<WaitStepOutcome, CallError> {
    match seen {
        Seen::Ready { count } => Ok(WaitStepOutcome::Ready(wait_ready(awaited, count)?)),
        seen @ (Seen::Armed { .. }
        | Seen::Scroll { .. }
        | Seen::Focused { .. }
        | Seen::Scrolled
        | Seen::Done
        | Seen::Selected { .. }
        | Seen::Unsupported { .. }
        | Seen::Answer { .. }
        | Seen::Count { .. }
        | Seen::Captured { .. }
        | Seen::CapturedAll { .. }) => Err(mismatched(&seen)),
        Seen::Invalid { selector, message } => {
            Err(locator::unparsed(selector.as_deref(), &message))
        }
        waiting @ Seen::Waiting { .. } => Ok(WaitStepOutcome::Waiting(waiting)),
    }
}

fn should_probe_isolated_wait(seen: &Seen, step: Step, flags: WaitProbeFlags) -> bool {
    match seen {
        Seen::Waiting {
            step: Step::Attached | Step::Count,
            ..
        } => flags.can_reprobe_main || flags.may_have_children,
        Seen::Ready { .. } if matches!(step, Step::Hidden | Step::Detached | Step::Count) => {
            (flags.can_reprobe_main && flags.dom_mutated) || flags.may_have_children
        }
        Seen::Ready { .. } if matches!(step, Step::Attached | Step::Visible) => {
            flags.can_reprobe_main && flags.dom_mutated
        }
        _ => false,
    }
}

fn wait_ready(awaited: Awaited, count: Option<u64>) -> Result<Waited, CallError> {
    match (awaited, count) {
        (Awaited::State(_), _) => Ok(Waited::State),
        (Awaited::Count(_), Some(count)) => Ok(Waited::Count(count)),
        (Awaited::Count(_), None) => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "the guard's script answered ready to a count wait, with no count",
        )),
    }
}

/// A non-waiting boolean question on a locator (ADR 0085): answers at once
/// without waiting and raises `target_not_unique` immediately when more than
/// one element matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Question {
    /// `locator.is_visible`.
    IsVisible,
    /// `locator.is_hidden`.
    IsHidden,
}

impl Question {
    const fn action_name(self) -> &'static str {
        match self {
            Self::IsVisible => "is_visible",
            Self::IsHidden => "is_hidden",
        }
    }

    const fn when_missing(self) -> bool {
        match self {
            Self::IsVisible => false,
            Self::IsHidden => true,
        }
    }
}

async fn sync_main_closed_roots_for_reads(
    cdp: &CdpPage,
    reads: &Reads,
    operation: &'static str,
) -> Result<ClosedRootsSync, CallError> {
    if let Some((main_ctx, _)) = reads
        .ensure_main_guard_bundle(&GUARD_BUNDLE, operation)
        .await?
    {
        return Ok(cdp.sync_main_closed_shadow_roots(main_ctx, false).await);
    }
    Ok(ClosedRootsSync::SkippedNone)
}

async fn check_now(
    page: &PageDriver,
    owner: &PageOwner,
    operation: &'static str,
    locator: LocatorRef<'_>,
    action: &str,
    test_id_attribute: &str,
) -> Result<Option<Seen>, CallError> {
    locator::validate(locator)?;
    let argument = check::wait_argument(
        (locator.selector, locator.by, locator.steps),
        action,
        (None, None),
        Duration::ZERO,
        test_id_attribute,
    );
    let cdp = CdpPage::of(page);
    let reads = owner.reads(cdp.clone()).await?;
    let sync_closed = !locator::is_pure_xpath(locator);
    let sync = if sync_closed {
        sync_main_closed_roots_for_reads(&cdp, &reads, operation).await?
    } else {
        ClosedRootsSync::SkippedNone
    };
    let Some((reply, active_ctx, _)) = reads
        .call_guard_with_bundle::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &argument, operation)
        .await?
    else {
        return Ok(None);
    };
    let mut seen = reply.seen;
    if sync_closed
        && !sync.probed()
        && reply.dom_mutated
        && cdp
            .sync_main_closed_shadow_roots(active_ctx, true)
            .await
            .is_present()
        && let Some(rechecked) = reads
            .call_guard::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &argument, operation)
            .await?
    {
        seen = rechecked.seen;
    }
    Ok(Some(seen))
}

/// Evaluates a non-waiting strict question (`isVisible`, `isHidden`) in one
/// page read through `page_reads::Reads`, never waiting and raising
/// `target_not_unique` at once on more than one match (ADRs 0085 and 0140).
///
/// # Errors
///
/// `target_not_unique` when more than one element matches; `selector_invalid`,
/// `pattern_unsupported` or `invalid_params` when the locator is invalid.
pub(crate) async fn ask(
    page: &PageDriver,
    owner: &PageOwner,
    operation: &'static str,
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    form: Form,
    question: Question,
) -> Result<bool, CallError> {
    let Some(seen) = check_now(
        page,
        owner,
        operation,
        locator,
        question.action_name(),
        test_id_attribute,
    )
    .await?
    else {
        return Ok(question.when_missing());
    };
    match seen {
        Seen::Answer { value } => Ok(value),
        Seen::Waiting {
            step: Step::Unique,
            matches,
            ..
        } => Err(target_not_unique_now(form, locator, matches)),
        Seen::Invalid { selector, message } => {
            Err(locator::unparsed(selector.as_deref(), &message))
        }
        other => Err(mismatched(&other)),
    }
}

/// Counts the elements matching `locator` in one page read through
/// `page_reads::Reads`, never waiting and never raising `target_not_unique`
/// (ADRs 0085 and 0140).
///
/// # Errors
///
/// `selector_invalid`, `pattern_unsupported` or `invalid_params` when the
/// locator is invalid.
pub(crate) async fn count(
    page: &PageDriver,
    owner: &PageOwner,
    operation: &'static str,
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
) -> Result<u64, CallError> {
    let Some(seen) = check_now(
        page,
        owner,
        operation,
        locator,
        "count_now",
        test_id_attribute,
    )
    .await?
    else {
        return Ok(0);
    };
    match seen {
        Seen::Count { count } => Ok(count),
        Seen::Invalid { selector, message } => {
            Err(locator::unparsed(selector.as_deref(), &message))
        }
        other => Err(mismatched(&other)),
    }
}

/// A single matched element captured in a frame's guard world for
/// `locator.evaluate` (ADRs 0085 and 0121).
pub(crate) struct CapturedElement {
    /// Child target session when matched in an out-of-process iframe, or `None`
    /// for the page's main session.
    pub(crate) target: Option<TargetSession>,
    /// CDP frame ID owning the captured element.
    pub(crate) frame: String,
    /// Guard world execution context ID owning `guard_bundle`.
    pub(crate) guard_context: i64,
    /// Guard bundle handle (`objectId`) holding `eval_handle`.
    pub(crate) guard_bundle: Arc<str>,
    /// Key inside `goodfetch.guard.evalTargets`.
    pub(crate) eval_handle: u64,
}

/// Request to wait for and capture one unique attached element for
/// `locator.evaluate`.
pub(crate) struct CaptureRequest<'a> {
    /// Operation name (`locator.evaluate`).
    pub(crate) operation: &'static str,
    /// The locator to resolve.
    pub(crate) locator: LocatorRef<'a>,
    /// Action timeout window (`timeout.action`).
    pub(crate) window: Window,
    /// Caller language form for `target_not_unique` / `deadline_exceeded`.
    pub(crate) form: Form,
    /// Page owner granting reads.
    pub(crate) owner: &'a PageOwner,
    /// Page's resolved `locator.test_id_attribute`.
    pub(crate) test_id_attribute: &'a str,
}

/// Waits until `request.locator` matches one unique attached element under
/// `timeout.action` (including inside closed author shadow roots and child
/// frames on Chromium) and captures it in its frame's guard world for
/// `locator.evaluate` (ADRs 0085 and 0121).
///
/// # Errors
///
/// `target_not_unique`, `deadline_exceeded`, `selector_invalid`,
/// `pattern_unsupported`, `invalid_params`, or the browser's failure codes.
#[expect(
    clippy::too_many_lines,
    reason = "deadline wait loop with main-frame and child-frame/OOPIF closed-shadow-root fallback capture"
)]
pub(crate) async fn capture_for_evaluate(
    page: &PageDriver,
    request: &CaptureRequest<'_>,
    clock: &Clock,
) -> Result<CapturedElement, CallError> {
    locator::validate(request.locator)?;
    let left = request.window.left();
    let progress = request.window.progress.clone();
    let mut budget = ActionBudget::new(*clock, left, progress.as_ref());
    let mut last = Seen::Waiting {
        step: Step::Attached,
        observed: "the page was not checked yet".to_owned(),
        matches: Vec::new(),
    };
    let reads = request.owner.reads(CdpPage::of(page)).await?;
    let cdp = CdpPage::of(page);
    let sync_closed = !locator::is_pure_xpath(request.locator);

    let deadline_err = |seen: Seen, spent: Duration| {
        at_deadline(
            Asked {
                locator: request.locator,
                form: request.form,
                limit: request.window.limit.clone(),
            },
            seen,
            spent + request.window.spent,
        )
    };

    let mut probed_isolated = false;

    loop {
        let remaining = budget.remaining();
        if remaining.is_zero() {
            return Err(deadline_err(last, budget.spent()));
        }
        let Some(main_bundle) = budget
            .run_before_deadline(reads.ensure_main_guard_bundle(&GUARD_BUNDLE, request.operation))
            .await
        else {
            return Err(deadline_err(last, budget.spent()));
        };
        let Some((main_ctx, _)) = main_bundle? else {
            if budget
                .run_before_deadline(clock.sleep(remaining.min(SLICE).min(RECHECK)))
                .await
                .is_none()
            {
                return Err(deadline_err(last, budget.spent()));
            }
            continue;
        };
        let sync = if sync_closed {
            let Some(sync) = budget
                .run_before_deadline(cdp.sync_main_closed_shadow_roots(main_ctx, false))
                .await
            else {
                return Err(deadline_err(last, budget.spent()));
            };
            sync
        } else {
            ClosedRootsSync::SkippedNone
        };
        let needs_headroom =
            !probed_isolated && ((sync_closed && !sync.probed()) || cdp.has_known_child_frames());
        let slice = check_slice(remaining, needs_headroom);
        let argument = check::wait_argument(
            (
                request.locator.selector,
                request.locator.by,
                request.locator.steps,
            ),
            "capture",
            (None, None),
            slice,
            request.test_id_attribute,
        );
        let grace = remaining.saturating_add(CHECK_GRACE);
        let check_result = tokio::select! {
            biased;
            res = budget.track(reads.call_guard_with_bundle::<_, GuardReply>(
                &GUARD_BUNDLE,
                CALL_CHECK,
                &argument,
                request.operation,
            )) => Some(res),
            () = sleep_window(clock, progress.as_ref(), grace) => None,
        };
        let Some(checked) = check_result else {
            return Err(deadline_err(last, budget.spent()));
        };
        let Some((reply, mut active_ctx, mut active_bundle)) = checked? else {
            if budget
                .run_before_deadline(clock.sleep(slice.min(RECHECK)))
                .await
                .is_none()
            {
                return Err(deadline_err(last, budget.spent()));
            }
            continue;
        };
        let mut seen = reply.seen;

        let missing = matches!(
            seen,
            Seen::Waiting {
                step: Step::Attached,
                ..
            }
        );
        let mutated_recheck = reply.dom_mutated && sync_closed && !sync.probed();
        if missing || mutated_recheck {
            if missing {
                probed_isolated = true;
            }
            let probe_arg = check::wait_argument(
                (
                    request.locator.selector,
                    request.locator.by,
                    request.locator.steps,
                ),
                "capture",
                (None, None),
                Duration::ZERO,
                request.test_id_attribute,
            );
            if sync_closed && !sync.probed() {
                let Some(forced_sync) = budget
                    .run_before_deadline(cdp.sync_main_closed_shadow_roots(active_ctx, true))
                    .await
                else {
                    return Err(deadline_err(seen, budget.spent()));
                };
                if forced_sync.is_present() {
                    if let Seen::Captured { eval_handle } = seen {
                        let _ = cdp
                            .call_on_handle::<_, serde::de::IgnoredAny>(
                                &active_bundle,
                                CALL_DROP_EVAL_TARGET,
                                &eval_handle,
                                false,
                            )
                            .await;
                    }
                    let Some(rechecked) = budget
                        .run_before_deadline(reads.call_guard_with_bundle::<_, GuardReply>(
                            &GUARD_BUNDLE,
                            CALL_CHECK,
                            &probe_arg,
                            request.operation,
                        ))
                        .await
                    else {
                        return Err(deadline_err(seen, budget.spent()));
                    };
                    if let Some((rechecked_reply, next_ctx, next_bundle)) = rechecked? {
                        seen = rechecked_reply.seen;
                        active_ctx = next_ctx;
                        active_bundle = next_bundle;
                    }
                }
            }

            if matches!(
                seen,
                Seen::Waiting {
                    step: Step::Attached,
                    ..
                }
            ) && cdp.may_have_child_frames()
            {
                let Some(child_capture) = budget
                    .run_before_deadline(probe_isolated_capture(
                        page,
                        &cdp,
                        &probe_arg,
                        sync_closed,
                    ))
                    .await
                else {
                    return Err(deadline_err(seen, budget.spent()));
                };
                match child_capture {
                    Some(IsolatedCapture::Captured(captured)) => return Ok(captured),
                    Some(IsolatedCapture::Seen(other)) => seen = other,
                    None => {}
                }
            }
        }

        match seen {
            Seen::Captured { eval_handle } => {
                return Ok(CapturedElement {
                    target: None,
                    frame: cdp.main_frame().to_owned(),
                    guard_context: active_ctx,
                    guard_bundle: active_bundle,
                    eval_handle,
                });
            }
            Seen::Invalid { selector, message } => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            waiting @ Seen::Waiting { .. } => last = waiting,
            other => return Err(mismatched(&other)),
        }
    }
}

enum IsolatedCapture {
    Captured(CapturedElement),
    Seen(Seen),
}

async fn probe_isolated_capture<A: Serialize + Sync>(
    page: &PageDriver,
    cdp: &CdpPage,
    probe_arg: &A,
    sync_closed: bool,
) -> Option<IsolatedCapture> {
    let mut best_waiting: Option<Seen> = None;
    for child in cdp.child_frames().await {
        let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
            continue;
        };
        let Some(bundle) =
            ensure_child_bundle(page, cdp, &child.session, &child.frame_id, ctx).await
        else {
            continue;
        };
        if sync_closed {
            let _ = cdp
                .sync_closed_shadow_roots(&child.session, &child.frame_id, ctx, true)
                .await;
        }
        let child_seen = match page
            .call_handle_in_typed::<_, GuardReply>(
                &child.session,
                &bundle,
                CALL_CHECK,
                probe_arg,
                true,
            )
            .await
        {
            Ok(reply) => reply.map(|reply| reply.seen),
            Err(Unanswered::WorldGone) => {
                cdp.forget_guard_world_on((&child.session, &child.frame_id), ctx);
                continue;
            }
            Err(Unanswered::Failed(_)) => continue,
        };
        match child_seen {
            Some(Seen::Captured { eval_handle }) => {
                return Some(IsolatedCapture::Captured(CapturedElement {
                    target: Some(child.session),
                    frame: child.frame_id,
                    guard_context: ctx,
                    guard_bundle: bundle,
                    eval_handle,
                }));
            }
            Some(invalid @ Seen::Invalid { .. }) => return Some(IsolatedCapture::Seen(invalid)),
            Some(waiting @ Seen::Waiting { step, .. })
                if step != Step::Attached && best_waiting.is_none() =>
            {
                best_waiting = Some(waiting);
            }
            _ => {}
        }
    }
    best_waiting.map(IsolatedCapture::Seen)
}

async fn ensure_child_bundle(
    page: &PageDriver,
    cdp: &CdpPage,
    session: &TargetSession,
    frame_id: &str,
    ctx: i64,
) -> Option<Arc<str>> {
    let (kept, generation) = page
        .worlds()
        .guard_bundle_for_context(&session.0, frame_id, ctx);
    if let Some(bundle) = kept {
        return Some(bundle);
    }
    match cdp
        .install_guard_bundle_on(session, ctx, &GUARD_BUNDLE)
        .await
    {
        Ok(Ok(Some(object_id))) => {
            let handle: Arc<str> = Arc::from(object_id);
            page.worlds().keep_guard_bundle_for_context(
                &session.0,
                frame_id,
                ctx,
                Arc::clone(&handle),
                generation,
            );
            Some(handle)
        }
        Err(not_taken) if not_taken.context_gone() => {
            cdp.forget_guard_world_on((session, frame_id), ctx);
            None
        }
        _ => None,
    }
}

/// Captures all matches of `locator` in the main frame's guard world (including
/// inside closed author shadow roots) for main-world `locator.evaluate_all`,
/// `locator.wait_for_function`, and `locator.scroll_collect`.
///
/// # Errors
///
/// `selector_invalid`, `pattern_unsupported`, `invalid_params`, or the
/// browser's failure codes.
pub(crate) async fn collect_for_evaluate_all(
    page: &PageDriver,
    reads: &Reads,
    operation: &'static str,
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
) -> Result<Option<CapturedAll>, CallError> {
    locator::validate(locator)?;
    let Some((main_ctx, _)) = reads
        .ensure_main_guard_bundle(&GUARD_BUNDLE, operation)
        .await?
    else {
        return Ok(None);
    };
    let cdp = CdpPage::of(page);
    let _ = cdp.sync_main_closed_shadow_roots(main_ctx, false).await;
    let argument = check::wait_argument(
        (locator.selector, locator.by, locator.steps),
        "collect_eval",
        (None, None),
        Duration::ZERO,
        test_id_attribute,
    );
    let Some((reply, active_ctx, active_bundle)) = reads
        .call_guard_with_bundle::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &argument, operation)
        .await?
    else {
        return Ok(None);
    };
    match reply.seen {
        Seen::CapturedAll { eval_handle, count } => Ok(Some(CapturedAll {
            guard_context: active_ctx,
            guard_bundle: active_bundle,
            eval_handle,
            count,
        })),
        Seen::Invalid { selector, message } => {
            Err(locator::unparsed(selector.as_deref(), &message))
        }
        other => Err(mismatched(&other)),
    }
}

fn target_not_unique_now(form: Form, locator: LocatorRef<'_>, matches: Vec<String>) -> CallError {
    let target = locator::render(form, locator, None);
    let matches: Vec<TargetMatch> = matches
        .into_iter()
        .enumerate()
        .map(|(index, element)| TargetMatch {
            element,
            locator: locator::render(form, locator, Some(index)),
        })
        .collect();
    let listed = matches
        .iter()
        .map(|found| format!("{} ({})", found.element, found.locator))
        .collect::<Vec<_>>()
        .join(", ");
    CallError::new(
        &TARGET_NOT_UNIQUE,
        format!(
            "{target} matched {} elements: {listed}. Make the locator match one element, or narrow it with `first()`, `last()`, or `nth()`.",
            matches.len(),
        ),
        &TargetNotUniqueDetails {
            target,
            matches,
            limit: None,
            elapsed: 0,
        },
    )
}

fn wait_deadline_error(wait: &Wait<'_>, last: Seen) -> CallError {
    let window = wait
        .window
        .as_ref()
        .expect("invariant: wait deadline fires only with a window");
    let asked = Asked {
        locator: wait.locator,
        form: wait.form,
        limit: window.limit.clone(),
    };
    at_deadline(asked, last, window.duration)
}

/// Fallback probe when the main frame's light DOM and open shadow roots found
/// no match for an action (or saw a DOM mutation while closed roots were cached
/// `None`): resolves closed author shadow roots in the main frame if not
/// already probed on this attempt, then probes same-origin iframes and
/// cross-origin OOPIFs (including their closed shadow roots).
async fn probe_isolated_action(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    human_scroll: bool,
    extras: CheckExtras<'_>,
    main_already_synced: bool,
    main_only: bool,
) -> Option<Seen> {
    let cdp = CdpPage::of(page);
    let target = Target::Locator(
        request.locator.selector,
        request.locator.by,
        request.locator.steps,
    );
    let probe_arg = check::argument(
        target,
        request.action.kind(),
        Duration::ZERO,
        human_scroll,
        request.test_id_attribute,
        extras,
    );
    let sync_closed = !locator::is_pure_xpath(request.locator);

    // 1. Closed author shadow roots in the main frame (skipped when already
    //    synced on this attempt to prevent double-probing).
    if !main_already_synced
        && sync_closed
        && let Ok(main_ctx) = turn.main_guard_world().await
        && cdp
            .sync_main_closed_shadow_roots(main_ctx, true)
            .await
            .is_present()
        && let Ok(Some(reply)) = turn
            .check::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &probe_arg)
            .await
        && (!matches!(
            reply.seen,
            Seen::Waiting {
                step: Step::Attached,
                ..
            }
        ) || main_only)
    {
        return Some(reply.seen);
    }

    if main_only {
        return None;
    }

    probe_child_frames_action(page, &cdp, turn, &probe_arg, sync_closed).await
}

/// Probes same-origin iframes and cross-origin OOPIFs (and their closed author
/// shadow roots when `sync_closed` is true) for an action target.
async fn probe_child_frames_action(
    page: &PageDriver,
    cdp: &CdpPage,
    turn: &mut Turn,
    probe_arg: &check::CheckArgument<'_>,
    sync_closed: bool,
) -> Option<Seen> {
    for child in cdp.child_frames().await {
        let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
            continue;
        };
        let mut child_seen = match page
            .call_in_typed::<_, Seen>(&child.session, ctx, &CHECK_SCRIPT, probe_arg)
            .await
        {
            Ok(seen) => seen,
            Err(Unanswered::WorldGone) => {
                cdp.forget_guard_world_on((&child.session, &child.frame_id), ctx);
                continue;
            }
            Err(Unanswered::Failed(_)) => continue,
        };
        if sync_closed
            && matches!(
                child_seen,
                Some(Seen::Waiting {
                    step: Step::Attached,
                    ..
                })
            )
            && cdp
                .sync_closed_shadow_roots(&child.session, &child.frame_id, ctx, true)
                .await
                .is_present()
        {
            child_seen = match page
                .call_in_typed::<_, Seen>(&child.session, ctx, &CHECK_SCRIPT, probe_arg)
                .await
            {
                Ok(seen) => seen,
                Err(Unanswered::WorldGone) => {
                    cdp.forget_guard_world_on((&child.session, &child.frame_id), ctx);
                    continue;
                }
                Err(Unanswered::Failed(_)) => continue,
            };
        }
        let Some(mut seen) = child_seen else {
            continue;
        };
        if matches!(
            seen,
            Seen::Waiting {
                step: Step::Attached,
                ..
            }
        ) {
            continue;
        }
        if let Seen::Armed {
            ref mut x,
            ref mut y,
            ..
        } = seen
        {
            let Some((ox, oy)) = cdp.child_frame_offset(&child.owner_chain).await else {
                let _ = page
                    .call_in_typed::<_, Landed>(&child.session, ctx, DISARM, &())
                    .await;
                continue;
            };
            *x += ox;
            *y += oy;
        }
        turn.focus_child_frame(child.session, child.frame_id, ctx);
        return Some(seen);
    }
    None
}

/// Calls `CHECK_SCRIPT` on `(session, frame_id, ctx)` for an isolated wait
/// probe, forgetting `ctx` in [`PageWorlds`] if `Unanswered::WorldGone`.
async fn call_isolated_wait<A: serde::Serialize + Sync>(
    page: &PageDriver,
    cdp: &CdpPage,
    session: &crate::cdp::TargetSession,
    frame_id: &str,
    ctx: i64,
    probe_arg: &A,
) -> Option<Seen> {
    match page
        .call_in_typed::<_, Seen>(session, ctx, &CHECK_SCRIPT, probe_arg)
        .await
    {
        Ok(seen) => seen,
        Err(Unanswered::WorldGone) => {
            cdp.forget_guard_world_on((session, frame_id), ctx);
            None
        }
        Err(Unanswered::Failed(_)) => None,
    }
}

/// Fallback probe for `locator.wait_for` / `locator.wait_for_count` across
/// closed author shadow roots and child/OOPIF frames (`#4227`/`#726`, `#3286`).
#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "handles hidden/detached, count summation, and attached/visible isolated probes without double-syncing main frame"
)]
async fn probe_isolated_wait(
    page: &PageDriver,
    reads: &Reads,
    wait: &Wait<'_>,
    step: Step,
    bounds: (Option<u64>, Option<u64>),
    initial_seen: &Seen,
    main_already_synced: bool,
    dom_mutated: bool,
) -> Option<Seen> {
    let cdp = CdpPage::of(page);
    let sync_closed = !locator::is_pure_xpath(wait.locator);

    if step == Step::Count {
        let count_arg = check::wait_argument(
            (wait.locator.selector, wait.locator.by, wait.locator.steps),
            Step::Count.as_str(),
            (None, None),
            Duration::ZERO,
            wait.test_id_attribute,
        );
        let main_newly_synced = if !main_already_synced
            && sync_closed
            && (dom_mutated || matches!(initial_seen, Seen::Waiting { .. }))
            && let Ok(main_ctx) = cdp.main_guard_world().await
        {
            cdp.sync_main_closed_shadow_roots(main_ctx, true)
                .await
                .is_present()
        } else {
            false
        };
        let children = cdp.child_frames().await;
        if !main_newly_synced && children.is_empty() {
            return None;
        }
        let mut total: u64 = if main_newly_synced {
            match reads
                .call_guard::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &count_arg, wait.operation)
                .await
                .ok()
                .flatten()
                .map(|reply| reply.seen)
            {
                Some(Seen::Ready { count: Some(count) }) => count,
                _ => 0,
            }
        } else if let Seen::Ready { count: Some(count) } = *initial_seen {
            count
        } else {
            match reads
                .call_guard::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &count_arg, wait.operation)
                .await
                .ok()
                .flatten()
                .map(|reply| reply.seen)
            {
                Some(Seen::Ready { count: Some(count) }) => count,
                _ => 0,
            }
        };
        for child in &children {
            let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
                continue;
            };
            if sync_closed {
                let _ = cdp
                    .sync_closed_shadow_roots(&child.session, &child.frame_id, ctx, true)
                    .await;
            }
            if let Some(Seen::Ready { count: Some(count) }) =
                call_isolated_wait(page, &cdp, &child.session, &child.frame_id, ctx, &count_arg)
                    .await
            {
                total = total.saturating_add(count);
            }
        }
        let in_bounds =
            bounds.0.is_none_or(|min| total >= min) && bounds.1.is_none_or(|max| total <= max);
        return Some(if in_bounds {
            Seen::Ready { count: Some(total) }
        } else {
            Seen::Waiting {
                step: Step::Count,
                observed: format!("{total} elements match"),
                matches: Vec::new(),
            }
        });
    }

    let probe_arg = check::wait_argument(
        (wait.locator.selector, wait.locator.by, wait.locator.steps),
        step.as_str(),
        bounds,
        Duration::ZERO,
        wait.test_id_attribute,
    );

    if matches!(step, Step::Hidden | Step::Detached) {
        if !main_already_synced
            && sync_closed
            && dom_mutated
            && let Ok(main_ctx) = cdp.main_guard_world().await
            && cdp
                .sync_main_closed_shadow_roots(main_ctx, true)
                .await
                .is_present()
            && let Ok(Some(reply)) = reads
                .call_guard::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &probe_arg, wait.operation)
                .await
            && matches!(reply.seen, Seen::Waiting { .. })
        {
            return Some(reply.seen);
        }
        for child in cdp.child_frames().await {
            let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
                continue;
            };
            if let Some(waiting @ Seen::Waiting { .. }) =
                call_isolated_wait(page, &cdp, &child.session, &child.frame_id, ctx, &probe_arg)
                    .await
            {
                return Some(waiting);
            }
            if sync_closed
                && cdp
                    .sync_closed_shadow_roots(&child.session, &child.frame_id, ctx, true)
                    .await
                    .is_present()
                && let Some(waiting @ Seen::Waiting { .. }) =
                    call_isolated_wait(page, &cdp, &child.session, &child.frame_id, ctx, &probe_arg)
                        .await
            {
                return Some(waiting);
            }
        }
        return None;
    }

    let mut best_waiting: Option<Seen> = None;
    let mut record = |seen: Seen| -> Option<Seen> {
        if matches!(seen, Seen::Ready { .. }) {
            return Some(seen);
        }
        if matches!(seen, Seen::Waiting { step, .. } if step != Step::Attached)
            && best_waiting.is_none()
        {
            best_waiting = Some(seen);
        }
        None
    };

    if !main_already_synced
        && sync_closed
        && let Ok(main_ctx) = cdp.main_guard_world().await
        && cdp
            .sync_main_closed_shadow_roots(main_ctx, true)
            .await
            .is_present()
        && let Ok(Some(reply)) = reads
            .call_guard::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &probe_arg, wait.operation)
            .await
    {
        if matches!(initial_seen, Seen::Ready { .. }) {
            // Re-checked after DOM mutation on an already-ready light match:
            // surface `target_not_unique` if a closed root added a 2nd match.
            return Some(reply.seen);
        }
        if let Some(ready) = record(reply.seen) {
            return Some(ready);
        }
    }

    if matches!(initial_seen, Seen::Ready { .. }) {
        return None;
    }

    for child in cdp.child_frames().await {
        let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
            continue;
        };
        let mut child_seen =
            call_isolated_wait(page, &cdp, &child.session, &child.frame_id, ctx, &probe_arg).await;
        if sync_closed
            && matches!(
                child_seen,
                Some(Seen::Waiting {
                    step: Step::Attached,
                    ..
                })
            )
            && cdp
                .sync_closed_shadow_roots(&child.session, &child.frame_id, ctx, true)
                .await
                .is_present()
        {
            child_seen =
                call_isolated_wait(page, &cdp, &child.session, &child.frame_id, ctx, &probe_arg)
                    .await;
        }
        if let Some(seen) = child_seen
            && let Some(ready) = record(seen)
        {
            return Some(ready);
        }
    }
    best_waiting
}

/// How long a locator wait leaves a document that is not there yet before
/// it checks again.
const RECHECK: Duration = Duration::from_millis(20);

/// What a call at its deadline asked: its locator, the Client's form and the
/// setting whose time passed. The call's handler heads the error with its
/// operation.
pub(super) struct Asked<'a> {
    pub(super) locator: LocatorRef<'a>,
    pub(super) form: Form,
    pub(super) limit: SettingLimit,
}

/// The error of an action or a locator wait whose deadline passed with
/// `last` its last observation.
fn at_deadline(asked: Asked<'_>, last: Seen, elapsed: Duration) -> CallError {
    let elapsed = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let target = locator::render(asked.form, asked.locator, None);
    let limit = asked.limit;
    let (step, observed, matches) = match last {
        Seen::Waiting {
            step,
            observed,
            matches,
        } => (step, observed, matches),
        Seen::Armed { .. }
        | Seen::Scroll { .. }
        | Seen::Focused { .. }
        | Seen::Scrolled
        | Seen::Done
        | Seen::Selected { .. }
        | Seen::Unsupported { .. }
        | Seen::Ready { .. }
        | Seen::Answer { .. }
        | Seen::Count { .. }
        | Seen::Captured { .. }
        | Seen::CapturedAll { .. }
        | Seen::Invalid { .. } => (
            Step::ReceivesEvents,
            "the target was ready".to_owned(),
            Vec::new(),
        ),
    };
    if step == Step::Unique {
        let matches: Vec<TargetMatch> = matches
            .into_iter()
            .enumerate()
            .map(|(index, element)| TargetMatch {
                element,
                locator: locator::render(asked.form, asked.locator, Some(index)),
            })
            .collect();
        let listed = matches
            .iter()
            .map(|found| format!("{} ({})", found.element, found.locator))
            .collect::<Vec<_>>()
            .join(", ");
        return CallError::new(
            &TARGET_NOT_UNIQUE,
            format!(
                "{target} still matched {} elements when `{}` ({} ms, {}) passed: {listed}. Make the locator match one element, or pick one with `nth()`.",
                matches.len(),
                limit.key,
                limit.value,
                limit.layer.as_str(),
            ),
            &TargetNotUniqueDetails {
                target,
                matches,
                limit: Some(limit),
                elapsed,
            },
        );
    }
    CallError::new(
        &DEADLINE_EXCEEDED,
        format!(
            "it waited for {target} to be {} until `{}` ({} ms, {}) passed: {observed}.",
            match step {
                Step::ReceivesEvents => "receiving the event",
                Step::Count => "matched as often as its count allows",
                other => other.as_str(),
            },
            limit.key,
            limit.value,
            limit.layer.as_str(),
        ),
        &DeadlineExceededDetails {
            limit,
            elapsed,
            waited_for: step.waited_for(),
            ended_by: None,
            observed: None,
        },
    )
}
