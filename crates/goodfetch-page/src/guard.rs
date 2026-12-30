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
use goodfetch_protocol::connection::{
    CALL_CANCELLED, DEADLINE_EXCEEDED, DeadlineExceededDetails, Form, WaitedFor,
};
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
    CALL_CHECK, CHECK, CLICK_EVENTS, CheckExtras, DISARM, GUARD_BUNDLE, HOVER_EVENTS, Seen, Step,
    TAP_EVENTS, Target, TargetIdentity,
};
use crate::cdp::driver::{GestureSettled, GestureWatch, PageDriver};
use crate::cdp::{
    CdpPage, ExecutionContextId, KeyPress, MouseButtonAction, MouseClick, MouseMove, Press,
    SyncMode, TargetSession, keys,
};
use crate::errors::{Call, Unanswered, stopped_by_person};
use crate::gesture_order::{Devices, GestureStop};
use crate::hiding::Hidden;
use crate::human_input::{PageHumanInput, Point, Viewport};
use crate::locator::{self, LocatorRef};
use crate::page_owner::PageOwner;
use crate::page_reads::{ActiveGuardTarget, Turn};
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
                | Self::Focus
                | Self::Blur
                | Self::ScrollIntoViewIfNeeded
        )
    }

    /// The row its attempt's commands count on: `C3.commands` of its kind
    /// (ADR 0140), with human-like gestures (`Click`, `Tap`, `Fill`,
    /// `FillSecret`, `PressSequentially`, `PressSequentiallySecret`,
    /// `PressAndHold`, `Scroll`, `ScrollIntoViewIfNeeded`) counted on their
    /// own action kind while direct actions keep their standard rows so
    /// `C3.commands.scroll_collect` stays unpolluted.
    const fn commands(&self, human_input: bool) -> Row {
        if human_input
            && matches!(
                self,
                Self::Click(_)
                    | Self::Tap
                    | Self::Fill(_)
                    | Self::FillSecret(_)
                    | Self::PressSequentially { .. }
                    | Self::PressSequentiallySecret { .. }
                    | Self::PressAndHold(_)
                    | Self::Scroll
                    | Self::ScrollIntoViewIfNeeded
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
    /// Safe-point stop signal for an Attended Session (`GestureStop::none()`
    /// when unattended; ADR 0151, #1960).
    pub(crate) stop: GestureStop,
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
    pub(super) fn new(page: &PageDriver, target: ActiveGuardTarget) -> Self {
        Self {
            page: page.uncounted(),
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
    async fn disarm_now(mut self) {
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
    let stop = request.stop.clone();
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
            let settled = if stop.is_active() {
                tokio::select! {
                    biased;
                    res = Box::pin(counted_page.settle_gesture(*watch, operation)) => Ok(res),
                    person = stop.stopped() => Err(stopped_by_person(person)),
                }
            } else {
                Ok(Box::pin(counted_page.settle_gesture(*watch, operation)).await)
            };
            match settled {
                Ok(Ok(GestureSettled::Committed)) => {
                    if let Some(disarm) = disarm.as_mut() {
                        disarm.forget();
                    }
                }
                Ok(Ok(GestureSettled::SameDocument)) => {
                    if let Some(disarm) = disarm.take() {
                        disarm.disarm_now().await;
                    }
                }
                Ok(Err(error)) => {
                    if error.code() == goodfetch_protocol::page::PAGE_CRASHED.name
                        && let Some(disarm) = disarm.as_mut()
                    {
                        disarm.forget();
                    }
                    return Err(error);
                }
                Err(stop_error) => {
                    // Pending navigation is not recalled (ADR 0151 / P37); drop
                    // any best-effort disarm so `stopping` reaches 0 promptly.
                    drop(disarm);
                    return Err(stop_error);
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

/// Returns `call_cancelled { by: person }` if an Attended Session control take
/// has signalled `stop` (ADR 0151, #1960). Zero cost when unattended.
pub(crate) fn check_stop(stop: &GestureStop) -> Option<CallError> {
    stop.stopped_person()
        .map(|stopped| stopped_by_person(stopped.0))
}

/// Sleeps for `duration` on `clock`, waking early with `Some(call_cancelled)`
/// if `stop` fires (ADR 0151, #1960).
///
/// # Cancel safety
///
/// Dropping the future stops waiting with no side effects.
pub(crate) async fn sleep_or_stop(
    clock: &Clock,
    duration: Duration,
    stop: &GestureStop,
) -> Option<CallError> {
    if let Some(err) = check_stop(stop) {
        return Some(err);
    }
    if duration.is_zero() {
        return None;
    }
    if !stop.is_active() {
        clock.sleep(duration).await;
        return None;
    }
    tokio::select! {
        biased;
        person = stop.stopped() => Some(stopped_by_person(person)),
        () = clock.sleep(duration) => None,
    }
}

/// Releases any mouse buttons or keys still held in `devices` on the uncounted
/// page driver so control hands over cleanly with zero extra `C3.commands`
/// (ADR 0151, #1960).
pub(super) async fn release_held_before_stop(
    page: &PageDriver,
    devices: &mut Devices,
    operation: &'static str,
) {
    if devices.buttons == 0 && devices.keys.is_empty() {
        return;
    }
    let uncounted = page.uncounted();
    let call = Call::Action { operation };
    let _ = CdpPage::of(&uncounted)
        .release_held_devices(devices, &call)
        .await;
}

/// Cleans up a stopped Gesture before dropping its `Turn`: releases any held
/// keys/buttons and, when `disarm_armed` is true, disarms `hook.active` on the
/// uncounted driver so holder input is never swallowed and zero extra
/// `C3.commands` are counted (ADR 0151, #1960).
pub(super) async fn stop_turn(
    page: &PageDriver,
    turn: &mut Turn,
    operation: &'static str,
    disarm_armed: bool,
    error: CallError,
) -> CallError {
    let uncounted = page.uncounted();
    release_held_before_stop(&uncounted, turn.devices(), operation).await;
    if disarm_armed && let Some(target) = turn.active_guard_target() {
        PendingDisarm::new(&uncounted, target).disarm_now().await;
    }
    error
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
    if let Some(err) = check_stop(&request.stop) {
        return Err(err);
    }
    let left = request.window.left();
    let progress = request.window.progress.clone();
    let mut budget = ActionBudget::new(*clock, left, progress.as_ref());
    let mut last = Seen::waiting(Step::Attached, "the action waited its turn on the page");
    let command_row = request.action.commands(request.human_input.is_some());
    let turn = if request.stop.is_active() {
        budget
            .run_before_deadline(async {
                tokio::select! {
                    biased;
                    person = request.stop.stopped() => Err(stopped_by_person(person)),
                    turn = request.owner.guard_turn(request.operation) => turn,
                }
            })
            .await
    } else {
        budget
            .run_before_deadline(request.owner.guard_turn(request.operation))
            .await
    };
    let Some(turn) = turn else {
        return Err(deadline_error(&request, last, budget.spent()));
    };
    let mut turn = turn?.counting(command_row);
    // ADR 0151: check the turn stop immediately after taking GestureOrder.
    if let Some(err) = check_stop(&request.stop) {
        return Err(stop_turn(page, &mut turn, request.operation, false, err).await);
    }
    let mut tracker = DispatchTracker::new(dispatched, request.force);
    if let Action::DragTo(ref target) = request.action {
        return drag::run(
            page,
            &request,
            target,
            turn,
            &mut budget,
            clock,
            &mut tracker,
        )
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
    let mutates_in_check = request.action.mutates_in_check();
    // Actions whose `check.js` mutates the page directly mark the send window
    // before the first check can mutate it.
    if mutates_in_check {
        request.sent.mark(request.operation).await?;
    }
    let mut isolated_probed = false;
    let mut verified_identity: Option<TargetIdentity> = None;
    let mut routed = request.owner.routed_requests();
    let mut should_yield = false;
    loop {
        if let Some(err) = check_stop(&request.stop) {
            return Err(stop_turn(page, &mut turn, request.operation, false, err).await);
        }
        if should_yield {
            turn = yield_if_routed(
                page,
                &request,
                turn,
                &mut routed,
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
        if let Some(err) = check_stop(&request.stop) {
            return Err(stop_turn(page, &mut turn, request.operation, false, err).await);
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
        let slice = remaining.min(check_slice(&routed));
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
            expected_identity: (!request.force)
                .then_some(verified_identity.as_ref())
                .flatten(),
            fast_miss: false,
        };
        let argument = check::argument(
            target,
            request.action.kind(),
            slice,
            human_scroll,
            request.test_id_attribute,
            extras,
        );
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
                },
                &argument,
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
                CheckOutcome::Seen(seen) => seen,
                CheckOutcome::WorldGone => continue,
                CheckOutcome::TimedOut => {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
            }
        } else {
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
            let mut seen = match check_outcome {
                CheckOutcome::Seen(seen) => {
                    if mutates_in_check && is_pre_mutation_seen(&seen) {
                        tracker.clear_tentative();
                    }
                    seen
                }
                CheckOutcome::WorldGone => {
                    if mutates_in_check {
                        tracker.mark_irrevocable();
                    }
                    continue;
                }
                CheckOutcome::TimedOut => {
                    return Err(tracker.deadline_error(&request, last, budget.spent()));
                }
            };
            if request.handle.is_none()
                && matches!(
                    seen,
                    Seen::Waiting {
                        step: Step::Attached,
                        ..
                    }
                )
            {
                if let Some(err) = check_stop(&request.stop) {
                    return Err(stop_turn(page, &mut turn, request.operation, false, err).await);
                }
                let probe_slice = budget.remaining().min(check_slice(&routed));
                if probe_slice.is_zero() {
                    return Err(tracker.deadline_error(&request, seen, budget.spent()));
                }
                let sync_mode = SyncMode::from_probed(isolated_probed);
                isolated_probed = true;
                let Some(isolated) = budget
                    .run_before_deadline(Box::pin(probe_isolated_action(
                        page,
                        &mut turn,
                        &request,
                        human_scroll,
                        extras,
                        IsolatedProbeConfig {
                            slice: probe_slice,
                            sync_mode,
                        },
                        &mut tracker,
                    )))
                    .await
                else {
                    return Err(tracker.deadline_error(&request, seen, budget.spent()));
                };
                let isolated = match isolated {
                    Ok(isolated) => isolated,
                    Err(error) => {
                        return Err(tracker.map_error(error, &request, budget.spent()));
                    }
                };
                if let Some(found) = isolated {
                    seen = found;
                }
            }
            seen
        };
        if let Some(err) = check_stop(&request.stop) {
            let disarm_armed = matches!(seen, Seen::Armed { forced: false, .. });
            return Err(stop_turn(page, &mut turn, request.operation, disarm_armed, err).await);
        }
        match seen {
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
                if let Some(err) = check_stop(&request.stop) {
                    return Err(stop_turn(page, &mut turn, request.operation, false, err).await);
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
                    if let Some(err) = check_stop(&request.stop) {
                        return Err(stop_turn(page, &mut turn, request.operation, false, err).await);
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
                            &request.stop,
                        ))
                        .await
                    {
                        if error.code() == CALL_CANCELLED.name {
                            return Err(stop_turn(
                                page,
                                &mut turn,
                                request.operation,
                                false,
                                error,
                            )
                            .await);
                        }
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
            Seen::Ready { .. } | Seen::Answer { .. } | Seen::Count { .. } | Seen::Scrolled => {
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

/// Check slice cap for the current poll: [`ROUTED_SLICE`] while at least
/// one request on the page waits on a route handler, or [`SLICE`] otherwise.
pub(super) fn check_slice(routed: &watch::Receiver<usize>) -> Duration {
    if *routed.borrow() > 0 {
        ROUTED_SLICE
    } else {
        SLICE
    }
}

/// Yields `turn` between two actionability checks whenever at least one
/// request on `page` currently waits on a route handler (`*routed > 0`), so
/// a gesture sent by that handler never deadlocks the gesture whose target
/// depends on the handler's answer (ADR 0085).
///
/// Fast path: when `*routed == 0`, returns `turn` immediately with zero
/// `PageOwner::turn` round trips so Shared path `C3` counts stay untouched.
///
/// # Cancel safety
///
/// Dropping this future at any await point leaves no gesture turn, pointer
/// hold, or pending CDP command behind: `turn` is dropped before awaiting the
/// routed watch or timer, and dropping while awaiting `request.owner.turn()`
/// closes the oneshot receiver so `GestureOrder` immediately releases the
/// turn back to the next waiter.
pub(super) async fn yield_if_routed(
    page: &PageDriver,
    request: &Request<'_>,
    mut turn: Turn,
    routed: &mut watch::Receiver<usize>,
    budget: &mut ActionBudget,
    last: &mut Seen,
    tracker: &DispatchTracker<'_>,
) -> Result<Turn, CallError> {
    if let Some(err) = check_stop(&request.stop) {
        return Err(stop_turn(page, &mut turn, request.operation, false, err).await);
    }
    if *routed.borrow_and_update() == 0 {
        return Ok(turn);
    }
    drop(turn);
    let clock = budget.clock;
    let progress = request.window.progress.as_ref();
    let waited = budget
        .run_before_deadline(async {
            if request.stop.is_active() {
                tokio::select! {
                    biased;
                    person = request.stop.stopped() => Err(stopped_by_person(person)),
                    res = routed.wait_for(|&n| n == 0) => {
                        let _ = res;
                        Ok(())
                    }
                    () = sleep_window(&clock, progress, ROUTED_YIELD_POLL) => Ok(()),
                }
            } else {
                tokio::select! {
                    biased;
                    res = routed.wait_for(|&n| n == 0) => {
                        let _ = res;
                        Ok(())
                    }
                    () = sleep_window(&clock, progress, ROUTED_YIELD_POLL) => Ok(()),
                }
            }
        })
        .await;
    match waited {
        None => {
            let last = std::mem::replace(
                last,
                Seen::waiting(Step::Attached, "the action waited its turn on the page"),
            );
            return Err(tracker.deadline_error(request, last, budget.spent()));
        }
        Some(Err(stop_err)) => return Err(stop_err),
        Some(Ok(())) => {}
    }
    let turn = if request.stop.is_active() {
        budget
            .run_before_deadline(async {
                tokio::select! {
                    biased;
                    person = request.stop.stopped() => Err(stopped_by_person(person)),
                    turn = request.owner.guard_turn(request.operation) => turn,
                }
            })
            .await
    } else {
        budget
            .run_before_deadline(request.owner.guard_turn(request.operation))
            .await
    };
    let Some(turn) = turn else {
        let last = std::mem::replace(
            last,
            Seen::waiting(Step::Attached, "the action waited its turn on the page"),
        );
        return Err(tracker.deadline_error(request, last, budget.spent()));
    };
    match turn {
        Ok(turn) => {
            let mut turn = turn.counting(request.action.commands(request.human_input.is_some()));
            if let Some(err) = check_stop(&request.stop) {
                return Err(stop_turn(page, &mut turn, request.operation, false, err).await);
            }
            Ok(turn)
        }
        Err(error) => Err(tracker.map_error(error, request, budget.spent())),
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
    /// The check answered with a parsed [`Seen`].
    Seen(Seen),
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
pub(super) async fn check_once<A: Serialize + Sync>(
    turn: &mut Turn,
    argument: &A,
    budget: &mut ActionBudget,
    timing: CheckTiming<'_>,
    answered: &mut bool,
) -> Result<CheckOutcome, CallError> {
    let CheckTiming {
        clock,
        progress,
        remaining,
    } = timing;
    let check_result = if *answered {
        let grace = remaining.saturating_add(CHECK_GRACE);
        tokio::select! {
            biased;
            res = budget.track(turn.check::<_, Seen>(&GUARD_BUNDLE, CALL_CHECK, argument)) => Some(res),
            () = sleep_window(clock, progress, grace) => None,
        }
    } else {
        Some(
            budget
                .track(turn.check::<_, Seen>(&GUARD_BUNDLE, CALL_CHECK, argument))
                .await,
        )
    };
    let Some(check_result) = check_result else {
        return Ok(CheckOutcome::TimedOut);
    };
    match check_result {
        Ok(Some(seen)) => {
            *answered = true;
            Ok(CheckOutcome::Seen(seen))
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

/// Text payload, per-key delay, and password flag for [`type_sequentially`].
struct SequentialTyping<'a> {
    text: &'a str,
    delay: Duration,
    password: bool,
}

/// Resolves `bound` for `frame_url`, aborting promptly with
/// `call_cancelled { by: person }` if an Attended Session control take arrives
/// before or while resolution is pending (ADR 0151, #1960).
async fn resolve_secret_or_stop(
    bound: &BoundSecret,
    frame_url: &str,
    stop: &GestureStop,
) -> Result<ResolvedSecret, CallError> {
    if let Some(err) = check_stop(stop) {
        return Err(err);
    }
    let resolved = if stop.is_active() {
        tokio::select! {
            biased;
            person = stop.stopped() => return Err(stopped_by_person(person)),
            resolved = bound.resolve(frame_url) => resolved?,
        }
    } else {
        bound.resolve(frame_url).await?
    };
    if let Some(err) = check_stop(stop) {
        return Err(err);
    }
    Ok(resolved)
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
    let outcome = dispatch_focused(page, turn, request, field, timing, tracker).await;
    if let Err(error) = outcome {
        if error.code() == CALL_CANCELLED.name {
            return Err(stop_turn(page, turn, request.operation, false, error).await);
        }
        return Err(error);
    }
    outcome
}

async fn dispatch_focused(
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
    } = field;
    let flags = FillFlags {
        set_value,
        password,
    };
    let pending_pause = |pending| {
        if let Some(err) = check_stop(&request.stop) {
            return Err(err);
        }
        Ok(FocusedOutcome::Done(Acted {
            password_filled: false,
            needs_human_pause: Some(pending),
            selected_values: Vec::new(),
        }))
    };
    match &request.action {
        Action::Fill(value) => {
            perform_fill(page, turn, request, value, flags, timing, tracker).await
        }
        Action::Clear => perform_fill(page, turn, request, "", flags, timing, tracker).await,
        Action::FillSecret(bound) => {
            bound.admit(page, frame_url)?;
            match resolve_secret_or_stop(bound, frame_url, &request.stop).await? {
                ResolvedSecret::Value(v) => {
                    perform_fill(
                        page,
                        turn,
                        request,
                        v.expose_secret(),
                        flags,
                        timing,
                        tracker,
                    )
                    .await
                }
                ResolvedSecret::NeedsHumanPause(pending) => pending_pause(pending),
            }
        }
        Action::Press {
            keys,
            events,
            delay,
        } => {
            let press = PressDispatch {
                keys,
                events,
                delay: *delay,
            };
            dispatch_press(page, turn, request, press, timing.clock, tracker).await
        }
        Action::PressSequentially { text, delay } => {
            type_sequentially(
                page,
                turn,
                request,
                SequentialTyping {
                    text,
                    delay: *delay,
                    password,
                },
                timing,
                tracker,
            )
            .await
        }
        Action::PressSequentiallySecret { bound, delay } => {
            bound.admit(page, frame_url)?;
            match resolve_secret_or_stop(bound, frame_url, &request.stop).await? {
                ResolvedSecret::Value(v) => {
                    type_sequentially(
                        page,
                        turn,
                        request,
                        SequentialTyping {
                            text: v.expose_secret(),
                            delay: *delay,
                            password,
                        },
                        timing,
                        tracker,
                    )
                    .await
                }
                ResolvedSecret::NeedsHumanPause(pending) => pending_pause(pending),
            }
        }
        _ => Err(mismatched(&"focused")),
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
    if let Some(err) = check_stop(&request.stop) {
        return Err(stop_turn(page, turn, request.operation, false, err).await);
    }
    request.sent.mark(request.operation).await?;
    if let Some(err) = check_stop(&request.stop) {
        return Err(stop_turn(page, turn, request.operation, false, err).await);
    }
    tracker.mark_irrevocable();
    let mut watch = page.watch_gesture();
    let call = Call::Action {
        operation: request.operation,
    };
    let stopped = Box::pin(watch.during(async {
        if delay.is_zero() {
            turn.press_keys(events).await?;
            Ok::<Option<CallError>, CallError>(None)
        } else {
            let cdp = CdpPage::of(page);
            cdp.keys_going((Press::Down, keys), turn.devices(), &call)
                .await?;
            let stopped = sleep_or_stop(clock, delay, &request.stop).await;
            let mut reversed = keys.to_vec();
            reversed.reverse();
            cdp.keys_going((Press::Up, &reversed), turn.devices(), &call)
                .await?;
            Ok(stopped.or_else(|| check_stop(&request.stop)))
        }
    }))
    .await?;
    if let Some(stop_err) = stopped {
        return Err(stop_turn(page, turn, request.operation, false, stop_err).await);
    }
    if let Some(res) = Box::pin(watch.during_epilogue(settled(turn))).await {
        res?;
    }
    Ok(FocusedOutcome::Settle(Box::new(watch)))
}

/// Types `typing.text` character by character as trusted keyboard input with
/// optional per-key `delay`, or human-like split `keyDown`/`keyUp` dwell when
/// `stealth.human_input` is active and `delay` is zero.
async fn type_sequentially(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    typing: SequentialTyping<'_>,
    timing: ActionTiming<'_>,
    tracker: &mut DispatchTracker<'_>,
) -> Result<FocusedOutcome, CallError> {
    let SequentialTyping {
        text,
        delay,
        password,
    } = typing;
    if let Some(err) = check_stop(&request.stop) {
        return Err(stop_turn(page, turn, request.operation, false, err).await);
    }
    request.sent.mark(request.operation).await?;
    if let Some(err) = check_stop(&request.stop) {
        return Err(stop_turn(page, turn, request.operation, false, err).await);
    }
    tracker.mark_irrevocable();
    if delay.is_zero()
        && !request.force
        && let Some(input) = &request.human_input
    {
        if !text.is_empty() {
            human::press_sequentially(turn, input, text, (timing.clock, timing.end), &request.stop)
                .await?;
        }
        return Ok(FocusedOutcome::Done(Acted {
            password_filled: password,
            needs_human_pause: None,
            selected_values: Vec::new(),
        }));
    }
    let clock = timing.clock;
    let cdp = CdpPage::of(page);
    let call = Call::Action {
        operation: request.operation,
    };
    if delay.is_zero() && !request.stop.is_active() {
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
    } else if delay.is_zero() {
        for character in text.chars() {
            if let Some(err) = check_stop(&request.stop) {
                return Err(stop_turn(page, turn, request.operation, false, err).await);
            }
            if let Some(key) = keys::typed(character) {
                cdp.press_held(std::slice::from_ref(&key), turn.devices(), &call)
                    .await?;
            } else {
                turn.insert_text(character.encode_utf8(&mut [0; 4])).await?;
            }
        }
    } else {
        for character in text.chars() {
            if let Some(err) = check_stop(&request.stop) {
                return Err(stop_turn(page, turn, request.operation, false, err).await);
            }
            if let Some(key) = keys::typed(character) {
                let single = std::slice::from_ref(&key);
                cdp.keys_going((Press::Down, single), turn.devices(), &call)
                    .await?;
                let stopped = sleep_or_stop(clock, delay, &request.stop).await;
                cdp.keys_going((Press::Up, single), turn.devices(), &call)
                    .await?;
                if let Some(err) = stopped.or_else(|| check_stop(&request.stop)) {
                    return Err(stop_turn(page, turn, request.operation, false, err).await);
                }
            } else {
                if let Some(err) = sleep_or_stop(clock, delay, &request.stop).await {
                    return Err(stop_turn(page, turn, request.operation, false, err).await);
                }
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
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    value: &str,
    flags: FillFlags,
    timing: ActionTiming<'_>,
    tracker: &mut DispatchTracker<'_>,
) -> Result<FocusedOutcome, CallError> {
    let FillFlags {
        set_value,
        password,
    } = flags;
    if let Some(err) = check_stop(&request.stop) {
        return Err(stop_turn(page, turn, request.operation, false, err).await);
    }
    request.sent.mark(request.operation).await?;
    if let Some(err) = check_stop(&request.stop) {
        return Err(stop_turn(page, turn, request.operation, false, err).await);
    }
    if set_value {
        tracker.mark_tentative();
        return match set_picked(turn, value).await? {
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
    match &request.human_input {
        Some(input) if !value.is_empty() && !request.force => {
            human::fill(
                turn,
                input,
                value,
                (timing.clock, timing.end),
                &request.stop,
            )
            .await?;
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

/// Runs a ready pointer action (`Click`, `Tap`, `Hover`, `Check`, or
/// `PressAndHold`) inside a navigation watch when it can navigate. Returns
/// `Landed(watch)` so the caller drops `turn` before settling any navigation
/// (ADR 0085), `Suppressed(observed)` when proved neutralized so the guard may
/// retry, or `Uncertain(observed)` when delivery cannot be ruled out (#4783).
#[expect(
    clippy::too_many_lines,
    reason = "dispatches all guarded pointer action variants (Click, Check, Tap, Hover, PressAndHold) inside navigation watch"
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
    if let Some(err) = check_stop(&request.stop) {
        return Err(stop_turn(page, turn, request.operation, !forced, err).await);
    }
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
            if let Some(err) = check_stop(&request.stop) {
                return Err(stop_turn(page, turn, request.operation, !forced, err).await);
            }
            mark_pointer_dispatch(tracker);
            let mut watch = page.watch_gesture();
            let single_left = opts.button == MouseButton::Left && opts.click_count == 1;
            let dispatched = if single_left
                && !forced
                && let Some(input) = &request.human_input
            {
                if opts.delay.is_zero() {
                    let clicked = human::click(
                        turn,
                        input,
                        (target, viewport),
                        (timing.clock, timing.end),
                        &request.stop,
                    );
                    Box::pin(watch.during(clicked)).await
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
                        &request.stop,
                    );
                    Box::pin(watch.during(held)).await
                }
            } else {
                let clicked = dispatch_click(
                    page,
                    turn,
                    ClickDispatch {
                        at: target,
                        opts: *opts,
                        clock: timing.clock,
                        stop: &request.stop,
                        call: &call,
                    },
                );
                Box::pin(watch.during(clicked)).await
            };
            if let Err(error) = dispatched {
                if error.code() == CALL_CANCELLED.name {
                    return Err(stop_turn(page, turn, request.operation, !forced, error).await);
                }
                return Err(error);
            }
            let outcome = finish_pointer(page, &mut watch, turn, forced).await?;
            pointer_outcome(outcome, watch, true)
        }
        Action::Check(_) => {
            request.sent.mark(request.operation).await?;
            if let Some(err) = check_stop(&request.stop) {
                return Err(stop_turn(page, turn, request.operation, !forced, err).await);
            }
            mark_pointer_dispatch(tracker);
            let mut watch = page.watch_gesture();
            let clicked = dispatch_click(
                page,
                turn,
                ClickDispatch {
                    at: target,
                    opts: ClickOptions::default(),
                    clock: timing.clock,
                    stop: &request.stop,
                    call: &call,
                },
            );
            if let Err(error) = Box::pin(watch.during(clicked)).await {
                if error.code() == CALL_CANCELLED.name {
                    return Err(stop_turn(page, turn, request.operation, !forced, error).await);
                }
                return Err(error);
            }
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
            if let Some(err) = check_stop(&request.stop) {
                return Err(stop_turn(page, turn, request.operation, !forced, err).await);
            }
            request.sent.mark(request.operation).await?;
            if let Some(err) = check_stop(&request.stop) {
                return Err(stop_turn(page, turn, request.operation, !forced, err).await);
            }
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
            if let Some(err) = check_stop(&request.stop) {
                return Err(stop_turn(page, turn, request.operation, !forced, err).await);
            }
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
            if let Some(err) = check_stop(&request.stop) {
                return Err(stop_turn(page, turn, request.operation, !forced, err).await);
            }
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
                &request.stop,
            );
            if let Err(error) = Box::pin(watch.during(action)).await {
                if error.code() == CALL_CANCELLED.name {
                    return Err(stop_turn(page, turn, request.operation, !forced, error).await);
                }
                return Err(error);
            }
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
                    .map(|target| PendingDisarm::new(page, target)),
            )),
        }
    }
}

/// Parameters for [`dispatch_click`].
#[derive(Clone, Copy)]
struct ClickDispatch<'a> {
    at: Point,
    opts: ClickOptions,
    clock: &'a Clock,
    stop: &'a GestureStop,
    call: &'a Call,
}

/// Dispatches a pointer click with `dispatch.opts` at `dispatch.at`.
async fn dispatch_click(
    page: &PageDriver,
    turn: &mut Turn,
    dispatch: ClickDispatch<'_>,
) -> Result<(), CallError> {
    if let Some(err) = check_stop(dispatch.stop) {
        return Err(err);
    }
    let Point { x, y } = dispatch.at;
    let opts = dispatch.opts;
    if opts.button == MouseButton::Left && opts.click_count == 1 && opts.delay.is_zero() {
        return turn.pointer_click(x, y).await;
    }
    if opts.delay.is_zero() && (opts.click_count <= 1 || !dispatch.stop.is_active()) {
        return CdpPage::of(page)
            .mouse_click(
                MouseClick {
                    to: (x, y),
                    button: opts.button,
                    click_count: opts.click_count,
                },
                turn.devices(),
                dispatch.call,
            )
            .await;
    }
    dispatch_click_steps(&CdpPage::of(page), turn, dispatch).await
}

async fn dispatch_click_steps(
    cdp: &CdpPage,
    turn: &mut Turn,
    dispatch: ClickDispatch<'_>,
) -> Result<(), CallError> {
    let ClickDispatch {
        at: Point { x, y },
        opts,
        clock,
        stop,
        call,
    } = dispatch;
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
        if count > 1 && !opts.delay.is_zero() {
            if let Some(err) = sleep_or_stop(clock, opts.delay, stop).await {
                return Err(err);
            }
        } else if let Some(err) = check_stop(stop) {
            return Err(err);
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
        let stopped = if opts.delay.is_zero() {
            None
        } else {
            sleep_or_stop(clock, opts.delay, stop).await
        };
        // Always finish press and release as a matched pair (ADR 0151, #1960).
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
        if let Some(err) = stopped.or_else(|| check_stop(stop)) {
            return Err(err);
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

/// Sets `value` on the input the check made ready, as a person picks it,
/// firing `input` and `change`.
///
/// # Errors
///
/// `invalid_params` for a value the input does not take, which keeps its
/// own.
async fn set_picked(turn: &mut Turn, value: &str) -> Result<PickedOutcome, CallError> {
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
    let (step, bounds) = match wait.awaited {
        Awaited::State(state) => (Step::waiting_for(state), (None, None)),
        Awaited::Count(count) => (Step::Count, (count.min, count.max)),
    };
    if !wait.locator.frames.is_empty() {
        return frames::wait(
            page,
            &wait,
            step,
            check::WaitBounds::new(bounds.0, bounds.1),
            clock,
        )
        .await;
    }
    let window_left = wait.window.as_ref().map(Window::left);
    let window_progress = wait.window.as_ref().and_then(|w| w.progress.clone());
    let mut expired = std::pin::pin!(async {
        match window_left {
            Some(left) => sleep_window(clock, window_progress.as_ref(), left).await,
            None => std::future::pending::<()>().await,
        }
    });
    let mut last = Seen::Waiting {
        step,
        observed: "the page was not checked yet".to_owned(),
        matches: Vec::new(),
    };
    // One ask of the Page's owner grants every check of the wait.
    let checking = wait.owner.reads().await?.counting(Row::ActionCheckCommands);
    let slice = window_left.map_or(SLICE, |left| left.min(SLICE));
    let query =
        check::LocatorQueryRef::new(wait.locator.selector, wait.locator.by, wait.locator.steps);
    let wait_bounds = check::WaitBounds::new(bounds.0, bounds.1);
    let mut isolated_probed = false;
    loop {
        if window_left.is_some_and(|left| left.is_zero()) {
            return Err(wait_deadline_error(&wait, last));
        }
        let argument = check::wait_argument(
            query,
            step.as_str(),
            wait_bounds,
            slice,
            wait.test_id_attribute,
        );
        // Each wait check invokes the guard bundle kept once per document in
        // the guard's isolated world, sending no script source (ADR 0140's C3,
        // #1893, C3-2).
        let checked = tokio::select! {
            biased;
            res = checking.call_guard::<_, Seen>(&GUARD_BUNDLE, CALL_CHECK, &argument, wait.operation) => res?,
            () = &mut expired => return Err(wait_deadline_error(&wait, last)),
        };
        let Some(mut seen) = checked else {
            // The document went, or is not yet: checked again in the next.
            tokio::select! {
                biased;
                () = clock.sleep(slice.min(RECHECK)) => {}
                () = &mut expired => return Err(wait_deadline_error(&wait, last)),
            }
            continue;
        };
        if (matches!(
            seen,
            Seen::Waiting {
                step: Step::Attached | Step::Count,
                ..
            }
        ) || (matches!(seen, Seen::Ready { .. })
            && matches!(step, Step::Hidden | Step::Detached | Step::Count)))
            && let Some(isolated) = {
                let sync_mode = SyncMode::from_probed(isolated_probed);
                isolated_probed = true;
                tokio::select! {
                    biased;
                    res = Box::pin(probe_isolated_wait(page, &wait, step, bounds, &seen, sync_mode)) => res,
                    () = &mut expired => return Err(wait_deadline_error(&wait, last)),
                }
            }
        {
            seen = isolated;
        }
        match finish_wait_seen(wait.awaited, seen)? {
            std::ops::ControlFlow::Break(waited) => return Ok(waited),
            std::ops::ControlFlow::Continue(waiting) => last = waiting,
        }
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
        | Seen::Count { .. }) => Err(mismatched(&seen)),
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
        return frames::ask(owner, operation, locator, test_id_attribute, form, question).await;
    }
    let argument = check::wait_argument(
        check::LocatorQueryRef {
            selector: locator.selector,
            by: locator.by,
            steps: locator.steps,
        },
        question.action_name(),
        check::WaitBounds::default(),
        Duration::ZERO,
        test_id_attribute,
    );
    let reads = owner.reads().await?;
    let Some(seen) = reads
        .call_guard::<_, Seen>(&GUARD_BUNDLE, CALL_CHECK, &argument, operation)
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
    let argument = check::wait_argument(
        check::LocatorQueryRef {
            selector: locator.selector,
            by: locator.by,
            steps: locator.steps,
        },
        "count_now",
        check::WaitBounds::default(),
        Duration::ZERO,
        test_id_attribute,
    );
    let reads = owner.reads().await?;
    let Some(seen) = reads
        .call_guard::<_, Seen>(&GUARD_BUNDLE, CALL_CHECK, &argument, operation)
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
    mutates_in_check: bool,
}

/// Slice budget and shadow-sync mode for [`probe_isolated_action`].
#[derive(Clone, Copy)]
struct IsolatedProbeConfig {
    slice: Duration,
    sync_mode: SyncMode,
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
        mutates_in_check,
    } = mode;
    let Ok(ctx) = cdp.guard_world_on((&session, &frame_id)).await else {
        return None;
    };
    let mut child_seen = call_child_frame_action(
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
    if matches!(
        child_seen,
        Some(Seen::Waiting {
            step: Step::Attached,
            ..
        })
    ) && cdp.sync_closed_shadow_roots(&session, ctx, sync_mode).await
    {
        child_seen = call_child_frame_action(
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
    }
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

/// Fallback probe when the main frame's light DOM and open shadow roots found
/// no match for an action: resolves closed author shadow roots in the main
/// frame, then probes same-origin iframes and cross-origin OOPIFs (including
/// their closed shadow roots). Never runs when the main frame already matched,
/// keeping Shared path `C3` counts unchanged on normal pages (`#4227`/`#726`).
async fn probe_isolated_action(
    page: &PageDriver,
    turn: &mut Turn,
    request: &Request<'_>,
    human_scroll: bool,
    mut extras: CheckExtras<'_>,
    config: IsolatedProbeConfig,
    tracker: &mut DispatchTracker<'_>,
) -> Result<Option<Seen>, CallError> {
    let IsolatedProbeConfig { slice, sync_mode } = config;
    let cdp = CdpPage::of(page);
    let mutates_in_check = request.action.mutates_in_check();
    let target = Target::Locator(
        request.locator.selector,
        request.locator.by,
        request.locator.steps,
    );
    extras.fast_miss = true;
    let probe_arg = check::argument(
        target,
        request.action.kind(),
        slice,
        human_scroll,
        request.test_id_attribute,
        extras,
    );

    // 1. Closed author shadow roots in the main frame.
    if let Ok(main_ctx) = turn.main_guard_world().await
        && cdp.sync_main_closed_shadow_roots(main_ctx, sync_mode).await
    {
        if mutates_in_check {
            tracker.mark_tentative();
        }
        match turn.call_typed::<_, Seen>(&CHECK_SCRIPT, &probe_arg).await {
            Ok(Some(seen)) => {
                if mutates_in_check && is_pre_mutation_seen(&seen) {
                    tracker.clear_tentative();
                }
                if !matches!(
                    seen,
                    Seen::Waiting {
                        step: Step::Attached,
                        ..
                    }
                ) {
                    return Ok(Some(seen));
                }
            }
            Ok(None) => {
                if mutates_in_check {
                    tracker.mark_irrevocable();
                }
                return Err(no_value());
            }
            Err(Unanswered::WorldGone) => {
                if mutates_in_check {
                    tracker.mark_irrevocable();
                }
                return Ok(None);
            }
            Err(Unanswered::Failed(error)) => {
                if mutates_in_check {
                    tracker.mark_irrevocable();
                }
                return Err(error);
            }
        }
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
                sync_mode,
                mutates_in_check,
            },
            tracker,
        )
        .await
        {
            return Ok(Some(seen));
        }
    }
    Ok(None)
}

/// Calls `CHECK_SCRIPT` on the page's main frame for an isolated wait probe,
/// forgetting `ctx` in [`PageWorlds`] if `ContextGone`.
async fn call_main_isolated_wait<A: serde::Serialize + Sync>(
    cdp: &CdpPage,
    ctx: i64,
    probe_arg: &A,
) -> Option<Seen> {
    match cdp
        .call_in_world::<_, Seen>(ctx, &CHECK_SCRIPT, probe_arg)
        .await
    {
        Ok(Ok(seen)) => seen,
        Err(not_taken) if not_taken.context_gone() => {
            cdp.forget_main_guard_world(ctx);
            None
        }
        Ok(Err(_)) | Err(_) => None,
    }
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

/// Fallback probe for `locator.wait_for` / `locator.count` across closed
/// author shadow roots and child/OOPIF frames (`#4227`/`#726`).
#[expect(
    clippy::too_many_lines,
    reason = "handles hidden/detached, count summation, and attached/visible isolated probes"
)]
async fn probe_isolated_wait(
    page: &PageDriver,
    wait: &Wait<'_>,
    step: Step,
    bounds: (Option<u64>, Option<u64>),
    initial_seen: &Seen,
    sync_mode: SyncMode,
) -> Option<Seen> {
    let cdp = CdpPage::of(page);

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
        let main_synced = if let Ok(main_ctx) = cdp.main_guard_world().await {
            cdp.sync_main_closed_shadow_roots(main_ctx, sync_mode).await
        } else {
            false
        };
        let children = cdp.child_frames().await;
        if !main_synced && children.is_empty() {
            return None;
        }
        let mut total: u64 = if main_synced {
            let main_ctx = cdp.main_guard_world().await.ok()?;
            match call_main_isolated_wait(&cdp, main_ctx, &count_arg).await {
                Some(Seen::Ready { count: Some(count) }) => count,
                _ => 0,
            }
        } else if let Seen::Ready { count: Some(count) } = *initial_seen {
            count
        } else if let Ok(main_ctx) = cdp.main_guard_world().await {
            match call_main_isolated_wait(&cdp, main_ctx, &count_arg).await {
                Some(Seen::Ready { count: Some(count) }) => count,
                _ => 0,
            }
        } else {
            0
        };
        for child in &children {
            let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
                continue;
            };
            let _ = cdp
                .sync_closed_shadow_roots(&child.session, ctx, sync_mode)
                .await;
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
        check::LocatorQueryRef {
            selector: wait.locator.selector,
            by: wait.locator.by,
            steps: wait.locator.steps,
        },
        step.as_str(),
        check::WaitBounds {
            min: bounds.0,
            max: bounds.1,
        },
        Duration::ZERO,
        wait.test_id_attribute,
    );

    if matches!(step, Step::Hidden | Step::Detached) {
        if let Ok(main_ctx) = cdp.main_guard_world().await
            && cdp.sync_main_closed_shadow_roots(main_ctx, sync_mode).await
            && let Some(waiting @ Seen::Waiting { .. }) =
                call_main_isolated_wait(&cdp, main_ctx, &probe_arg).await
        {
            return Some(waiting);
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
            if cdp
                .sync_closed_shadow_roots(&child.session, ctx, sync_mode)
                .await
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

    if let Ok(main_ctx) = cdp.main_guard_world().await
        && cdp.sync_main_closed_shadow_roots(main_ctx, sync_mode).await
        && let Some(seen) = call_main_isolated_wait(&cdp, main_ctx, &probe_arg).await
        && let Some(ready) = record(seen)
    {
        return Some(ready);
    }

    for child in cdp.child_frames().await {
        let Ok(ctx) = cdp.guard_world_on((&child.session, &child.frame_id)).await else {
            continue;
        };
        let mut child_seen =
            call_isolated_wait(page, &cdp, &child.session, &child.frame_id, ctx, &probe_arg).await;
        if matches!(
            child_seen,
            Some(Seen::Waiting {
                step: Step::Attached,
                ..
            })
        ) && cdp
            .sync_closed_shadow_roots(&child.session, ctx, sync_mode)
            .await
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
