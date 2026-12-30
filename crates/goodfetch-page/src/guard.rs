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
//! listener are one round trip into the guard's isolated world, requiring
//! independent observations of stable geometry and semantic identity even
//! without CSS animations or transitions, and rechecking identity at input.
//! The locator is resolved again before verification, so a re-render that
//! replaces its element can establish fresh stability while a post-verification
//! material change in role, action name or control type never activates the
//! substitute. A target live hiding hid has its rule lifted for the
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

pub(crate) mod check;
mod drag;
pub(crate) mod frames;
mod human;
mod locator_handlers;
pub(crate) mod reads;
#[cfg(test)]
mod tests;

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::runs::{PauseWatcher, Progress, RunSendWindow};
use goodfetch_engine::sync::{AtomicBool, Ordering};
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails, Form, WaitedFor};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::actions::SelectOption;
use goodfetch_protocol::page::input::MouseButton;
use goodfetch_protocol::page::waits::{Count, ElementState};
use goodfetch_protocol::page::{
    Locator, TARGET_NOT_UNIQUE, TARGET_UNSUPPORTED, TargetMatch, TargetNotUniqueDetails,
    TargetUnsupportedDetails,
};
use goodfetch_protocol::settings::SettingLimit;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::Instant;

use self::check::{
    CALL_CHECK, CHECK, CLICK_EVENTS, CheckArgument, CheckExtras, DISARM, GUARD_BUNDLE, GuardReply,
    HOVER_EVENTS, SLIP_GUARD, Seen, Step, TAP_EVENTS, Target, TargetIdentity,
};
pub(crate) use self::check::{CALL_DROP_EVAL_TARGET, CALL_GET_EVAL_ITEM, CALL_TAKE_EVAL_TARGET};
use crate::cdp::driver::{GestureSettled, GestureWatch, PageDriver};
use crate::cdp::{
    CdpPage, ExecutionContextId, KeyPress, MouseButtonAction, MouseClick, MouseMove, Press,
    SyncMode, SyncResult, TargetSession, keys,
};
use crate::errors::{Call, Unanswered};
use crate::hiding::Hidden;
use crate::human_input::{PageHumanInput, Point, Viewport};
use crate::locator::{self, LocatorRef};
use crate::page_owner::PageOwner;
use crate::page_reads::{ActiveGuardTarget, CapturedAll, Reads, Turn};
use crate::placeholders::{BoundSecret, PendingCodePause, ResolvedSecret};

tokio::task_local! {
    /// Whether the currently active forced gesture has dispatched real input to
    /// the page, so Provenance still marks `forced_action` (`"unguarded": true`)
    /// when the call subsequently fails or is cancelled (#4783).
    static FORCED_DISPATCHED: Arc<AtomicBool>;
}

/// Marks that the current forced action has actually dispatched input to the
/// page (ADR 0085, #4783).
pub(super) fn mark_forced_dispatch(forced: bool) {
    set_forced_dispatch(forced, true);
}

/// Sets whether the current forced action has dispatched input or page
/// mutation (ADR 0085, #4783).
pub(super) fn set_forced_dispatch(forced: bool, dispatched: bool) {
    if forced {
        let _ = FORCED_DISPATCHED.try_with(|flag| flag.store(dispatched, Ordering::Release));
    }
}

/// Tracks whether the current action attempt has dispatched input or a
/// page-mutating script, keeping `act`'s atomic `dispatched` flag and the
/// task-local `FORCED_DISPATCHED` flag in lockstep (#4783).
///
/// Once [`Self::mark_irrevocable`] is called (for an irreversible input
/// dispatch or an unconfirmed mutating check such as `WorldGone` or a
/// child-frame probe failure), [`Self::clear_tentative`] becomes a no-op so
/// later pre-mutation checks can never clear either flag.
pub(super) struct DispatchTracker<'a> {
    dispatched: &'a AtomicBool,
    forced: bool,
    irrevocable: bool,
}

impl<'a> DispatchTracker<'a> {
    pub(super) const fn new(dispatched: &'a AtomicBool, forced: bool) -> Self {
        Self {
            dispatched,
            forced,
            irrevocable: false,
        }
    }

    /// Marks input or a potentially-mutating check in flight; reversible via
    /// [`Self::clear_tentative`] only if the operation later proves no
    /// mutation occurred and nothing earlier was marked irrevocable.
    pub(super) fn mark_tentative(&self) {
        self.dispatched.store(true, Ordering::Release);
        mark_forced_dispatch(self.forced);
    }

    /// Permanently marks that input or a possibly-mutating command was sent,
    /// latching both flags so no later check can clear them.
    pub(super) fn mark_irrevocable(&mut self) {
        self.irrevocable = true;
        self.dispatched.store(true, Ordering::Release);
        mark_forced_dispatch(self.forced);
    }

    /// Clears both dispatch flags after an operation proved no mutation
    /// occurred, unless an earlier irrevocable dispatch already latched them.
    pub(super) fn clear_tentative(&self) {
        if !self.irrevocable {
            self.dispatched.store(false, Ordering::Release);
            set_forced_dispatch(self.forced, false);
        }
    }

    /// Returns whether input or a page mutation is currently considered
    /// dispatched.
    pub(super) fn is_dispatched(&self) -> bool {
        self.dispatched.load(Ordering::Acquire)
    }

    /// Routes `error` through [`post_dispatch_error`] whenever input or a page
    /// mutation is currently considered dispatched.
    pub(super) fn map_error(
        &self,
        error: CallError,
        request: &Request<'_>,
        spent: Duration,
    ) -> CallError {
        if self.is_dispatched() {
            post_dispatch_error(error, asked_of(request), spent + request.window.spent)
        } else {
            error
        }
    }

    /// Builds the deadline error for `request`, upgrading to non-retryable
    /// uncertain delivery with `observed` whenever a mutating check or input
    /// dispatch may already have run.
    pub(super) fn deadline_error(
        &self,
        request: &Request<'_>,
        last: Seen,
        spent: Duration,
    ) -> CallError {
        if self.is_dispatched() {
            uncertain_at(
                asked_of(request),
                WaitedFor::BROWSER_ANSWER,
                "the page mutation may already have run before the action's deadline passed without confirming whether it completed".to_owned(),
                spent + request.window.spent,
            )
        } else {
            deadline_error(request, last, spent)
        }
    }
}

/// Whether `seen` proves a `mutates_in_check` invocation returned before
/// mutating the page.
pub(super) const fn is_pre_mutation_seen(seen: &Seen) -> bool {
    matches!(
        seen,
        Seen::Waiting { .. }
            | Seen::Unsupported { .. }
            | Seen::Invalid { .. }
            | Seen::Scroll { .. }
            | Seen::Handler { .. }
    )
}

/// Cancel-safe guard returned by [`track_forced_dispatch`] that runs its
/// `on_cancel` callback if dropped after forced input/mutation was dispatched
/// (including while awaiting `trace::provenance`), and stops doing so once
/// [`Self::disarm`] is called after provenance has finished recording (#4783).
pub(crate) struct ForcedDispatchGuard<C: FnOnce()> {
    flag: Option<Arc<AtomicBool>>,
    on_cancel: Option<C>,
}

impl<C: FnOnce()> ForcedDispatchGuard<C> {
    /// Returns whether forced input or page mutation was marked dispatched.
    pub(crate) fn dispatched(&self) -> bool {
        self.flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// Marks the guard as dispatched so cancellation while recording
    /// provenance still runs `on_cancel`.
    pub(crate) fn mark_dispatched(&self) {
        if let Some(flag) = &self.flag {
            flag.store(true, Ordering::Release);
        }
    }

    /// Disarms the cancel callback once provenance has finished recording.
    pub(crate) fn disarm(mut self) {
        self.on_cancel = None;
    }
}

impl<C: FnOnce()> Drop for ForcedDispatchGuard<C> {
    fn drop(&mut self) {
        if self.dispatched()
            && let Some(on_cancel) = self.on_cancel.take()
        {
            on_cancel();
        }
    }
}

/// Runs `future` while tracking whether a forced gesture actually dispatched
/// input or page mutation; returns the output alongside a
/// [`ForcedDispatchGuard`] that stays armed until the caller calls
/// [`ForcedDispatchGuard::disarm`] after Provenance has been recorded (#4783).
pub(crate) async fn track_forced_dispatch<F, T, C>(
    forced: bool,
    future: F,
    on_cancel: C,
) -> (T, ForcedDispatchGuard<C>)
where
    F: Future<Output = T>,
    C: FnOnce(),
{
    if !forced {
        let output = future.await;
        return (
            output,
            ForcedDispatchGuard {
                flag: None,
                on_cancel: None,
            },
        );
    }
    let flag = Arc::new(AtomicBool::new(false));
    let guard = ForcedDispatchGuard {
        flag: Some(Arc::clone(&flag)),
        on_cancel: Some(on_cancel),
    };
    let output = FORCED_DISPATCHED.scope(flag, future).await;
    (output, guard)
}

/// Standalone check function used strictly on fallback isolated-frame probes
/// (closed shadow roots / child frames / OOPIFs).
static CHECK_SCRIPT: LazyLock<String> = LazyLock::new(|| {
    let resolve = locator::RESOLVE_JS;
    format!(
        "async function(arg) {{ {resolve}\n{CHECK}\n{SLIP_GUARD}\nif (!arg?.slip_indices?.length) return await check(arg, resolveLocator);\nreturn armSlipGuard(arg, await check(arg, resolveLocator)); }}"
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

/// Maximum duration of a check slice when closed roots were cached `None` on
/// this document, leaving headroom inside short timeouts (`<= SLICE`) for
/// fallback closed-root re-probing when a timer attaches a closed root onto an
/// existing element without a light-DOM `childList` mutation.
const FIRST_PROBE_SLICE: Duration = Duration::from_millis(250);

/// Safety headroom reserved below a deadline-bounded locator wait's
/// remaining budget so `check.js` (<=20 ms timer overshoot + CDP IPC)
/// returns its observation before the outer deadline cancels the call.
pub(super) const WAIT_SLICE_HEADROOM: Duration = Duration::from_millis(200);

/// Computes the `check.js` poll slice for a locator wait (`guard::wait` and
/// `frames::wait`), capping the first unanswered poll to
/// [`FIRST_PROBE_SLICE`] and reserving [`WAIT_SLICE_HEADROOM`] (or half the
/// remaining time on sub-400 ms budgets) below any finite deadline so
/// `check.js` answers its observation before the outer deadline fires.
pub(super) fn wait_poll_slice(
    remaining: Option<Duration>,
    base_slice: Duration,
    answered: bool,
) -> Duration {
    let Some(rem) = remaining else {
        return base_slice;
    };
    let headroom = WAIT_SLICE_HEADROOM.min(rem / 2);
    let safe = rem.saturating_sub(headroom);
    let bounded = base_slice.min(safe);
    if answered {
        bounded
    } else {
        bounded.min(FIRST_PROBE_SLICE)
    }
}

/// Computes the `check.js` wait slice for `remaining`, capping to
/// [`FIRST_PROBE_SLICE`] (and `remaining / 2` when `first_unprobed`) only when
/// `needs_probe_headroom` is set and `remaining <= base_slice + WAIT_SLICE_HEADROOM`
/// so short timeouts leave headroom for fallback closed-root and child-frame
/// probes while longer timeouts preserve `base_slice` (`SLICE` / `ROUTED_SLICE`).
pub(super) fn slice_with_probe_headroom(
    remaining: Duration,
    base_slice: Duration,
    needs_probe_headroom: bool,
    first_unprobed: bool,
) -> Duration {
    let slice = remaining.min(base_slice);
    if !needs_probe_headroom || remaining > base_slice.saturating_add(WAIT_SLICE_HEADROOM) {
        return slice;
    }
    let capped = slice.min(FIRST_PROBE_SLICE);
    if first_unprobed {
        capped.min(remaining / 2)
    } else {
        capped
    }
}

/// Shorter check slice while a route handler holds one or more requests on
/// the page, so a waiting gesture yields its turn promptly without starving
/// `check.js`'s stability (32 ms) or scroll-settle (200 ms) windows
/// (ADR 0085).
const ROUTED_SLICE: Duration = Duration::from_millis(300);

/// How long a yielded gesture waits for all held route slots to drain or
/// another turn to start before re-entering the FIFO turn queue (ADR 0085).
const ROUTED_YIELD_POLL: Duration = Duration::from_millis(50);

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
    /// Sets files (already staged inside the Run's directory) on an
    /// `<input type="file">` through `DOM.setFileInputFiles` (ADRs 0056 and
    /// 0085).
    SetInputFiles(Vec<String>),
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
    /// Clicks a matched element during link discovery
    /// (`crawl_request.enqueue_links_by_clicking_elements`), counted on its
    /// own `C3.commands.click_to_enqueue` row (ADR 0140, #1475).
    ClickToEnqueue,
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
            Self::Click(_) | Self::ClickToEnqueue | Self::PressAndHold(_) => "pointer",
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
                | Self::Focus
                | Self::Blur
                | Self::ScrollIntoViewIfNeeded
        )
    }

    /// The row its attempt's commands count on: `C3.commands` of its kind
    /// (ADR 0140), with human-like typing (`Fill`, `FillSecret`,
    /// `PressSequentially`, `PressSequentiallySecret`) counted on
    /// `C3.commands.human_typing` (#1022) and human-like pointer/scroll
    /// gestures (`Click`, `Tap`, `PressAndHold`, `Scroll`,
    /// `ScrollIntoViewIfNeeded`) counted on `C3.commands.human_input` (#1018),
    /// while direct actions and `ClickToEnqueue` keep their own rows so
    /// `C3.commands.fill`, `C3.commands.scroll_collect`, and
    /// `C3.commands.click_to_enqueue` stay unpolluted.
    const fn commands(&self, human_input: bool) -> Row {
        if human_input {
            match self {
                Self::Fill(_)
                | Self::FillSecret(_)
                | Self::PressSequentially { .. }
                | Self::PressSequentiallySecret { .. } => {
                    return Row::ActionHumanTypingCommands;
                }
                Self::Click(_)
                | Self::Tap
                | Self::PressAndHold(_)
                | Self::Scroll
                | Self::ScrollIntoViewIfNeeded => {
                    return Row::ActionHumanInputCommands;
                }
                _ => {}
            }
        }
        match self {
            Self::Click(_)
            | Self::Tap
            | Self::Hover
            | Self::Check(_)
            | Self::DragTo(_)
            | Self::PressAndHold(_) => Row::ActionClickCommands,
            Self::ClickToEnqueue => Row::ActionClickToEnqueueCommands,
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

/// Per-Session Timeline capture inputs handed to [`act`] so action frames and
/// `DOMSnapshot.captureSnapshot` run once per action inside the guard on
/// `counted_page` (`C3.commands`, ADRs 0031 and 0140; #1026). `None` when
/// `trace.keep: never`.
#[derive(Clone, Copy)]
pub(crate) struct TraceAction<'a> {
    pub(crate) stage: &'a crate::cdp::TraceCaptureStage,
    pub(crate) page_id: &'a goodfetch_protocol::page::PageId,
    pub(crate) latest_frame: &'a crate::cdp::LatestFrame,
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
    /// The page's locator-handler epoch sampled synchronously on wire arrival
    /// so `GestureOrder` defers pre-queued gestures while a handler runs
    /// (ADR 0085).
    pub(crate) arrival_epoch: u64,
    /// The page's send window, which the action's first input marks before
    /// it goes out (ADR 0106).
    pub(crate) sent: SentMark<'a>,
    /// The page's human-like input model when the Session is `stealth` with
    /// `stealth.human_input` on; `None` for direct input.
    pub(crate) human_input: Option<PageHumanInput>,
    /// The page's resolved `locator.test_id_attribute`.
    pub(crate) test_id_attribute: &'a str,
    /// Per-Session Timeline capture stage (`None` when `trace.keep: never`).
    pub(crate) trace: Option<TraceAction<'a>>,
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

/// Where a gesture landed as reported by `disarm.js`.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum DisarmOutcome {
    Landed,
    Suppressed { observed: String },
    Uncertain { observed: String },
    Missing,
}

/// Cancel-safe guard that queues a best-effort `mouseReleased` if an action
/// future is dropped, timed out, or fails while the primary pointer button is
/// depressed, without leaving a pending CDP entry.
pub(super) struct HeldPointer {
    cdp: CdpPage,
    at: Point,
    armed: bool,
}

impl HeldPointer {
    pub(super) fn arm(cdp: CdpPage, at: Point) -> Self {
        Self {
            cdp,
            at,
            armed: true,
        }
    }

    pub(super) fn move_to(&mut self, at: Point) {
        self.at = at;
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }

    pub(super) fn is_armed(&self) -> bool {
        self.armed
    }

    pub(super) fn position(&self) -> Point {
        self.at
    }
}

impl Drop for HeldPointer {
    fn drop(&mut self) {
        if self.armed {
            self.cdp.pointer_up_best_effort(self.at.x, self.at.y);
        }
    }
}

/// Kept guard target (`objectId` bundle or child-frame context) whose
/// `hook.active` listener remained armed when `during_epilogue` yielded early
/// on a started cross-document navigation (#4783).
///
/// Dropping it while still armed queues a best-effort `disarm()` without
/// waiting for a reply (zero `CdpPendingOrphans`); [`Self::disarm_now`] awaits
/// `disarm()` once a non-replacing navigation ends on the same document;
/// [`Self::forget`] suppresses disarm once a new document committed or the
/// renderer crashed.
pub(super) struct PendingDisarm {
    page: PageDriver,
    target: Option<ActiveGuardTarget>,
}

impl PendingDisarm {
    pub(super) fn new(page: PageDriver, target: ActiveGuardTarget) -> Self {
        Self {
            page,
            target: Some(target),
        }
    }

    /// Suppresses disarm once a new document committed or the renderer crashed.
    pub(super) fn forget(&mut self) {
        self.target = None;
    }

    /// Awaits `disarm()` on the same document so subsequent non-guard input is
    /// never cancelled after a non-replacing navigation (download, HTTP 204,
    /// `window.stop()`).
    pub(super) async fn disarm_now(mut self) {
        let Some(target) = self.target.take() else {
            return;
        };
        match target {
            ActiveGuardTarget::Bundle {
                session: None,
                object_id,
            } => {
                let _ = CdpPage::of(&self.page)
                    .call_on_handle_no_args::<serde::de::IgnoredAny>(&object_id, CALL_DISARM, false)
                    .await;
            }
            ActiveGuardTarget::Bundle {
                session: Some(session),
                object_id,
            } => {
                let _ = self
                    .page
                    .call_handle_no_args_in_typed::<serde::de::IgnoredAny>(
                        &session,
                        &object_id,
                        CALL_DISARM,
                        false,
                    )
                    .await;
            }
            ActiveGuardTarget::Context { session, context } => {
                let _ = self
                    .page
                    .call_in_typed::<_, serde::de::IgnoredAny>(&session, context, DISARM, &())
                    .await;
            }
        }
    }
}

impl Drop for PendingDisarm {
    fn drop(&mut self) {
        let Some(target) = self.target.take() else {
            return;
        };
        match target {
            ActiveGuardTarget::Bundle { session, object_id } => {
                self.page.call_handle_no_args_best_effort(
                    session.as_ref(),
                    &object_id,
                    CALL_DISARM,
                );
            }
            ActiveGuardTarget::Context { session, context } => {
                self.page.call_in_best_effort(&session, context, DISARM);
            }
        }
    }
}

/// Post-action navigation watch plus any armed guard target to disarm if the
/// navigation settles on the same document or fails without crashing (#4783).
pub(super) struct PendingSettle {
    pub(super) watch: Box<GestureWatch>,
    pub(super) disarm: Option<PendingDisarm>,
}

/// Resolved post-dispatch gesture outcome after checking navigation/crash
/// signals when the guard witness disappeared (#4783).
enum ResolvedOutcome {
    Landed,
    Suppressed(String),
    Uncertain(String),
}

/// Resolves a raw [`DisarmOutcome`] answer from `disarm.js` (or `WorldGone`
/// mapped to `Missing`) against the gesture's navigation watch: a missing
/// witness is treated as `Landed` only when the main frame recorded a
/// navigation signal, as `page_crashed` when the renderer crashed, and
/// fail-closed as `Uncertain` otherwise (#4783).
fn resolve_landed(
    landed: DisarmOutcome,
    watch: &GestureWatch,
) -> Result<ResolvedOutcome, CallError> {
    match landed {
        DisarmOutcome::Landed => Ok(ResolvedOutcome::Landed),
        DisarmOutcome::Suppressed { observed } => Ok(ResolvedOutcome::Suppressed(observed)),
        DisarmOutcome::Uncertain { observed } => Ok(ResolvedOutcome::Uncertain(observed)),
        DisarmOutcome::Missing => {
            if watch.crashed() {
                Err(crate::errors::renderer_crashed().non_retryable())
            } else if watch.has_navigated() {
                Ok(ResolvedOutcome::Landed)
            } else {
                Ok(ResolvedOutcome::Uncertain(
                    "the guard's witness disappeared before confirming whether the gesture landed"
                        .to_owned(),
                ))
            }
        }
    }
}

/// Outcome of disarming the guard on a consent [`Element`] click (#4783).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElementLanded {
    /// Confirmed landed on the element, or its frame disappeared with the click.
    Landed,
    /// Proved suppressed before reaching the page; safe to retry.
    Suppressed,
    /// Outcome could not be confirmed; do not retry automatically.
    Uncertain,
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

/// Sleeps up to `RECHECK` before retrying a transient `WorldGone` or failed
/// closed-shadow sync, returning `false` when `budget` expires first so retry
/// loops never spin at 0 ms.
pub(super) async fn sleep_retry(
    budget: &mut ActionBudget,
    clock: &Clock,
    progress: Option<&Progress>,
) -> bool {
    let rem = budget.remaining();
    if rem.is_zero() {
        return false;
    }
    budget
        .run_before_deadline(sleep_window(clock, progress, RECHECK.min(rem)))
        .await
        .is_some()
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
    pub(super) fn new(clock: Clock, remaining: Duration, progress: Option<&Progress>) -> Self {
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
/// `delay` and direct key presses without `delay` are sent as one atomic CDP
/// burst, leaving no key and no button down. Human-like clicks, human-like
/// typing (`fill` and `pressSequentially`), and `PressAndHold` guard every
/// held pointer button and key with a cancel-safe drop guard that queues a
/// best-effort release (`mouseReleased` / `keyUp`) without leaving pending CDP
/// orphans if the future is dropped mid-dwell. Multi-step moves, wheel
/// scrolling, delayed direct `Click` and `Press`, and `DragTo` `.await`
/// between CDP steps; dropping the future mid-gesture stops after the last
/// acknowledged step and may leave a typed prefix in the field. An
/// interception listener armed for a gesture never sent removes itself at the
/// next check, or after 10 s.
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
    // Every command the attempt, its post-gesture navigation settlement, and
    // its optional Timeline capture stage send counts on its kind's row
    // (`C3.commands`, ADR 0140).
    let operation = request.operation;
    let owner = request.owner;
    let trace = request.trace;
    let started = trace.map(|_| clock.now());
    let counted_page = page.counting(request.action.commands(request.human_input.is_some()));
    // A check answers within its slice of the deadline, so the guard's own
    // loop reports what it saw last; past that, the page is not answering.
    let left = request.window.left();
    let total = request.window.duration;
    let progress = request.window.progress.clone();
    let dispatched = AtomicBool::new(false);
    let outcome: Result<Acted, CallError> = async {
        let (acted, settle) = tokio::select! {
            biased;
            acted = Box::pin(attempt(&counted_page, request, clock, &dispatched)) => acted?,
            () = sleep_window(clock, progress.as_ref(), left + SLICE) => {
                return if dispatched.load(Ordering::Acquire) {
                    Err(uncertain_at(
                        asked,
                        WaitedFor::BROWSER_ANSWER,
                        "input was dispatched before the action's deadline passed without confirming whether it landed".to_owned(),
                        total + SLICE,
                    ))
                } else {
                    Err(at_deadline(
                        asked,
                        Seen::Waiting {
                            step: Step::Attached,
                            observed: "the page answered none of the action's checks in time: its main thread is busy, or another action holds its turn".to_owned(),
                            matches: Vec::new(),
                        },
                        total + SLICE,
                    ))
                };
            }
        };
        if let Some(PendingSettle { watch, mut disarm }) = settle {
            match Box::pin(counted_page.settle_gesture(*watch, operation)).await {
                Ok(GestureSettled::Committed) => {
                    if let Some(disarm) = disarm.as_mut() {
                        disarm.forget();
                    }
                }
                Ok(GestureSettled::SameDocument) => {
                    if let Some(disarm) = disarm.take() {
                        disarm.disarm_now().await;
                    }
                }
                Err(error) => {
                    if error.code() == goodfetch_protocol::page::PAGE_CRASHED.name
                        && let Some(disarm) = disarm.as_mut()
                    {
                        disarm.forget();
                    }
                    return Err(error);
                }
            }
        }
        Ok(acted)
    }
    .await;
    if let Some(trace) = trace {
        Box::pin(record_action_trace(
            trace,
            &counted_page,
            owner,
            clock,
            started,
            operation,
            &outcome,
        ))
        .await;
    }
    outcome
}

/// Records the outcome of a guarded action into the Run trace Timeline,
/// skipping blocking post-action CDP capture on expired/cancelled/crashed
/// outcomes so the caller gets its error at the deadline (ADR 0080).
async fn record_action_trace(
    trace: TraceAction<'_>,
    counted_page: &PageDriver,
    owner: &PageOwner,
    clock: &Clock,
    started: Option<Instant>,
    operation: &str,
    outcome: &Result<Acted, CallError>,
) {
    let completed_at = clock.now();
    let duration_ms = started.map_or(0, |t| {
        u64::try_from(completed_at.saturating_duration_since(t).as_millis()).unwrap_or(u64::MAX)
    });
    let (outcome_label, capture) = match outcome {
        Ok(_) => (
            Some("ok".to_owned()),
            crate::cdp::trace_capture::ActionCapture::WithCdp,
        ),
        Err(error) => {
            let code = error.code();
            (
                Some(code.to_owned()),
                crate::cdp::trace_capture::ActionCapture::for_error_code(code),
            )
        }
    };
    trace
        .stage
        .record_action(
            counted_page,
            trace.latest_frame,
            completed_at,
            crate::cdp::trace_capture::ActionTrace {
                page_id: trace.page_id,
                operation,
                url: owner.current_url(),
                duration_ms,
                outcome: outcome_label,
                capture,
            },
        )
        .await;
}

/// Performs `request` on `page` through the guard, as [`act`] does, until
/// it lands, fails or its deadline passes between two checks, returning any
/// navigation watch to settle outside [`act`]'s action deadline (`#4783`).
#[expect(
    clippy::too_many_lines,
    reason = "actionability check-and-act state loop across scroll, armed, focused, unsupported, and waiting states"
)]
async fn attempt(
    page: &PageDriver,
    request: Request<'_>,
    clock: &Clock,
    dispatched: &AtomicBool,
) -> Result<(Acted, Option<PendingSettle>), CallError> {
    let left = request.window.left();
    let progress = request.window.progress.clone();
    let mut budget = ActionBudget::new(*clock, left, progress.as_ref());
    let mut last = Seen::waiting(Step::Attached, "the action waited its turn on the page");
    let command_row = request.action.commands(request.human_input.is_some());
    let Some(turn) = budget
        .run_before_deadline(
            request
                .owner
                .guard_turn_at(request.operation, request.arrival_epoch),
        )
        .await
    else {
        return Err(deadline_error(&request, last, budget.spent()));
    };
    let mut turn = turn?.counting(command_row);
    let mut tracker = DispatchTracker::new(dispatched, request.force);
    if let Action::DragTo(ref target) = request.action {
        return Box::pin(drag::run(
            page,
            &request,
            target,
            turn,
            &mut budget,
            clock,
            &mut tracker,
        ))
        .await;
    }
    let mut human_scrolled = false;
    let mut answered_any = false;
    let click_offsets = if !request.force
        && matches!(
            request.action,
            Action::Click(_) | Action::PressAndHold(_) | Action::Tap
        )
        && let Some(input) = &request.human_input
    {
        Some(input.click_offsets().await)
    } else {
        None
    };
    let mut planned_strokes = if !request.force
        && let Action::PressSequentially { text, delay } = &request.action
        && delay.is_zero()
        && !text.is_empty()
        && let Some(input) = &request.human_input
    {
        Some(input.typing(text, Duration::MAX).await)
    } else {
        None
    };
    let slip_indices: Option<Vec<usize>> = planned_strokes
        .as_deref()
        .map(human::slip_keydown_indices)
        .filter(|indices| !indices.is_empty());
    let mutates_in_check = request.action.mutates_in_check();
    // Actions whose `check.js` mutates the page directly mark the send window
    // before the first check can mutate it.
    if mutates_in_check {
        request.sent.mark(request.operation).await?;
    }
    let mut isolated_probed = false;
    let mut verified_identity: Option<TargetIdentity> = None;
    let mut yield_watches = TurnYieldWatches::of(request.owner);
    let mut should_yield = false;
    let cdp = CdpPage::of(page);
    let sync_closed = request.handle.is_none()
        && request.locator.frames.is_empty()
        && !locator::is_pure_xpath(request.locator);
    let mut ran_no_wait_after: Vec<u64> = Vec::new();
    loop {
        if should_yield {
            turn = yield_if_routed(
                &request,
                turn,
                &mut yield_watches,
                &mut budget,
                &mut last,
                &tracker,
            )
            .await?;
        }
        should_yield = true;
        // The pointer is the turn's from the check that arms the listener
        // to the disarm, and lent between two checks to the Consent prompt
        // runner's clicks.
        if budget
            .run_before_deadline(turn.lend_pointer())
            .await
            .is_none()
        {
            return Err(tracker.deadline_error(&request, last, budget.spent()));
        }
        let target_in_main = request.handle.is_none() && request.locator.frames.is_empty();
        let prepared_handlers =
            locator_handlers::PreparedHandlers::prepare(&request, &ran_no_wait_after);
        if let Some(handler) = locator_handlers::check_non_inline(
            &request,
            &mut turn,
            &prepared_handlers,
            target_in_main,
            &mut budget,
            &tracker,
        )
        .await?
        {
            turn = locator_handlers::run_handler(
                &request,
                turn,
                &handler,
                &mut budget,
                &mut last,
                &tracker,
                &mut ran_no_wait_after,
            )
            .await?;
            human_scrolled = false;
            continue;
        }
        let remaining = budget.remaining();
        if remaining.is_zero() {
            return Err(tracker.deadline_error(&request, last, budget.spent()));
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
            && (!mutates_in_check || matches!(request.action, Action::ScrollIntoViewIfNeeded));
        let slice_cap = yield_watches.check_slice();
        let main_handler_queries = prepared_handlers.main_queries(target_in_main);
        // Spec #4662: on an unprobed normal document where no closed roots have
        // been observed yet, keep lazy miss-triggered sync (`examples/counts.rs`
        // `(0, 0, 0)` on non-closed-shadow cells); once closed roots are known
        // or dirtied, always sync before checking so light+closed strictness holds.
        let (pre_ctx, pre_sync) = if sync_closed
            && (cdp.main_closed_roots_cached_present() || cdp.main_closed_roots_dirty())
        {
            if let Ok((main_ctx, _)) = turn.ensure_main_guard_bundle(&GUARD_BUNDLE).await {
                (
                    Some(main_ctx),
                    cdp.sync_main_closed_shadow_roots_result(main_ctx, SyncMode::Cached)
                        .await,
                )
            } else {
                (
                    None,
                    SyncResult::failed(cdp.closed_shadow_epoch(None), true),
                )
            }
        } else {
            (None, SyncResult::unprobed(cdp.closed_shadow_epoch(None)))
        };
        if mutates_in_check
            && sync_closed
            && (pre_sync.failed_sync() || pre_sync.epoch != cdp.closed_shadow_epoch(None))
        {
            if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                return Err(tracker.deadline_error(&request, last, budget.spent()));
            }
            continue;
        }
        let cached_none = cdp.main_closed_roots_cached_none();
        let slice = slice_with_probe_headroom(
            remaining,
            slice_cap,
            sync_closed && cached_none,
            !isolated_probed,
        );
        let fast_miss = !isolated_probed && sync_closed && !cached_none && request.handle.is_none();
        let extras = CheckExtras {
            force: request.force,
            events: request.action.events(),
            options: match &request.action {
                Action::SelectOption(options) => Some(options.as_slice()),
                _ => None,
            },
            file_count: match &request.action {
                Action::SetInputFiles(files) => Some(files.len()),
                _ => None,
            },
            click_offsets: click_offsets.as_ref().map(AsRef::as_ref),
            slip_indices: slip_indices.as_deref(),
            expected_identity: (!request.force)
                .then_some(verified_identity.as_ref())
                .flatten(),
            fast_miss,
            locator_handlers: main_handler_queries.as_deref(),
        };
        let seen = if request.handle.is_none() && !request.locator.frames.is_empty() {
            let check_outcome = match frames::check_action(
                page,
                &mut turn,
                frames::FrameCheckContext {
                    locator: request.locator,
                    operation: request.operation,
                    test_id_attribute: request.test_id_attribute,
                    kind: request.action.kind(),
                    human_scroll,
                    mutates_in_check,
                    extras,
                    slice_cap,
                },
                &mut budget,
                CheckTiming {
                    clock,
                    progress: progress.as_ref(),
                    remaining,
                },
                frames::FrameCheckState {
                    answered: &mut answered_any,
                    isolated_probed: &mut isolated_probed,
                    tracker: &mut tracker,
                },
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    return Err(tracker.map_error(error, &request, budget.spent()));
                }
            };
            match check_outcome {
                CheckOutcome::Seen(reply) => reply.seen,
                CheckOutcome::WorldGone => {
                    if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                        return Err(tracker.deadline_error(&request, last, budget.spent()));
                    }
                    continue;
                }
                CheckOutcome::TimedOut => {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
            }
        } else {
            let argument = check::argument(
                target,
                request.action.kind(),
                slice,
                human_scroll,
                request.test_id_attribute,
                extras,
            );
            if mutates_in_check {
                tracker.mark_tentative();
            }
            let check_outcome = match check_once(
                &mut turn,
                &argument,
                &mut budget,
                CheckTiming {
                    clock,
                    progress: progress.as_ref(),
                    remaining,
                },
                &mut answered_any,
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    return Err(tracker.map_error(error, &request, budget.spent()));
                }
            };
            let reply = match check_outcome {
                CheckOutcome::Seen(reply) => {
                    if mutates_in_check && is_pre_mutation_seen(&reply.seen) {
                        tracker.clear_tentative();
                    }
                    reply
                }
                CheckOutcome::WorldGone => {
                    if mutates_in_check {
                        tracker.mark_irrevocable();
                    }
                    if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                        return Err(tracker.deadline_error(&request, last, budget.spent()));
                    }
                    continue;
                }
                CheckOutcome::TimedOut => {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
            };
            let ctx_changed = pre_ctx
                .is_some_and(|ctx| cdp.worlds().main_guard_bundle(cdp.main_frame()).0 != Some(ctx));
            let mutated_since =
                ctx_changed || reply.mutated_since_sync(pre_sync, cdp.closed_shadow_epoch(None));
            let mut seen = reply.seen;
            let missing = matches!(
                seen,
                Seen::Waiting {
                    step: Step::Attached,
                    ..
                }
            );
            let mutated_recheck = mutated_since
                && sync_closed
                && !matches!(seen, Seen::Invalid { .. })
                && (!mutates_in_check || is_pre_mutation_seen(&seen));
            if reply.dom_mutated && !(sync_closed && (missing || mutated_recheck)) {
                cdp.invalidate_closed_shadow_roots(None);
            }
            if request.handle.is_none() && (missing || mutated_recheck) {
                let mut pending_disarm = matches!(seen, Seen::Armed { forced: false, .. })
                    .then(|| {
                        turn.active_guard_target()
                            .map(|target| PendingDisarm::new(page.clone(), target))
                    })
                    .flatten();
                if mutated_since && sync_closed {
                    cdp.note_dom_mutation(None);
                }
                let rem = budget.remaining();
                if rem.is_zero() {
                    let deadline_seen = if matches!(
                        last,
                        Seen::Waiting {
                            step: Step::Unique,
                            ..
                        }
                    ) {
                        last
                    } else {
                        seen
                    };
                    return Err(tracker.deadline_error(&request, deadline_seen, budget.spent()));
                }
                if missing {
                    isolated_probed = true;
                }
                let main_only = !missing && mutated_recheck;
                let probe_slice = if main_only {
                    Duration::ZERO
                } else {
                    rem.min(yield_watches.check_slice())
                        .min(FIRST_PROBE_SLICE)
                        .min(rem / 2)
                };
                let Some(isolated) = budget
                    .run_before_deadline(Box::pin(probe_isolated_action(
                        page,
                        &mut turn,
                        &request,
                        human_scroll,
                        CheckExtras {
                            locator_handlers: None,
                            ..extras
                        },
                        IsolatedProbeConfig {
                            slice: probe_slice,
                            sync_mode: SyncMode::AfterMiss,
                            main_already_probed: pre_sync.probed() && !mutated_since,
                            main_only,
                        },
                        &mut tracker,
                    )))
                    .await
                else {
                    let deadline_seen = if matches!(
                        last,
                        Seen::Waiting {
                            step: Step::Unique,
                            ..
                        }
                    ) {
                        last
                    } else {
                        seen
                    };
                    return Err(tracker.deadline_error(&request, deadline_seen, budget.spent()));
                };
                let isolated = match isolated {
                    Ok(isolated) => isolated,
                    Err(error) => {
                        return Err(tracker.map_error(error, &request, budget.spent()));
                    }
                };
                match isolated {
                    IsolatedProbeOutcome::Seen(found) => {
                        if let Some(disarm) = pending_disarm.as_mut() {
                            disarm.forget();
                        }
                        seen = found;
                    }
                    IsolatedProbeOutcome::Unchanged => {
                        if let Some(disarm) = pending_disarm.as_mut() {
                            disarm.forget();
                        }
                    }
                    IsolatedProbeOutcome::WorldGone => {
                        if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                            return Err(tracker.deadline_error(&request, last, budget.spent()));
                        }
                        continue;
                    }
                }
            }
            seen
        };
        match seen {
            Seen::Handler { index } => {
                if let Some(handler) = locator_handlers::resolve_inline_handler(
                    &request,
                    &mut turn,
                    &prepared_handlers,
                    index,
                    &mut budget,
                    &tracker,
                )
                .await?
                {
                    turn = locator_handlers::run_handler(
                        &request,
                        turn,
                        &handler,
                        &mut budget,
                        &mut last,
                        &tracker,
                        &mut ran_no_wait_after,
                    )
                    .await?;
                    human_scrolled = false;
                } else if budget.remaining().is_zero() {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
            }
            Seen::Unsupported { accepts, found } => {
                return Err(tracker.map_error(
                    target_unsupported(request.operation, accepts, found),
                    &request,
                    budget.spent(),
                ));
            }
            Seen::Done => return Ok((Acted::default(), None)),
            Seen::FileInputReady => {
                let Action::SetInputFiles(files) = &request.action else {
                    return Err(tracker.map_error(mismatched(&seen), &request, budget.spent()));
                };
                if budget.remaining().is_zero() {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
                if let Err(error) = request.sent.mark(request.operation).await {
                    return Err(tracker.map_error(error, &request, budget.spent()));
                }
                tracker.mark_irrevocable();
                let Some(set) = budget
                    .run_before_deadline(turn.set_file_input_files(files))
                    .await
                else {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                };
                let set = match set {
                    Ok(set) => set,
                    Err(error) => {
                        return Err(tracker.map_error(error, &request, budget.spent()));
                    }
                };
                if set {
                    return Ok((Acted::default(), None));
                }
            }
            Seen::Selected { values } => {
                return Ok((
                    Acted {
                        selected_values: values,
                        ..Acted::default()
                    },
                    None,
                ));
            }
            Seen::Scroll {
                dx,
                dy,
                width,
                height,
                anchor,
            } => {
                let remaining_after = budget.remaining();
                if remaining_after.is_zero() {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
                let step_end = clock.now() + remaining_after;
                let viewport = Viewport { width, height };
                human_scrolled = true;
                if let Some(input) = &request.human_input {
                    if let Err(error) = request.sent.mark(request.operation).await {
                        return Err(tracker.map_error(error, &request, budget.spent()));
                    }
                    if mutates_in_check {
                        tracker.mark_irrevocable();
                    }
                    if let Err(error) = budget
                        .track(human::scroll(
                            &turn,
                            input,
                            human::ScrollSpec {
                                delta: (dx, dy),
                                viewport,
                                anchor_override: anchor,
                            },
                            human::PaceDeadline {
                                clock,
                                end: step_end,
                            },
                        ))
                        .await
                    {
                        return Err(tracker.map_error(error, &request, budget.spent()));
                    }
                }
            }
            Seen::Armed {
                x,
                y,
                width,
                height,
                forced,
                identity,
            } => {
                if !forced && verified_identity.is_none() {
                    verified_identity = identity;
                }
                let remaining_after = budget.remaining();
                if remaining_after.is_zero() {
                    if !forced && let Some(target) = turn.active_guard_target() {
                        drop(PendingDisarm::new(page.clone(), target));
                    }
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
                let step_end = clock.now() + remaining_after;
                let (target, viewport) = (Point { x, y }, Viewport { width, height });
                let outcome = match budget
                    .track(perform_pointer(
                        page,
                        &mut turn,
                        &request,
                        PointerTarget {
                            target,
                            viewport,
                            forced,
                        },
                        ActionTiming {
                            clock,
                            end: step_end,
                        },
                        &mut tracker,
                    ))
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        return Err(tracker.map_error(error, &request, budget.spent()));
                    }
                };
                match outcome {
                    PointerOutcome::Landed(settle) => {
                        drop(turn);
                        let settle = if request.handle.is_none() {
                            settle
                        } else {
                            None
                        };
                        return Ok((Acted::default(), settle));
                    }
                    PointerOutcome::Suppressed(observed) => {
                        tracker.clear_tentative();
                        ran_no_wait_after.clear();
                        last = Seen::waiting(Step::ReceivesEvents, observed);
                    }
                    PointerOutcome::Uncertain(observed) => {
                        return Err(uncertain_error(&request, observed, budget.spent()));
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
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
                let step_end = clock.now() + remaining_after;
                let outcome = match budget
                    .track(Box::pin(perform_focused(
                        page,
                        &mut turn,
                        &request,
                        FocusedField {
                            set_value,
                            password,
                            frame_url,
                            planned_strokes: planned_strokes.take(),
                        },
                        ActionTiming {
                            clock,
                            end: step_end,
                        },
                        &mut tracker,
                    )))
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        return Err(tracker.map_error(error, &request, budget.spent()));
                    }
                };
                match outcome {
                    FocusedOutcome::Done(acted) => return Ok((acted, None)),
                    FocusedOutcome::Retry => {
                        tracker.clear_tentative();
                        ran_no_wait_after.clear();
                    }
                    FocusedOutcome::Uncertain(observed) => {
                        return Err(uncertain_at(
                            asked_of(&request),
                            WaitedFor::BROWSER_ANSWER,
                            observed,
                            budget.spent() + request.window.spent,
                        ));
                    }
                    FocusedOutcome::Settle(watch) => {
                        drop(turn);
                        return Ok((
                            Acted::default(),
                            Some(PendingSettle {
                                watch,
                                disarm: None,
                            }),
                        ));
                    }
                }
            }
            Seen::Scrolled if matches!(request.action, Action::Scroll) => {
                return Ok((Acted::default(), None));
            }
            Seen::Ready { .. }
            | Seen::Answer { .. }
            | Seen::Count { .. }
            | Seen::Captured { .. }
            | Seen::CapturedAll { .. }
            | Seen::Scrolled => {
                return Err(tracker.map_error(mismatched(&seen), &request, budget.spent()));
            }
            Seen::Invalid { selector, message } => {
                return Err(tracker.map_error(
                    locator::unparsed(selector.as_deref(), &message),
                    &request,
                    budget.spent(),
                ));
            }
            Seen::Waiting {
                step: Step::Visible,
                ..
            } => {
                last = seen;
                if budget.remaining().is_zero() {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
                if let Err(error) = budget.track(lift_hiding(&request, &mut turn)).await {
                    return Err(tracker.map_error(error, &request, budget.spent()));
                }
            }
            waiting @ Seen::Waiting { .. } => {
                last = waiting;
                if budget.remaining().is_zero() {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
            }
        }
    }
}

/// Lock-free page watches that ask a waiting guarded action to shorten its
/// poll slice and yield its Gesture turn between checks: active route
/// handlers (`routed > 0`) and active locator handlers (`handler_epoch` odd).
pub(super) struct TurnYieldWatches {
    routed: watch::Receiver<usize>,
    handler_epoch: watch::Receiver<u64>,
}

impl TurnYieldWatches {
    pub(super) fn of(owner: &PageOwner) -> Self {
        Self {
            routed: owner.routed_requests(),
            handler_epoch: owner.locator_handler_epoch_watch(),
        }
    }

    /// Check slice cap for the current poll: [`ROUTED_SLICE`] while a route
    /// handler or locator handler is active on the page, or [`SLICE`]
    /// otherwise.
    pub(super) fn check_slice(&self) -> Duration {
        if *self.routed.borrow() > 0 || *self.handler_epoch.borrow() & 1 == 1 {
            ROUTED_SLICE
        } else {
            SLICE
        }
    }

    fn busy_flags_and_update(&mut self) -> (bool, bool) {
        (
            *self.routed.borrow_and_update() > 0,
            *self.handler_epoch.borrow_and_update() & 1 == 1,
        )
    }

    async fn wait_until_idle(&mut self) {
        loop {
            let (routed_active, handler_active) = self.busy_flags_and_update();
            if !routed_active && !handler_active {
                return;
            }
            tokio::select! {
                biased;
                res = self.routed.changed(), if routed_active => {
                    if res.is_err() {
                        return;
                    }
                }
                res = self.handler_epoch.changed(), if handler_active => {
                    if res.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// Yields `turn` between two actionability checks whenever at least one
/// request on `page` currently waits on a route handler (`*routed > 0`) or a
/// locator handler is currently running (`*handler_running`), so a gesture
/// sent by that handler never deadlocks a waiting gesture (ADR 0085).
///
/// Fast path: when neither is active, returns `turn` immediately with zero
/// `PageOwner::turn` round trips so Shared path `C3` counts stay untouched.
///
/// # Cancel safety
///
/// Dropping this future at any await point leaves no gesture turn, pointer
/// hold, or pending CDP command behind: `turn` is dropped before awaiting the
/// watches or timer, and dropping while awaiting `request.owner.turn()`
/// closes the oneshot receiver so `GestureOrder` immediately releases the
/// turn back to the next waiter.
pub(super) async fn yield_if_routed(
    request: &Request<'_>,
    turn: Turn,
    watches: &mut TurnYieldWatches,
    budget: &mut ActionBudget,
    last: &mut Seen,
    tracker: &DispatchTracker<'_>,
) -> Result<Turn, CallError> {
    let (routed_active, handler_active) = watches.busy_flags_and_update();
    if !routed_active && !handler_active {
        return Ok(turn);
    }
    drop(turn);
    let clock = budget.clock;
    let progress = request.window.progress.as_ref();
    if budget
        .run_before_deadline(async {
            tokio::select! {
                biased;
                () = watches.wait_until_idle() => {}
                () = sleep_window(&clock, progress, ROUTED_YIELD_POLL) => {}
            }
        })
        .await
        .is_none()
    {
        let last = std::mem::replace(
            last,
            Seen::waiting(Step::Attached, "the action waited its turn on the page"),
        );
        return Err(tracker.deadline_error(request, last, budget.spent()));
    }
    let Some(turn) = budget
        .run_before_deadline(
            request
                .owner
                .guard_turn_at(request.operation, request.arrival_epoch),
        )
        .await
    else {
        let last = std::mem::replace(
            last,
            Seen::waiting(Step::Attached, "the action waited its turn on the page"),
        );
        return Err(tracker.deadline_error(request, last, budget.spent()));
    };
    match turn {
        Ok(turn) => Ok(turn.counting(request.action.commands(request.human_input.is_some()))),
        Err(error) => Err(tracker.map_error(error, request, budget.spent())),
    }
}

/// Builds `target_unsupported` immediately when an action or typed getter
/// matched an element of the wrong kind (ADR 0085).
pub(super) fn target_unsupported(
    action: &'static str,
    accepts: String,
    found: String,
) -> CallError {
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

/// Timing context for a single `check.js` poll.
pub(super) struct CheckTiming<'a> {
    pub(super) clock: &'a Clock,
    pub(super) progress: Option<&'a Progress>,
    pub(super) remaining: Duration,
}

/// Runs one `check.js` check against `turn`, enforcing the grace timer once
/// `answered` is `true` so a hanging follow-up check preserves the last seen
/// waiting step.
pub(super) async fn check_once(
    turn: &mut Turn,
    argument: &CheckArgument<'_>,
    budget: &mut ActionBudget,
    timing: CheckTiming<'_>,
    answered: &mut bool,
) -> Result<CheckOutcome, CallError> {
    let CheckTiming {
        clock,
        progress,
        remaining,
    } = timing;
    let call = argument.call_stub();
    let check_result = if *answered {
        let grace = remaining.saturating_add(CHECK_GRACE);
        tokio::select! {
            biased;
            res = budget.track(turn.check::<_, GuardReply>(&GUARD_BUNDLE, call, argument)) => Some(res),
            () = sleep_window(clock, progress, grace) => None,
        }
    } else {
        Some(
            budget
                .track(turn.check::<_, GuardReply>(&GUARD_BUNDLE, call, argument))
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
    Uncertain(String),
    Settle(Box<crate::cdp::driver::GestureWatch>),
}

/// Clock and step deadline shared across focused and pointer dispatch helpers.
#[derive(Clone, Copy)]
struct ActionTiming<'a> {
    clock: &'a Clock,
    end: tokio::time::Instant,
}

/// Focused field properties observed when an input control is ready.
struct FocusedField<'a> {
    set_value: bool,
    password: bool,
    frame_url: &'a str,
    planned_strokes: Option<Vec<crate::human_input::Keystroke>>,
}

/// Flags controlling how [`perform_fill`] mutates a focused control.
#[derive(Clone, Copy)]
struct FillFlags {
    set_value: bool,
    password: bool,
}

/// Key sequence and hold delay for [`dispatch_press`].
struct PressDispatch<'a> {
    keys: &'a [keys::Key],
    events: &'a KeyPress,
    delay: Duration,
}

/// Target point, viewport dimensions, and force flag for [`perform_pointer`].
#[derive(Clone, Copy)]
struct PointerTarget {
    target: Point,
    viewport: Viewport,
    forced: bool,
}

/// Outcome of admitting and resolving a [`BoundSecret`] for a focused field.
enum SecretOutcome {
    Value(secrecy::SecretString),
    Pause(FocusedOutcome),
}

/// Admits and resolves `bound` on `frame_url`, returning either the resolved
/// secret value or an early [`FocusedOutcome::Done`] carrying a pending Human
/// pause when a `code_source` produced no code.
async fn resolve_bound_secret(
    page: &PageDriver,
    bound: &BoundSecret,
    frame_url: &str,
) -> Result<SecretOutcome, CallError> {
    bound.admit(page, frame_url)?;
    match bound.resolve(frame_url).await? {
        ResolvedSecret::Value(value) => Ok(SecretOutcome::Value(value)),
        ResolvedSecret::NeedsHumanPause(pending) => {
            Ok(SecretOutcome::Pause(FocusedOutcome::Done(Acted {
                password_filled: false,
                needs_human_pause: Some(pending),
                selected_values: Vec::new(),
            })))
        }
    }
}

/// Runs a ready `Fill`, `FillSecret`, `Clear`, `Press`, `PressSequentially`,
/// or `PressSequentiallySecret` action on a focused field.
async fn perform_focused(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    field: FocusedField<'_>,
    timing: ActionTiming<'_>,
    tracker: &mut DispatchTracker<'_>,
) -> Result<FocusedOutcome, CallError> {
    let FocusedField {
        set_value,
        password,
        frame_url,
        planned_strokes,
    } = field;
    let flags = FillFlags {
        set_value,
        password,
    };
    match &request.action {
        Action::Fill(value) => {
            perform_fill(
                turn,
                request,
                TypedText::Plain(value),
                flags,
                timing,
                tracker,
            )
            .await
        }
        Action::Clear => {
            perform_fill(turn, request, TypedText::Plain(""), flags, timing, tracker).await
        }
        Action::FillSecret(bound) => match resolve_bound_secret(page, bound, frame_url).await? {
            SecretOutcome::Value(value) => {
                let payload = TypedText::Secret {
                    placeholder: bound.placeholder(),
                    value: &value,
                };
                perform_fill(turn, request, payload, flags, timing, tracker).await
            }
            SecretOutcome::Pause(pause) => Ok(pause),
        },
        Action::Press {
            keys,
            events,
            delay,
        } => {
            let dispatch = PressDispatch {
                keys,
                events,
                delay: *delay,
            };
            dispatch_press(page, turn, request, dispatch, timing.clock, tracker).await
        }
        Action::PressSequentially { text, delay } => {
            type_sequentially(
                page,
                turn,
                request,
                TypedText::Plain(text),
                *delay,
                password,
                planned_strokes,
                (timing.clock, timing.end),
                tracker,
            )
            .await
        }
        Action::PressSequentiallySecret { bound, delay } => {
            match resolve_bound_secret(page, bound, frame_url).await? {
                SecretOutcome::Value(value) => {
                    let payload = TypedText::Secret {
                        placeholder: bound.placeholder(),
                        value: &value,
                    };
                    type_sequentially(
                        page,
                        turn,
                        request,
                        payload,
                        *delay,
                        password,
                        None,
                        (timing.clock, timing.end),
                        tracker,
                    )
                    .await
                }
                SecretOutcome::Pause(pause) => Ok(pause),
            }
        }
        _ => Err(mismatched(&"focused")),
    }
}

/// Text payload for `fill` or `press_sequentially`, keeping Secret
/// placeholders distinct from plain text so human-like typing never passes
/// resolved Secret values to the typing model (ADR 0092, #1022).
enum TypedText<'a> {
    Plain(&'a str),
    Secret {
        placeholder: &'a str,
        value: &'a secrecy::SecretString,
    },
}

impl<'a> TypedText<'a> {
    fn expose(&self) -> &'a str {
        match self {
            Self::Plain(text) => text,
            Self::Secret { value, .. } => value.expose_secret(),
        }
    }

    /// Safe human-readable representation for diagnostics and error messages:
    /// formats secrets as `%{placeholder}%` so resolved values never leak
    /// (ADR 0092, #1022).
    fn label(&self) -> std::borrow::Cow<'a, str> {
        match self {
            Self::Plain(text) => std::borrow::Cow::Borrowed(text),
            Self::Secret { placeholder, .. } => std::borrow::Cow::Owned(format!("%{placeholder}%")),
        }
    }
}

/// Dispatches a focused key press and runs its post-input epilogue under a
/// [`GestureWatch`] so any started cross-document navigation settles outside
/// `timeout.action` (#4783).
async fn dispatch_press(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    press: PressDispatch<'_>,
    clock: &Clock,
    tracker: &mut DispatchTracker<'_>,
) -> Result<FocusedOutcome, CallError> {
    let PressDispatch {
        keys,
        events,
        delay,
    } = press;
    request.sent.mark(request.operation).await?;
    tracker.mark_irrevocable();
    let mut watch = page.watch_gesture();
    let call = Call::Action {
        operation: request.operation,
    };
    Box::pin(watch.during(async {
        if delay.is_zero() {
            turn.press_keys(events).await
        } else {
            let cdp = CdpPage::of(page);
            cdp.keys_going((Press::Down, keys), turn.devices(), &call)
                .await?;
            clock.sleep(delay).await;
            let mut reversed = keys.to_vec();
            reversed.reverse();
            cdp.keys_going((Press::Up, &reversed), turn.devices(), &call)
                .await
        }
    }))
    .await?;
    if let Some(res) = Box::pin(watch.during_epilogue(settled(turn))).await {
        res?;
    }
    Ok(FocusedOutcome::Settle(Box::new(watch)))
}

/// Types `payload` character by character as trusted keyboard input with
/// optional per-key `delay`, or human-like split `keyDown`/`keyUp` dwell when
/// `stealth.human_input` is active and `delay` is zero. For Secret
/// placeholders, the typing model paces solely from the placeholder token and
/// never sees the resolved value (ADR 0092, #1022).
#[expect(
    clippy::too_many_arguments,
    reason = "sequential keyboard dispatch passes page, turn, request, payload, timing, and dispatch tracker"
)]
async fn type_sequentially(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    payload: TypedText<'_>,
    delay: Duration,
    password: bool,
    planned_strokes: Option<Vec<crate::human_input::Keystroke>>,
    timing: (&Clock, tokio::time::Instant),
    tracker: &mut DispatchTracker<'_>,
) -> Result<FocusedOutcome, CallError> {
    request.sent.mark(request.operation).await?;
    tracker.mark_irrevocable();
    if delay.is_zero()
        && !request.force
        && let Some(input) = &request.human_input
    {
        match payload {
            TypedText::Plain(text) => {
                if !text.is_empty() {
                    if let Some(strokes) = planned_strokes {
                        human::press_sequentially_planned(turn, strokes, timing).await?;
                    } else {
                        human::press_sequentially(turn, input, text, timing).await?;
                    }
                }
                return Ok(FocusedOutcome::Done(Acted {
                    password_filled: password,
                    needs_human_pause: None,
                    selected_values: Vec::new(),
                }));
            }
            TypedText::Secret { placeholder, value } => {
                if !value.expose_secret().is_empty() {
                    human::pace_placeholder(input, placeholder, timing).await;
                }
            }
        }
    }
    let text = payload.expose();
    let clock = timing.0;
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
            turn.insert_text(character.encode_utf8(&mut [0; 4])).await?;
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
                turn.insert_text(character.encode_utf8(&mut [0; 4])).await?;
            }
        }
    }
    Ok(FocusedOutcome::Done(Acted {
        password_filled: password,
        needs_human_pause: None,
        selected_values: Vec::new(),
    }))
}

/// Completes a focused fill; returns `Retry` only when setting a picked
/// control's value proved the element disconnected before mutation, and
/// `Uncertain` when its execution context vanished mid-`setValue` (#4783).
async fn perform_fill(
    turn: &mut Turn,
    request: &Request<'_>,
    payload: TypedText<'_>,
    flags: FillFlags,
    timing: ActionTiming<'_>,
    tracker: &mut DispatchTracker<'_>,
) -> Result<FocusedOutcome, CallError> {
    let FillFlags {
        set_value,
        password,
    } = flags;
    request.sent.mark(request.operation).await?;
    if set_value {
        tracker.mark_tentative();
        return match set_picked(turn, payload).await? {
            PickedOutcome::Set => Ok(FocusedOutcome::Done(Acted::default())),
            PickedOutcome::GoneBeforeMutation => Ok(FocusedOutcome::Retry),
            PickedOutcome::WorldGone => {
                tracker.mark_irrevocable();
                Ok(FocusedOutcome::Uncertain(
                    "the execution context disappeared before confirming whether the picked value was set"
                        .to_owned(),
                ))
            }
        };
    }
    tracker.mark_irrevocable();
    match (&request.human_input, payload) {
        (Some(input), TypedText::Plain(value)) if !value.is_empty() && !request.force => {
            human::fill(turn, input, value, (timing.clock, timing.end)).await?;
        }
        (Some(input), TypedText::Secret { placeholder, value })
            if !value.expose_secret().is_empty() && !request.force =>
        {
            human::pace_placeholder(input, placeholder, (timing.clock, timing.end)).await;
            fill(turn, value.expose_secret()).await?;
        }
        (_, payload) => fill(turn, payload.expose()).await?,
    }
    Ok(FocusedOutcome::Done(Acted {
        password_filled: password,
        needs_human_pause: None,
        selected_values: Vec::new(),
    }))
}

/// What a pointer action produced before settling any navigation it started.
enum PointerOutcome {
    Landed(Option<PendingSettle>),
    Suppressed(String),
    Uncertain(String),
}

/// Maps a resolved gesture outcome onto a [`PointerOutcome`], keeping `watch`
/// only when it landed and may have started a navigation.
fn pointer_outcome(
    (landed, mut pending_disarm): (DisarmOutcome, Option<PendingDisarm>),
    watch: GestureWatch,
    settle: bool,
) -> Result<PointerOutcome, CallError> {
    match resolve_landed(landed, &watch) {
        Ok(ResolvedOutcome::Landed) => Ok(PointerOutcome::Landed(settle.then(|| PendingSettle {
            watch: Box::new(watch),
            disarm: pending_disarm,
        }))),
        Ok(ResolvedOutcome::Suppressed(observed)) => Ok(PointerOutcome::Suppressed(observed)),
        Ok(ResolvedOutcome::Uncertain(observed)) => Ok(PointerOutcome::Uncertain(observed)),
        Err(error) => {
            if let Some(disarm) = pending_disarm.as_mut() {
                disarm.forget();
            }
            Err(error)
        }
    }
}

/// Runs a ready pointer action (`Click`, `ClickToEnqueue`, `Tap`, `Hover`,
/// `Check`, or `PressAndHold`) inside a navigation watch when it can navigate. Returns
/// `Landed(watch)` so the caller drops `turn` before settling any navigation
/// (ADR 0085), `Suppressed(observed)` when proved neutralized so the guard may
/// retry, or `Uncertain(observed)` when delivery cannot be ruled out (#4783).
#[expect(
    clippy::too_many_lines,
    reason = "dispatches all guarded pointer action variants (Click, ClickToEnqueue, Check, Tap, Hover, PressAndHold) inside navigation watch"
)]
async fn perform_pointer(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    pointer: PointerTarget,
    timing: ActionTiming<'_>,
    tracker: &mut DispatchTracker<'_>,
) -> Result<PointerOutcome, CallError> {
    let PointerTarget {
        target,
        viewport,
        forced,
    } = pointer;
    let call = Call::Action {
        operation: request.operation,
    };
    let mark_pointer_dispatch = |tracker: &mut DispatchTracker<'_>| {
        if forced {
            tracker.mark_irrevocable();
        } else {
            tracker.mark_tentative();
        }
    };
    match &request.action {
        Action::Click(opts) => {
            request.sent.mark(request.operation).await?;
            mark_pointer_dispatch(tracker);
            let mut watch = page.watch_gesture();
            let single_left = opts.button == MouseButton::Left && opts.click_count == 1;
            if single_left
                && !forced
                && let Some(input) = &request.human_input
            {
                if opts.delay.is_zero() {
                    let clicked =
                        human::click(turn, input, (target, viewport), (timing.clock, timing.end));
                    Box::pin(watch.during(clicked)).await?;
                } else {
                    let held = human::press_and_hold(
                        turn,
                        Some(input),
                        human::HoldSpec {
                            target,
                            viewport,
                            hold: opts.delay,
                        },
                        human::PaceDeadline {
                            clock: timing.clock,
                            end: timing.end,
                        },
                    );
                    Box::pin(watch.during(held)).await?;
                }
            } else {
                let clicked =
                    dispatch_click(page, turn, (target.x, target.y), *opts, timing.clock, &call);
                Box::pin(watch.during(clicked)).await?;
            }
            let outcome = finish_pointer(page, &mut watch, turn, forced).await?;
            pointer_outcome(outcome, watch, true)
        }
        Action::Check(_) | Action::ClickToEnqueue => {
            request.sent.mark(request.operation).await?;
            mark_pointer_dispatch(tracker);
            let mut watch = page.watch_gesture();
            let clicked = dispatch_click(
                page,
                turn,
                (target.x, target.y),
                ClickOptions::default(),
                timing.clock,
                &call,
            );
            Box::pin(watch.during(clicked)).await?;
            let outcome = finish_pointer(page, &mut watch, turn, forced).await?;
            pointer_outcome(outcome, watch, true)
        }
        Action::Tap => {
            let contact = if !forced && let Some(input) = &request.human_input {
                input
                    .touch_contact()
                    .await
                    .map(|c| crate::cdp::TouchContact {
                        radius_x: c.radius_x,
                        radius_y: c.radius_y,
                        force: c.force,
                    })
            } else {
                None
            };
            request.sent.mark(request.operation).await?;
            mark_pointer_dispatch(tracker);
            let mut watch = page.watch_gesture();
            let cdp = CdpPage::of(page);
            let tapped =
                cdp.touch_tap_with_contact((target.x, target.y), contact, turn.devices(), &call);
            Box::pin(watch.during(tapped)).await?;
            let outcome = finish_pointer(page, &mut watch, turn, forced).await?;
            pointer_outcome(outcome, watch, true)
        }
        Action::Hover => {
            request.sent.mark(request.operation).await?;
            mark_pointer_dispatch(tracker);
            let mut watch = page.watch_gesture();
            let cdp = CdpPage::of(page);
            let hovered = cdp.mouse_move(
                MouseMove {
                    to: (target.x, target.y),
                    steps: 1,
                },
                turn.devices(),
                &call,
            );
            Box::pin(watch.during(hovered)).await?;
            let outcome = finish_pointer(page, &mut watch, turn, forced).await?;
            pointer_outcome(outcome, watch, false)
        }
        Action::PressAndHold(hold) => {
            request.sent.mark(request.operation).await?;
            mark_pointer_dispatch(tracker);
            let mut watch = page.watch_gesture();
            let action = human::press_and_hold(
                turn,
                request.human_input.as_ref(),
                human::HoldSpec {
                    target,
                    viewport,
                    hold: *hold,
                },
                human::PaceDeadline {
                    clock: timing.clock,
                    end: timing.end,
                },
            );
            Box::pin(watch.during(action)).await?;
            let outcome = finish_pointer(page, &mut watch, turn, forced).await?;
            pointer_outcome(outcome, watch, true)
        }
        _ => Err(mismatched(&"armed")),
    }
}

/// Runs the post-input epilogue (`settled` for forced gestures, `landed` for
/// guarded gestures) under [`GestureWatch::during_epilogue`], yielding early
/// with [`DisarmOutcome::Missing`] plus a [`PendingDisarm`] handle if a
/// requested cross-document navigation has already started and Chromium is
/// holding renderer commands (#4783).
async fn finish_pointer(
    page: &PageDriver,
    watch: &mut GestureWatch,
    turn: &mut Turn,
    forced: bool,
) -> Result<(DisarmOutcome, Option<PendingDisarm>), CallError> {
    if forced {
        if let Some(res) = Box::pin(watch.during_epilogue(settled(turn))).await {
            res?;
        }
        Ok((DisarmOutcome::Landed, None))
    } else {
        match Box::pin(watch.during_epilogue(landed(turn))).await {
            Some(res) => Ok((res?, None)),
            None => Ok((
                DisarmOutcome::Missing,
                turn.active_guard_target()
                    .map(|target| PendingDisarm::new(page.clone(), target)),
            )),
        }
    }
}

/// Dispatches a pointer click with `opts` at `(x, y)`.
async fn dispatch_click(
    page: &PageDriver,
    turn: &mut Turn,
    (x, y): (f64, f64),
    opts: ClickOptions,
    clock: &Clock,
    call: &Call,
) -> Result<(), CallError> {
    if opts.button == MouseButton::Left && opts.click_count == 1 && opts.delay.is_zero() {
        turn.pointer_click(x, y).await?;
    } else if opts.delay.is_zero() {
        CdpPage::of(page)
            .mouse_click(
                MouseClick {
                    to: (x, y),
                    button: opts.button,
                    click_count: opts.click_count,
                },
                turn.devices(),
                call,
            )
            .await?;
    } else {
        let cdp = CdpPage::of(page);
        cdp.mouse_move(
            MouseMove {
                to: (x, y),
                steps: 1,
            },
            turn.devices(),
            call,
        )
        .await?;
        for count in 1..=opts.click_count {
            if count > 1 {
                clock.sleep(opts.delay).await;
            }
            cdp.mouse_button(
                MouseButtonAction {
                    press: Press::Down,
                    button: opts.button,
                    click_count: count,
                },
                turn.devices(),
                call,
            )
            .await?;
            clock.sleep(opts.delay).await;
            cdp.mouse_button(
                MouseButtonAction {
                    press: Press::Up,
                    button: opts.button,
                    click_count: count,
                },
                turn.devices(),
                call,
            )
            .await?;
        }
    }
    Ok(())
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

/// Whether the click just sent at a ready [`Element`] landed on it, was proved
/// suppressed before reaching the page, or ended uncertain: a frame gone with
/// the click means it dismissed/navigated, while a missing or uncertain
/// witness prevents automatic retries (#4783).
pub(crate) async fn landed_on(page: &PageDriver, element: &Element<'_>) -> ElementLanded {
    let bundle = match element_bundle(page, element).await {
        Ok(bundle) => bundle,
        Err(Unanswered::WorldGone) => return ElementLanded::Landed,
        Err(Unanswered::Failed(_)) => return ElementLanded::Uncertain,
    };
    match page
        .call_handle_no_args_in_typed::<DisarmOutcome>(element.session, &bundle, CALL_DISARM, false)
        .await
    {
        Ok(Some(DisarmOutcome::Landed)) => ElementLanded::Landed,
        Ok(Some(DisarmOutcome::Suppressed { .. })) => ElementLanded::Suppressed,
        Err(Unanswered::WorldGone) => {
            page.worlds()
                .forget_guard(&element.session.0, element.frame, element.context);
            ElementLanded::Landed
        }
        Ok(Some(DisarmOutcome::Uncertain { .. } | DisarmOutcome::Missing) | None)
        | Err(Unanswered::Failed(_)) => ElementLanded::Uncertain,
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

/// Where the gesture just sent landed; a gone execution context maps to
/// [`DisarmOutcome::Missing`] so the caller resolves it against navigation/crash
/// signals (#4783).
async fn landed(turn: &mut Turn) -> Result<DisarmOutcome, CallError> {
    match turn
        .call_guard_no_args::<DisarmOutcome>(&GUARD_BUNDLE, CALL_DISARM, false)
        .await
    {
        Ok(Some(landed)) => Ok(landed),
        Ok(None) => Err(no_value()),
        Err(Unanswered::WorldGone) => Ok(DisarmOutcome::Missing),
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

/// Outcome of `set_value.js` on a picked input (`<input type="date">`,
/// `color`, `range`, etc.), distinguishing pre-mutation disconnection from a
/// vanished execution context that may follow `input`/`change` (#4783).
enum PickedOutcome {
    Set,
    GoneBeforeMutation,
    WorldGone,
}

/// Sets `payload` on the input the check made ready, as a person picks it,
/// firing `input` and `change`.
///
/// # Errors
///
/// `invalid_params` for a value the input does not take, which keeps its
/// own (redacting Secret payloads as `%{placeholder}%`, ADR 0092).
async fn set_picked(turn: &mut Turn, payload: TypedText<'_>) -> Result<PickedOutcome, CallError> {
    let value = payload.expose();
    let answer = match turn
        .call_guard::<_, ValueSet>(&GUARD_BUNDLE, CALL_SET_VALUE, &value, false)
        .await
    {
        Ok(Some(answer)) => answer,
        Ok(None) => return Err(no_value()),
        Err(Unanswered::WorldGone) => return Ok(PickedOutcome::WorldGone),
        Err(Unanswered::Failed(error)) => return Err(error),
    };
    match answer {
        ValueSet { set: true, .. } => Ok(PickedOutcome::Set),
        ValueSet { gone: true, .. } => Ok(PickedOutcome::GoneBeforeMutation),
        ValueSet { .. } => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "`{}` is not a value the input takes, so it keeps its own",
                payload.label()
            ),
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
#[expect(
    clippy::too_many_lines,
    reason = "deadline wait loop with main-frame pre-sync and isolated closed-shadow/child-frame fallback"
)]
pub(crate) async fn wait(
    page: &PageDriver,
    wait: Wait<'_>,
    clock: &Clock,
) -> Result<Waited, CallError> {
    locator::validate(wait.locator)?;
    let (step, bounds) = match wait.awaited {
        Awaited::State(state) => (Step::waiting_for(state), (None, None)),
        Awaited::Count(count) => (Step::Count, (count.min, count.max)),
    };
    if !wait.locator.frames.is_empty() {
        return Box::pin(frames::wait(
            page,
            &wait,
            step,
            check::WaitBounds::new(bounds.0, bounds.1),
            clock,
        ))
        .await;
    }
    let mut budget = wait
        .window
        .as_ref()
        .map(|w| ActionBudget::new(*clock, w.left(), w.progress.as_ref()));
    let mut last = Seen::Waiting {
        step,
        observed: "the page was not checked yet".to_owned(),
        matches: Vec::new(),
    };
    // One ask of the Page's owner grants every check of the wait.
    let cdp = CdpPage::of(page);
    let reads = wait.owner.reads().await?;
    let checking = reads.counting(Row::ActionCheckCommands);
    let query =
        check::LocatorQueryRef::new(wait.locator.selector, wait.locator.by, wait.locator.steps);
    let wait_bounds = check::WaitBounds::new(bounds.0, bounds.1);
    let sync_closed = !locator::is_pure_xpath(wait.locator);
    let mut isolated_probed = false;
    let mut answered = false;
    loop {
        if budget.as_mut().is_some_and(|b| b.remaining().is_zero()) {
            return Err(wait_deadline_error(&wait, last));
        }
        // Spec #4662: keep `Step::Attached` lazy on unprobed normal documents
        // (`benches/session.rs` runs `wait_for("body", "attached")` inside `C2`
        // on all 28 non-closed-shadow cells); sync eagerly under `SyncMode::Cached`
        // for `Visible`/`Hidden`/`Detached`/`Count` (0 extra commands once cached)
        // and whenever closed roots are known or dirtied.
        let eager_sync = !matches!(step, Step::Attached);
        let (pre_ctx, pre_sync) = if sync_closed
            && (eager_sync
                || cdp.main_closed_roots_cached_present()
                || cdp.main_closed_roots_dirty())
        {
            let Some(res) = run_with_budget(
                &mut budget,
                sync_main_closed_roots_for_reads(&cdp, &reads, wait.operation),
            )
            .await
            else {
                return Err(wait_deadline_error(&wait, last));
            };
            res?
        } else {
            (None, SyncResult::unprobed(cdp.closed_shadow_epoch(None)))
        };
        let remaining = budget.as_mut().map(ActionBudget::remaining);
        if remaining.is_some_and(|r| r.is_zero()) {
            return Err(wait_deadline_error(&wait, last));
        }
        let cached_none = cdp.main_closed_roots_cached_none();
        let base_slice = slice_with_probe_headroom(
            remaining.unwrap_or(SLICE),
            SLICE,
            sync_closed && cached_none,
            !isolated_probed,
        );
        let slice = wait_poll_slice(remaining, base_slice, answered);
        let fast_miss = !isolated_probed
            && sync_closed
            && !cached_none
            && matches!(step, Step::Attached | Step::Visible | Step::Enabled);
        let argument = check::wait_argument(
            query,
            step.as_str(),
            wait_bounds,
            slice,
            wait.test_id_attribute,
        )
        .with_fast_miss(fast_miss);
        // Each wait check invokes the guard bundle kept once per document in
        // the guard's isolated world, sending no script source (ADR 0140's C3,
        // #1893, C3-2).
        let Some(checked_res) = run_with_budget(
            &mut budget,
            checking.call_guard_with_bundle::<_, GuardReply>(
                &GUARD_BUNDLE,
                CALL_CHECK,
                &argument,
                wait.operation,
            ),
        )
        .await
        else {
            return Err(wait_deadline_error(&wait, last));
        };
        let Some((reply, active_ctx, _)) = checked_res? else {
            // The document went, or is not yet: checked again in the next.
            if run_with_budget(&mut budget, clock.sleep(slice.min(RECHECK)))
                .await
                .is_none()
            {
                return Err(wait_deadline_error(&wait, last));
            }
            continue;
        };
        answered = true;
        let ctx_changed = pre_ctx.is_some_and(|ctx| active_ctx != ctx);
        let mutated_since =
            ctx_changed || reply.mutated_since_sync(pre_sync, cdp.closed_shadow_epoch(None));
        let mut seen = reply.seen;
        if reply.dom_mutated && (!sync_closed || matches!(seen, Seen::Invalid { .. })) {
            cdp.invalidate_closed_shadow_roots(None);
        }
        let needs_full_probe = matches!(
            seen,
            Seen::Waiting {
                step: Step::Attached | Step::Count,
                ..
            }
        ) || (matches!(seen, Seen::Ready { .. })
            && matches!(step, Step::Hidden | Step::Detached | Step::Count));
        let mutated_recheck = sync_closed && mutated_since && !matches!(seen, Seen::Invalid { .. });
        if needs_full_probe || mutated_recheck {
            if mutated_since && sync_closed {
                cdp.note_dom_mutation(None);
            }
            if needs_full_probe {
                isolated_probed = true;
            }
            let Some(isolated) = run_with_budget(
                &mut budget,
                Box::pin(probe_isolated_wait(
                    page,
                    &reads,
                    &wait,
                    step,
                    wait_bounds,
                    &seen,
                    WaitProbeConfig {
                        sync_mode: SyncMode::AfterMiss,
                        main_already_probed: pre_sync.probed() && !mutated_since,
                        dom_mutated: mutated_since,
                        main_only: !needs_full_probe,
                    },
                )),
            )
            .await
            else {
                return Err(wait_deadline_error(&wait, timeout_seen(last, seen)));
            };
            match isolated? {
                IsolatedWaitOutcome::Seen(isolated) => seen = isolated,
                IsolatedWaitOutcome::Unchanged => {}
                IsolatedWaitOutcome::Retry => {
                    if matches!(seen, Seen::Waiting { .. }) {
                        last = seen;
                    }
                    let rem = budget.as_mut().map(ActionBudget::remaining);
                    if rem.is_some_and(|r| r.is_zero()) {
                        return Err(wait_deadline_error(&wait, last));
                    }
                    let pause = rem.map_or(RECHECK, |r| r.min(RECHECK));
                    let wait_progress = wait.window.as_ref().and_then(|w| w.progress.as_ref());
                    if run_with_budget(&mut budget, sleep_window(clock, wait_progress, pause))
                        .await
                        .is_none()
                    {
                        return Err(wait_deadline_error(&wait, last));
                    }
                    continue;
                }
            }
        }
        match finish_wait_seen(wait.awaited, seen)? {
            std::ops::ControlFlow::Break(waited) => return Ok(waited),
            std::ops::ControlFlow::Continue(waiting) => last = waiting,
        }
    }
}

pub(super) async fn run_with_budget<F: Future>(
    budget: &mut Option<ActionBudget>,
    future: F,
) -> Option<F::Output> {
    match budget.as_mut() {
        Some(budget) => budget.run_before_deadline(future).await,
        None => Some(future.await),
    }
}

fn finish_wait_seen(
    awaited: Awaited,
    seen: Seen,
) -> Result<std::ops::ControlFlow<Waited, Seen>, CallError> {
    match seen {
        Seen::Ready { count } => match (awaited, count) {
            (Awaited::State(_), _) => Ok(std::ops::ControlFlow::Break(Waited::State)),
            (Awaited::Count(_), Some(count)) => {
                Ok(std::ops::ControlFlow::Break(Waited::Count(count)))
            }
            (Awaited::Count(_), None) => Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "the guard's script answered ready to a count wait, with no count",
            )),
        },
        seen @ (Seen::Armed { .. }
        | Seen::Scroll { .. }
        | Seen::Focused { .. }
        | Seen::Scrolled
        | Seen::Done
        | Seen::FileInputReady
        | Seen::Selected { .. }
        | Seen::Unsupported { .. }
        | Seen::Answer { .. }
        | Seen::Count { .. }
        | Seen::Captured { .. }
        | Seen::CapturedAll { .. }
        | Seen::Handler { .. }) => Err(mismatched(&seen)),
        Seen::Invalid { selector, message } => {
            Err(locator::unparsed(selector.as_deref(), &message))
        }
        waiting @ Seen::Waiting { .. } => Ok(std::ops::ControlFlow::Continue(waiting)),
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
) -> Result<(Option<i64>, SyncResult), CallError> {
    if let Some((main_ctx, _)) = reads
        .ensure_main_guard_bundle(&GUARD_BUNDLE, operation)
        .await?
    {
        return Ok((
            Some(main_ctx),
            cdp.sync_main_closed_shadow_roots_result(main_ctx, SyncMode::Cached)
                .await,
        ));
    }
    Ok((
        None,
        SyncResult::failed(cdp.closed_shadow_epoch(None), true),
    ))
}

async fn check_now(
    owner: &PageOwner,
    operation: &'static str,
    locator: LocatorRef<'_>,
    action: &str,
    test_id_attribute: &str,
) -> Result<Option<Seen>, CallError> {
    let argument = check::wait_argument(
        check::LocatorQueryRef {
            selector: locator.selector,
            by: locator.by,
            steps: locator.steps,
        },
        action,
        check::WaitBounds::default(),
        Duration::ZERO,
        test_id_attribute,
    );
    let reads = owner.reads().await?;
    let cdp = reads.cdp();
    let sync_closed = !locator::is_pure_xpath(locator);
    let (pre_ctx, sync) = if sync_closed {
        sync_main_closed_roots_for_reads(cdp, &reads, operation).await?
    } else {
        (None, SyncResult::unprobed(cdp.closed_shadow_epoch(None)))
    };
    let Some((reply, active_ctx, _)) = reads
        .call_guard_with_bundle::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &argument, operation)
        .await?
    else {
        return Ok(None);
    };
    let ctx_changed = pre_ctx.is_some_and(|ctx| active_ctx != ctx);
    let mutated_since =
        ctx_changed || reply.mutated_since_sync(sync, cdp.closed_shadow_epoch(None));
    let mut seen = reply.seen;
    if reply.dom_mutated && (!sync_closed || matches!(seen, Seen::Invalid { .. })) {
        cdp.invalidate_closed_shadow_roots(None);
    }
    if sync_closed && mutated_since && !matches!(seen, Seen::Invalid { .. }) {
        cdp.note_dom_mutation(None);
        let recheck_sync = cdp
            .sync_main_closed_shadow_roots_result(active_ctx, SyncMode::AfterMiss)
            .await;
        if recheck_sync.failed_sync() {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("closed shadow-root synchronization failed during `{operation}`"),
            ));
        }
        if recheck_sync.present() {
            let Some(rechecked) = reads
                .call_guard::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &argument, operation)
                .await?
            else {
                return Ok(None);
            };
            seen = rechecked.seen;
        }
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
    owner: &PageOwner,
    operation: &'static str,
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    form: Form,
    question: Question,
) -> Result<bool, CallError> {
    locator::validate(locator)?;
    if !locator.frames.is_empty() {
        return Box::pin(frames::ask(
            owner,
            operation,
            locator,
            test_id_attribute,
            form,
            question,
        ))
        .await;
    }
    let Some(seen) = check_now(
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
    interpret_answer(seen, form, locator)
}

/// Converts a guard question check outcome (`is_visible` / `is_hidden`) into
/// its boolean answer or immediate protocol error.
pub(super) fn interpret_answer(
    seen: Seen,
    form: Form,
    locator: LocatorRef<'_>,
) -> Result<bool, CallError> {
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
    owner: &PageOwner,
    operation: &'static str,
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
) -> Result<u64, CallError> {
    locator::validate(locator)?;
    if !locator.frames.is_empty() {
        return frames::count(owner, operation, locator, test_id_attribute).await;
    }
    let Some(seen) = check_now(owner, operation, locator, "count_now", test_id_attribute).await?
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

/// Shared setup state for main-frame and frame-scoped `locator.evaluate`
/// capture loops.
pub(in crate::guard) struct CaptureSetup<'a> {
    pub(in crate::guard) budget: ActionBudget,
    pub(in crate::guard) progress: Option<Progress>,
    pub(in crate::guard) last: Seen,
    pub(in crate::guard) cdp: CdpPage,
    pub(in crate::guard) reads: Reads,
    pub(in crate::guard) sync_closed: bool,
    pub(in crate::guard) query: check::LocatorQueryRef<'a>,
}

impl<'a> CaptureSetup<'a> {
    pub(in crate::guard) async fn start(
        page: &PageDriver,
        request: &CaptureRequest<'a>,
        clock: &Clock,
        initial_observed: &str,
    ) -> Result<Self, CallError> {
        let left = request.window.left();
        let progress = request.window.progress.clone();
        let budget = ActionBudget::new(*clock, left, progress.as_ref());
        let last = Seen::Waiting {
            step: Step::Attached,
            observed: initial_observed.to_owned(),
            matches: Vec::new(),
        };
        let cdp = CdpPage::of(page);
        let reads = request.owner.reads().await?;
        let sync_closed = !locator::is_pure_xpath(request.locator);
        let query = check::LocatorQueryRef::new(
            request.locator.selector,
            request.locator.by,
            request.locator.steps,
        );
        Ok(Self {
            budget,
            progress,
            last,
            cdp,
            reads,
            sync_closed,
            query,
        })
    }
}

pub(in crate::guard) fn capture_deadline_err(
    request: &CaptureRequest<'_>,
    seen: Seen,
    spent: Duration,
) -> CallError {
    at_deadline(
        Asked {
            locator: request.locator,
            form: request.form,
            limit: request.window.limit.clone(),
        },
        seen,
        spent + request.window.spent,
    )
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
///
/// # Cancel safety
///
/// Dropping the future stops polling; any captured `evalTargets` handle
/// expires automatically via its bounded TTL timer in `check.js`.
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
    if !request.locator.frames.is_empty() {
        return frames::capture_for_evaluate(page, request, clock).await;
    }
    let CaptureSetup {
        mut budget,
        progress,
        mut last,
        cdp,
        reads,
        sync_closed,
        query,
    } = CaptureSetup::start(page, request, clock, "the page was not checked yet").await?;

    let mut probed_isolated = false;

    loop {
        let remaining = budget.remaining();
        if remaining.is_zero() {
            return Err(capture_deadline_err(request, last, budget.spent()));
        }
        let Some(main_bundle) = budget
            .run_before_deadline(reads.ensure_main_guard_bundle(&GUARD_BUNDLE, request.operation))
            .await
        else {
            return Err(capture_deadline_err(request, last, budget.spent()));
        };
        let Some((main_ctx, _)) = main_bundle? else {
            if budget
                .run_before_deadline(clock.sleep(remaining.min(SLICE).min(RECHECK)))
                .await
                .is_none()
            {
                return Err(capture_deadline_err(request, last, budget.spent()));
            }
            continue;
        };
        let sync = if sync_closed {
            let Some(sync) = budget
                .run_before_deadline(cdp.sync_main_closed_shadow_roots_result(
                    main_ctx,
                    SyncMode::from_probed(probed_isolated),
                ))
                .await
            else {
                return Err(capture_deadline_err(request, last, budget.spent()));
            };
            sync
        } else {
            SyncResult::unprobed(cdp.closed_shadow_epoch(None))
        };
        let cached_none = cdp.main_closed_roots_cached_none();
        let slice = slice_with_probe_headroom(
            remaining,
            SLICE,
            sync_closed && cached_none,
            !probed_isolated,
        );
        let fast_miss = !probed_isolated && sync_closed && !sync.probed() && !cached_none;
        let argument = check::wait_argument(
            query,
            "capture",
            check::WaitBounds::default(),
            slice,
            request.test_id_attribute,
        )
        .with_fast_miss(fast_miss);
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
            return Err(capture_deadline_err(request, last, budget.spent()));
        };
        let Some((reply, mut active_ctx, mut active_bundle)) = checked? else {
            if budget
                .run_before_deadline(clock.sleep(slice.min(RECHECK)))
                .await
                .is_none()
            {
                return Err(capture_deadline_err(request, last, budget.spent()));
            }
            continue;
        };
        let ctx_changed = active_ctx != main_ctx;
        let mutated_since =
            ctx_changed || reply.mutated_since_sync(sync, cdp.closed_shadow_epoch(None));
        let mut seen = reply.seen;
        if reply.dom_mutated && (!sync_closed || matches!(seen, Seen::Invalid { .. })) {
            cdp.invalidate_closed_shadow_roots(None);
        }

        let missing = matches!(
            seen,
            Seen::Waiting {
                step: Step::Attached,
                ..
            }
        );
        let mutated_recheck = mutated_since && sync_closed && !matches!(seen, Seen::Invalid { .. });
        if missing || mutated_recheck {
            if mutated_since && sync_closed {
                cdp.note_dom_mutation(None);
            }
            if missing {
                probed_isolated = true;
            }
            let probe_arg = check::wait_argument(
                query,
                "capture",
                check::WaitBounds::default(),
                Duration::ZERO,
                request.test_id_attribute,
            );
            if sync_closed && (!sync.probed() || mutated_since) {
                let Some(forced_sync) = budget
                    .run_before_deadline(
                        cdp.sync_main_closed_shadow_roots_result(active_ctx, SyncMode::AfterMiss),
                    )
                    .await
                else {
                    drop_captured_handle(&cdp, None, &active_bundle, &seen).await;
                    return Err(capture_deadline_err(
                        request,
                        timeout_seen(last, seen),
                        budget.spent(),
                    ));
                };
                if forced_sync.failed_sync() {
                    drop_captured_handle(&cdp, None, &active_bundle, &seen).await;
                    if mutated_since || matches!(seen, Seen::Captured { .. }) {
                        if matches!(seen, Seen::Waiting { .. }) {
                            last = seen;
                        }
                        if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                            return Err(capture_deadline_err(request, last, budget.spent()));
                        }
                        continue;
                    }
                } else if forced_sync.present() {
                    drop_captured_handle(&cdp, None, &active_bundle, &seen).await;
                    let Some(rechecked) = budget
                        .run_before_deadline(reads.call_guard_with_bundle::<_, GuardReply>(
                            &GUARD_BUNDLE,
                            CALL_CHECK,
                            &probe_arg,
                            request.operation,
                        ))
                        .await
                    else {
                        return Err(capture_deadline_err(
                            request,
                            timeout_seen(last, seen),
                            budget.spent(),
                        ));
                    };
                    if let Some((rechecked_reply, next_ctx, next_bundle)) = rechecked? {
                        active_ctx = next_ctx;
                        active_bundle = next_bundle;
                        if matches!(rechecked_reply.seen, Seen::Captured { .. })
                            && rechecked_reply
                                .mutated_since_sync(forced_sync, cdp.closed_shadow_epoch(None))
                        {
                            drop_captured_handle(&cdp, None, &active_bundle, &rechecked_reply.seen)
                                .await;
                            cdp.note_dom_mutation(None);
                            last = Seen::waiting(
                                Step::Stable,
                                "DOM mutated during closed-root verification",
                            );
                            if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                                return Err(capture_deadline_err(request, last, budget.spent()));
                            }
                            continue;
                        }
                        seen = rechecked_reply.seen;
                    } else {
                        if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                            return Err(capture_deadline_err(request, last, budget.spent()));
                        }
                        continue;
                    }
                }
            }

            if matches!(
                seen,
                Seen::Waiting {
                    step: Step::Attached,
                    ..
                }
            ) {
                let Some(child_capture) = budget
                    .run_before_deadline(probe_isolated_capture(
                        page,
                        &cdp,
                        &probe_arg,
                        sync_closed,
                        SyncMode::AfterMiss,
                    ))
                    .await
                else {
                    return Err(capture_deadline_err(
                        request,
                        timeout_seen(last, seen),
                        budget.spent(),
                    ));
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
    sync_mode: SyncMode,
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
        let child_sync = if sync_closed {
            let synced = cdp
                .sync_frame_closed_shadow_roots(&child.session, &child.frame_id, ctx, sync_mode)
                .await;
            if synced.failed_sync() {
                continue;
            }
            synced
        } else {
            SyncResult::unprobed(cdp.closed_shadow_epoch(Some(&child.session)))
        };
        let child_reply = match page
            .call_handle_in_typed::<_, GuardReply>(
                &child.session,
                &bundle,
                CALL_CHECK,
                probe_arg,
                true,
            )
            .await
        {
            Ok(Some(reply)) => reply,
            Ok(None) | Err(Unanswered::Failed(_)) => continue,
            Err(Unanswered::WorldGone) => {
                cdp.forget_guard_world_on((&child.session, &child.frame_id), ctx);
                continue;
            }
        };
        if child_reply.dom_mutated
            && (!sync_closed || matches!(child_reply.seen, Seen::Invalid { .. }))
        {
            cdp.invalidate_closed_shadow_roots(Some(&child.session));
        } else if sync_closed
            && child_reply
                .mutated_since_sync(child_sync, cdp.closed_shadow_epoch(Some(&child.session)))
        {
            drop_captured_handle(cdp, Some(&child.session), &bundle, &child_reply.seen).await;
            cdp.note_dom_mutation(Some(&child.session));
            continue;
        }
        match child_reply.seen {
            Seen::Captured { eval_handle } => {
                return Some(IsolatedCapture::Captured(CapturedElement {
                    target: Some(child.session),
                    frame: child.frame_id,
                    guard_context: ctx,
                    guard_bundle: bundle,
                    eval_handle,
                }));
            }
            invalid @ Seen::Invalid { .. } => return Some(IsolatedCapture::Seen(invalid)),
            waiting @ Seen::Waiting { step, .. }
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

async fn drop_captured_all_main(cdp: &CdpPage, bundle: &str, seen: &Seen) {
    if let Seen::CapturedAll { eval_handle, count } = seen
        && *count > 0
    {
        let _ = cdp
            .call_on_handle::<_, serde::de::IgnoredAny>(
                bundle,
                CALL_DROP_EVAL_TARGET,
                eval_handle,
                false,
            )
            .await;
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
///
/// # Cancel safety
///
/// Dropping the future stops capture; any captured `evalTargets` handle
/// expires automatically via its bounded TTL timer in `check.js`.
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
    let sync_closed = !locator::is_pure_xpath(locator);
    let sync = if sync_closed {
        cdp.sync_main_closed_shadow_roots_result(main_ctx, SyncMode::Cached)
            .await
    } else {
        SyncResult::unprobed(cdp.closed_shadow_epoch(None))
    };
    let argument = check::wait_argument(
        check::LocatorQueryRef {
            selector: locator.selector,
            by: locator.by,
            steps: locator.steps,
        },
        "collect_eval",
        check::WaitBounds::default(),
        Duration::ZERO,
        test_id_attribute,
    );
    let Some((mut reply, mut active_ctx, mut active_bundle)) = reads
        .call_guard_with_bundle::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &argument, operation)
        .await?
    else {
        return Ok(None);
    };
    if reply.dom_mutated && (!sync_closed || matches!(reply.seen, Seen::Invalid { .. })) {
        cdp.invalidate_closed_shadow_roots(None);
    }
    let ctx_changed = active_ctx != main_ctx;
    if sync_closed
        && !matches!(reply.seen, Seen::Invalid { .. })
        && (ctx_changed || reply.mutated_since_sync(sync, cdp.closed_shadow_epoch(None)))
    {
        cdp.note_dom_mutation(None);
        let recheck = cdp
            .sync_main_closed_shadow_roots_result(active_ctx, SyncMode::AfterMiss)
            .await;
        if recheck.failed_sync() {
            drop_captured_all_main(&cdp, &active_bundle, &reply.seen).await;
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("closed shadow-root synchronization failed during `{operation}`"),
            ));
        }
        if recheck.present() {
            drop_captured_all_main(&cdp, &active_bundle, &reply.seen).await;
            let Some((rechecked, next_ctx, next_bundle)) = reads
                .call_guard_with_bundle::<_, GuardReply>(
                    &GUARD_BUNDLE,
                    CALL_CHECK,
                    &argument,
                    operation,
                )
                .await?
            else {
                return Ok(None);
            };
            reply = rechecked;
            active_ctx = next_ctx;
            active_bundle = next_bundle;
        }
    }
    match reply.seen {
        Seen::CapturedAll { eval_handle, count } => Ok(Some(CapturedAll {
            target: None,
            frame: String::new(),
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

fn render_target_matches(
    form: Form,
    locator: LocatorRef<'_>,
    matches: Vec<String>,
) -> (String, Vec<TargetMatch>, String) {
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
    (target, matches, listed)
}

pub(crate) fn target_not_unique_now(
    form: Form,
    locator: LocatorRef<'_>,
    matches: Vec<String>,
) -> CallError {
    let (target, matches, listed) = render_target_matches(form, locator, matches);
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

/// Target frame session, frame ID, and execution context for
/// [`call_child_frame_action`].
struct ChildFrameContext<'a> {
    session: &'a TargetSession,
    frame_id: &'a str,
    ctx: ExecutionContextId,
}

/// Child frame identity and ancestor chain for [`probe_child_frame_action`].
struct ChildFrameTarget<'a> {
    session: TargetSession,
    frame_id: String,
    owner_chain: &'a [(TargetSession, String)],
}

/// Shadow-sync mode and mutation flag for [`probe_child_frame_action`].
#[derive(Clone, Copy)]
struct ChildProbeMode {
    sync_mode: SyncMode,
    sync_closed: bool,
    mutates_in_check: bool,
}

/// Slice budget and shadow-sync mode for [`probe_isolated_action`].
#[derive(Clone, Copy)]
struct IsolatedProbeConfig {
    slice: Duration,
    sync_mode: SyncMode,
    main_already_probed: bool,
    main_only: bool,
}

/// Shadow-sync configuration for [`probe_isolated_wait`].
#[derive(Clone, Copy)]
struct WaitProbeConfig {
    sync_mode: SyncMode,
    main_already_probed: bool,
    dom_mutated: bool,
    main_only: bool,
}

/// Invokes `CHECK_SCRIPT` once on child frame `frame`, updating `tracker` when
/// `mutates_in_check` is true so `WorldGone`, `Unanswered::Failed`, and
/// missing replies latch irrevocable dispatch while proved pre-mutation `Seen`
/// answers clear tentative dispatch (#4783).
async fn call_child_frame_action<A: Serialize + Sync>(
    page: &PageDriver,
    cdp: &CdpPage,
    frame: ChildFrameContext<'_>,
    probe_arg: &A,
    mutates_in_check: bool,
    tracker: &mut DispatchTracker<'_>,
) -> Option<Seen> {
    let ChildFrameContext {
        session,
        frame_id,
        ctx,
    } = frame;
    if mutates_in_check {
        tracker.mark_tentative();
    }
    match page
        .call_in_typed::<_, Seen>(session, ctx, &CHECK_SCRIPT, probe_arg)
        .await
    {
        Ok(Some(seen)) => {
            if mutates_in_check && is_pre_mutation_seen(&seen) {
                tracker.clear_tentative();
            }
            Some(seen)
        }
        Err(Unanswered::WorldGone) => {
            cdp.forget_guard_world_on((session, frame_id), ctx);
            if mutates_in_check {
                tracker.mark_irrevocable();
            }
            None
        }
        Ok(None) | Err(Unanswered::Failed(_)) => {
            if mutates_in_check {
                tracker.mark_irrevocable();
            }
            None
        }
    }
}

/// Probes one child frame (and its closed author shadow roots) for an action,
/// returning any matched [`Seen`] (with viewport offset applied for `Armed`)
/// and updating `tracker` at every `CHECK_SCRIPT` call site.
async fn probe_child_frame_action<A: Serialize + Sync>(
    page: &PageDriver,
    cdp: &CdpPage,
    frame: ChildFrameTarget<'_>,
    turn: &mut Turn,
    probe_arg: &A,
    mode: ChildProbeMode,
    tracker: &mut DispatchTracker<'_>,
) -> Option<Seen> {
    let ChildFrameTarget {
        session,
        frame_id,
        owner_chain,
    } = frame;
    let ChildProbeMode {
        sync_mode,
        sync_closed,
        mutates_in_check,
    } = mode;
    let Ok(ctx) = cdp.guard_world_on((&session, &frame_id)).await else {
        return None;
    };
    if sync_closed
        && cdp
            .sync_frame_closed_shadow_roots(&session, &frame_id, ctx, sync_mode)
            .await
            .failed_sync()
    {
        return None;
    }
    let child_seen = call_child_frame_action(
        page,
        cdp,
        ChildFrameContext {
            session: &session,
            frame_id: &frame_id,
            ctx,
        },
        probe_arg,
        mutates_in_check,
        tracker,
    )
    .await;
    let mut seen = child_seen?;
    if matches!(
        seen,
        Seen::Waiting {
            step: Step::Attached,
            ..
        }
    ) {
        return None;
    }
    translate_child_frame_seen(page, cdp, &session, ctx, owner_chain, &mut seen).await?;
    turn.focus_child_frame(session, frame_id, ctx);
    Some(seen)
}

/// Translates child-frame `Seen::Armed` / `Seen::Scroll` coordinates into
/// main-viewport CSS pixels, disarming the child frame if its owner offset is
/// no longer available.
async fn translate_child_frame_seen(
    page: &PageDriver,
    cdp: &CdpPage,
    session: &TargetSession,
    ctx: ExecutionContextId,
    owner_chain: &[(TargetSession, String)],
    seen: &mut Seen,
) -> Option<()> {
    match seen {
        Seen::Armed {
            x,
            y,
            width,
            height,
            ..
        } => {
            let Some((ox, oy)) = cdp.child_frame_offset(owner_chain).await else {
                let _ = page
                    .call_in_typed::<_, DisarmOutcome>(session, ctx, DISARM, &())
                    .await;
                return None;
            };
            *x += ox;
            *y += oy;
            if let Some((mw, mh)) = cdp.main_viewport_size().await {
                *width = mw;
                *height = mh;
            } else {
                *width = (*width + ox).max(*x + 1.0);
                *height = (*height + oy).max(*y + 1.0);
            }
        }
        Seen::Scroll {
            width,
            height,
            anchor,
            ..
        } => {
            let (ox, oy) = cdp.child_frame_offset(owner_chain).await?;
            let main_viewport = cdp.main_viewport_size().await;
            *anchor = Some(frames::visible_frame_center(
                (ox, oy),
                (*width, *height),
                main_viewport,
            ));
            if let Some((mw, mh)) = main_viewport {
                *width = mw;
                *height = mh;
            }
        }
        _ => {}
    }
    Some(())
}

/// Outcome of probing closed author shadow roots and/or child frames after a
/// main-frame miss or DOM mutation.
enum IsolatedProbeOutcome {
    /// Recheck produced a fresh [`Seen`] observation replacing the initial one.
    Seen(Seen),
    /// Confirmed no isolated target matched (or zero closed shadow roots exist).
    Unchanged,
    /// Document or execution context went away (or sync failed during a
    /// `main_only` mutation recheck); caller must retry and never dispatch stale
    /// `Seen::Armed`.
    WorldGone,
}

/// Probes closed author shadow roots in the main frame for an action after a
/// main-frame light-DOM/open-shadow miss or DOM mutation.
async fn probe_main_closed_shadow_action<A: serde::Serialize + Sync>(
    cdp: &CdpPage,
    turn: &mut Turn,
    probe_arg: &A,
    config: IsolatedProbeConfig,
    mutates_in_check: bool,
    tracker: &mut DispatchTracker<'_>,
) -> Result<std::ops::ControlFlow<IsolatedProbeOutcome>, CallError> {
    let (main_ctx, _) = match turn.ensure_main_guard_bundle(&GUARD_BUNDLE).await {
        Ok(pair) => pair,
        Err(Unanswered::WorldGone) => {
            return Ok(std::ops::ControlFlow::Break(
                IsolatedProbeOutcome::WorldGone,
            ));
        }
        Err(Unanswered::Failed(error)) => return Err(error),
    };
    let recheck_sync = cdp
        .sync_main_closed_shadow_roots_result(main_ctx, config.sync_mode)
        .await;
    if recheck_sync.failed_sync() {
        if config.main_only {
            return Ok(std::ops::ControlFlow::Break(
                IsolatedProbeOutcome::WorldGone,
            ));
        }
        return Ok(std::ops::ControlFlow::Continue(()));
    }
    if !recheck_sync.present() {
        return Ok(std::ops::ControlFlow::Continue(()));
    }
    if mutates_in_check {
        tracker.mark_tentative();
    }
    match turn
        .check::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, probe_arg)
        .await
    {
        Ok(Some(reply)) => {
            if mutates_in_check && is_pre_mutation_seen(&reply.seen) {
                tracker.clear_tentative();
            }
            if reply.mutated_since_sync(recheck_sync, cdp.closed_shadow_epoch(None))
                && (matches!(reply.seen, Seen::Armed { .. } | Seen::Focused { .. })
                    || (!mutates_in_check && matches!(reply.seen, Seen::Done)))
            {
                if matches!(reply.seen, Seen::Armed { forced: false, .. }) {
                    let _ = turn
                        .call_guard_no_args::<DisarmOutcome>(&GUARD_BUNDLE, CALL_DISARM, false)
                        .await;
                }
                cdp.note_dom_mutation(None);
                return Ok(std::ops::ControlFlow::Break(IsolatedProbeOutcome::Seen(
                    Seen::waiting(Step::Stable, "DOM mutated during closed-root verification"),
                )));
            }
            let missing = matches!(
                reply.seen,
                Seen::Waiting {
                    step: Step::Attached,
                    ..
                }
            );
            if !missing || config.main_only {
                Ok(std::ops::ControlFlow::Break(IsolatedProbeOutcome::Seen(
                    reply.seen,
                )))
            } else {
                Ok(std::ops::ControlFlow::Continue(()))
            }
        }
        Ok(None) => {
            if mutates_in_check {
                tracker.mark_irrevocable();
            }
            Err(no_value())
        }
        Err(Unanswered::WorldGone) => {
            if mutates_in_check {
                tracker.mark_irrevocable();
            }
            Ok(std::ops::ControlFlow::Break(
                IsolatedProbeOutcome::WorldGone,
            ))
        }
        Err(Unanswered::Failed(error)) => {
            if mutates_in_check {
                tracker.mark_irrevocable();
            }
            Err(error)
        }
    }
}

/// Probes isolated targets after a main-frame miss or DOM/shadow mutation:
/// first closed author shadow roots in the main frame (including `main_only`
/// mutation rechecks on already-matched main-frame targets), then same-origin
/// iframes and cross-origin OOPIFs (including their closed shadow roots). On
/// static normal pages where the main frame matched with no mutation, never
/// runs, keeping Shared path `C3` counts unchanged (`#4227`/`#726`).
async fn probe_isolated_action(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    human_scroll: bool,
    mut extras: CheckExtras<'_>,
    config: IsolatedProbeConfig,
    tracker: &mut DispatchTracker<'_>,
) -> Result<IsolatedProbeOutcome, CallError> {
    let cdp = CdpPage::of(page);
    let mutates_in_check = request.action.mutates_in_check();
    let sync_closed = !locator::is_pure_xpath(request.locator);
    let target = Target::Locator(
        request.locator.selector,
        request.locator.by,
        request.locator.steps,
    );
    extras.fast_miss = true;
    let probe_arg = check::argument(
        target,
        request.action.kind(),
        config.slice,
        human_scroll,
        request.test_id_attribute,
        extras,
    );

    // 1. Closed author shadow roots in the main frame.
    if !config.main_already_probed
        && sync_closed
        && let std::ops::ControlFlow::Break(outcome) = probe_main_closed_shadow_action(
            &cdp,
            turn,
            &probe_arg,
            config,
            mutates_in_check,
            tracker,
        )
        .await?
    {
        return Ok(outcome);
    }

    if config.main_only {
        return Ok(IsolatedProbeOutcome::Unchanged);
    }

    // 2. Child frames (same-origin iframes and cross-origin OOPIFs) and any
    //    closed author shadow roots inside them.
    for child in cdp.child_frames().await {
        if let Some(seen) = probe_child_frame_action(
            page,
            &cdp,
            ChildFrameTarget {
                session: child.session,
                frame_id: child.frame_id,
                owner_chain: &child.owner_chain,
            },
            turn,
            &probe_arg,
            ChildProbeMode {
                sync_mode: config.sync_mode,
                sync_closed,
                mutates_in_check,
            },
            tracker,
        )
        .await
        {
            return Ok(IsolatedProbeOutcome::Seen(seen));
        }
    }
    Ok(IsolatedProbeOutcome::Unchanged)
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

/// Outcome of [`probe_isolated_wait`] across main closed shadow roots and
/// child frames, keeping failure and `WorldGone` distinct from confirmed
/// unchanged observations so `guard::wait` never returns false `Ok`.
enum IsolatedWaitOutcome {
    /// Updated wait observation from closed roots or a child frame.
    Seen(Seen),
    /// Confirmed no isolated/closed-root target invalidates `initial_seen`.
    Unchanged,
    /// Sync failed or execution context went away; retry the wait loop.
    Retry,
}

/// Drops a `Seen::Captured` eval handle in `bundle` (main or child session)
/// when discarding a stale or timed-out capture.
pub(in crate::guard) async fn drop_captured_handle(
    cdp: &CdpPage,
    target: Option<&TargetSession>,
    bundle: &str,
    seen: &Seen,
) {
    let Seen::Captured { eval_handle } = seen else {
        return;
    };
    match target {
        Some(session) => {
            let _ = cdp
                .call_on_handle_on::<_, serde::de::IgnoredAny>(
                    session,
                    bundle,
                    CALL_DROP_EVAL_TARGET,
                    eval_handle,
                    false,
                )
                .await;
        }
        None => {
            let _ = cdp
                .call_on_handle::<_, serde::de::IgnoredAny>(
                    bundle,
                    CALL_DROP_EVAL_TARGET,
                    eval_handle,
                    false,
                )
                .await;
        }
    }
}

/// Chooses the most informative observation for a deadline error when a
/// post-check isolated probe times out: prefers `Step::Unique` from either
/// observation, otherwise any `Seen::Waiting` in `current`, falling back to
/// `last` so unverified `Ready`/`Captured` states never misreport
/// `receives_events`.
pub(in crate::guard) fn timeout_seen(last: Seen, current: Seen) -> Seen {
    if matches!(
        current,
        Seen::Waiting {
            step: Step::Unique,
            ..
        }
    ) {
        return current;
    }
    if matches!(
        last,
        Seen::Waiting {
            step: Step::Unique,
            ..
        }
    ) {
        return last;
    }
    if matches!(current, Seen::Waiting { .. }) {
        current
    } else {
        last
    }
}

/// Fallback probe for `locator.wait_for` / `locator.wait_for_count` across
/// closed author shadow roots and child/OOPIF frames (`#4227`/`#726`, `#3286`).
#[expect(
    clippy::too_many_lines,
    reason = "handles hidden/detached, count summation, and attached/visible isolated probes"
)]
async fn probe_isolated_wait(
    page: &PageDriver,
    reads: &Reads,
    wait: &Wait<'_>,
    step: Step,
    bounds: check::WaitBounds,
    initial_seen: &Seen,
    config: WaitProbeConfig,
) -> Result<IsolatedWaitOutcome, CallError> {
    let WaitProbeConfig {
        sync_mode,
        main_already_probed,
        dom_mutated,
        main_only,
    } = config;
    let cdp = CdpPage::of(page);
    let sync_closed = !locator::is_pure_xpath(wait.locator);

    if step == Step::Count {
        let count_arg = check::wait_argument(
            check::LocatorQueryRef {
                selector: wait.locator.selector,
                by: wait.locator.by,
                steps: wait.locator.steps,
            },
            Step::Count.as_str(),
            check::WaitBounds::default(),
            Duration::ZERO,
            wait.test_id_attribute,
        );
        let mut main_sync = None;
        if !main_already_probed
            && sync_closed
            && (dom_mutated || matches!(initial_seen, Seen::Waiting { .. }))
        {
            let Some((main_ctx, _)) = reads
                .ensure_main_guard_bundle(&GUARD_BUNDLE, wait.operation)
                .await?
            else {
                return Ok(IsolatedWaitOutcome::Retry);
            };
            let recheck_sync = cdp
                .sync_main_closed_shadow_roots_result(main_ctx, sync_mode)
                .await;
            if recheck_sync.failed_sync() {
                return Ok(IsolatedWaitOutcome::Retry);
            }
            if recheck_sync.present() {
                main_sync = Some(recheck_sync);
            }
        }
        let children = cdp.child_frames().await;
        if main_sync.is_none() && children.is_empty() {
            return Ok(IsolatedWaitOutcome::Unchanged);
        }
        let mut total: u64 = if main_sync.is_none()
            && let Seen::Ready { count: Some(count) } = *initial_seen
        {
            count
        } else {
            let Some(reply) = reads
                .call_guard::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &count_arg, wait.operation)
                .await?
            else {
                return Ok(IsolatedWaitOutcome::Retry);
            };
            if let Some(recheck_sync) = main_sync
                && reply.mutated_since_sync(recheck_sync, cdp.closed_shadow_epoch(None))
            {
                cdp.note_dom_mutation(None);
                return Ok(IsolatedWaitOutcome::Seen(Seen::waiting(
                    Step::Count,
                    "DOM mutated during closed-root verification",
                )));
            }
            match reply.seen {
                Seen::Ready { count: Some(count) } => count,
                invalid @ Seen::Invalid { .. } => return Ok(IsolatedWaitOutcome::Seen(invalid)),
                _ => return Ok(IsolatedWaitOutcome::Retry),
            }
        };
        for child in &children {
            let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
                continue;
            };
            if sync_closed
                && cdp
                    .sync_frame_closed_shadow_roots(&child.session, &child.frame_id, ctx, sync_mode)
                    .await
                    .failed_sync()
            {
                return Ok(IsolatedWaitOutcome::Retry);
            }
            if let Some(Seen::Ready { count: Some(count) }) =
                call_isolated_wait(page, &cdp, &child.session, &child.frame_id, ctx, &count_arg)
                    .await
            {
                total = total.saturating_add(count);
            }
        }
        let in_bounds =
            bounds.min.is_none_or(|min| total >= min) && bounds.max.is_none_or(|max| total <= max);
        return Ok(IsolatedWaitOutcome::Seen(if in_bounds {
            Seen::Ready { count: Some(total) }
        } else {
            Seen::Waiting {
                step: Step::Count,
                observed: format!("{total} elements match"),
                matches: Vec::new(),
            }
        }));
    }

    let probe_arg = check::wait_argument(
        check::LocatorQueryRef {
            selector: wait.locator.selector,
            by: wait.locator.by,
            steps: wait.locator.steps,
        },
        step.as_str(),
        bounds,
        Duration::ZERO,
        wait.test_id_attribute,
    );

    if matches!(step, Step::Hidden | Step::Detached) {
        if !main_already_probed && sync_closed {
            let Some((main_ctx, _)) = reads
                .ensure_main_guard_bundle(&GUARD_BUNDLE, wait.operation)
                .await?
            else {
                return Ok(IsolatedWaitOutcome::Retry);
            };
            let recheck_sync = cdp
                .sync_main_closed_shadow_roots_result(main_ctx, sync_mode)
                .await;
            if recheck_sync.failed_sync() {
                return Ok(IsolatedWaitOutcome::Retry);
            }
            if recheck_sync.present() {
                let Some(reply) = reads
                    .call_guard::<_, GuardReply>(
                        &GUARD_BUNDLE,
                        CALL_CHECK,
                        &probe_arg,
                        wait.operation,
                    )
                    .await?
                else {
                    return Ok(IsolatedWaitOutcome::Retry);
                };
                if matches!(reply.seen, Seen::Waiting { .. } | Seen::Invalid { .. }) {
                    return Ok(IsolatedWaitOutcome::Seen(reply.seen));
                }
                if matches!(reply.seen, Seen::Ready { .. })
                    && reply.mutated_since_sync(recheck_sync, cdp.closed_shadow_epoch(None))
                {
                    cdp.note_dom_mutation(None);
                    return Ok(IsolatedWaitOutcome::Seen(Seen::waiting(
                        step,
                        "DOM mutated during closed-root verification",
                    )));
                }
            }
        }
        if main_only {
            return Ok(IsolatedWaitOutcome::Unchanged);
        }
        for child in cdp.child_frames().await {
            let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
                continue;
            };
            if sync_closed
                && cdp
                    .sync_frame_closed_shadow_roots(&child.session, &child.frame_id, ctx, sync_mode)
                    .await
                    .failed_sync()
            {
                return Ok(IsolatedWaitOutcome::Retry);
            }
            if let Some(waiting @ Seen::Waiting { .. }) =
                call_isolated_wait(page, &cdp, &child.session, &child.frame_id, ctx, &probe_arg)
                    .await
            {
                return Ok(IsolatedWaitOutcome::Seen(waiting));
            }
        }
        return Ok(IsolatedWaitOutcome::Unchanged);
    }

    let mut best_waiting: Option<Seen> = None;
    let mut record = |seen: Seen| -> Option<Seen> {
        if matches!(seen, Seen::Ready { .. } | Seen::Invalid { .. }) {
            return Some(seen);
        }
        if matches!(seen, Seen::Waiting { step, .. } if step != Step::Attached)
            && best_waiting.is_none()
        {
            best_waiting = Some(seen);
        }
        None
    };

    if !main_already_probed && sync_closed {
        let Some((main_ctx, _)) = reads
            .ensure_main_guard_bundle(&GUARD_BUNDLE, wait.operation)
            .await?
        else {
            return Ok(IsolatedWaitOutcome::Retry);
        };
        let recheck_sync = cdp
            .sync_main_closed_shadow_roots_result(main_ctx, sync_mode)
            .await;
        if recheck_sync.failed_sync() {
            if main_only || dom_mutated || matches!(initial_seen, Seen::Ready { .. }) {
                return Ok(IsolatedWaitOutcome::Retry);
            }
        } else if recheck_sync.present() {
            let Some(reply) = reads
                .call_guard::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &probe_arg, wait.operation)
                .await?
            else {
                return Ok(IsolatedWaitOutcome::Retry);
            };
            if matches!(reply.seen, Seen::Ready { .. })
                && reply.mutated_since_sync(recheck_sync, cdp.closed_shadow_epoch(None))
            {
                cdp.note_dom_mutation(None);
                return Ok(IsolatedWaitOutcome::Seen(Seen::waiting(
                    step,
                    "DOM mutated during closed-root verification",
                )));
            }
            if main_only {
                // Re-checked after DOM mutation on an already-matched light element
                // (`Ready` or `Waiting { step: Visible | Unique }`): surface any
                // closed-root duplicate or newly ready match without scanning child frames.
                return Ok(IsolatedWaitOutcome::Seen(reply.seen));
            }
            if let Some(ready) = record(reply.seen) {
                return Ok(IsolatedWaitOutcome::Seen(ready));
            }
        }
    }

    if main_only {
        return Ok(IsolatedWaitOutcome::Unchanged);
    }

    for child in cdp.child_frames().await {
        let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
            continue;
        };
        if sync_closed
            && cdp
                .sync_frame_closed_shadow_roots(&child.session, &child.frame_id, ctx, sync_mode)
                .await
                .failed_sync()
        {
            return Ok(IsolatedWaitOutcome::Retry);
        }
        let child_seen =
            call_isolated_wait(page, &cdp, &child.session, &child.frame_id, ctx, &probe_arg).await;
        if let Some(seen) = child_seen
            && let Some(ready) = record(seen)
        {
            return Ok(IsolatedWaitOutcome::Seen(ready));
        }
    }
    Ok(best_waiting.map_or(IsolatedWaitOutcome::Unchanged, IsolatedWaitOutcome::Seen))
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

/// Builds the ADR 0085 `target_not_unique` error when a locator deadline
/// expires while multiple elements still match.
pub(crate) fn target_not_unique_at_deadline(
    form: Form,
    locator: LocatorRef<'_>,
    matches: Vec<String>,
    limit: SettingLimit,
    elapsed: u64,
) -> CallError {
    let (target, matches, listed) = render_target_matches(form, locator, matches);
    CallError::new(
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
    )
}

/// Builds the [`Asked`] descriptor for `request`.
fn asked_of<'a>(request: &'a Request<'a>) -> Asked<'a> {
    Asked {
        locator: request.locator,
        form: request.form,
        limit: request.window.limit.clone(),
    }
}

/// Builds a non-retryable `deadline_exceeded` error reporting uncertain
/// delivery after input may already have reached the site (#4783).
fn uncertain_error(request: &Request<'_>, observed: String, spent: Duration) -> CallError {
    uncertain_at(
        asked_of(request),
        Step::ReceivesEvents.waited_for(),
        observed,
        spent + request.window.spent,
    )
}

/// Builds a non-retryable `deadline_exceeded` error carrying `observed` for an
/// action whose input may already have reached the site (#4783).
fn uncertain_at(
    asked: Asked<'_>,
    waited_for: WaitedFor,
    observed: String,
    elapsed: Duration,
) -> CallError {
    let elapsed = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let target = locator::render(asked.form, asked.locator, None);
    let limit = asked.limit;
    CallError::new(
        &DEADLINE_EXCEEDED,
        format!(
            "input for {target} may already have reached the site and could not be confirmed: {observed}."
        ),
        &DeadlineExceededDetails {
            limit,
            elapsed,
            waited_for,
            ended_by: None,
            observed: Some(observed),
        },
    )
    .non_retryable()
}

/// Marks a post-dispatch failure non-retryable, preserving cancellation and
/// link/crash error codes while ensuring a deadline/lost-reply carries
/// `observed` (#4783).
fn post_dispatch_error(error: CallError, asked: Asked<'_>, elapsed: Duration) -> CallError {
    if error.code() == DEADLINE_EXCEEDED.name
        && error
            .details()
            .and_then(|details| details.get("observed"))
            .is_none_or(serde_json::Value::is_null)
    {
        return uncertain_at(
            asked,
            WaitedFor::BROWSER_ANSWER,
            "input was dispatched before the browser stopped answering without confirming whether it landed".to_owned(),
            elapsed,
        );
    }
    error.non_retryable()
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
        | Seen::FileInputReady
        | Seen::Selected { .. }
        | Seen::Unsupported { .. }
        | Seen::Ready { .. }
        | Seen::Answer { .. }
        | Seen::Count { .. }
        | Seen::Captured { .. }
        | Seen::CapturedAll { .. }
        | Seen::Handler { .. }
        | Seen::Invalid { .. } => (
            Step::ReceivesEvents,
            "the target was ready".to_owned(),
            Vec::new(),
        ),
    };
    if step == Step::Unique {
        return target_not_unique_at_deadline(asked.form, asked.locator, matches, limit, elapsed);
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
