//! The driver (spec #577): a Session's pages driven over CDP. The
//! Session-level driver of ADR 0129 owns what every browser behind a
//! Session shares (its browser context, its pages, the commands they send,
//! each with its timeout and its record in the Run trace) and asks its
//! browser for one primitive, `connect()`, which yields the browser's CDP
//! connection: a browser the engine launched fills it here, a Browser host
//! later. The driver never enables `Runtime`: `page_events` does, on a page
//! whose `page.on` call listens to `console` or `page_error`, and nothing
//! turns it off again. The guard's script lives in an isolated world no
//! page script reaches (ADR 0019). A page's navigations run on its owner
//! (`page_navigation`), which this driver serves with the navigation
//! tracking (`navigation`), the call's deadline and its permit waits; the
//! back/forward cache is off at launch, so going back or forward always
//! loads its document again (ADR 0121). Every page reports itself focused,
//! so one behind another tab of its Session keeps its timers (ADR 0085's
//! question), and a headless browser's pages show the identity it shows
//! with a window (`identity`). Each browser attaches the engine to its
//! service workers before they run (`service_workers`; ADR 0121); a page's
//! owner attaches it to the page's out-of-process frames and dedicated
//! workers (`page_children`; ADR 0014). Each browser the
//! engine launches is graded against the shipped release table before a
//! Session uses it (`version_check`; ADR 0035). A page carries what Foxhound sets on it
//! (`page_value`): its lease check is asked before each command it sends,
//! and its waits for its navigation gate's permits count against none of
//! its deadlines (`permit_waits`). What is a browser's own, its service
//! workers, its popups and its hidden pages (`hidden_pages`), its owner's
//! value holds (ADR 0146); a panic of one of that owner's tasks is the
//! browser's crash (ADR 0148).
//!
//! Size: one page's driver, whose commands, navigations and turns all read
//! the page's one connection and state; its navigation tracking, worlds,
//! targets, service workers, hidden pages, endings, permit waits and how
//! a response the browser reports is read (`cdp_response`) are in their own
//! modules.

mod carry;
pub(crate) mod cdp_response;
mod emulation;
mod ending;
mod gestures;
mod hidden_pages;
pub(super) mod identity;

pub(crate) mod navigation;
mod page_reader;
mod permit_waits;
mod popups;
#[cfg(test)]
pub(crate) mod replay;
mod service_workers;
mod targets;
#[cfg(test)]
mod tests;
pub(crate) mod world;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::FutureExt as _;
use goodfetch_cdp::generated::{
    browser, emulation as cdp_emulation, fetch, network, page, runtime, storage, target,
};
use goodfetch_cdp::{
    Answer, Command, Connection, Failure, RawEvent, Refusal, SessionId as TargetSession,
    Subscription, SubscriptionEnd,
};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::tasks::{self, TaskOwner, TaskStarter};
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::BrowserExit;
use goodfetch_protocol::settings::{
    TIMEOUT_ACTION, TIMEOUT_CLOSE, TIMEOUT_LAUNCH, TIMEOUT_NAVIGATION,
};
use tokio::sync::{OnceCell, watch};
use tokio_util::sync::CancellationToken;

use crate::sync::{AsyncMutex as Mutex, Mutex as SyncMutex, Ordering, StaticAtomicU64};

pub(crate) use self::carry::{CookieOp, Origins};
pub(crate) use self::ending::{ENDING_KNOWN_WITHIN, Lost};
pub(crate) use self::gestures::{GestureSettled, GestureWatch};
use self::hidden_pages::HiddenPages;
pub(crate) use self::navigation::{Arrived, ArrivedDocument, browser_id, hop_id};
pub(crate) use self::page_reader::{ClosedShadowDecision, ClosedShadowResync, SyncMode};
use self::page_reader::{ClosedShadowKey, PageReader};
use self::permit_waits::PermitWaits;
use self::popups::{AttachDisposition, SessionKey};
pub(crate) type LentTargetsGuard = self::popups::LentTargetsGuard<OnPopup>;
pub(crate) use self::targets::{mouse_event, pointer_click};
use super::borrowed::{self, CdpUrl, ConnectError, ConnectedBorrowed};
use super::failures::call_error;
use super::launch::{LocalBrowserConfig, launch};
use super::provider_limits::{PermitOutcome, ProviderLimits, ProviderPermit};
use super::{FrameId, TargetId};
use crate::browser_run::BrowserRun;
use crate::egress_relay::EgressRelay;
use crate::emulation::SessionEmulation;
use crate::errors::Call;
use crate::page_value::{self, PageValue};
use crate::page_worlds::PageWorlds;
use crate::proxy::{ProxyPermit, SessionProxy};
use identity::{Emulated, Identity};

/// Unique identifier of a connected [`Browser`], used to route attached worker
/// targets back to the browser that owns them without storing a [`Browser`]
/// inside [`AttachedTarget`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct BrowserId(u64);

static NEXT_BROWSER_ID: StaticAtomicU64 = StaticAtomicU64::new(1);
static NEXT_SESSION_KEY: StaticAtomicU64 = StaticAtomicU64::new(1);

impl SessionKey {
    fn next() -> Self {
        Self(NEXT_SESSION_KEY.fetch_add(1, Ordering::Relaxed))
    }
}

impl BrowserId {
    fn next() -> Self {
        Self(NEXT_BROWSER_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// A page or worker target attached by the browser, carrying its browser's ID,
/// CDP session, browser context, and target ID so a Session or interception
/// handler can wrap it in a [`PageDriver`] without creating a callback cycle
/// back into [`Browser`] or [`PageDriver`].
pub(crate) struct AttachedTarget {
    browser_id: BrowserId,
    session: TargetSession,
    context: browser::BrowserContextID,
    target_id: target::TargetID,
}

impl AttachedTarget {
    fn new(
        browser_id: BrowserId,
        session: TargetSession,
        context: browser::BrowserContextID,
        target_id: target::TargetID,
    ) -> Self {
        Self {
            browser_id,
            session,
            context,
            target_id,
        }
    }

    /// The browser that attached this target.
    pub(crate) fn browser_id(&self) -> BrowserId {
        self.browser_id
    }

    /// Unwraps the target's CDP session, browser context, and target ID.
    pub(super) fn into_parts(self) -> (TargetSession, browser::BrowserContextID, target::TargetID) {
        (self.session, self.context, self.target_id)
    }

    #[cfg(test)]
    pub(crate) fn played(
        browser_id: BrowserId,
        session: TargetSession,
        context: browser::BrowserContextID,
        target_id: target::TargetID,
    ) -> Self {
        Self::new(browser_id, session, context, target_id)
    }
}

/// What a browser context's Session does with a page target one of the
/// context's pages opened, before it runs.
pub(crate) trait PopupHandler: Send + Sync {
    /// Whether the page whose target is `opener` is, or was, one of the
    /// Session's: only such a page's popups are the Session's.
    fn holds(&self, opener: TargetId) -> Pin<Box<dyn Future<Output = bool> + Send>>;

    /// Takes the popup `target`, which the page whose target is `opener`
    /// opened, in as a page of the Session: whether it did.
    fn take_in(
        &self,
        target: AttachedTarget,
        opener: TargetId,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>>;

    /// Takes a library-created tab (`Target.createTarget` on a Lent page)
    /// into the Session under its `Fetch` interception, domain policy, Filter
    /// lists, and `NavigationGate` before letting it run, without publishing a
    /// `page.popup` event (ADR 0089).
    fn take_in_lent(
        &self,
        target: AttachedTarget,
        lent_page: TargetId,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>>;
}

/// A browser context's handler of its popups.
pub(crate) type OnPopup = Arc<dyn PopupHandler>;

/// What one service or shared worker's Session does once the browser
/// attached the engine to it, before it runs: given the attached worker
/// target and the token cancelled once the worker's target goes, it answers
/// whether the interception now holds the worker's requests, whose tasks start
/// on the identity it is given, its browser's owner's (ADR 0146). A worker it
/// does not hold never runs: the domain policy fails closed (ADR 0014).
pub(crate) type OnWorker = Arc<
    dyn Fn(
            AttachedTarget,
            CancellationToken,
            RunIdentity,
        ) -> Pin<Box<dyn Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

/// What becomes of a browser context's service workers.
#[derive(Clone)]
pub(crate) enum ServiceWorkers {
    /// They run, each first handed to its Session's interception.
    Allow(OnWorker),
    /// None runs: the fetch of each one's script fails.
    Block,
}

/// Suspends `timeout.navigation` and holds the crawl-handler lease while an
/// operation excluded from both (such as the Challenge ladder, ADRs 0080 and
/// 0093) runs.
pub(crate) struct ExcludedWait {
    _permit: Option<permit_waits::Waiting>,
    _lease: Option<goodfetch_engine::lease::PermitWait>,
}

/// No bound of a command's own: its call's deadline bounds it, such as a
/// navigation's, or none, as Playwright's `evaluate` has none, and then
/// the call ends when its Client cancels it, or with its page or its
/// browser.
const UNBOUNDED: Duration = Duration::MAX;

/// Whether the browser shows a page the engine opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Visibility {
    /// Shown, as a program's page is.
    Visible,
    /// Shown nowhere (`Target.createTarget`'s `hidden`), as an engine page
    /// is: a hidden page has no icon to show, so Chromium never asks its
    /// document's site for `/favicon.ico`, a request that leaves past the
    /// page's interception once that stops (ticket #1608).
    Hidden,
}

/// The deadlines of a Run's settings that its browser's commands wait under
/// (ADRs 0059 and 0080): a command the browser leaves unanswered past its
/// call's raises `deadline_exceeded` naming its setting.
pub(crate) struct Deadlines {
    /// `timeout.launch`: the bound of each command of bringing the browser
    /// up, its identity read included, and of that read's page load.
    launch: Deadline,
    /// `timeout.navigation`: a navigation's, and the bound of each command
    /// of opening a page, reading its document or its history, and of the
    /// engine's own closing commands.
    navigation: Deadline,
    /// `timeout.action`: each command of a locator action's.
    action: Deadline,
    /// `timeout.close`: how long a lost browser's exit is waited for, to
    /// name it.
    close: Deadline,
}

impl Deadlines {
    /// The deadlines of `run`'s settings.
    fn of(run: &RunIdentity) -> Arc<Self> {
        let settings = run.settings().map(RunSettings::resolved);
        Arc::new(Self {
            launch: Deadline::of_resolved(settings, &TIMEOUT_LAUNCH),
            navigation: Deadline::of_resolved(settings, &TIMEOUT_NAVIGATION),
            action: Deadline::of_resolved(settings, &TIMEOUT_ACTION),
            close: Deadline::of_resolved(settings, &TIMEOUT_CLOSE),
        })
    }

    /// The deadline the commands of `call` wait under.
    fn of_call(&self, call: &Call) -> &Deadline {
        match call {
            Call::Launch { .. } => &self.launch,
            Call::OpenPage { .. } | Call::Document | Call::Navigation { .. } | Call::History => {
                &self.navigation
            }
            Call::Action { .. } => &self.action,
        }
    }

    /// How long one command of `call` may go unanswered: a navigation's
    /// commands as long as the navigation goes on, since the navigation's
    /// own deadline, which leaves out its waits for permits, bounds them;
    /// any other's its call's deadline.
    fn command_limit(&self, call: &Call) -> Duration {
        match call {
            Call::Navigation { .. } => UNBOUNDED,
            Call::Launch { .. }
            | Call::OpenPage { .. }
            | Call::Document
            | Call::History
            | Call::Action { .. } => self.of_call(call).duration(),
        }
    }
}

/// Main-world new-document fallback used only when a launched browser refuses
/// `Browser.setGlobalPrivacyControl` as unsupported (`-32000` / `-32601`,
/// e.g. distribution Chromium 156): exposes `navigator.globalPrivacyControl`
/// as `true` to match the `Sec-GPC: 1` extra HTTP header.
const GPC_FALLBACK_SCRIPT: &str = "(() => {\
    Object.defineProperty(Navigator.prototype, 'globalPrivacyControl', {\
        get: () => true,\
        enumerable: true,\
        configurable: true,\
    });\
})();";

/// The isolated world of the guard and every engine script (ADR 0019).
pub(crate) const GUARD_WORLD: &str = "goodfetch-guard";

/// What the guard's world holds before the guard does: a marker, which no
/// page script can read, as the Proving ground's CDP probe checks, plus an
/// early capture hook installed on `window` before any page script runs so
/// `check.js` can prove whether an intercepted event was suppressed before
/// any site listener could observe it (ADR 0019, #4783).
pub(crate) const GUARD_MARKER: &str = r#"globalThis.__goodfetch_guard__ = true;
(() => {
  const key = Symbol.for("goodfetch.guard.hook");
  if (globalThis[key]) return;
  const types = [
    "pointerdown", "pointerup", "pointermove", "pointerenter",
    "mousedown", "mouseup", "mousemove", "mouseenter",
    "click", "auxclick", "dblclick", "contextmenu", "touchstart", "touchend",
  ];
  const early =
    document.readyState === "loading" &&
    !document.documentElement &&
    document.scripts.length === 0;
  const hook = { early, types, active: null };
  const dispatch = (event) => {
    const active = hook.active;
    if (active) active(event);
  };
  for (const type of types) window.addEventListener(type, dispatch, true);
  globalThis[key] = hook;
})();"#;

/// A pipelined command already queued in submission order by [`Browser::start`],
/// carrying its start instant and deadline so [`Browser::finish`] can run
/// `#2328`'s [`Refusal::PageNotActive`] retry within the same caller budget.
pub(crate) struct Started<T> {
    answer: Answer<T>,
    at: tokio::time::Instant,
    limit: Duration,
}

/// Pending CDP answer paired with its params for one pipelined emulation
/// command started by [`Browser::start_emulation`], so [`Browser::finish_emulation`]
/// can retry on [`Refusal::PageNotActive`] (#2328, #4054).
enum EmulationAnswer {
    SetDeviceMetricsOverride(
        Box<cdp_emulation::SetDeviceMetricsOverrideParams>,
        Started<cdp_emulation::SetDeviceMetricsOverrideReturns>,
    ),
    ClearDeviceMetricsOverride(
        cdp_emulation::ClearDeviceMetricsOverrideParams,
        Started<cdp_emulation::ClearDeviceMetricsOverrideReturns>,
    ),
    SetTouchEmulationEnabled(
        cdp_emulation::SetTouchEmulationEnabledParams,
        Started<cdp_emulation::SetTouchEmulationEnabledReturns>,
    ),
    SetEmulatedMedia(
        cdp_emulation::SetEmulatedMediaParams,
        Started<cdp_emulation::SetEmulatedMediaReturns>,
    ),
    SetScriptExecutionDisabled(
        cdp_emulation::SetScriptExecutionDisabledParams,
        Started<cdp_emulation::SetScriptExecutionDisabledReturns>,
    ),
    SetLocaleOverride(
        cdp_emulation::SetLocaleOverrideParams,
        Started<cdp_emulation::SetLocaleOverrideReturns>,
    ),
    SetTimezoneOverride(
        cdp_emulation::SetTimezoneOverrideParams,
        Started<cdp_emulation::SetTimezoneOverrideReturns>,
    ),
    SetGeolocationOverride(
        cdp_emulation::SetGeolocationOverrideParams,
        Started<cdp_emulation::SetGeolocationOverrideReturns>,
    ),
    ClearGeolocationOverride(
        cdp_emulation::ClearGeolocationOverrideParams,
        Started<cdp_emulation::ClearGeolocationOverrideReturns>,
    ),
    EmulateNetworkConditions(
        network::EmulateNetworkConditionsParams,
        Started<network::EmulateNetworkConditionsReturns>,
    ),
}

/// Whether the engine alone drives a browser or other code may also read and
/// drive it (ADRs 0056 and 0114).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BrowserOwnership {
    /// Only the engine drives this browser (launched, local CDP, or exclusive `cdp_url`).
    Exclusive,
    /// Other code may also drive this browser (`running_browser`, `run.borrow()`,
    /// or non-exclusive `cdp_url`).
    Shared,
}

/// Which Chromium build a connected browser runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BrowserBuild {
    Full,
    HeadlessShell,
}

/// How this browser applies Global Privacy Control to prepared pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GpcDelivery {
    /// Browser handles GPC natively (or GPC is disabled); pages need no extra
    /// header or init-script override.
    Native,
    /// `Browser.setGlobalPrivacyControl` was refused as unsupported
    /// (`-32000` / `-32601`, e.g. distribution Chromium 156); every prepared
    /// page applies `Network.setExtraHTTPHeaders` (`Sec-GPC: 1`) plus a
    /// new-document `navigator.globalPrivacyControl` override.
    PageFallback,
}

/// Immutable per-browser state shared by every [`Browser`] handle and
/// referenced weakly by [`WeakBrowser`].
pub(crate) struct BrowserShared {
    id: BrowserId,
    connection: Connection,
    exit: watch::Receiver<Option<BrowserExit>>,
    executable: String,
    /// The identity a headless browser's pages show; `None` with a window.
    identity: Option<Identity>,
    /// What it reports as its product, such as
    /// `HeadlessChrome/131.0.6778.85`, once it answered.
    product: Option<Arc<str>>,
    /// Its process's ID.
    process: Option<u32>,
    /// Cancelled once the engine closes it, so its exit is not a loss.
    closing: CancellationToken,
    /// Whether the engine launched it, so its process's exit tells a quit
    /// from a crash; a Borrowed browser's ended connection is its quit
    /// (spec #594's decision 11).
    launched: bool,
    /// Whether other code may also drive this browser (ADRs 0056 and 0114).
    ownership: BrowserOwnership,
    /// Whether this browser uses its default browser context (a Borrowed
    /// browser or a profile-directory launch), where `Target.createTarget`
    /// omits `browserContextId`.
    default_context: bool,
    /// Whether this connection is to an engine-managed local CDP WebSocket
    /// server (Lightpanda, issue 1653), which does not host out-of-process
    /// child targets or service workers and treats `Target.setAutoAttach`
    /// globally without target filtering.
    local_cdp: bool,
    /// Which Chromium build this browser runs: `chrome-headless-shell`
    /// defaults downloads to `deny` with events disabled (#3298).
    build: BrowserBuild,
    /// How this browser delivers Global Privacy Control to prepared pages.
    gpc_delivery: GpcDelivery,
    /// Its own state, its owner's: its service workers, its popups, its
    /// hidden pages.
    state: Arc<BrowserState>,
    /// Cancelled once the reader of its own events, its workers' and new
    /// pages' attachments, fell 4,096 events behind: what it attached
    /// meanwhile may wait for the engine forever, so its pool takes it out
    /// of service (spec #2256, #3261).
    root_fell_behind: CancellationToken,
    /// Its Run's deadlines, which its commands wait under.
    deadlines: Arc<Deadlines>,
    /// Its Run's clock, bounding retry loops without reading wall time directly
    /// (ADR 0059).
    clock: Clock,
    /// Its Run's Counted work, where its commands and its pages' reads
    /// count (ADR 0140's C2, C3 and C7).
    work: CountedWork,
}

/// Weak reference to a connected [`Browser`]'s shared state, held by a
/// Session's interception so attached workers can be wrapped without retaining
/// evicted or stopped browsers or forming a reference cycle.
#[derive(Clone)]
pub(crate) struct WeakBrowser(Weak<BrowserShared>);

impl WeakBrowser {
    /// Whether the underlying browser is still live.
    pub(crate) fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// Upgrades to the browser's shared state if the browser is still live.
    pub(super) fn upgrade_shared(&self) -> Option<Arc<BrowserShared>> {
        self.0.upgrade()
    }
}

/// A browser's CDP connection as the driver uses it.
#[derive(Clone)]
pub(crate) struct Browser {
    shared: Arc<BrowserShared>,
    /// The request value of the page this connection drives, whose lease
    /// check, when it has one, is asked before each command it sends; none
    /// on the browser's own connection (ADR 0087).
    request: Option<RequestValue>,
    /// The row each command it sends counts on as well: a guarded action's
    /// attempt, by its kind (ADR 0140's C3), or a guard's check; none on
    /// every other handle.
    counting: Option<Row>,
}

impl std::ops::Deref for Browser {
    type Target = BrowserShared;

    fn deref(&self) -> &Self::Target {
        &self.shared
    }
}

tokio::task_local! {
    /// Set `true` while a page opens: each command sent meanwhile, awaited in
    /// turn, counts on `C7.opening_commands` (ADR 0140). Set `false` inside
    /// per-Session relay authentication priming, which counts once per Session
    /// on `C7.relay_auth_pages` (#1895), and inside a `stealth` Session page's
    /// Fingerprint method setup, which counts on `C7.stealth_setup_commands`
    /// (#4621). Work the opening spawns, which it does not await, counts
    /// nothing there.
    static OPENING: bool;

    /// Set `true` while a `stealth` Session page applies its Fingerprint
    /// method during opening (`emulate_opening` or stealth init-script setup):
    /// each command sent meanwhile counts on `C7.stealth_setup_commands`
    /// instead of `C7.opening_commands` (ADR 0140, #4621).
    static STEALTH_SETUP: bool;

    /// Set while a page releases to become a Spare page: each command sent
    /// meanwhile counts on `C7.release_commands` (ADR 0143).
    static RELEASING: ();

    /// Set while a browser-fetch HTTP hop runs: each command sent meanwhile
    /// counts on `C7.hop_commands` (ADR 0143; #3266).
    static HOP: ();
}

/// Runs `opening`, a page's opening, from its target's creation to its last
/// set-up, counting each command it sends on `C7.opening_commands` and
/// each task it starts on `C7.page_tasks`, on `work`, its Run's.
/// The opening is boxed, once a page: its two scopes would otherwise grow
/// every future that awaits it.
pub(crate) async fn counted_as_opening<F: Future>(work: &CountedWork, opening: F) -> F::Output {
    let opening = Box::pin(OPENING.scope(true, opening));
    tasks::counting_starts(work.clone(), Row::PageTasks, opening).await
}

/// Runs `setup`, a `stealth` Session page's Fingerprint method setup
/// (`emulate_opening` or stealth init-script registration), counting each CDP
/// command it sends on `C7.stealth_setup_commands` and excluding those
/// commands from `C7.opening_commands` (ADR 0140, #4621).
pub(crate) async fn counted_as_stealth_setup<F: Future>(setup: F) -> F::Output {
    Box::pin(OPENING.scope(false, STEALTH_SETUP.scope(true, setup))).await
}

/// Runs `releasing`, a page's release work to become a Spare page, counting
/// each CDP command it sends on `C7.release_commands` (ADR 0143).
pub(crate) async fn counted_as_releasing<F: Future>(releasing: F) -> F::Output {
    Box::pin(RELEASING.scope((), releasing)).await
}

/// Runs `hop`, a browser-fetch HTTP hop, counting each CDP command it sends
/// on `C7.hop_commands` (ADR 0143; #3266).
pub(crate) async fn counted_as_hop<F: Future>(hop: F) -> F::Output {
    Box::pin(HOP.scope((), hop)).await
}

/// What is a browser's own, which its owner's value holds and every handle
/// of the browser shares (ADR 0146): its service workers, its popups and
/// its hidden pages, and whether the engine treats it as crashed.
#[derive(Default)]
struct BrowserState {
    /// Its service workers, which it attaches the engine to (ADR 0121).
    service_workers: service_workers::ServiceWorkerChoices<ServiceWorkers, OnWorker>,
    /// What each browser context does with the popups its pages open.
    popups: popups::Popups<OnPopup>,
    /// Each browser context's Session emulation settings, for popups.
    emulations: self::emulation::ContextEmulations,
    /// Its hidden pages still open, by their browser context.
    hidden: HiddenPages,
    /// Cancelled once a task of its owner panicked: the engine treats the
    /// browser as crashed, so its connection's end reads as a crash
    /// whatever its exit (ADR 0148).
    panicked: CancellationToken,
    /// The browser's task starter, which runs cleanup commands spawned on
    /// drop (such as closing a cancelled target or context); `None` only on
    /// an in-process test [`Browser::played`].
    tasks: Option<TaskStarter>,
    /// Sessions currently guarded by pre-adopt `Fetch.enable` during `noopener`
    /// popup adoption (`handle_popup_attach`). When Session interception takes
    /// over `Fetch` via `Fetch.enable` on the session, its token is cancelled
    /// so the pre-adopt aborter hands off cleanly with zero unintercepted gap
    /// (ADR 0089 D3).
    pre_adopt_fetch: SyncMutex<BTreeMap<String, CancellationToken>>,
}

/// Active pre-adopt `Fetch` guard for a `noopener` popup (`waitingForDebugger:
/// true`, `canAccessOpener: false`). Keeps pre-adopt `Fetch.enable` active and
/// aborts every `Fetch.requestPaused` across `Runtime.runIfWaitingForDebugger`,
/// `prepare_page`, and `handler.take_in` until either Session interception
/// installs its own `Fetch.enable` (cancelling `handed_off` with zero
/// unintercepted gap) or the guard disables pre-adopt `Fetch` / closes the
/// rejected target (ADR 0089 D3).
struct PreAdoptFetch {
    state: Arc<BrowserState>,
    session_id: String,
    events: Subscription,
    handed_off: CancellationToken,
    deferred: Option<(String, Option<String>)>,
}

impl PreAdoptFetch {
    fn new(state: Arc<BrowserState>, session: &TargetSession, events: Subscription) -> Self {
        let handed_off = CancellationToken::new();
        state
            .pre_adopt_fetch
            .lock()
            .insert(session.0.clone(), handed_off.clone());
        Self {
            state,
            session_id: session.0.clone(),
            events,
            handed_off,
            deferred: None,
        }
    }

    fn was_handed_off(&self) -> bool {
        self.handed_off.is_cancelled()
    }
}

impl Drop for PreAdoptFetch {
    fn drop(&mut self) {
        if let Some(mut map) = self.state.pre_adopt_fetch.lock_on_drop() {
            map.remove(&self.session_id);
        }
    }
}

impl BrowserState {
    fn with_tasks(tasks: TaskStarter) -> Self {
        Self {
            tasks: Some(tasks),
            ..Self::default()
        }
    }
}

#[cfg(test)]
impl Browser {
    /// A browser no Run holds, over `connection`, under the timeouts'
    /// declared defaults, as a test plays one in process.
    fn played(connection: Connection) -> Self {
        Self::played_on(connection, CountedWork::default())
    }

    /// As [`Self::played`], sharing `work` with the played connection so
    /// `PageDriver::work` sees CDP-layer counts alongside page-layer counts.
    fn played_on(connection: Connection, work: CountedWork) -> Self {
        Self::new(BrowserShared {
            id: BrowserId::next(),
            connection,
            exit: watch::channel(None).1,
            executable: "played".to_owned(),
            identity: None,
            product: None,
            process: None,
            closing: CancellationToken::new(),
            launched: true,
            ownership: BrowserOwnership::Exclusive,
            default_context: false,
            local_cdp: false,
            build: BrowserBuild::Full,
            gpc_delivery: GpcDelivery::Native,
            state: Arc::default(),
            root_fell_behind: CancellationToken::new(),
            deadlines: Arc::new(Deadlines {
                launch: Deadline::declared(&TIMEOUT_LAUNCH),
                navigation: Deadline::declared(&TIMEOUT_NAVIGATION),
                action: Deadline::declared(&TIMEOUT_ACTION),
                close: Deadline::declared(&TIMEOUT_CLOSE),
            }),
            clock: Clock::system(),
            work,
        })
    }

    /// Replaces this test browser's clock (e.g. with a paused test [`Clock`]).
    fn with_clock(mut self, clock: Clock) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("invariant: test browser clock is set before the handle is shared")
            .clock = clock;
        self
    }
}

#[cfg(test)]
impl PageDriver {
    /// The driver of the page whose session is [`replay::SESSION`] and main
    /// frame [`replay::FRAME`], in a browser no Run holds, over
    /// `connection`, as a test plays one in process: its reader is read
    /// once the test runs [`PageDriver::reading`].
    pub(crate) fn played(connection: Connection) -> Self {
        Self::played_on(connection, CountedWork::default())
    }

    /// As [`Self::played`], sharing `work` with the played connection.
    pub(crate) fn played_on(connection: Connection, work: CountedWork) -> Self {
        let browser = Browser::played_on(connection, work);
        let session = TargetSession(replay::SESSION.to_owned());
        Self::new(
            browser,
            session,
            SessionEgress::default(),
            "context".to_owned(),
            replay::FRAME.to_owned(),
            SessionKey(0),
        )
    }

    /// Attaches `proxy` to this played test driver's Session egress.
    pub(crate) fn with_proxy(mut self, proxy: Arc<SessionProxy>) -> Self {
        Arc::make_mut(&mut self.shared).egress.proxy = Some(proxy);
        self
    }
}

impl Browser {
    /// Wraps immutable per-browser state in a fresh [`Browser`] handle with no
    /// page-specific request value or command counting.
    fn new(shared: BrowserShared) -> Self {
        Self::from_shared(Arc::new(shared))
    }

    /// Reconstructs a [`Browser`] handle from shared per-browser state with no
    /// page-specific request value or command counting.
    fn from_shared(shared: Arc<BrowserShared>) -> Self {
        Self {
            shared,
            request: None,
            counting: None,
        }
    }

    /// This browser's unique identifier.
    fn id(&self) -> BrowserId {
        self.shared.id
    }

    /// A clone of this browser handle stripped of page-specific request value
    /// and command counting.
    fn detached(&self) -> Self {
        Self::from_shared(Arc::clone(&self.shared))
    }

    /// Weak reference to this browser's shared state.
    fn downgrade(&self) -> WeakBrowser {
        WeakBrowser(Arc::downgrade(&self.shared))
    }

    /// Returns this browser handle carrying `request`, whose lease check is
    /// asked before each command it sends.
    fn with_request(self, request: RequestValue) -> Self {
        Self {
            shared: self.shared,
            request: Some(request),
            counting: self.counting,
        }
    }

    /// Returns this browser handle with each command also counted on `row`.
    fn with_counting(self, row: Row) -> Self {
        Self {
            shared: self.shared,
            request: self.request,
            counting: Some(row),
        }
    }

    /// Sets the headless window identity during connect, before the browser
    /// handle is shared with watchers or pages.
    fn set_identity(&mut self, identity: Identity) {
        Arc::get_mut(&mut self.shared)
            .expect("invariant: browser identity is set before the handle is shared")
            .identity = Some(identity);
    }

    /// Sets the reported CDP product string during connect, before the browser
    /// handle is shared with watchers or pages.
    fn set_product(&mut self, product: Arc<str>) {
        Arc::get_mut(&mut self.shared)
            .expect("invariant: browser product is set before the handle is shared")
            .product = Some(product);
    }

    /// Sets how this browser delivers Global Privacy Control during connect,
    /// before the browser handle is shared with watchers or pages.
    fn set_gpc_delivery(&mut self, gpc_delivery: GpcDelivery) {
        Arc::get_mut(&mut self.shared)
            .expect("invariant: browser GPC delivery is set before the handle is shared")
            .gpc_delivery = gpc_delivery;
    }

    /// Enables Global Privacy Control via `Browser.setGlobalPrivacyControl`,
    /// returning [`GpcDelivery::Native`] when native CDP GPC succeeded and
    /// [`GpcDelivery::PageFallback`] when the browser refused the method as
    /// unsupported (`-32000` / `-32601`, e.g. distribution Chromium 156) so
    /// pages apply the header + JS fallback instead of failing browser launch.
    async fn enable_gpc_or_fallback(&self) -> Result<GpcDelivery, CallError> {
        let call = self.launching();
        let limit = self.deadlines.command_limit(&call);
        match self
            .try_send_within(
                None,
                &browser::SetGlobalPrivacyControlParams { gpc: true },
                limit,
            )
            .await
        {
            Ok(_) => Ok(GpcDelivery::Native),
            Err(Failure::Refused { code, .. }) if matches!(code, -32000 | -32601) => {
                tracing::debug!(
                    code,
                    executable = %self.executable,
                    "Browser.setGlobalPrivacyControl unsupported; falling back to Sec-GPC header and navigator.globalPrivacyControl init script"
                );
                Ok(GpcDelivery::PageFallback)
            }
            Err(failure) => Err(self.failed(&call, &failure).await),
        }
    }

    /// Sends `params` on `session` within the deadline of `call`; a failure
    /// raises the code of `call`.
    async fn send<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        call: &Call,
    ) -> Result<C::Returns, CallError> {
        let limit = self.deadlines.command_limit(call);
        match self.try_send_within(session, params, limit).await {
            Ok(returned) => Ok(returned),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Sends `params` on `session`, answering the failure itself, for a caller that acts on some failures: the
    /// caller's own deadline bounds it, such as a navigation's, which
    /// leaves out its waits for permits while the browser holds back its
    /// `Page.navigate`, and the connection's end ends it.
    async fn try_send<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
    ) -> Result<C::Returns, Failure> {
        self.try_send_within(session, params, UNBOUNDED).await
    }

    /// Sends `params` on `session` as [`Self::send`] does, without counting
    /// `Fetch` domain setup commands on per-request `C5.*` rows (#1895).
    async fn send_browser_setup<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        call: &Call,
    ) -> Result<C::Returns, CallError> {
        let limit = self.deadlines.command_limit(call);
        let result = match self.leased::<C>() {
            Ok(()) => {
                self.counted();
                self.connection
                    .send_browser_setup(session, params, limit)
                    .await
            }
            Err(failure) => Err(failure),
        };
        match result {
            Ok(returned) => Ok(returned),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Sends `params` on `session`, waiting for its answer at most `limit`,
    /// answering the failure itself. When Chromium refuses a page-session
    /// command with [`Refusal::PageNotActive`] ("Not attached to an active
    /// page") while a navigation's document commits, waits for the navigation
    /// to finish via a round trip into the renderer (`Runtime.getIsolateId`)
    /// and retries up to 5 times (issue #2328).
    async fn try_send_within<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        limit: Duration,
    ) -> Result<C::Returns, Failure> {
        self.leased::<C>()?;
        self.counted();
        let started = self.clock.now();
        match self.connection.send(session, params, limit).await {
            Err(
                failure @ Failure::Refused {
                    refusal: Refusal::PageNotActive,
                    ..
                },
            ) => match session {
                Some(target) => {
                    Box::pin(self.retry_when_active(target, params, limit, started, failure)).await
                }
                None => Err(failure),
            },
            outcome => outcome,
        }
    }

    /// Cold retry path for [`Self::try_send_within`]: boxed at the call site
    /// so every `try_send_within` caller's future stays small (`large_futures`).
    async fn retry_when_active<C: Command>(
        &self,
        target: &TargetSession,
        params: &C,
        limit: Duration,
        started: tokio::time::Instant,
        initial: Failure,
    ) -> Result<C::Returns, Failure> {
        /// Maximum retries after waiting out a navigation transition.
        const MAX_PAGE_NOT_ACTIVE_RETRIES: usize = 5;

        let remaining = || -> Result<Duration, Failure> {
            if limit == UNBOUNDED {
                return Ok(UNBOUNDED);
            }
            let elapsed = self.clock.now().saturating_duration_since(started);
            let left = limit.saturating_sub(elapsed);
            if left.is_zero() {
                Err(Failure::TimedOut {
                    method: Cow::Borrowed(C::METHOD),
                })
            } else {
                Ok(left)
            }
        };

        let mut last = initial;
        for _ in 0..MAX_PAGE_NOT_ACTIVE_RETRIES {
            if self.closing.is_cancelled() {
                return Err(last);
            }
            self.leased::<C>()?;
            let wait_limit = remaining()?.min(self.deadlines.navigation.duration());
            // DevTools holds back commands routed to the renderer from a
            // navigation's start until the browser finishes making the new
            // document active, so one round trip answers once the page is
            // active again (or fails if the target/renderer really died).
            if let Err(wait_failure) = self
                .connection
                .send(Some(target), &runtime::GetIsolateIdParams {}, wait_limit)
                .await
            {
                match wait_failure {
                    Failure::TimedOut { .. } if limit != UNBOUNDED => {
                        return Err(Failure::TimedOut {
                            method: Cow::Borrowed(C::METHOD),
                        });
                    }
                    Failure::Disconnected
                    | Failure::TimedOut { .. }
                    | Failure::Refused {
                        refusal: Refusal::TargetGone,
                        ..
                    } => return Err(wait_failure),
                    _ => {}
                }
            }
            self.leased::<C>()?;
            let retry_limit = remaining()?;
            match self
                .connection
                .send(Some(target), params, retry_limit)
                .await
            {
                Err(Failure::TimedOut { .. }) if limit != UNBOUNDED => {
                    return Err(Failure::TimedOut {
                        method: Cow::Borrowed(C::METHOD),
                    });
                }
                Err(
                    failure @ Failure::Refused {
                        refusal: Refusal::PageNotActive,
                        ..
                    },
                ) => last = failure,
                outcome => return outcome,
            }
        }
        Err(last)
    }

    /// Queues `params` on `session` in strict wire order without waiting for
    /// its reply, checking the lease and counting the command before awaiting
    /// room in the driver's queue
    /// ([`Connection::start_ordered`](goodfetch_cdp::Connection::start_ordered)).
    async fn start<C>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        call: &Call,
    ) -> Result<Started<C::Returns>, CallError>
    where
        C: Command,
        C::Returns: Send + 'static,
    {
        if let Err(failure) = self.leased::<C>() {
            return Err(self.failed(call, &failure).await);
        }
        self.counted();
        let at = self.clock.now();
        let limit = self.deadlines.command_limit(call);
        match self.connection.start_ordered(session, params, limit).await {
            Ok(answer) => Ok(Started { answer, at, limit }),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Awaits a command queued with [`Self::start`], preserving `#2328`'s
    /// [`Refusal::PageNotActive`] retry via [`Self::retry_when_active`] on
    /// page-session commands. Returns `(returned, retried)`.
    async fn finish<C>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        started: Started<C::Returns>,
        call: &Call,
    ) -> Result<(C::Returns, bool), CallError>
    where
        C: Command,
    {
        match started.answer.await {
            Ok(returned) => Ok((returned, false)),
            Err(
                failure @ Failure::Refused {
                    refusal: Refusal::PageNotActive,
                    ..
                },
            ) => match session {
                Some(target) => match Box::pin(self.retry_when_active(
                    target,
                    params,
                    started.limit,
                    started.at,
                    failure,
                ))
                .await
                {
                    Ok(returned) => Ok((returned, true)),
                    Err(retry_failure) => Err(self.failed(call, &retry_failure).await),
                },
                None => Err(self.failed(call, &failure).await),
            },
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Sends `commands` on `session` as one burst
    /// ([`Connection::burst`](goodfetch_cdp::Connection::burst)) within the
    /// deadline of `call`; a failure raises the code of `call`.
    async fn burst<C: Command>(
        &self,
        session: Option<&TargetSession>,
        commands: &[C],
        call: &Call,
    ) -> Result<(), CallError> {
        let limit = self.deadlines.command_limit(call);
        match self.try_burst_within(session, commands, limit).await {
            Ok(()) => Ok(()),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Sends `commands` on `session` as one burst, waiting for its answers
    /// at most `limit`, answering the failure itself. The lease is checked
    /// once, as the burst goes out whole or not at all.
    async fn try_burst_within<C: Command>(
        &self,
        session: Option<&TargetSession>,
        commands: &[C],
        limit: Duration,
    ) -> Result<(), Failure> {
        self.leased::<C>()?;
        for _ in commands {
            self.counted();
        }
        self.connection.burst(session, commands, limit).await
    }

    /// Queues `params` on `session` synchronously without waiting for a reply,
    /// for cancel-safe drop cleanup (such as releasing a held pointer button
    /// or key when an action future is dropped mid-dwell). Unleased so an
    /// ended lease or cancellation never leaves browser input stuck down.
    fn send_best_effort<C: Command>(&self, session: Option<&TargetSession>, params: &C) -> bool {
        let queued = self.connection.send_best_effort(session, params);
        if queued {
            self.counted();
        }
        queued
    }

    /// Sends a raw CDP command `method` with `params` on `session` within the
    /// deadline of `call`, checking the page's in-memory lease before sending
    /// (ADR 0085, ADR 0140, ticket #751).
    async fn send_raw(
        &self,
        session: Option<&TargetSession>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<serde_json::Value, CallError> {
        let limit = self.deadlines.command_limit(call);
        let method: Cow<'static, str> = Cow::Owned(method);
        let result = match self.leased_method(method.clone()) {
            Ok(()) => {
                self.counted();
                self.connection
                    .send_raw(method, session, params, limit)
                    .await
            }
            Err(failure) => Err(failure),
        };
        match result {
            Ok(returned) => Ok(returned),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Queues a raw CDP command `method` with `params` on `session` in
    /// submission order without waiting for its reply, checking the page's
    /// in-memory lease before queueing (ADRs 0085, 0089, 0140).
    async fn start_raw(
        &self,
        session: Option<&TargetSession>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<RawCdpReply, CallError> {
        let limit = self.deadlines.command_limit(call);
        let method: Cow<'static, str> = Cow::Owned(method);
        let result = match self.leased_method(method.clone()) {
            Ok(()) => {
                self.counted();
                self.connection
                    .start_raw_ordered(method, session, params, limit)
                    .await
            }
            Err(failure) => Err(failure),
        };
        let answer = match result {
            Ok(answer) => answer,
            Err(failure) => return Err(self.failed(call, &failure).await),
        };
        let browser = self.clone();
        let call = call.clone();
        Ok(Box::pin(async move {
            match answer.await {
                Ok(returned) => Ok(returned),
                Err(failure) => Err(browser.failed(&call, &failure).await),
            }
        }))
    }

    /// Sends a raw CDP command `method` with `params` on `session` without
    /// checking the page's in-memory lease, for engine-owned teardown cleanup
    /// after an attempt's lease ends (ADR 0089).
    async fn send_raw_unleased(
        &self,
        session: Option<&TargetSession>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<serde_json::Value, CallError> {
        let limit = self.deadlines.command_limit(call);
        self.counted();
        match self
            .connection
            .send_raw(Cow::Owned(method), session, params, limit)
            .await
        {
            Ok(returned) => Ok(returned),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Withholds the command `C` once the page's work item's lease ended.
    fn leased<C: Command>(&self) -> Result<(), Failure> {
        self.leased_method(Cow::Borrowed(C::METHOD))
    }

    /// Withholds `method` once the page's work item's lease ended.
    fn leased_method(&self, method: Cow<'static, str>) -> Result<(), Failure> {
        match self.request.as_ref().and_then(RequestValue::lease) {
            Some(lease) if lease.check().is_err() => Err(Failure::Withheld { method }),
            _ => Ok(()),
        }
    }

    /// Sends `params` on `session` whatever the lease, as the engine closes
    /// a page of its own.
    async fn send_unleased<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
    ) -> Result<C::Returns, Failure> {
        self.counted();
        self.connection
            .send(session, params, self.deadlines.navigation.duration())
            .await
    }

    /// Counts one command it sends on the row it counts its commands on,
    /// and on C7's while a page opens (ADR 0140).
    fn counted(&self) {
        if let Some(row) = self.counting {
            self.work.count(row);
        }
        if OPENING.try_with(|&opening| opening).unwrap_or(false) {
            self.work.count(Row::PageOpeningCommands);
        }
        if STEALTH_SETUP.try_with(|&setup| setup).unwrap_or(false) {
            self.work.count(Row::StealthSetupCommands);
        }
        if RELEASING.try_with(|()| ()).is_ok() {
            self.work.count(Row::PageReleaseCommands);
        }
        if HOP.try_with(|()| ()).is_ok() {
            self.work.count(Row::HopCommands);
        }
    }

    /// The Error code `failure` raises from `call`, naming how the browser
    /// ended when it was lost; a command the lease check withheld raises
    /// the error that check gives, the Product's own (ADR 0087).
    async fn failed(&self, call: &Call, failure: &Failure) -> CallError {
        if let Failure::Withheld { method } = failure
            && let Some(lease) = self.request.as_ref().and_then(RequestValue::lease)
        {
            let ended = lease.check().err().unwrap_or(LeaseEnded::Released);
            return lease.withheld(ended, method);
        }
        let mut exit = self.exit.clone();
        let ended = if *failure == Failure::Disconnected {
            tokio::time::timeout(
                self.deadlines.close.duration(),
                exit.wait_for(Option::is_some),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|ended| ended.clone())
        } else {
            None
        };
        call_error(call, failure, ended, self.deadlines.of_call(call))
    }

    /// The call of opening a page in the browser, once it came up.
    fn opening(&self) -> Call {
        Call::OpenPage {
            executable: self.executable.clone(),
        }
    }

    /// The call of bringing the browser up, whose every failure is the
    /// launch's.
    fn launching(&self) -> Call {
        Call::Launch {
            executable: self.executable.clone(),
        }
    }

    /// Builds the `Emulation.setUserAgentOverride` params carrying the
    /// headless window identity (when present) and `browser.locale` as
    /// `acceptLanguage`. On headful Chromium (`identity: None`), returns an
    /// empty `userAgent` (leaving Chromium's UA intact) whenever `locale` is
    /// set or `force_all` restores after a Lent page's attach ends.
    fn identity_locale_command(
        &self,
        emulation: &SessionEmulation,
        force_all: bool,
    ) -> Option<cdp_emulation::SetUserAgentOverrideParams> {
        if let Some(identity) = &self.identity {
            return Some(identity.command(emulation.locale.as_deref()));
        }
        if !emulation.is_borrowed() && (force_all || emulation.locale.is_some()) {
            return Some(cdp_emulation::SetUserAgentOverrideParams {
                user_agent: String::new(),
                accept_language: emulation.locale.clone(),
                platform: None,
                user_agent_metadata: None,
            });
        }
        None
    }

    /// Sends `Emulation.setUserAgentOverride` carrying the headless window
    /// identity (when present) and `browser.locale` as `acceptLanguage`.
    async fn apply_identity_locale(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
        call: &Call,
        force_all: bool,
    ) -> Result<(), CallError> {
        if let Some(params) = self.identity_locale_command(emulation, force_all) {
            return self.send(Some(session), &params, call).await.map(drop);
        }
        Ok(())
    }

    /// Starts the planned emulation commands for `emulation` on page target
    /// `session` in order so they pipeline onto the wire during page opening.
    async fn start_emulation(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
        call: &Call,
        force_all: bool,
    ) -> Result<Vec<EmulationAnswer>, CallError> {
        let mut answers = Vec::new();
        for command in self::emulation::page_commands(emulation, force_all) {
            let answer = match command {
                self::emulation::PageCommand::SetDeviceMetricsOverride(params) => {
                    let started = self.start(Some(session), &*params, call).await?;
                    EmulationAnswer::SetDeviceMetricsOverride(params, started)
                }
                self::emulation::PageCommand::ClearDeviceMetricsOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::ClearDeviceMetricsOverride(params, started)
                }
                self::emulation::PageCommand::SetTouchEmulationEnabled(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetTouchEmulationEnabled(params, started)
                }
                self::emulation::PageCommand::SetEmulatedMedia(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetEmulatedMedia(params, started)
                }
                self::emulation::PageCommand::SetScriptExecutionDisabled(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetScriptExecutionDisabled(params, started)
                }
                self::emulation::PageCommand::SetLocaleOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetLocaleOverride(params, started)
                }
                self::emulation::PageCommand::SetTimezoneOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetTimezoneOverride(params, started)
                }
                self::emulation::PageCommand::SetGeolocationOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetGeolocationOverride(params, started)
                }
                self::emulation::PageCommand::ClearGeolocationOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::ClearGeolocationOverride(params, started)
                }
                self::emulation::PageCommand::EmulateNetworkConditions(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::EmulateNetworkConditions(params, started)
                }
            };
            answers.push(answer);
        }
        Ok(answers)
    }

    /// Awaits pipelined emulation answers in the order they were started,
    /// retrying any command refused with [`Refusal::PageNotActive`] (#2328).
    async fn finish_emulation(
        &self,
        session: &TargetSession,
        answers: Vec<EmulationAnswer>,
        call: &Call,
    ) -> Result<(), CallError> {
        for answer in answers {
            match answer {
                EmulationAnswer::SetDeviceMetricsOverride(params, ans) => {
                    self.finish(Some(session), &*params, ans, call).await?;
                }
                EmulationAnswer::ClearDeviceMetricsOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetTouchEmulationEnabled(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetEmulatedMedia(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetScriptExecutionDisabled(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetLocaleOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetTimezoneOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetGeolocationOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::ClearGeolocationOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::EmulateNetworkConditions(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
            }
        }
        Ok(())
    }

    /// Sends the planned emulation commands for `emulation` on page target
    /// `session`. Sends zero commands for Borrowed sessions and headful
    /// `viewport: null` sessions with default scale and desktop mode when
    /// `force_all` is `false`.
    async fn apply_emulation(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
        call: &Call,
        force_all: bool,
    ) -> Result<(), CallError> {
        for command in self::emulation::page_commands(emulation, force_all) {
            match command {
                self::emulation::PageCommand::SetDeviceMetricsOverride(params) => {
                    self.send(Some(session), &*params, call).await?;
                }
                self::emulation::PageCommand::ClearDeviceMetricsOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                self::emulation::PageCommand::SetTouchEmulationEnabled(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                self::emulation::PageCommand::SetEmulatedMedia(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                self::emulation::PageCommand::SetScriptExecutionDisabled(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                self::emulation::PageCommand::SetLocaleOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                self::emulation::PageCommand::SetTimezoneOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                self::emulation::PageCommand::SetGeolocationOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                self::emulation::PageCommand::ClearGeolocationOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                self::emulation::PageCommand::EmulateNetworkConditions(params) => {
                    self.send(Some(session), &params, call).await?;
                }
            }
        }
        Ok(())
    }

    /// Grants `emulation.permissions` on `context` (`Browser.grantPermissions`).
    /// Sends zero commands when the Session is borrowed or declares none.
    async fn grant_permissions(
        &self,
        context: &browser::BrowserContextID,
        emulation: &SessionEmulation,
        call: &Call,
    ) -> Result<(), CallError> {
        if let Some(params) = self::emulation::grant_permissions_command(context, emulation) {
            self.send(None, &params, call).await?;
        }
        Ok(())
    }

    /// Enables download events without saving files on `chrome-headless-shell`
    /// (`Browser.setDownloadBehavior(deny, eventsEnabled: true)`), which
    /// otherwise suppresses `Page.downloadWillBegin` on PDF navigations (#3298).
    async fn enable_shell_download_events(
        &self,
        context_id: Option<browser::BrowserContextID>,
        call: &Call,
    ) -> Result<(), CallError> {
        self.send(
            None,
            &browser::SetDownloadBehaviorParams {
                behavior: browser::SetDownloadBehaviorBehavior::Deny,
                browser_context_id: context_id,
                download_path: None,
                events_enabled: Some(true),
            },
            call,
        )
        .await
        .map(drop)
    }

    /// Resets any permission overrides an attached library may have changed
    /// on `context`, then re-grants `emulation.permissions`.
    async fn reset_and_grant_permissions(
        &self,
        context: &browser::BrowserContextID,
        emulation: &SessionEmulation,
        call: &Call,
    ) -> Result<(), CallError> {
        if emulation.is_borrowed() {
            return Ok(());
        }
        self.send(
            None,
            &browser::ResetPermissionsParams {
                browser_context_id: Some(context.clone()),
            },
            call,
        )
        .await?;
        self.grant_permissions(context, emulation, call).await
    }

    /// Attaches the engine to the page target `target_id` itself, a
    /// session it drives the page through, which is never let go of; a
    /// failure raises the code of `call`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future decrements its in-flight attach entry so no
    /// target stays recorded in `popups.own.attaching`.
    pub(super) async fn attach_own(
        &self,
        target_id: &target::TargetID,
        call: &Call,
    ) -> Result<TargetSession, CallError> {
        let guard = self.state.popups.begin_attaching(target_id);
        let attached = self
            .send(
                None,
                &target::AttachToTargetParams {
                    target_id: target_id.clone(),
                    flatten: Some(true),
                },
                call,
            )
            .await;
        guard.finish(
            attached
                .as_ref()
                .ok()
                .map(|attached| attached.session_id.as_str()),
        );
        attached.map(|attached| TargetSession(attached.session_id))
    }

    /// Turns on, once per browser, the browser's own interception of workers'
    /// scripts (`Other` requests at request stage), so a worker's script fetch
    /// can fail when blocked or send its context's identity instead of the
    /// headless browser's own.
    async fn enable_worker_scripts(&self, call: &Call) -> Result<(), CallError> {
        self.state
            .service_workers
            .init_scripts(|| async {
                self.send_browser_setup(None, &service_workers::script_fetch_enable_params(), call)
                    .await
                    .map(drop)
            })
            .await
    }

    /// Starts following this browser's service workers, shared workers, and
    /// new pages on `tasks`, its owner's (ADR 0121, ADR 0085, ADR 0146): its
    /// browser events are read from now, then the browser attaches the engine
    /// to each worker and each page before it runs. A headless browser (whose
    /// pages show a non-headless window identity) also turns on worker-script
    /// interception here at launch, once per browser rather than on its first
    /// page's opening (C7, ADR 0140).
    async fn start_target_watchers(&self, tasks: &RunIdentity) -> Result<(), CallError> {
        let events = self.connection.subscribe(None);
        tasks.spawn(self.clone().follow_root_events(events, tasks.clone()));
        self.send(
            None,
            &service_workers::auto_attach_params(popups::PAGE),
            &self.launching(),
        )
        .await
        .map(drop)?;
        if self.identity.is_some() {
            self.enable_worker_scripts(&self.launching()).await?;
        }
        Ok(())
    }

    /// Reads the browser's own events until its connection ends: each worker
    /// or page attached is handed on as its context chose, each detached
    /// session is forgotten, and each paused worker script fetch is answered.
    /// A reader that fell 4,096 events behind marks the browser so and
    /// resubscribes (spec #2256, #3261).
    async fn follow_root_events(self, mut events: Subscription, tasks: RunIdentity) {
        loop {
            while let Some(event) = events.next().await {
                self.handle_root_event(&event, &tasks);
            }
            if events.ended() != Some(SubscriptionEnd::FellBehind) {
                return;
            }
            tracing::warn!(
                executable = %self.executable,
                "the reader of a browser's own events fell behind and lost some: it reads them again, and what the browser attached meanwhile may never run"
            );
            self.root_fell_behind.cancel();
            events = self.connection.subscribe(None);
        }
    }

    /// Acts on one browser-level event, spawning what it calls for on `tasks`.
    fn handle_root_event(&self, event: &RawEvent, tasks: &RunIdentity) {
        if let Some(attached) = event.read::<target::AttachedToTargetEvent>() {
            if attached.target_info.r#type == service_workers::SERVICE_WORKER {
                let choice = self
                    .state
                    .service_workers
                    .of(attached.target_info.browser_context_id.as_ref());
                tasks.spawn(
                    self.clone()
                        .handle_worker_attach(attached, tasks.clone(), choice),
                );
            } else if attached.target_info.r#type == service_workers::SHARED_WORKER {
                let choice = self
                    .state
                    .service_workers
                    .shared_of(attached.target_info.browser_context_id.as_ref())
                    .map(ServiceWorkers::Allow);
                tasks.spawn(
                    self.clone()
                        .handle_worker_attach(attached, tasks.clone(), choice),
                );
            } else if attached.target_info.r#type == popups::PAGE {
                tasks.spawn(self.clone().handle_popup_attach(attached));
            }
        } else if let Some(detached) = event.read::<target::DetachedFromTargetEvent>() {
            let detached = TargetSession(detached.session_id);
            self.state.popups.forget(&detached);
            self.state.service_workers.detach_worker(&detached);
        } else if let Some(paused) = event.read::<fetch::RequestPausedEvent>() {
            tasks.spawn(self.clone().handle_script_fetch(paused));
        }
    }

    /// Resolves which Session handler (if any) owns `info`, handling terminal
    /// dispositions (`OwnTarget`, `LetGo`, `CloseLentTab`, and already-cancelled
    /// `LentTab`) before page preparation begins.
    async fn resolve_popup_owner(
        &self,
        info: &target::TargetInfo,
        session: &TargetSession,
        waiting: bool,
    ) -> Option<(
        TargetId,
        OnPopup,
        browser::BrowserContextID,
        Option<tokio::sync::oneshot::Sender<Option<TargetSession>>>,
    )> {
        let resolved = match self
            .state
            .popups
            .resolve_attach(info, session, waiting)
            .await
        {
            AttachDisposition::OwnTarget => return None,
            AttachDisposition::LetGo => {
                self.let_go_target(session, waiting).await;
                return None;
            }
            AttachDisposition::Popup {
                opener,
                handlers,
                context,
            } => {
                let mut matched = None;
                for candidate in handlers {
                    if candidate.holds(opener.clone()).await {
                        matched = Some(candidate);
                        break;
                    }
                }
                let Some(handler) = matched else {
                    self.let_go_target(session, waiting).await;
                    return None;
                };
                (opener, handler, context, None)
            }
            AttachDisposition::LentTab {
                opener,
                handler,
                context,
                adopted,
            } => (opener, handler, context, Some(adopted)),
            AttachDisposition::CloseLentTab => {
                self.close_rejected_popup(info.target_id.clone(), None)
                    .await;
                return None;
            }
        };
        if resolved
            .3
            .as_ref()
            .is_some_and(tokio::sync::oneshot::Sender::is_closed)
        {
            self.close_rejected_popup(info.target_id.clone(), None)
                .await;
            return None;
        }
        Some(resolved)
    }

    /// Handles a newly attached page target: hands a Session's popup (or lent
    /// tab) to its Session before letting it run, closes it if not taken in,
    /// leaves engine-attached targets untouched, and lets any other page target
    /// run and detaches from it (ADR 0056, ADR 0085, ADR 0089).
    async fn handle_popup_attach(self, attached: target::AttachedToTargetEvent) {
        let session = TargetSession(attached.session_id);
        let mut waiting = attached.waiting_for_debugger;
        let info = attached.target_info;
        let Some((opener, handler, context, adopted)) =
            self.resolve_popup_owner(&info, &session, waiting).await
        else {
            return;
        };
        let target = info.target_id.clone();
        let emulation = if self.launched {
            self.state.emulations.of(&context)
        } else {
            SessionEmulation::borrowed()
        };
        // On Chromium, `<a target="_blank">` (implicit `noopener`) and
        // `window.open(..., "noopener")` attach in a fresh browsing context
        // group with `waitingForDebugger: true` and `canAccessOpener: false`
        // before the renderer agent is active, so renderer-bound commands in
        // `prepare_page` deadlock until `Runtime.runIfWaitingForDebugger`
        // unpauses the navigation throttle. Enable browser-process `Fetch`
        // first so the initial navigation pauses before any byte leaves,
        // unpause, abort and capture its URL so the renderer activates, keep
        // pre-adopt `Fetch` active across `prepare_page` and `handler.take_in`
        // until Session interception installs its own `Fetch.enable` (or, on a
        // clean relayed Session, disable pre-adopt `Fetch` after `take_in`
        // succeeds), and replay `Page.navigate` under the adopted interception
        // (ADR 0089 D3).
        let mut pre_adopt: Option<PreAdoptFetch> = None;
        let prepared = if adopted.is_none() && waiting && !info.can_access_opener {
            let res = self
                .prepare_noopener_popup(&session, &emulation, &mut pre_adopt)
                .await;
            if pre_adopt.is_some() {
                waiting = false;
            }
            res
        } else {
            self.prepare_page(&session, &emulation).await
        };
        let taken = match prepared {
            Ok(()) => {
                if adopted
                    .as_ref()
                    .is_some_and(tokio::sync::oneshot::Sender::is_closed)
                {
                    self.close_rejected_popup(target, pre_adopt.as_mut().map(|g| (&session, g)))
                        .await;
                    return;
                }
                let attached_target =
                    AttachedTarget::new(self.id(), session.clone(), context, info.target_id);
                if adopted.is_some() {
                    handler.take_in_lent(attached_target, opener).await
                } else if let Some(guard) = pre_adopt.as_mut() {
                    self.run_aborting_pre_adopt_fetch(
                        &session,
                        &mut guard.events,
                        &mut guard.deferred,
                        Some(&guard.handed_off),
                        handler.take_in(attached_target, opener),
                    )
                    .await
                } else {
                    handler.take_in(attached_target, opener).await
                }
            }
            Err(error) => {
                tracing::debug!(%error, "a popup went before it was prepared");
                false
            }
        };
        if taken {
            self.finish_taken_popup(target, &session, waiting, adopted, pre_adopt)
                .await;
            return;
        }
        if let Some(adopted) = adopted {
            let _ = adopted.send(None);
        }
        tracing::warn!(
            "a popup of a Session's page was not taken in, so it is closed before it runs"
        );
        self.close_rejected_popup(target, pre_adopt.as_mut().map(|g| (&session, g)))
            .await;
    }

    /// Completes adoption of a popup or lent tab after `take_in` /
    /// `take_in_lent` succeeded: disables temporary pre-adopt `Fetch` on clean
    /// relayed Sessions (`!was_handed_off()`), failing closed on error, then
    /// resumes, notifies any lent waiter, and replays any deferred navigation.
    async fn finish_taken_popup(
        &self,
        target: target::TargetID,
        session: &TargetSession,
        waiting: bool,
        adopted: Option<tokio::sync::oneshot::Sender<Option<TargetSession>>>,
        pre_adopt: Option<PreAdoptFetch>,
    ) {
        let deferred_navigation = if let Some(mut guard) = pre_adopt {
            if !guard.was_handed_off() {
                // Clean relayed Session (`needs_fetch == false`) skipped
                // `Fetch.enable` and primed relay auth instead: disable
                // temporary pre-adopt `Fetch` while still aborting paused
                // requests, and fail closed on error so no popup is left
                // with stalled pre-adopt `Fetch`.
                let disabled = self
                    .run_aborting_pre_adopt_fetch(
                        session,
                        &mut guard.events,
                        &mut guard.deferred,
                        None,
                        self.try_send(Some(session), &fetch::DisableParams {}),
                    )
                    .await;
                self.drain_pre_adopt_fetch(session, &mut guard.events, &mut guard.deferred)
                    .await;
                if let Err(error) = disabled {
                    tracing::warn!(
                        %error,
                        "could not disable pre-adopt Fetch on a noopener popup, so it is closed"
                    );
                    self.close_rejected_popup(target, Some((session, &mut guard)))
                        .await;
                    return;
                }
            }
            guard.deferred.take()
        } else {
            None
        };
        if adopted
            .as_ref()
            .is_some_and(tokio::sync::oneshot::Sender::is_closed)
        {
            self.close_rejected_popup(target, None).await;
            return;
        }
        self.resume_target(session, waiting).await;
        if let Some(adopted) = adopted {
            let _ = adopted.send(Some(session.clone()));
        }
        if let Some((url, referrer)) = deferred_navigation {
            self.replay_deferred_navigation(session, url, referrer)
                .await;
        }
    }

    /// Closes a popup target that was not taken in (or whose clean-relayed
    /// pre-adopt `Fetch.disable` failed), keeping any active pre-adopt `Fetch`
    /// aborter running across `Target.closeTarget` so no request can escape.
    async fn close_rejected_popup(
        &self,
        target: target::TargetID,
        pre_adopt: Option<(&TargetSession, &mut PreAdoptFetch)>,
    ) {
        let close_params = target::CloseTargetParams { target_id: target };
        let close = self.try_send(None, &close_params);
        let result = match pre_adopt {
            Some((session, guard)) => {
                self.drain_pre_adopt_fetch(session, &mut guard.events, &mut guard.deferred)
                    .await;
                self.run_aborting_pre_adopt_fetch(
                    session,
                    &mut guard.events,
                    &mut guard.deferred,
                    None,
                    close,
                )
                .await
            }
            None => close.await,
        };
        if let Err(failure) = result {
            tracing::debug!(%failure, "a popup not taken in went before it was closed");
        }
    }

    /// Signals any active pre-adopt `Fetch` guard on `session` that Session
    /// interception has taken over `Fetch` via `Fetch.enable`.
    fn handoff_pre_adopt_fetch(&self, session: &TargetSession) {
        if let Some(handed_off) = self.state.pre_adopt_fetch.lock().remove(&session.0) {
            handed_off.cancel();
        }
    }

    async fn replay_deferred_navigation(
        &self,
        session: &TargetSession,
        url: String,
        referrer: Option<String>,
    ) {
        if let Err(failure) = self
            .try_send(
                Some(session),
                &page::NavigateParams {
                    url,
                    referrer,
                    transition_type: None,
                    frame_id: None,
                    referrer_policy: None,
                },
            )
            .await
        {
            tracing::debug!(%failure, "a noopener popup went before its navigation replayed");
        }
    }

    /// Prepares a `noopener` popup (`waitingForDebugger: true`,
    /// `canAccessOpener: false`) without deadlocking Chromium's renderer-less
    /// initial throttle: enables browser-process `Fetch` before unpausing,
    /// stores the active [`PreAdoptFetch`] guard into `pre_adopt` so pre-adopt
    /// `Fetch` remains active through `handler.take_in` (and through
    /// `Target.closeTarget` on failure) with zero unintercepted gap, and
    /// aborts/captures the initial document navigation so the renderer
    /// activates and `prepare_page` completes (ADR 0089 D3).
    async fn prepare_noopener_popup(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
        pre_adopt: &mut Option<PreAdoptFetch>,
    ) -> Result<(), CallError> {
        let opening = self.opening();
        let events = self.connection.subscribe(Some(session));
        let fetch_params = fetch::EnableParams {
            patterns: Some(vec![fetch::RequestPattern {
                url_pattern: Some("*".to_owned()),
                resource_type: None,
                request_stage: Some(fetch::RequestStage::Request),
            }]),
            handle_auth_requests: None,
        };
        self.send_browser_setup(Some(session), &fetch_params, &opening)
            .await?;
        let guard = pre_adopt.insert(PreAdoptFetch::new(Arc::clone(&self.state), session, events));
        self.run_aborting_pre_adopt_fetch(
            session,
            &mut guard.events,
            &mut guard.deferred,
            None,
            self.send(
                Some(session),
                &runtime::RunIfWaitingForDebuggerParams {},
                &opening,
            ),
        )
        .await?;
        self.run_aborting_pre_adopt_fetch(
            session,
            &mut guard.events,
            &mut guard.deferred,
            None,
            self.prepare_page(session, emulation),
        )
        .await
    }

    /// Drives `future` while aborting any `Fetch.requestPaused` emitted on
    /// `session`, stopping the pre-adopt abort loop as soon as `handed_off`
    /// cancels (when Session interception takes over `Fetch.enable`).
    async fn run_aborting_pre_adopt_fetch<T>(
        &self,
        session: &TargetSession,
        events: &mut Subscription,
        deferred: &mut Option<(String, Option<String>)>,
        handed_off: Option<&CancellationToken>,
        future: impl Future<Output = T>,
    ) -> T {
        let mut future = std::pin::pin!(future);
        loop {
            if handed_off.is_some_and(CancellationToken::is_cancelled) {
                return future.await;
            }
            tokio::select! {
                biased;
                () = async {
                    match handed_off {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => return future.await,
                event = events.next() => {
                    let Some(event) = event else {
                        return future.await;
                    };
                    self.abort_pre_adopt_fetch(session, &event, deferred).await;
                }
                result = &mut future => return result,
            }
        }
    }

    /// Aborts any already-buffered `Fetch.requestPaused` events queued on
    /// `events` without waiting.
    async fn drain_pre_adopt_fetch(
        &self,
        session: &TargetSession,
        events: &mut Subscription,
        deferred: &mut Option<(String, Option<String>)>,
    ) {
        while let Some(Some(event)) = events.next().now_or_never() {
            self.abort_pre_adopt_fetch(session, &event, deferred).await;
        }
    }

    /// Aborts any `Fetch.requestPaused` emitted on a `noopener` popup before
    /// Session adoption, recording the first main-frame document `(url, referrer)`.
    async fn abort_pre_adopt_fetch(
        &self,
        session: &TargetSession,
        event: &RawEvent,
        deferred: &mut Option<(String, Option<String>)>,
    ) {
        let Some(paused) = event.read::<fetch::RequestPausedEvent>() else {
            return;
        };
        if deferred.is_none() && paused.resource_type == network::ResourceType::Document {
            let referrer = paused
                .request
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("referer"))
                .and_then(|(_, val)| val.as_str())
                .map(str::to_owned);
            *deferred = Some((paused.request.url, referrer));
        }
        let _ = self
            .try_send(
                Some(session),
                &fetch::FailRequestParams {
                    request_id: paused.request_id,
                    error_reason: network::ErrorReason::Aborted,
                },
            )
            .await;
    }

    /// Handles a newly attached service or shared worker: hands a site's
    /// worker to its Session's interception under `choice`'s `allow`, closes
    /// it when interception cannot hold it or `choice` blocks it, then applies
    /// identity and fingerprint overrides before letting it run.
    async fn handle_worker_attach(
        self,
        attached: target::AttachedToTargetEvent,
        tasks: RunIdentity,
        choice: Option<ServiceWorkers>,
    ) {
        let session = TargetSession(attached.session_id);
        let info = attached.target_info;
        let of_a_site = info.url.starts_with("http://") || info.url.starts_with("https://");
        let choice = choice.filter(|_| of_a_site);
        let held = match (choice, info.browser_context_id.clone()) {
            (Some(ServiceWorkers::Allow(handle)), Some(context)) => {
                let gone = tasks.owner().child_token();
                self.state
                    .service_workers
                    .attach_worker(session.clone(), gone.clone());
                let attached_target = AttachedTarget::new(
                    self.id(),
                    session.clone(),
                    context,
                    info.target_id.clone(),
                );
                handle(attached_target, gone, tasks).await
            }
            // A worker of a context that blocks them, whose script fetch went
            // through all the same, never runs.
            (Some(ServiceWorkers::Block), _) => false,
            (None | Some(ServiceWorkers::Allow(_)), _) => true,
        };
        if !held {
            let closed = self
                .try_send(
                    None,
                    &target::CloseTargetParams {
                        target_id: info.target_id,
                    },
                )
                .await;
            if let Err(failure) = closed {
                tracing::debug!(%failure, "a worker that may not run went first");
            }
            return;
        }
        if let Some(identity) = &self.identity
            && let Err(failure) = self
                .try_send(Some(&session), &identity.worker_command())
                .await
        {
            tracing::debug!(%failure, "a service worker went before it took its browser's identity");
        }
        let context = info.browser_context_id;
        if let Some(mask) = self.state.service_workers.mask_of(context.as_ref())
            && context.is_some()
            && let Err(error) = self.emulate_worker_opening(&session, &mask).await
        {
            tracing::debug!(%error, "a worker went before it took its Session's Fingerprint method's values");
        }
        if attached.waiting_for_debugger
            && let Err(failure) = self
                .try_send(Some(&session), &runtime::RunIfWaitingForDebuggerParams {})
                .await
        {
            tracing::debug!(%failure, "a worker went before it was let run");
        }
    }

    /// Prepares the page target attached on `session` for the engine, before
    /// it runs anything of its own: it reports itself focused, shows its
    /// browser's identity, reports its frames' lifecycle and its network, and
    /// applies the Session's device emulation (pipelined in order over CDP;
    /// the guard-world marker is registered together with the Consent prompt
    /// runner, or alone when consent handling is `off`, during `hold`; #4054).
    async fn prepare_page(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
    ) -> Result<(), CallError> {
        let opening = self.opening();
        let focus_params = cdp_emulation::SetFocusEmulationEnabledParams { enabled: true };
        let identity_params = self.identity_locale_command(emulation, false);
        let page_enable_params = page::EnableParams::default();
        let lifecycle_params = page::SetLifecycleEventsEnabledParams { enabled: true };
        let network_params = network::EnableParams::default();

        let focus = self.start(Some(session), &focus_params, &opening).await?;
        let identity = match &identity_params {
            Some(params) => Some(self.start(Some(session), params, &opening).await?),
            None => None,
        };
        let page_enable = self
            .start(Some(session), &page_enable_params, &opening)
            .await?;
        let lifecycle = self
            .start(Some(session), &lifecycle_params, &opening)
            .await?;
        let network = self.start(Some(session), &network_params, &opening).await?;
        let emulation_answers = self
            .start_emulation(session, emulation, &opening, false)
            .await?;

        self.finish(Some(session), &focus_params, focus, &opening)
            .await?;
        if let (Some(params), Some(ans)) = (&identity_params, identity) {
            self.finish(Some(session), params, ans, &opening).await?;
        }
        let (_, page_retried) = self
            .finish(Some(session), &page_enable_params, page_enable, &opening)
            .await?;
        if page_retried {
            // `Page.enable` only succeeded after a `PageNotActive` retry, so
            // drop the pipelined `Page.setLifecycleEventsEnabled` answer and
            // re-issue it cleanly now that the Page agent is enabled.
            drop(lifecycle);
            self.send(Some(session), &lifecycle_params, &opening)
                .await?;
        } else {
            self.finish(Some(session), &lifecycle_params, lifecycle, &opening)
                .await?;
        }
        self.finish(Some(session), &network_params, network, &opening)
            .await?;
        self.finish_emulation(session, emulation_answers, &opening)
            .await?;
        if self.gpc_delivery == GpcDelivery::PageFallback {
            let mut headers = network::Headers::new();
            headers.insert(
                "Sec-GPC".to_owned(),
                serde_json::Value::String("1".to_owned()),
            );
            self.send(
                Some(session),
                &network::SetExtraHTTPHeadersParams { headers },
                &opening,
            )
            .await?;
            self.send(
                Some(session),
                &page::AddScriptToEvaluateOnNewDocumentParams {
                    source: GPC_FALLBACK_SCRIPT.to_owned(),
                    world_name: None,
                    include_command_line_api: None,
                    run_immediately: Some(true),
                },
                &opening,
            )
            .await?;
        }
        Ok(())
    }

    /// Has the worker attached on `session` show those of `values` a worker
    /// reads (its user agent, time zone and core count) within a deadline of
    /// opening a page.
    async fn emulate_worker_opening(
        &self,
        session: &TargetSession,
        values: &Emulated,
    ) -> Result<(), CallError> {
        let opening = self.opening();
        if let Some(params) = values.worker_user_agent_command() {
            self.send(Some(session), &params, &opening).await?;
        }
        if let Some(zone) = &values.time_zone {
            self.send(
                Some(session),
                &cdp_emulation::SetTimezoneOverrideParams {
                    timezone_id: zone.clone(),
                },
                &opening,
            )
            .await?;
        }
        if let Some(cores) = values.core_count {
            self.send(
                Some(session),
                &cdp_emulation::SetHardwareConcurrencyOverrideParams {
                    hardware_concurrency: i64::from(cores),
                },
                &opening,
            )
            .await?;
        }
        Ok(())
    }

    /// Answers a browser-level paused request: fails a worker script fetch in
    /// a context that blocks service workers (or whose context cannot be
    /// resolved, ADR 0014), and otherwise continues it with the context's
    /// shown user agent and client hints.
    async fn handle_script_fetch(self, paused: fetch::RequestPausedEvent) {
        let worker = if service_workers::is_script_fetch(&paused.request.headers) {
            Some(self.context_of_worker(&paused.frame_id).await)
        } else {
            None
        };
        // A worker the browser cannot name a context for is held as blocking,
        // so a failed lookup lets no worker run (ADR 0014: the policy fails
        // closed).
        let blocked = match &worker {
            None => false,
            Some(Err(_)) => true,
            Some(Ok(context)) => matches!(
                self.state.service_workers.of(context.as_ref()),
                Some(ServiceWorkers::Block)
            ),
        };
        let headers = match worker {
            Some(Ok(context)) => self
                .state
                .service_workers
                .shown(self.identity.as_ref(), context.as_ref())
                .map(|identity| service_workers::with_identity(&paused.request.headers, &identity)),
            None | Some(Err(_)) => None,
        };
        let answered = if blocked {
            self.try_send(
                None,
                &fetch::FailRequestParams {
                    request_id: paused.request_id,
                    error_reason: network::ErrorReason::Failed,
                },
            )
            .await
            .map(drop)
        } else {
            self.try_send(
                None,
                &fetch::ContinueRequestParams {
                    request_id: paused.request_id,
                    url: None,
                    method: None,
                    post_data: None,
                    headers,
                    intercept_response: None,
                },
            )
            .await
            .map(drop)
        };
        if let Err(failure) = answered {
            tracing::debug!(%failure, "a request went before the browser's interception answered it");
        }
    }

    /// The browser context of the worker whose target is `worker`, which a
    /// script fetch names as its frame, as the browser names it.
    async fn context_of_worker(
        &self,
        worker: &str,
    ) -> Result<Option<browser::BrowserContextID>, Failure> {
        self.try_send(
            None,
            &target::GetTargetInfoParams {
                target_id: Some(worker.to_owned()),
            },
        )
        .await
        .map(|found| found.target_info.browser_context_id)
    }

    /// Lets the target attached on `session` run, when it waits for the engine.
    async fn resume_target(&self, session: &TargetSession, waiting: bool) {
        if waiting
            && let Err(failure) = self
                .try_send(Some(session), &runtime::RunIfWaitingForDebuggerParams {})
                .await
        {
            tracing::debug!(%failure, "a page target went before it was let run");
        }
    }

    /// Lets the target attached on `session` run, then detaches the engine
    /// from it: the engine keeps no session on a page it does not drive there.
    async fn let_go_target(&self, session: &TargetSession, waiting: bool) {
        self.resume_target(session, waiting).await;
        if let Err(failure) = self
            .try_send(
                None,
                &target::DetachFromTargetParams {
                    session_id: Some(session.0.clone()),
                    target_id: None,
                },
            )
            .await
        {
            tracing::debug!(%failure, "a page target went before it was let go of");
        }
    }
}

/// The primitive each browser behind a Session fills (ADR 0129): its CDP
/// connection, opened on the first call.
pub(crate) trait Connect: Send + Sync {
    /// The browser's connection.
    fn connect(&self) -> impl Future<Output = Result<Browser, CallError>> + Send;

    /// Whether it is a Borrowed browser, whose Session holds its default
    /// browser context and never closes it (ADR 0056).
    fn borrowed(&self) -> bool {
        false
    }

    /// Whether Sessions on this browser share the browser's persistent default
    /// browser context rather than creating an ephemeral incognito context
    /// (true for Borrowed browsers and in-place `profile_directory` launches,
    /// ADR 0056).
    fn uses_default_context(&self) -> bool {
        self.borrowed()
    }

    /// Maps an open-time failure on a Borrowed browser (e.g. connection dropped
    /// while `Opening`) to `cdp_url_unreachable`.
    fn map_open_failure(&self, error: CallError) -> CallError {
        error
    }
}

/// A browser several Sessions share, as the Run's Sessions share the
/// browser the engine launched for it (ADR 0037 / SA-09).
impl<B: Connect> Connect for Arc<B> {
    async fn connect(&self) -> Result<Browser, CallError> {
        B::connect(self).await
    }

    fn borrowed(&self) -> bool {
        B::borrowed(self)
    }

    fn uses_default_context(&self) -> bool {
        B::uses_default_context(self)
    }

    fn map_open_failure(&self, error: CallError) -> CallError {
        B::map_open_failure(self, error)
    }
}

/// The browser behind a Session: one the engine launched, or a Borrowed
/// one.
#[derive(Clone)]
pub(crate) enum Behind {
    /// A browser of the Run's browser pool.
    Launched(Arc<LocalBrowser>),
    /// A Borrowed browser, outside the pool.
    Borrowed(Arc<BorrowedBrowser>),
}

/// Waits until `owner` records a panic, `owner` closes cleanly, or `stopping`
/// is cancelled.
async fn wait_for_owner_panic(
    owner: &TaskOwner,
    stopping: CancellationToken,
) -> Option<Option<String>> {
    let closed = owner.child_token();
    tokio::select! {
        biased;
        () = stopping.cancelled() => None,
        () = owner.panicked() => Some(owner.panicked_crash_report().map(str::to_owned)),
        () = closed.cancelled() => None,
    }
}

impl Behind {
    /// Whether any task of the browser's owner has panicked (ADR 0148).
    pub(crate) fn has_panicked(&self) -> bool {
        match self {
            Self::Launched(browser) => browser.has_panicked(),
            Self::Borrowed(browser) => browser.has_panicked(),
        }
    }

    /// Waits until a task of the browser's owner panics, or returns `None` if
    /// `stopping` or the browser's owner closes first (ADR 0148).
    pub(crate) async fn wait_for_panic(
        &self,
        stopping: CancellationToken,
    ) -> Option<Option<String>> {
        match self {
            Self::Launched(browser) => browser.wait_for_panic(stopping).await,
            Self::Borrowed(browser) => browser.wait_for_panic(stopping).await,
        }
    }

    /// Treats the browser as crashed, so its connection's end, the
    /// engine's close included, reads as a crash (ADR 0148).
    pub(crate) fn treat_as_crashed(&self) {
        match self {
            Self::Launched(browser) => browser.treat_as_crashed(),
            Self::Borrowed(browser) => browser.treat_as_crashed(),
        }
    }

    /// Closes a launched browser, or ends the engine's connection to a
    /// Borrowed one, which stays open; answers once every task its owner
    /// started ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting: the browser still closes.
    pub(crate) async fn stop(&self) {
        match self {
            Self::Launched(browser) => browser.close().await,
            Self::Borrowed(browser) => browser.stop().await,
        }
    }
}

impl Connect for Behind {
    async fn connect(&self) -> Result<Browser, CallError> {
        match self {
            Self::Launched(browser) => browser.connect().await,
            Self::Borrowed(browser) => browser.connect().await,
        }
    }

    fn borrowed(&self) -> bool {
        match self {
            Self::Launched(_) => false,
            Self::Borrowed(browser) => browser.is_borrowed(),
        }
    }

    fn uses_default_context(&self) -> bool {
        match self {
            Self::Launched(browser) => browser.uses_default_context(),
            Self::Borrowed(browser) => browser.uses_default_context(),
        }
    }

    fn map_open_failure(&self, error: CallError) -> CallError {
        match self {
            Self::Launched(_) => error,
            Self::Borrowed(browser) => browser.map_open_failure(error),
        }
    }
}

/// Where a [`BorrowedBrowser`]'s CDP connection comes from.
pub(crate) enum BorrowedSource {
    /// A `cdp_url` address (ADRs 0056 and 0115), governed by per-provider
    /// Politeness limits (ADRs 0040, 0053, 0088).
    CdpUrl(CdpUrl),
    /// A person's consented running browser (`running_browser`, ADR 0056).
    RunningBrowser(CdpUrl),
    /// A client-relayed browser over `run.borrow()` (ADRs 0056 and 0089).
    Relayed {
        owner: TaskOwner,
        connection: Connection,
        label: String,
    },
    /// An engine-managed local WebSocket CDP server such as `lightpanda serve`
    /// (own context, issue 1653).
    Local(String),
}

enum BorrowedOrigin {
    CdpUrl(CdpUrl),
    RunningBrowser(CdpUrl),
    Relayed {
        connection: Connection,
        label: String,
    },
    Local(String),
}

/// A Borrowed browser reached through its `cdp_url` (ADRs 0056 and 0115),
/// relayed through `run.borrow()` (ADRs 0056 and 0089), or an engine-managed
/// loopback CDP WebSocket server (`lightpanda serve`, issue 1653): the engine
/// holds its own connection, which ends with the Run or borrow.
pub(crate) struct BorrowedBrowser {
    run: Arc<BrowserRun>,
    source: BorrowedOrigin,
    /// The browser's owner, beside its Run's Sessions (ADR 0146): it holds
    /// the engine's connection, the readers of the browser's own events and
    /// every task started for the browser, so its stop ends them all.
    owner: TaskOwner,
    /// Cancelled when [`BorrowedBrowser::stop`],
    /// [`BorrowedBrowser::release_provider_permit`], or [`Drop`] closes this
    /// browser's WebSocket connection, after `Sessions::leave_with` finishes
    /// lent-page teardown and detached closes (matching
    /// [`LocalBrowser::close_browser`], #2181).
    close_browser: CancellationToken,
    /// The browser's own state, which its owner holds.
    state: Arc<BrowserState>,
    /// Closed and empty: the engine sees no exit of a browser it did not
    /// launch, so a call that lost its connection waits for none to name
    /// the loss (fix queue 104: each such call waited `timeout.close`).
    exit: watch::Receiver<Option<BrowserExit>>,
    connected: OnceCell<Browser>,
    /// Cloud-browser provider Politeness Permit held for this `cdp_url`
    /// Session's lifetime (ADRs 0040, 0053, 0088; #743).
    provider_permit: SyncMutex<Option<ProviderPermit>>,
    /// Canonical `cdp_url:<ws_address>` key set once an `http(s)://` or
    /// `ws(s)://` `cdp_url` connects to a single already-running browser
    /// instance (`/devtools/browser/<id>`), so Sessions enforce
    /// `browser_borrowed` on the reached browser (ADR 0056).
    reached_instance_key: std::sync::OnceLock<String>,
}

impl BorrowedBrowser {
    pub(crate) fn new(run: Arc<BrowserRun>, source: BorrowedSource) -> Self {
        let (owner, close_browser, source) = match source {
            BorrowedSource::CdpUrl(cdp_url) => (
                run.identity.owner().child(),
                CancellationToken::new(),
                BorrowedOrigin::CdpUrl(cdp_url),
            ),
            BorrowedSource::RunningBrowser(cdp_url) => (
                run.identity.owner().child(),
                CancellationToken::new(),
                BorrowedOrigin::RunningBrowser(cdp_url),
            ),
            BorrowedSource::Relayed {
                owner,
                connection,
                label,
            } => {
                let close_browser = owner.child_token();
                (
                    owner,
                    close_browser,
                    BorrowedOrigin::Relayed { connection, label },
                )
            }
            BorrowedSource::Local(ws_url) => (
                run.identity.owner().child(),
                CancellationToken::new(),
                BorrowedOrigin::Local(ws_url),
            ),
        };
        let state = Arc::new(BrowserState::with_tasks(TaskStarter::clone(&owner)));
        let provider_permit = SyncMutex::owned(None, owner.state_owner());
        Self {
            run,
            source,
            owner,
            close_browser,
            state,
            exit: watch::channel(None).1,
            connected: OnceCell::new(),
            provider_permit,
            reached_instance_key: std::sync::OnceLock::new(),
        }
    }

    /// Connects to an engine-managed loopback CDP WebSocket server (such as
    /// `lightpanda serve`, issue 1653).
    pub(crate) fn new_local(run: Arc<BrowserRun>, ws_url: String) -> Self {
        Self::new(run, BorrowedSource::Local(ws_url))
    }

    fn is_borrowed(&self) -> bool {
        !matches!(self.source, BorrowedOrigin::Local(_))
    }

    /// Resolves the browser context ID for `target_id` (via `Target.getTargetInfo`)
    /// or the browser's default context (via `Target.getBrowserContexts`),
    /// returning `(context_id, is_default_context)`.
    pub(crate) async fn resolve_context(
        &self,
        target_id: Option<&str>,
    ) -> Result<(String, bool), CallError> {
        let browser = self.connect().await?;
        let opening = browser.opening();
        let contexts = browser
            .send(None, &target::GetBrowserContextsParams {}, &opening)
            .await?;
        let default_ctx = contexts.default_browser_context_id.unwrap_or_default();
        if let Some(target_id) = target_id {
            let info = browser
                .send(
                    None,
                    &target::GetTargetInfoParams {
                        target_id: Some(target_id.to_owned()),
                    },
                    &opening,
                )
                .await?;
            if let Some(ctx) = info.target_info.browser_context_id
                && !ctx.is_empty()
            {
                let is_default = ctx == default_ctx;
                return Ok((ctx, is_default));
            }
        }
        if default_ctx.is_empty() {
            return Err(CallError::new(
                &goodfetch_protocol::page::BROWSER_LAUNCH_FAILED,
                "the Borrowed browser names no default browser context",
                &goodfetch_protocol::page::BrowserLaunchFailedDetails {
                    executable: browser.executable.clone(),
                    exit: None,
                },
            ));
        }
        Ok((default_ctx, true))
    }

    /// The starting side of the browser's owner, whose tasks end with it.
    pub(crate) fn tasks(&self) -> &TaskStarter {
        &self.owner
    }

    fn has_panicked(&self) -> bool {
        self.owner.has_panicked()
    }

    fn treat_as_crashed(&self) {
        self.state.panicked.cancel();
    }

    async fn wait_for_panic(&self, stopping: CancellationToken) -> Option<Option<String>> {
        wait_for_owner_panic(&self.owner, stopping).await
    }

    /// Closes the engine's connection for single-Session `cdp_url` browsers and
    /// then releases any held cloud-browser provider Politeness Permit
    /// synchronously (called when a `cdp_url` Session closes so waiting Runs
    /// wake only after the WebSocket close finishes and cannot race the
    /// provider's concurrent-session cap).
    pub(crate) async fn release_provider_permit(&self) {
        let permit = self.provider_permit.lock().take();
        if matches!(self.source, BorrowedOrigin::CdpUrl(_)) {
            self.close_browser.cancel();
            self.owner.stop().await;
        }
        if let Some(permit) = permit {
            permit.release().await;
        }
    }

    /// Ends the engine's connection to the browser, which stays open, answers
    /// once every task its owner started ended, and then releases any held
    /// cloud-browser provider Politeness Permit.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting: the connection still ends and any
    /// taken Permit releases on drop.
    pub(crate) async fn stop(&self) {
        let permit = self.provider_permit.lock().take();
        self.close_browser.cancel();
        self.owner.stop().await;
        if let Some(permit) = permit {
            permit.release().await;
        }
    }

    /// Canonical key of the single browser instance reached by this `cdp_url`
    /// connection, when its WebSocket path targets `/devtools/browser/<id>`.
    pub(crate) fn reached_browser_key(&self) -> Option<&str> {
        self.reached_instance_key.get().map(String::as_str)
    }

    /// Whether this Borrowed browser's connection has been stopped.
    pub(crate) fn is_stopped(&self) -> bool {
        self.close_browser.is_cancelled() || self.owner.child_token().is_cancelled()
    }
}

impl Drop for BorrowedBrowser {
    fn drop(&mut self) {
        self.close_browser.cancel();
    }
}

impl BorrowedBrowser {
    /// Waits until the browser, once connected to, is lost: its connection
    /// ended, a quit (decision 11), or the engine closed it with its Run.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: it only reads.
    pub(crate) async fn ended(&self) -> Lost {
        match self.connected.get() {
            Some(browser) => browser.ended().await,
            None => Lost::EngineClosed,
        }
    }
}

impl Connect for BorrowedBrowser {
    async fn connect(&self) -> Result<Browser, CallError> {
        self.connected
            .get_or_try_init(
                || -> Pin<Box<dyn Future<Output = Result<Browser, CallError>> + Send + '_>> {
                    Box::pin(self.connect_once())
                },
            )
            .await
            .cloned()
    }

    fn borrowed(&self) -> bool {
        self.is_borrowed()
    }

    fn map_open_failure(&self, error: CallError) -> CallError {
        Self::map_open_failure(self, error)
    }
}

impl BorrowedBrowser {
    async fn abort_connect(&self, browser: Browser, permit: Option<ProviderPermit>) {
        drop(browser);
        if !matches!(self.source, BorrowedOrigin::Relayed { .. }) {
            self.close_browser.cancel();
            self.owner.stop().await;
        }
        if let Some(held) = permit {
            held.abandoned().await;
        }
    }

    async fn connect_once(&self) -> Result<Browser, CallError> {
        let tasks = self.run.identity.starting_on(&self.owner);
        let (connection, address, ownership, mut permit, cdp_probe) =
            self.open_origin(&tasks).await?;
        let mut browser = Browser::new(BrowserShared {
            id: BrowserId::next(),
            connection,
            exit: self.exit.clone(),
            executable: address,
            identity: None,
            product: None,
            process: None,
            closing: self.close_browser.child_token(),
            launched: false,
            ownership,
            default_context: self.is_borrowed(),
            local_cdp: !self.is_borrowed(),
            build: BrowserBuild::Full,
            gpc_delivery: GpcDelivery::Native,
            state: Arc::clone(&self.state),
            root_fell_behind: CancellationToken::new(),
            deadlines: Deadlines::of(&self.run.identity),
            clock: self.run.identity.clock(),
            work: self.run.identity.metrics().counted_work().clone(),
        });
        let product = if let Some((cdp_url, connected)) = cdp_probe {
            match self.verify_cdp_browser(&browser, cdp_url, &connected).await {
                Ok(product) => product,
                Err(err) => {
                    self.abort_connect(browser, permit.take()).await;
                    return Err(err);
                }
            }
        } else {
            match browser
                .send(None, &browser::GetVersionParams {}, &browser.launching())
                .await
            {
                Ok(version) => version.product,
                Err(error) => {
                    let mapped = self.map_open_failure(error);
                    self.abort_connect(browser, permit.take()).await;
                    return Err(mapped);
                }
            }
        };
        browser.set_product(Arc::from(product));
        // Local WebSocket endpoints (Lightpanda, issue 1653) do not host
        // service workers and ignore `Target.setAutoAttach`'s target filter,
        // which would auto-attach an extra session to every page target and
        // siphon `Page.*`/`Network.*` events.
        if self.is_borrowed()
            && let Err(error) = browser.start_target_watchers(&tasks).await
        {
            let mapped = self.map_open_failure(error);
            self.abort_connect(browser, permit.take()).await;
            return Err(mapped);
        }
        if let Some(held) = permit {
            *self.provider_permit.lock() = Some(held);
        }
        Ok(browser)
    }

    async fn open_origin<'a>(
        &'a self,
        tasks: &RunIdentity,
    ) -> Result<
        (
            Connection,
            String,
            BrowserOwnership,
            Option<ProviderPermit>,
            Option<(&'a CdpUrl, ConnectedBorrowed)>,
        ),
        CallError,
    > {
        match &self.source {
            BorrowedOrigin::CdpUrl(cdp_url) => self.open_cdp_url_origin(cdp_url, tasks).await,
            BorrowedOrigin::RunningBrowser(cdp_url) => {
                let connected = borrowed::connect(
                    (&self.run, tasks),
                    cdp_url,
                    self.close_browser.child_token(),
                )
                .await
                .map_err(ConnectError::into_error)?;
                let conn = connected.connection.clone();
                Ok((
                    conn,
                    cdp_url.address(),
                    BrowserOwnership::Shared,
                    None,
                    Some((cdp_url, connected)),
                ))
            }
            BorrowedOrigin::Relayed { connection, label } => Ok((
                connection.clone(),
                label.clone(),
                BrowserOwnership::Shared,
                None,
                None,
            )),
            BorrowedOrigin::Local(ws_url) => Ok((
                borrowed::connect_local(
                    (&self.run, tasks),
                    ws_url,
                    self.close_browser.child_token(),
                )
                .await?,
                ws_url.clone(),
                BrowserOwnership::Exclusive,
                None,
                None,
            )),
        }
    }

    async fn open_cdp_url_origin<'a>(
        &'a self,
        cdp_url: &'a CdpUrl,
        tasks: &RunIdentity,
    ) -> Result<
        (
            Connection,
            String,
            BrowserOwnership,
            Option<ProviderPermit>,
            Option<(&'a CdpUrl, ConnectedBorrowed)>,
        ),
        CallError,
    > {
        let settings = self
            .run
            .identity
            .settings()
            .map(goodfetch_engine::settings::RunSettings::resolved);
        let mut permit = if !cdp_url.is_browser_instance()
            && let Some(limits) = ProviderLimits::open(
                &self.run,
                settings,
                &cdp_url.url,
                &cdp_url.headers,
                self.owner.child_token(),
            )
            .await
        {
            match limits.take().await {
                PermitOutcome::Granted(permit) => Some(permit),
                PermitOutcome::Unlimited => None,
                PermitOutcome::Cancelled => {
                    return Err(borrowed::unreachable(
                        &cdp_url.address(),
                        cdp_url.origin.layer,
                        goodfetch_protocol::page::cdp_url::CdpUrlConnectFailure::ConnectionReset,
                        "cancelled while waiting for a browser provider Permit",
                    ));
                }
            }
        } else {
            None
        };
        let connected = match borrowed::connect(
            (&self.run, tasks),
            cdp_url,
            self.close_browser.child_token(),
        )
        .await
        {
            Ok(connected) => connected,
            Err(ConnectError::TooManyRequests(err)) => {
                if let Some(held) = permit.take() {
                    held.refused().await;
                }
                return Err(err);
            }
            Err(ConnectError::Other(err)) => {
                if let Some(held) = permit.take() {
                    held.abandoned().await;
                }
                return Err(err);
            }
        };
        if connected.ws_path.starts_with("/devtools/browser/") {
            let _ = self.reached_instance_key.set(format!(
                "cdp_url:{}",
                connected.ws_address.trim_end_matches('/')
            ));
            if let Some(held) = permit.take() {
                held.abandoned().await;
            }
        }
        let conn = connected.connection.clone();
        let ownership = if cdp_url.exclusive {
            BrowserOwnership::Exclusive
        } else {
            BrowserOwnership::Shared
        };
        Ok((
            conn,
            cdp_url.address(),
            ownership,
            permit,
            Some((cdp_url, connected)),
        ))
    }

    /// Verifies `Browser.getVersion` and browser-target identity on a `cdp_url`
    /// WebSocket, returning ADR 0115's `cdp_url_not_browser`,
    /// `cdp_url_unreachable`, or `deadline_exceeded` naming the sanitized URL.
    async fn verify_cdp_browser(
        &self,
        browser: &Browser,
        cdp_url: &CdpUrl,
        connected: &ConnectedBorrowed,
    ) -> Result<String, CallError> {
        let product = self.verify_cdp_version(browser, cdp_url, connected).await?;
        self.verify_browser_target(browser, cdp_url, connected)
            .await?;
        Ok(product)
    }

    fn remaining_launch_budget(
        &self,
        connected: &ConnectedBorrowed,
        address: &str,
    ) -> Result<Duration, CallError> {
        let clock = self.run.identity.clock();
        let elapsed = clock.now().saturating_duration_since(connected.started);
        let limit = connected.deadline.duration().saturating_sub(elapsed);
        if limit.is_zero() {
            return Err(borrowed::cdp_deadline_exceeded(
                &connected.deadline,
                elapsed,
                address,
            ));
        }
        Ok(limit)
    }

    async fn verify_cdp_version(
        &self,
        browser: &Browser,
        cdp_url: &CdpUrl,
        connected: &ConnectedBorrowed,
    ) -> Result<String, CallError> {
        let clock = self.run.identity.clock();
        let address = cdp_url.address();
        let layer = cdp_url.origin.layer;
        let limit = self.remaining_launch_budget(connected, &address)?;
        let version = match browser
            .connection
            .send(None, &browser::GetVersionParams {}, limit)
            .await
        {
            Ok(version) => version,
            Err(Failure::TimedOut { .. }) => {
                return Err(borrowed::cdp_deadline_exceeded(
                    &connected.deadline,
                    clock.now().saturating_duration_since(connected.started),
                    &address,
                ));
            }
            Err(Failure::Refused { message, .. }) => {
                let browser_url =
                    borrowed::probe_browser_url(&connected.probe_target, &clock).await;
                return Err(borrowed::not_browser(
                    &address,
                    layer,
                    format!("CDP refused `Browser.getVersion`: {message}"),
                    browser_url,
                ));
            }
            Err(Failure::Disconnected) => {
                return Err(borrowed::unreachable(
                    &address,
                    layer,
                    goodfetch_protocol::page::cdp_url::CdpUrlConnectFailure::ConnectionReset,
                    "connection closed before `Browser.getVersion` answered",
                ));
            }
            Err(other) => {
                let browser_url =
                    borrowed::probe_browser_url(&connected.probe_target, &clock).await;
                return Err(borrowed::not_browser(
                    &address,
                    layer,
                    format!("unexpected CDP response to `Browser.getVersion`: {other}"),
                    browser_url,
                ));
            }
        };
        if !borrowed::is_supported_browser_product(&version.product) {
            let browser_url = borrowed::probe_browser_url(&connected.probe_target, &clock).await;
            return Err(borrowed::not_browser(
                &address,
                layer,
                format!("unsupported product `{}`", version.product),
                browser_url,
            ));
        }
        Ok(version.product)
    }

    async fn verify_browser_target(
        &self,
        browser: &Browser,
        cdp_url: &CdpUrl,
        connected: &ConnectedBorrowed,
    ) -> Result<(), CallError> {
        let clock = self.run.identity.clock();
        let address = cdp_url.address();
        let layer = cdp_url.origin.layer;
        let ctx_limit = self.remaining_launch_budget(connected, &address)?;
        // `Target.getBrowserContexts` is a browser-target-only CDP command:
        // Chromium, `CertifiedFakeCdp`, and cloud browser endpoints answer it
        // on a browser target, while `page`, `worker`, and `node` targets
        // refuse it (ADR 0115).
        match browser
            .connection
            .send(None, &target::GetBrowserContextsParams {}, ctx_limit)
            .await
        {
            Ok(_) => Ok(()),
            Err(Failure::TimedOut { .. }) => Err(borrowed::cdp_deadline_exceeded(
                &connected.deadline,
                clock.now().saturating_duration_since(connected.started),
                &address,
            )),
            Err(Failure::Disconnected) => Err(borrowed::unreachable(
                &address,
                layer,
                goodfetch_protocol::page::cdp_url::CdpUrlConnectFailure::ConnectionReset,
                "connection closed before browser target check answered",
            )),
            Err(Failure::Refused { message, .. }) => {
                let observed = self
                    .describe_non_browser_target(browser, connected, &message.to_string())
                    .await;
                let browser_url =
                    borrowed::probe_browser_url(&connected.probe_target, &clock).await;
                Err(borrowed::not_browser(
                    &address,
                    layer,
                    observed,
                    browser_url,
                ))
            }
            Err(other) => {
                let browser_url =
                    borrowed::probe_browser_url(&connected.probe_target, &clock).await;
                Err(borrowed::not_browser(
                    &address,
                    layer,
                    format!("not a browser target: {other}"),
                    browser_url,
                ))
            }
        }
    }

    async fn describe_non_browser_target(
        &self,
        browser: &Browser,
        connected: &ConnectedBorrowed,
        refusal: &str,
    ) -> String {
        let address = &browser.executable;
        if let Ok(limit) = self.remaining_launch_budget(connected, address)
            && let Ok(info) = browser
                .connection
                .send(
                    None,
                    &target::GetTargetInfoParams { target_id: None },
                    limit,
                )
                .await
            && !info.target_info.r#type.is_empty()
            && info.target_info.r#type != "browser"
        {
            return format!(
                "CDP `{}` target (expected a `browser` target)",
                info.target_info.r#type
            );
        }
        if connected.ws_path.starts_with("/devtools/page/") {
            "CDP `page` target (expected a `browser` target)".to_owned()
        } else {
            format!("not a browser target (`Target.getBrowserContexts` refused: {refusal})")
        }
    }

    /// Maps a connection drop during `Opening` on a `cdp_url` or
    /// `running_browser` to `cdp_url_unreachable` (ADRs 0056 and 0115; #742).
    fn map_open_failure(&self, error: CallError) -> CallError {
        let cdp_url = match &self.source {
            BorrowedOrigin::CdpUrl(cdp_url) | BorrowedOrigin::RunningBrowser(cdp_url) => cdp_url,
            BorrowedOrigin::Relayed { .. } | BorrowedOrigin::Local(_) => return error,
        };
        if error.code() == goodfetch_protocol::page::BROWSER_LAUNCH_FAILED.name
            || error.code() == goodfetch_protocol::page::PAGE_CRASHED.name
        {
            return borrowed::unreachable(
                &cdp_url.address(),
                cdp_url.origin.layer,
                goodfetch_protocol::page::cdp_url::CdpUrlConnectFailure::ConnectionReset,
                &error.to_string(),
            );
        }
        error
    }
}

/// A browser the engine launches for a Run, numbered in the Run's browser
/// pool, on the first Session that needs it, showing its pages as its
/// window says; it closes when the Run stops or the pool closes it.
pub(crate) struct LocalBrowser {
    config: LocalBrowserConfig,
    /// The browser's owner, beside its Run's Sessions (ADR 0146): it
    /// supervises the browser's process, reads its own events and holds
    /// every task started for it, so its stop closes the browser and ends
    /// them all.
    owner: TaskOwner,
    /// Cancelled when [`LocalBrowser::close`] shuts down this browser, after
    /// the Run's Sessions have waited for any in-flight detached page closes
    /// (#2181), rather than racing them on the Run's token.
    close_browser: CancellationToken,
    /// The browser's own state, which its owner holds.
    state: Arc<BrowserState>,
    launched: OnceCell<Browser>,
    /// Cancelled once the browser the last launch started is gone, its
    /// Browser data folder with it: a launch whose browser did not come up
    /// waits for it before it takes the same folder.
    released: Mutex<Option<CancellationToken>>,
}

impl LocalBrowser {
    pub(crate) fn new(config: LocalBrowserConfig) -> Self {
        let owner = config.run.identity.owner().child();
        let state = Arc::new(BrowserState::with_tasks(TaskStarter::clone(&owner)));
        Self {
            config,
            owner,
            close_browser: CancellationToken::new(),
            state,
            launched: OnceCell::new(),
            released: Mutex::new(None),
        }
    }

    /// Closes the browser, if it was launched: asked to close, then killed
    /// if it does not; answers once it is gone and every task its owner
    /// started ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting: the browser still closes.
    pub(crate) async fn close(&self) {
        self.close_browser.cancel();
        self.owner.stop().await;
    }

    /// The starting side of the browser's owner, whose tasks end with it.
    pub(crate) fn tasks(&self) -> &TaskStarter {
        &self.owner
    }

    fn has_panicked(&self) -> bool {
        self.owner.has_panicked()
    }

    fn treat_as_crashed(&self) {
        self.state.panicked.cancel();
    }

    async fn wait_for_panic(&self, stopping: CancellationToken) -> Option<Option<String>> {
        wait_for_owner_panic(&self.owner, stopping).await
    }

    /// Its process's ID, once launched.
    pub(crate) fn process(&self) -> Option<u32> {
        self.launched.get().and_then(|browser| browser.process)
    }

    /// Whether it came up and its connection ended since.
    pub(crate) fn is_lost(&self) -> bool {
        self.launched
            .get()
            .is_some_and(|browser| browser.connection.is_closed())
    }

    /// Waits until the browser, once it came up, is lost, and says how: it
    /// quit, it crashed, or the engine closed it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: it only reads.
    pub(crate) async fn ended(&self) -> Lost {
        match self.launched.get() {
            Some(browser) => browser.ended().await,
            None => Lost::EngineClosed,
        }
    }

    /// Waits until the reader of the browser's own events, once it came
    /// up, fell behind; never for one that did not come up.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: it only reads.
    pub(crate) async fn root_fell_behind(&self) {
        match self.launched.get() {
            Some(browser) => browser.root_fell_behind.cancelled().await,
            None => std::future::pending().await,
        }
    }

    /// How many hidden pages are still tracked on this browser.
    #[cfg(test)]
    pub(crate) fn hidden_count(&self) -> usize {
        self.state.hidden.count()
    }

    /// How many in-flight own attaches are tracked on this browser.
    #[cfg(test)]
    pub(crate) fn attaching_count(&self) -> usize {
        self.state.popups.attaching_count()
    }
}

/// A browser launched and not yet up: closed, then killed, unless it comes
/// up, whether its bring-up fails or its call gives up on it.
struct Attempt(Option<tokio_util::sync::DropGuard>);

impl Attempt {
    /// The browser came up: it stays.
    fn up(mut self) {
        if let Some(guard) = self.0.take() {
            guard.disarm();
        }
    }
}

impl Drop for LocalBrowser {
    fn drop(&mut self) {
        self.close_browser.cancel();
    }
}

impl Connect for LocalBrowser {
    fn uses_default_context(&self) -> bool {
        self.config.profile.is_some()
    }

    /// Launches the browser on the first call, then answers its connection.
    /// A launch whose browser does not come up closes it before it answers,
    /// and the next launch takes its data folder once that browser is gone.
    async fn connect(&self) -> Result<Browser, CallError> {
        self.launched
            .get_or_try_init(|| async {
                let earlier = self.released.lock().await.take();
                if let Some(released) = earlier {
                    released.cancelled().await;
                }
                let run = &self.config.run;
                let tasks = run.identity.starting_on(&self.owner);
                let attempt = self.close_browser.child_token();
                let launched = launch(&self.config, &tasks, attempt.clone()).await?;
                *self.released.lock().await = Some(launched.released.clone());
                let coming_up = Attempt(Some(attempt.clone().drop_guard()));
                let mut browser = Browser::new(BrowserShared {
                    id: BrowserId::next(),
                    connection: launched.connection,
                    exit: launched.exit,
                    executable: launched.executable.display().to_string(),
                    identity: None,
                    product: None,
                    process: launched.process,
                    closing: attempt,
                    launched: true,
                    ownership: BrowserOwnership::Exclusive,
                    default_context: self.config.profile.is_some(),
                    local_cdp: false,
                    build: if launched.headless_shell {
                        BrowserBuild::HeadlessShell
                    } else {
                        BrowserBuild::Full
                    },
                    gpc_delivery: GpcDelivery::Native,
                    state: Arc::clone(&self.state),
                    root_fell_behind: CancellationToken::new(),
                    deadlines: Deadlines::of(&run.identity),
                    clock: run.identity.clock(),
                    work: run.identity.metrics().counted_work().clone(),
                });
                // The first answer says the browser is up.
                let version = browser
                    .send(None, &browser::GetVersionParams {}, &browser.launching())
                    .await?;
                if self.config.gpc {
                    let gpc_delivery = browser.enable_gpc_or_fallback().await?;
                    browser.set_gpc_delivery(gpc_delivery);
                }
                if launched.headless_shell {
                    browser.set_identity(identity::for_headless_shell(
                        &version.user_agent,
                        &version.product,
                    ));
                } else if launched.headless {
                    let identity =
                        identity::read(&browser, &version.user_agent, &version.product).await?;
                    browser.set_identity(identity);
                }
                crate::version_check::check(&run.identity, &run.warnings, &version.product).await;
                browser.set_product(Arc::from(version.product));
                browser.start_target_watchers(&tasks).await?;
                coming_up.up();
                Ok(browser)
            })
            .await
            .cloned()
    }
}

/// One parsed `session.http_credentials` entry, with its `password` already
/// parsed as a [`SecretReference`] when the Session opened.
pub(crate) struct BoundHttpCredential {
    pub(crate) username: String,
    pub(crate) password: goodfetch_protocol::secret_reference::SecretReference,
    pub(crate) domains: Vec<String>,
}

/// The `session.http_credentials` entries loaded once when a Session opens
/// (ADR 0092, ticket #733), together with the Run's Secrets that resolve
/// their passwords on matching HTTP authentication challenges.
pub(crate) struct HttpCredentials {
    pub(crate) run_id: goodfetch_protocol::run::RunId,
    pub(crate) secrets: goodfetch_engine::secrets::RunSecrets,
    pub(crate) entries: Vec<BoundHttpCredential>,
    pub(crate) layer: Option<goodfetch_protocol::settings::SettingsLayer>,
}

/// What a Session's connections leave through: its upstream proxy, if it
/// has one, the egress relay its browser reaches the network through,
/// if it has one, and its domain-bound HTTP authentication credentials, if
/// configured.
#[derive(Clone, Default)]
pub(crate) struct SessionEgress {
    pub(crate) proxy: Option<Arc<SessionProxy>>,
    pub(crate) relay: Option<Arc<EgressRelay>>,
    pub(crate) http_credentials: Option<Arc<HttpCredentials>>,
}

/// The Session-level driver: one Session's browser context, its own
/// cookies and storage (ADR 0037 / SA-10) and its one proxy, set on the
/// context so no page or request has another (SA-22), in which it opens its
/// pages, made on its first use.
/// On a Borrowed browser, the Session holds the browser's default context,
/// where the login lives, and closes only the pages it opened there (ADR
/// 0056).
pub(crate) struct SessionDriver<B> {
    browser: B,
    egress: SessionEgress,
    emulation: SessionEmulation,
    context: OnceCell<browser::BrowserContextID>,
    /// When borrowing a specific non-default browser context (e.g. an incognito
    /// context in `run.borrow()`), `new_page_in` passes `browser_context_id` so
    /// new pages open in that context rather than the browser's default context.
    explicit_non_default_context: bool,
    /// The pages it opened in a Borrowed browser's default context, which
    /// its close closes.
    opened: SyncMutex<Vec<target::TargetID>>,
    /// Unique identifier for registering and cleaning up this Session's popup
    /// handler in `Popups` when multiple Sessions share a browser context.
    session_key: SessionKey,
}

/// Disposes a freshly created browser context if `context_in` fails or is
/// dropped before storing it in `SessionDriver::context`.
struct OpeningContext {
    browser: Browser,
    context_id: Option<browser::BrowserContextID>,
}

impl OpeningContext {
    fn arm(browser: &Browser, context_id: browser::BrowserContextID) -> Self {
        Self {
            browser: browser.clone(),
            context_id: Some(context_id),
        }
    }

    fn disarm(&mut self) {
        self.context_id = None;
    }

    async fn dispose_now(&mut self) {
        let Some(browser_context_id) = self.context_id.clone() else {
            return;
        };
        let _ = self
            .browser
            .try_send(
                None,
                &target::DisposeBrowserContextParams { browser_context_id },
            )
            .await;
        self.context_id = None;
    }
}

impl Drop for OpeningContext {
    fn drop(&mut self) {
        let Some(browser_context_id) = self.context_id.take() else {
            return;
        };
        if let Some(tasks) = self.browser.state.tasks.clone() {
            let browser = self.browser.clone();
            tasks.spawn(async move {
                let _ = browser
                    .try_send(
                        None,
                        &target::DisposeBrowserContextParams { browser_context_id },
                    )
                    .await;
            });
        }
    }
}

/// Closes a freshly created page target and removes its `HiddenPages` /
/// default-context / own-session tracking if `SessionDriver::new_page_in`
/// fails or is dropped before returning a `PageDriver`.
struct OpeningTarget<'a> {
    browser: Browser,
    context: browser::BrowserContextID,
    target_id: Option<target::TargetID>,
    session: Option<TargetSession>,
    opened: Option<&'a SyncMutex<Vec<target::TargetID>>>,
    hidden: bool,
}

impl<'a> OpeningTarget<'a> {
    fn arm(
        browser: &Browser,
        context: &browser::BrowserContextID,
        target_id: target::TargetID,
        opened: &'a SyncMutex<Vec<target::TargetID>>,
        uses_default_context: bool,
        visibility: Visibility,
    ) -> Self {
        let hidden = !uses_default_context && visibility == Visibility::Hidden;
        let opened = if uses_default_context {
            opened.lock().push(target_id.clone());
            Some(opened)
        } else {
            if hidden {
                browser.state.hidden.opened(context, &target_id);
            }
            None
        };
        Self {
            browser: browser.clone(),
            context: context.clone(),
            target_id: Some(target_id),
            session: None,
            opened,
            hidden,
        }
    }

    fn attached(&mut self, session: &TargetSession) {
        self.session = Some(session.clone());
    }

    fn disarm(&mut self) {
        self.target_id = None;
        self.session = None;
    }

    fn forget_tracking(&mut self, target_id: &target::TargetID) {
        if self.hidden {
            self.browser
                .state
                .hidden
                .closed_on_drop(&self.context, target_id);
        }
        if let Some(session) = self.session.take() {
            self.browser.state.popups.forget_on_drop(&session);
        }
        if let Some(opened) = self.opened
            && let Some(mut targets) = opened.lock_on_drop()
            && let Some(pos) = targets.iter().rposition(|id| id == target_id)
        {
            targets.remove(pos);
        }
    }

    async fn close_now(&mut self) {
        let Some(target_id) = self.target_id.clone() else {
            return;
        };
        self.forget_tracking(&target_id);
        if let Err(failure) = self
            .browser
            .send_unleased(None, &target::CloseTargetParams { target_id })
            .await
        {
            tracing::debug!(%failure, "a page that did not open was gone already");
        }
        self.target_id = None;
    }
}

impl Drop for OpeningTarget<'_> {
    fn drop(&mut self) {
        let Some(target_id) = self.target_id.take() else {
            return;
        };
        self.forget_tracking(&target_id);
        if let Some(tasks) = self.browser.state.tasks.clone() {
            let browser = self.browser.clone();
            tasks.spawn(async move {
                if let Err(failure) = browser
                    .send_unleased(None, &target::CloseTargetParams { target_id })
                    .await
                {
                    tracing::debug!(%failure, "a page that did not open was gone already");
                }
            });
        }
    }
}

impl SessionDriver<Behind> {
    /// Whether its browser is one of the pool's whose connection ended: it
    /// quit or crashed, whether or not its pool has heard yet.
    pub(crate) fn browser_lost(&self) -> bool {
        match &self.browser {
            Behind::Launched(browser) => browser.is_lost(),
            Behind::Borrowed(_) => false,
        }
    }
}

impl<B: Connect> SessionDriver<B> {
    /// The driver of a Session of `browser` whose requests leave through
    /// `egress` and whose pages run under `emulation`. Pass
    /// `existing_context = Some((context_id, is_default_context))` to pin a
    /// borrowed Session to an existing browser context (`run.borrow()`).
    pub(crate) fn new(
        browser: B,
        egress: SessionEgress,
        emulation: SessionEmulation,
        existing_context: Option<(browser::BrowserContextID, bool)>,
    ) -> Self {
        let context = OnceCell::new();
        let explicit_non_default_context = if let Some((context_id, is_default)) = existing_context
        {
            let _ = context.set(context_id);
            !is_default
        } else {
            false
        };
        Self {
            browser,
            egress,
            emulation,
            context,
            explicit_non_default_context,
            opened: SyncMutex::new(Vec::new()),
            session_key: SessionKey::next(),
        }
    }

    /// Connects to (or launches) the browser behind this Session, under
    /// `timeout.launch` (ADR 0080, #2813).
    pub(crate) async fn connect(&self) -> Result<Browser, CallError> {
        self.browser.connect().await
    }

    /// Makes the Session's browser context in `browser`, which [`Self::connect`]
    /// already brought up.
    pub(crate) async fn open_context(&self, browser: &Browser) -> Result<(), CallError> {
        self.context_in(browser).await.map(drop)
    }

    /// Whether the Session's browser context has already been created.
    pub(crate) fn has_context(&self) -> bool {
        self.context.get().is_some()
    }

    /// Makes the Session's browser context, connecting to its browser
    /// first: a missing build or a browser that does not start raises its
    /// code here.
    pub(crate) async fn open(&self) -> Result<(), CallError> {
        let browser = self.connect().await?;
        self.open_context(&browser).await
    }

    /// Re-applies shared browser-context settings (permissions) after a Lent
    /// page's attach ends, even when the lent page target itself has closed
    /// (ADRs 0083 and 0089; #4786).
    pub(crate) async fn reapply_shared_after_attach(&self) -> Result<(), CallError> {
        if self.emulation.is_borrowed() {
            return Ok(());
        }
        let Some(context) = self.context.get() else {
            return Ok(());
        };
        let browser = self.browser.connect().await?;
        let call = browser.opening();
        browser
            .reset_and_grant_permissions(context, &self.emulation, &call)
            .await
    }

    /// The Session's browser context in `browser`, made on first use; a
    /// Borrowed browser's default one.
    async fn context_in(&self, browser: &Browser) -> Result<browser::BrowserContextID, CallError> {
        let opening = browser.opening();
        self.context
            .get_or_try_init(|| async {
                if self.browser.uses_default_context() {
                    let contexts = browser
                        .send(None, &target::GetBrowserContextsParams {}, &opening)
                        .await
                        .map_err(|error| self.browser.map_open_failure(error))?;
                    let default = contexts.default_browser_context_id.ok_or_else(|| {
                        self.browser.map_open_failure(CallError::new(
                            &goodfetch_protocol::page::BROWSER_LAUNCH_FAILED,
                            "the browser names no default browser context",
                            &goodfetch_protocol::page::BrowserLaunchFailedDetails {
                                executable: browser.executable.clone(),
                                exit: None,
                            },
                        ))
                    })?;
                    let emulation = if self.browser.borrowed() {
                        SessionEmulation::borrowed()
                    } else {
                        self.emulation.clone()
                    };
                    if !self.browser.borrowed() {
                        browser
                            .grant_permissions(&default, &emulation, &opening)
                            .await?;
                        if browser.build == BrowserBuild::HeadlessShell {
                            browser.enable_shell_download_events(None, &opening).await?;
                        }
                    }
                    browser.state.emulations.remember(&default, emulation);
                    return Ok(default);
                }
                // Through its egress relay, every connection, loopback's
                // included; else through its proxy, if it has one.
                let (proxy_server, proxy_bypass_list) =
                    match (&self.egress.relay, &self.egress.proxy) {
                        (Some(relay), _) => (
                            Some(relay.browser_server()),
                            Some(crate::proxy::PROXIED_LOOPBACK.to_owned()),
                        ),
                        (None, Some(proxy)) => {
                            (Some(proxy.browser_server()), Some(proxy.browser_bypass()))
                        }
                        (None, None) => (None, None),
                    };
                let created = browser
                    .send(
                        None,
                        &target::CreateBrowserContextParams {
                            proxy_server,
                            proxy_bypass_list,
                            ..target::CreateBrowserContextParams::default()
                        },
                        &opening,
                    )
                    .await?;
                browser.work.count(Row::ContextsCreated);
                let mut guard = OpeningContext::arm(browser, created.browser_context_id.clone());
                if let Err(error) = browser
                    .grant_permissions(&created.browser_context_id, &self.emulation, &opening)
                    .await
                {
                    guard.dispose_now().await;
                    return Err(error);
                }
                if browser.build == BrowserBuild::HeadlessShell
                    && !self.browser.borrowed()
                    && let Err(error) = browser
                        .enable_shell_download_events(
                            Some(created.browser_context_id.clone()),
                            &opening,
                        )
                        .await
                {
                    guard.dispose_now().await;
                    return Err(error);
                }
                guard.disarm();
                browser
                    .state
                    .emulations
                    .remember(&created.browser_context_id, self.emulation.clone());
                Ok(created.browser_context_id)
            })
            .await
            .cloned()
    }

    /// Closes the Session's browser context, and with it every page in it,
    /// its hidden pages closed first, which the context's disposal leaves
    /// open; the browser itself stays, for the Run's other Sessions. A
    /// browser already gone has nothing left to close. On a Borrowed
    /// browser, only the pages the Session opened close, and its default
    /// context stays.
    pub(crate) async fn close(&self) {
        let Some(context) = self.context.get() else {
            return;
        };
        let Ok(browser) = self.browser.connect().await else {
            return;
        };
        // Its popup handler, service workers' choice and emulation go with it.
        browser
            .state
            .popups
            .forget_session(context, self.session_key);
        browser.state.service_workers.forget(context);
        if self.browser.uses_default_context() {
            browser.state.emulations.forget(context);
            let opened = std::mem::take(&mut *self.opened.lock());
            for target_id in opened {
                if let Err(failure) = browser
                    .try_send(None, &target::CloseTargetParams { target_id })
                    .await
                {
                    tracing::debug!(%failure, "a page of the Session was gone already");
                }
            }
            return;
        }
        browser.state.emulations.forget(context);
        // Closed, each one's target detaches, and its commands in flight
        // fail at once.
        for target_id in browser.state.hidden.take(context) {
            if let Err(failure) = browser
                .try_send(None, &target::CloseTargetParams { target_id })
                .await
            {
                tracing::debug!(%failure, "a hidden page of the Session was gone already");
            }
        }
        if let Err(failure) = browser
            .try_send(
                None,
                &target::DisposeBrowserContextParams {
                    browser_context_id: context.clone(),
                },
            )
            .await
        {
            tracing::debug!(%failure, "the Session's browser context was gone already");
        }
    }

    /// Opens a page in the Session, of `visibility`, its navigations'
    /// deadline its Run's `timeout.navigation`, counted on
    /// `C7.opening_commands` and `C7.page_tasks`.
    pub(crate) async fn new_page(&self, visibility: Visibility) -> Result<PageDriver, CallError> {
        let browser = self.browser.connect().await?;
        let work = browser.work.clone();
        counted_as_opening(&work, self.new_page_in(browser, visibility)).await
    }

    /// Opens an engine-internal hidden page (such as a browser-fetch HTTP hop
    /// page) in the Session without counting its setup on program-page
    /// `C7.opening_commands` / `C7.page_tasks` (#2100, #3266).
    pub(crate) async fn new_engine_page(&self) -> Result<PageDriver, CallError> {
        let browser = self.browser.connect().await?;
        self.new_page_in(browser, Visibility::Hidden).await
    }

    /// Opens a page in the Session, of `visibility`, in its browser
    /// `browser`, once it came up.
    async fn new_page_in(
        &self,
        browser: Browser,
        visibility: Visibility,
    ) -> Result<PageDriver, CallError> {
        let opening = browser.opening();
        let context = self.context_in(&browser).await?;
        let created = browser
            .send(
                None,
                &target::CreateTargetParams {
                    url: "about:blank".to_owned(),
                    // A browser's default context takes no ID; an explicit
                    // non-default borrowed context passes its ID so new pages
                    // open in that Session's context.
                    browser_context_id: (!self.browser.uses_default_context()
                        || self.explicit_non_default_context)
                        .then(|| context.clone()),
                    left: None,
                    top: None,
                    // Never pass `width`/`height` here: Chromium refuses them
                    // (-32602) on the second tab in an existing browser
                    // context unless `new_window` is true. Viewport sizing
                    // (including default headless `1280×720`) is applied via
                    // `Emulation.setDeviceMetricsOverride` in `prepare_page`.
                    width: None,
                    height: None,
                    window_state: None,
                    enable_begin_frame_control: None,
                    new_window: None,
                    background: None,
                    for_tab: None,
                    hidden: (visibility == Visibility::Hidden).then_some(true),
                    focus: None,
                },
                &opening,
            )
            .await?;
        // A page's main frame has its target's ID.
        let frame = created.target_id.clone();
        // A target the page never became is closed — whether preparation
        // fails or this future is dropped on timeout — so no tab or hidden
        // entry is left outside the Session's pages and the governor's count.
        let mut target = OpeningTarget::arm(
            &browser,
            &context,
            created.target_id.clone(),
            &self.opened,
            self.browser.uses_default_context(),
            visibility,
        );
        let session = match browser.attach_own(&created.target_id, &opening).await {
            Ok(session) => {
                target.attached(&session);
                match browser.prepare_page(&session, &self.emulation).await {
                    Ok(()) => {
                        target.disarm();
                        session
                    }
                    Err(error) => {
                        target.close_now().await;
                        return Err(error);
                    }
                }
            }
            Err(error) => {
                target.close_now().await;
                return Err(error);
            }
        };
        Ok(PageDriver::new(
            browser,
            session,
            self.egress.clone(),
            context,
            frame,
            self.session_key,
        ))
    }

    /// Attaches to an existing page target in a Borrowed browser without
    /// creating or owning the tab (`run.borrow(page)`, ADRs 0056 and 0089).
    /// Closing the Session or Run never closes this target.
    pub(crate) async fn attach_existing_page(
        &self,
        target_id: target::TargetID,
    ) -> Result<PageDriver, CallError> {
        let browser = self.browser.connect().await?;
        let opening = browser.opening();
        let context = self.context_in(&browser).await?;
        let session = browser.attach_own(&target_id, &opening).await?;
        browser.prepare_page(&session, &self.emulation).await?;
        Ok(PageDriver::new(
            browser,
            session,
            self.egress.clone(),
            context,
            target_id,
            self.session_key,
        ))
    }
}

/// Shared per-page fields of [`PageDriver`], held behind one `Arc` so
/// cloning a driver (e.g. for `counting(row)` or `CdpPage::of`) bumps one
/// reference count instead of cloning every field (case C3-4).
#[derive(Clone)]
pub(crate) struct PageShared {
    /// Its page's one reader, which its parts subscribe to, those of its
    /// frames' drivers included.
    page_reader: PageReader,
    /// Its Session's proxy and egress relay.
    egress: SessionEgress,
    /// Its Session's browser context.
    context: browser::BrowserContextID,
    /// The page's main frame, whose ID is its target's too.
    frame: FrameId,
    /// How many navigations the engine started on the page, by which one
    /// the browser cancelled is known to be superseded.
    started: Arc<watch::Sender<u64>>,
    /// How many cross-document navigations the engine confirmed with the
    /// browser (`Page.navigate` returning a loader/download, `Page.reload`,
    /// or `Page.navigateToHistoryEntry`), excluding same-document `#hash`,
    /// `javascript:`, and refused `page.goto` calls (#4783).
    cross_document_started: Arc<watch::Sender<u64>>,
    /// Active navigation calls waiting on the page now, together with the
    /// newest call's deadline budget so verification inherits per-call
    /// deadlines and observes cancellation (#4914).
    navigating: Arc<watch::Sender<WaitingNavigations>>,
    /// How many external holders currently have read access to this page
    /// (an open CDP session from `page.newCDPSession`, or a library holding a
    /// Lent page via `page.lend`): while non-zero, Secrets and HTTP
    /// credentials are refused with `secret_input_refused` (ADR 0092).
    other_code: Arc<watch::Sender<usize>>,
    /// What it carries for Foxhound for the request it serves now: its
    /// navigation gate and lease check, the latter asked before each
    /// command its `browser` sends.
    value: RequestValue,
    /// Its waits for its gate's and its Session's proxy's permits, once it
    /// carries a value: whichever value replaces it, the waits are the
    /// page's.
    waits: Option<Arc<PermitWaits>>,
    /// The document reader Foxhound registered on it, no part of its
    /// value: none on a program's page (ADR 0119), replaced with its
    /// request part on Spare-page reuse (ADR 0143).
    reader: Arc<watch::Sender<Option<page_value::Reader>>>,
    /// Owning Session's popup-routing key on the browser.
    session_key: SessionKey,
    /// Owning Session's popup handler captured by [`PageDriver::follow_popups`]
    /// so [`PageDriver::begin_lent_targets`] routes `LentTab` directly to this
    /// page's Session even when multiple Sessions share a `RunningBrowser`.
    popup_handler: Arc<SyncMutex<Option<OnPopup>>>,
}

/// One page's target, driven over its CDP session.
#[derive(Clone)]
pub(crate) struct PageDriver {
    browser: Browser,
    session: TargetSession,
    /// What the call driving it spent of its own deadline before its work
    /// began ([`Self::having_spent`]).
    spent: Duration,
    /// Shared worlds registry scoped to this driver's child session when
    /// created by [`Self::on_child`]; `None` on the main page driver so
    /// cloning a main driver adds zero `Arc` refcount traffic (case C3-4).
    child_worlds: Option<PageWorlds>,
    shared: Arc<PageShared>,
}

impl std::ops::Deref for PageDriver {
    type Target = PageShared;

    fn deref(&self) -> &Self::Target {
        &self.shared
    }
}

impl PageDriver {
    fn new(
        browser: Browser,
        session: TargetSession,
        egress: SessionEgress,
        context: browser::BrowserContextID,
        frame: FrameId,
        session_key: SessionKey,
    ) -> Self {
        let page_reader = PageReader::new(&browser.connection, &session);
        Self {
            browser,
            session,
            spent: Duration::ZERO,
            child_worlds: None,
            shared: Arc::new(PageShared {
                page_reader,
                egress,
                context,
                frame,
                started: Arc::new(watch::Sender::new(0)),
                cross_document_started: Arc::new(watch::Sender::new(0)),
                navigating: Arc::new(watch::Sender::new(WaitingNavigations::default())),
                other_code: Arc::new(watch::Sender::new(0)),
                value: RequestValue::new(PageValue::empty()),
                waits: None,
                reader: Arc::new(watch::Sender::new(None)),
                session_key,
                popup_handler: Arc::new(SyncMutex::new(None)),
            }),
        }
    }
}

/// What a page carries for Foxhound for the request it serves now, which
/// every handle of the page shares, its frames', its workers' and its
/// commands' included: its request part's (ADR 0146), replaced with it.
#[derive(Clone)]
pub(crate) struct RequestValue(Arc<watch::Sender<Arc<PageValue>>>);

impl RequestValue {
    pub(crate) fn new(value: PageValue) -> Self {
        Self(Arc::new(watch::Sender::new(Arc::new(value))))
    }

    /// Replaces the carried value with `value`.
    pub(crate) fn replace(&self, value: PageValue) {
        self.0.send_replace(Arc::new(value));
    }

    /// The value now.
    fn now(&self) -> Arc<PageValue> {
        Arc::clone(&self.0.borrow())
    }

    /// The lease check of the value now, when it has one.
    fn lease(&self) -> Option<Arc<dyn LeaseCheck>> {
        self.0.borrow().lease().cloned()
    }
}

/// Active navigation call's deadline budget on a [`PageDriver`], held until
/// its [`NavigationCall`] drops (#4914).
#[derive(Clone)]
struct ActiveNavigation {
    deadline: Option<Deadline>,
    started_at: tokio::time::Instant,
    prior_spent: Duration,
    excluded_at_start: Duration,
}

/// Active navigation calls waiting on a [`PageDriver`]: their count and
/// deadline stack (#4914).
#[derive(Clone, Default)]
struct WaitingNavigations {
    count: u32,
    next_token: u64,
    stack: Vec<(u64, ActiveNavigation)>,
}

/// A navigation's deadline and the active (non-excluded) time already spent
/// against it (#4914).
#[derive(Clone)]
pub(crate) struct RemainingDeadline {
    pub(crate) deadline: Deadline,
    pub(crate) spent: Duration,
}

impl RemainingDeadline {
    /// Time left before the deadline expires.
    pub(crate) fn left(&self) -> Duration {
        self.deadline.duration().saturating_sub(self.spent)
    }
}

/// Watches the originating navigation on a [`PageDriver`], resolving once its
/// specific waiting navigation call ends (cancelled, timed out, or dropped) or
/// a superseding navigation starts (#4914).
#[derive(Clone)]
pub(crate) struct NavigationGuard {
    /// Token and deadline snapshot of the `NavigationCall` active when this
    /// guard was captured (`None` for non-`page.goto` navigations such as
    /// clicks or script-initiated loads).
    captured: Option<(u64, ActiveNavigation)>,
    started_at: u64,
    navigating: watch::Receiver<WaitingNavigations>,
    started: watch::Receiver<u64>,
}

impl NavigationGuard {
    /// Whether a navigation call was waiting when this guard was created.
    pub(crate) fn was_waiting(&self) -> bool {
        self.captured.is_some()
    }

    /// Whether the originating navigation has already ended or been superseded.
    pub(crate) fn has_ended(&self) -> bool {
        let call_ended = self.captured.as_ref().is_some_and(|(token, _)| {
            !self
                .navigating
                .borrow()
                .stack
                .iter()
                .any(|(id, _)| *id == *token)
        });
        call_ended || *self.started.borrow() > self.started_at
    }

    /// Resolves once the originating navigation ends or is superseded.
    pub(crate) async fn ended(&mut self) {
        let watch_call = self.captured.is_some();
        loop {
            let call_ended = self.captured.as_ref().is_some_and(|(token, _)| {
                !self
                    .navigating
                    .borrow_and_update()
                    .stack
                    .iter()
                    .any(|(id, _)| *id == *token)
            });
            if call_ended || *self.started.borrow_and_update() > self.started_at {
                return;
            }
            tokio::select! {
                changed = self.navigating.changed(), if watch_call => {
                    if changed.is_err() {
                        return;
                    }
                }
                changed = self.started.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// A navigation call waiting on its page, counted until dropped.
pub(crate) struct NavigationCall<'page> {
    navigating: &'page watch::Sender<WaitingNavigations>,
    token: u64,
}

/// Marks a page as readable by external code (an open CDP session or a Lent
/// page) until dropped (ADR 0092, ticket #733).
pub(crate) struct OtherCodeGuard {
    counter: Arc<watch::Sender<usize>>,
}

impl Drop for OtherCodeGuard {
    fn drop(&mut self) {
        self.counter.send_modify(|n| *n = n.saturating_sub(1));
    }
}

impl<'page> NavigationCall<'page> {
    fn start(
        navigating: &'page watch::Sender<WaitingNavigations>,
        active: ActiveNavigation,
    ) -> Self {
        let mut token = 0;
        navigating.send_modify(|state| {
            state.count += 1;
            token = state.next_token;
            state.next_token = state.next_token.wrapping_add(1);
            state.stack.push((token, active));
        });
        Self { navigating, token }
    }
}

impl Drop for NavigationCall<'_> {
    fn drop(&mut self) {
        let token = self.token;
        self.navigating.send_modify(|state| {
            state.count = state.count.saturating_sub(1);
            if let Some(pos) = state.stack.iter().rposition(|(t, _)| *t == token) {
                state.stack.remove(pos);
            }
        });
    }
}

/// Raw CDP event subscription returned by [`PageDriver::subscribe_raw_cdp`].
pub(crate) type RawCdpSubscription = Subscription;

/// Which CDP session a raw command or event subscription addresses.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RawCdpTarget<'a> {
    /// This page's own target session.
    Page,
    /// The browser connection itself (no session ID).
    Browser,
    /// A specific CDP session ID (such as a Lent page client session).
    Session(&'a str),
}

/// Pending answer to a raw CDP command already queued in submission order by
/// [`PageDriver::start_raw_cdp`].
pub(crate) type RawCdpReply =
    Pin<Box<dyn Future<Output = Result<serde_json::Value, CallError>> + Send>>;

/// Result of creating and adopting a library-initiated Lent tab at
/// `"about:blank"` (Phase 1 of `Target.createTarget`, ADR 0089; #775).
pub(crate) struct CreatedLentTarget {
    /// Raw CDP answer (`{ "targetId": ... }`) returned by `Target.createTarget`.
    pub(crate) answer: serde_json::Value,
    /// Target ID extracted from `answer`, when present.
    pub(crate) target_id: Option<String>,
    /// Engine's adopted CDP session on which `Fetch` and `NavigationGate` are
    /// already installed (`None` only on local CDP / Lightpanda).
    pub(crate) adopted_session: Option<AdoptedLentSession>,
}

/// Opaque handle for the engine's adopted CDP session on a newly created Lent
/// tab so `lending` never depends on `goodfetch_cdp` directly (`modules.toml`).
pub(crate) struct AdoptedLentSession(TargetSession);

/// Tracks an in-flight Phase-1 `Target.createTarget` on a Lent page outside
/// `LoopFence::race` so cancellation or lease expiry never drops the queued
/// JSON-RPC reply before learning its exact `targetId` (ADR 0056, ADR 0089;
/// #775).
pub(crate) struct PendingLentCreate {
    create: Option<popups::LentCreateGuard<OnPopup>>,
    reply: Option<RawCdpReply>,
    target_id: Option<String>,
    browser: Browser,
}

impl PendingLentCreate {
    /// Disarms the drop-time `Target.closeTarget` failsafe once ownership of
    /// the created tab has moved into `created_targets` or an explicit close
    /// succeeded.
    pub(crate) fn disarm(mut self) {
        self.target_id = None;
    }

    /// Takes the settled `targetId` once Chrome has answered
    /// `Target.createTarget` (`self.reply.is_none()`), or returns `None` while
    /// the creation RPC is still awaiting its reply.
    pub(crate) fn take_settled_target_id(&mut self) -> Option<String> {
        if self.reply.is_none() {
            self.target_id.take()
        } else {
            None
        }
    }

    /// Resolves an abandoned Phase-1 `Target.createTarget` during teardown:
    /// reads the already-queued reply (bounded by `deadlines.close` and
    /// browser closing), marks the exact `targetId` as `CloseLentTab` via
    /// [`popups::LentCreateGuard::abandon`] so parked attaches close it without
    /// touching other owners' tabs (ADR 0056), and returns the `targetId` for
    /// `created_targets` cleanup.
    pub(crate) async fn resolve_abandoned(mut self) -> Option<String> {
        if let Some(reply) = self.reply.take() {
            let answer = tokio::select! {
                biased;
                () = self.browser.closing.cancelled() => None,
                res = tokio::time::timeout(self.browser.deadlines.close.duration(), reply) => {
                    res.ok().and_then(Result::ok)
                }
            };
            let tid = answer
                .as_ref()
                .and_then(|val| val.get("targetId"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            if let Some(create) = self.create.take() {
                create.abandon(tid.clone());
            }
            return tid;
        }
        drop(self.create.take());
        self.target_id.take()
    }
}

impl Drop for PendingLentCreate {
    fn drop(&mut self) {
        if let Some(tid) = self.target_id.take() {
            let _ = self
                .browser
                .send_best_effort(None, &target::CloseTargetParams { target_id: tid });
        }
    }
}

/// Access and browser-context metadata of a [`PageDriver`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct PageAccessInfo<'a> {
    /// Whether this page's browser is a Borrowed browser (not launched by the
    /// engine).
    pub(crate) borrowed: bool,
    /// Whether other code may read this page or its browser: a Borrowed
    /// browser, a page with an open CDP session, or a Lent page while a
    /// library is attached (ADR 0092, ticket #733).
    pub(crate) other_code_may_read: bool,
    /// The browser context ID of this page's Session.
    pub(crate) browser_context_id: &'a str,
}

impl PageDriver {
    /// The page's main frame.
    pub(crate) fn main_frame(&self) -> &FrameId {
        &self.frame
    }

    /// The page's target, by which a popup names it as its opener.
    pub(crate) fn target(&self) -> TargetId {
        TargetId(self.frame.clone())
    }

    /// What its browser reports as its product, such as
    /// `HeadlessChrome/131.0.6778.85`.
    pub(crate) fn browser_product(&self) -> Option<&str> {
        self.browser.product.as_deref()
    }

    /// Its Session's proxy, if it has one.
    pub(crate) fn proxy(&self) -> Option<&SessionProxy> {
        self.egress.proxy.as_deref()
    }

    /// Its Session's egress relay, if it has one.
    pub(crate) fn relay(&self) -> Option<&EgressRelay> {
        self.egress.relay.as_deref()
    }

    /// Access and browser-context metadata of this page.
    pub(crate) fn access_info(&self) -> PageAccessInfo<'_> {
        PageAccessInfo {
            borrowed: !self.browser.launched,
            other_code_may_read: self.browser.ownership == BrowserOwnership::Shared
                || *self.other_code.borrow() > 0,
            browser_context_id: &self.context,
        }
    }

    /// Marks this page as readable by other code until the returned guard is
    /// dropped (for an open CDP session or a Lent page).
    pub(crate) fn attach_other_code(&self) -> OtherCodeGuard {
        self.other_code.send_modify(|n| *n += 1);
        OtherCodeGuard {
            counter: Arc::clone(&self.other_code),
        }
    }

    /// Resolves `target` into an optional CDP target session ID.
    fn resolve_raw_target(&self, target: RawCdpTarget<'_>) -> Option<TargetSession> {
        match target {
            RawCdpTarget::Page => Some(self.session.clone()),
            RawCdpTarget::Browser => None,
            RawCdpTarget::Session(id) => Some(TargetSession(id.to_owned())),
        }
    }

    /// Sends a raw CDP command on `target` through `goodfetch-cdp`'s single
    /// browser connection (`send_raw`), without acquiring the page's gesture
    /// turn or opening a second socket/pipe to the browser (ADRs 0085, 0089,
    /// 0140; tickets #749, #751).
    pub(crate) async fn send_raw_cdp(
        &self,
        target: RawCdpTarget<'_>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<serde_json::Value, CallError> {
        let session = self.resolve_raw_target(target);
        self.browser
            .send_raw(session.as_ref(), method, params, call)
            .await
    }

    /// Queues a raw CDP command on `target` in submission order without waiting
    /// for its reply, returning a [`RawCdpReply`] future that resolves to the
    /// browser's answer (ADRs 0085, 0089).
    pub(crate) async fn start_raw_cdp(
        &self,
        target: RawCdpTarget<'_>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<RawCdpReply, CallError> {
        let session = self.resolve_raw_target(target);
        self.browser
            .start_raw(session.as_ref(), method, params, call)
            .await
    }

    /// Sends a raw CDP command on `target` without checking the page's
    /// in-memory lease, for engine-owned teardown cleanup after an attempt's
    /// lease ends (ADR 0089).
    pub(crate) async fn send_raw_cdp_unleased(
        &self,
        target: RawCdpTarget<'_>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<serde_json::Value, CallError> {
        let session = self.resolve_raw_target(target);
        self.browser
            .send_raw_unleased(session.as_ref(), method, params, call)
            .await
    }

    /// Attaches a Lent page client's CDP session to `target_id` with
    /// `flatten: true`, registering the session with `Popups` so the engine's
    /// popup watcher does not detach it (ADR 0089; ticket #750).
    pub(crate) async fn attach_lent_target(
        &self,
        target_id: &str,
        call: &Call,
    ) -> Result<String, CallError> {
        self.browser
            .attach_own(&target_id.to_owned(), call)
            .await
            .map(|session| session.0)
    }

    /// Subscribes to raw CDP events on `target` over `goodfetch-cdp`'s
    /// connection (ADR 0089, ticket #749).
    pub(crate) fn subscribe_raw_cdp(&self, target: RawCdpTarget<'_>) -> Subscription {
        let session = self.resolve_raw_target(target);
        self.browser.connection.subscribe(session.as_ref())
    }

    /// Re-applies shared browser-context settings (permissions) for this
    /// page's Session after a Lent page's attach ends (ADRs 0083 and 0089;
    /// #4786).
    pub(crate) async fn reapply_shared_after_attach(
        &self,
        emulation: &SessionEmulation,
    ) -> Result<(), CallError> {
        if emulation.is_borrowed() {
            return Ok(());
        }
        let call = self.browser.opening();
        self.browser
            .reset_and_grant_permissions(&self.context, emulation, &call)
            .await
    }

    /// Re-applies Page-local settings (identity locale, device emulation,
    /// network throttling) to this page target after a Lent page's attach ends
    /// (ADRs 0083 and 0089; #4786).
    pub(crate) async fn reapply_page_local_after_attach(
        &self,
        emulation: &SessionEmulation,
    ) -> Result<(), CallError> {
        if emulation.is_borrowed() {
            return Ok(());
        }
        let call = self.browser.opening();
        self.browser
            .apply_identity_locale(&self.session, emulation, &call, true)
            .await?;
        self.browser
            .apply_emulation(&self.session, emulation, &call, true)
            .await
    }

    /// Whether the browser asks the engine for authentication credentials:
    /// its Session's egress relay's, an HTTP or HTTPS proxy's, or the
    /// Session's domain-bound `session.http_credentials`.
    pub(crate) fn answers_authentication(&self) -> bool {
        self.relay().is_some()
            || self
                .proxy()
                .is_some_and(SessionProxy::answers_authentication)
            || self.egress.http_credentials.is_some()
    }

    /// Supplies this Session's egress relay credentials once in its browser
    /// context via a hidden priming page so clean pages can skip
    /// `Fetch.enable` without meeting a 407 challenge (ADR 0140, #1895, #2337).
    ///
    /// # Errors
    ///
    /// The code of opening a page if the browser rejects the priming page.
    pub(crate) async fn prime_relay_auth(&self) -> Result<(), CallError> {
        let Some(relay) = self.relay() else {
            return Ok(());
        };
        let endpoint = relay.endpoint();
        let (username, password) = (endpoint.username.to_owned(), endpoint.password.to_owned());
        relay
            .ensure_auth_primed(|| {
                OPENING.scope(false, async move {
                    let browser = &self.browser;
                    let opening = browser.opening();
                    browser.work.count(Row::RelayAuthPages);
                    let created = browser
                        .send(
                            None,
                            &target::CreateTargetParams {
                                url: "about:blank".to_owned(),
                                browser_context_id: (!browser.default_context)
                                    .then(|| self.context.clone()),
                                left: None,
                                top: None,
                                width: None,
                                height: None,
                                window_state: None,
                                enable_begin_frame_control: None,
                                new_window: None,
                                background: Some(true),
                                for_tab: None,
                                hidden: Some(true),
                                focus: None,
                            },
                            &opening,
                        )
                        .await?;
                    let target_id = created.target_id;
                    if !browser.default_context {
                        browser.state.hidden.opened(&self.context, &target_id);
                    }
                    let primed = self
                        .run_relay_auth_probe(&target_id, &username, &password, &opening)
                        .await;
                    if !browser.default_context {
                        browser.state.hidden.closed(&self.context, &target_id);
                    }
                    let _ = browser
                        .send_unleased(None, &target::CloseTargetParams { target_id })
                        .await;
                    primed
                })
            })
            .await
    }

    /// Runs the one-request relay authentication handshake on the hidden target
    /// `target_id` so the browser context caches the relay's credentials.
    async fn run_relay_auth_probe(
        &self,
        target_id: &target::TargetID,
        username: &str,
        password: &str,
        opening: &Call,
    ) -> Result<(), CallError> {
        let browser = &self.browser;
        let session = browser.attach_own(target_id, opening).await?;
        let _priming = browser.connection.mark_auth_priming(&session);
        let mut events = browser.connection.subscribe(Some(&session));
        browser
            .send(Some(&session), &page::EnableParams::default(), opening)
            .await?;
        browser
            .send(
                Some(&session),
                &fetch::EnableParams {
                    patterns: Some(vec![fetch::RequestPattern {
                        url_pattern: None,
                        resource_type: Some(network::ResourceType::Document),
                        request_stage: Some(fetch::RequestStage::Request),
                    }]),
                    handle_auth_requests: Some(true),
                },
                opening,
            )
            .await?;
        let deadline = browser.deadlines.navigation.duration();
        let navigate = async {
            let navigated = browser
                .send(
                    Some(&session),
                    &page::NavigateParams {
                        url: crate::egress_relay::serve::AUTH_PROBE_URL.to_owned(),
                        referrer: None,
                        transition_type: None,
                        frame_id: None,
                        referrer_policy: None,
                    },
                    opening,
                )
                .await?;
            if let Some(error_text) = navigated.error_text {
                return Err(CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    format!("relay auth priming navigation failed: {error_text}"),
                ));
            }
            Ok(())
        };
        let probe = Self::handle_relay_auth_probe_events(
            browser,
            &session,
            &mut events,
            username,
            password,
            opening,
        );
        let ((), ()) = tokio::time::timeout(deadline, async { tokio::try_join!(navigate, probe) })
            .await
            .map_err(|_| {
                CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    "relay auth priming timed out waiting for authentication",
                )
            })??;
        Ok(())
    }

    /// Drives the `Fetch` pause/auth events of [`Self::run_relay_auth_probe`]
    /// until credentials are provided and the probe navigation stops loading.
    async fn handle_relay_auth_probe_events(
        browser: &Browser,
        session: &TargetSession,
        events: &mut Subscription,
        username: &str,
        password: &str,
        opening: &Call,
    ) -> Result<(), CallError> {
        let mut auth_answered = false;
        while let Some(event) = events.next().await {
            if let Some(paused) = event.read::<fetch::RequestPausedEvent>() {
                browser
                    .send(
                        Some(session),
                        &fetch::ContinueRequestParams {
                            request_id: paused.request_id,
                            url: None,
                            method: None,
                            post_data: None,
                            headers: None,
                            intercept_response: None,
                        },
                        opening,
                    )
                    .await?;
            } else if let Some(required) = event.read::<fetch::AuthRequiredEvent>() {
                browser
                    .send(
                        Some(session),
                        &fetch::ContinueWithAuthParams {
                            request_id: required.request_id,
                            auth_challenge_response: fetch::AuthChallengeResponse {
                                response: fetch::AuthChallengeResponseResponse::ProvideCredentials,
                                username: Some(username.to_owned()),
                                password: Some(password.to_owned()),
                            },
                        },
                        opening,
                    )
                    .await?;
                auth_answered = true;
            } else if auth_answered
                && (event.read::<page::LoadEventFiredEvent>().is_some()
                    || event.read::<page::FrameStoppedLoadingEvent>().is_some())
            {
                return Ok(());
            }
        }
        Err(CallError::protocol(
            goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
            "relay auth priming event stream ended before authentication completed",
        ))
    }

    /// The credentials the engine answers the browser's proxy's 407 with:
    /// the egress relay's own when the Session has one, which sends the
    /// upstream proxy's itself, else its proxy's, if it has any.
    pub(crate) fn proxy_credentials(&self) -> Option<(&str, &str)> {
        if let Some(relay) = self.relay() {
            let endpoint = relay.endpoint();
            return Some((endpoint.username, endpoint.password));
        }
        self.proxy()?.credentials().map(|(username, password)| {
            (
                username,
                password.map_or("", |password| {
                    secrecy::ExposeSecret::expose_secret(password)
                }),
            )
        })
    }

    /// The page carrying `value`, its Run reading time from `clock`: its
    /// commands from now on ask its lease check first, and its navigations'
    /// deadlines leave out its waits for its gate's permits and for its
    /// Session's proxy's.
    pub(crate) fn with_value(self, value: PageValue, clock: Clock) -> Self {
        self.carrying(RequestValue::new(value), clock)
    }

    /// The page carrying `carried`, another page's value, which it follows
    /// as that page's request part is replaced; its Run reads time from
    /// `clock`, as [`Self::with_value`] says.
    pub(crate) fn carrying(mut self, carried: RequestValue, clock: Clock) -> Self {
        self.browser = self.browser.with_request(carried.clone());
        // Whether or not the value now has a gate: a later request part's
        // value, which every handle follows, may have one.
        let shared = Arc::make_mut(&mut self.shared);
        shared.waits = Some(PermitWaits::new(clock));
        shared.value = carried;
        self
    }

    /// Attaches the Run's [`goodfetch_engine::runs::Progress`] to this page's
    /// waits so active Human pauses suspend enclosing navigation and request
    /// deadlines (ADRs 0080 and 0092).
    pub(crate) fn with_progress(
        mut self,
        progress: goodfetch_engine::runs::Progress,
        clock: Clock,
    ) -> Self {
        Arc::make_mut(&mut self.shared).waits =
            Some(PermitWaits::with_progress(clock, Some(progress)));
        self
    }

    /// Shares `other`'s [`PermitWaits`] so permit waits on a hidden verification
    /// page also suspend the originating page's navigation deadline (ADR 0093,
    /// #4914).
    pub(crate) fn share_waits_of(&mut self, other: &Self) {
        if let Some(waits) = &other.waits {
            Arc::make_mut(&mut self.shared).waits = Some(Arc::clone(waits));
        }
    }

    /// Refuses an operation whose page value's lease has ended, before any
    /// further command leaves for it (ADR 0087, #4914).
    pub(crate) fn check_lease(&self, method: &str) -> Result<(), CallError> {
        match self.value().lease() {
            Some(lease) => lease.check().map_err(|ended| lease.withheld(ended, method)),
            None => Ok(()),
        }
    }

    /// What the page carries for Foxhound for the request it serves now.
    pub(crate) fn value(&self) -> Arc<PageValue> {
        self.value.now()
    }

    /// Replaces its value with `value`, its next request's, as its request
    /// part is replaced (ADR 0146): every handle of the page carries it,
    /// its commands from now on asking `value`'s lease check. Its permit
    /// waits stay the page's.
    pub(crate) fn replace_value(&self, value: PageValue) {
        self.value.0.send_replace(Arc::new(value));
    }

    /// The page reading its documents through `reader`, when one is
    /// registered.
    pub(crate) fn with_reader(self, reader: Option<page_value::Reader>) -> Self {
        self.reader.send_replace(reader);
        self
    }

    /// Replaces the document reader registered on the page (shared across all
    /// driver clones, including interception's reader task, ADR 0143).
    pub(crate) fn replace_reader(&self, reader: Option<page_value::Reader>) {
        self.reader.send_replace(reader);
    }

    /// The document reader registered on the page, if any.
    pub(crate) fn reader(&self) -> Option<page_value::Reader> {
        self.reader.borrow().clone()
    }

    /// Whether the page's target or its browser connection has already ended.
    pub(crate) fn is_lost(&self) -> bool {
        self.browser.connection.is_closed() || self.page_reader.is_ended()
    }

    /// Asks the page's navigation gate to admit `navigation`, answering its
    /// permit; none from a page with no gate, which admits everything. The
    /// wait counts against no deadline of the page, and the page's lease
    /// check holds the lease through it (ADR 0093).
    ///
    /// # Errors
    ///
    /// The gate's refusal.
    pub(crate) async fn admit(
        &self,
        navigation: &page_value::Navigation,
    ) -> Result<Option<page_value::Permit>, page_value::Refusal> {
        let value = self.value();
        let Some(gate) = value.gate() else {
            return Ok(None);
        };
        let waiting = self.waits.as_ref().map(PermitWaits::begin);
        let holding = value
            .lease()
            .map(|lease| lease.permit_wait(&navigation.url));
        let admitted = gate.admit(navigation).await;
        drop((holding, waiting));
        admitted.map(Some)
    }

    /// Tells the page's navigation gate that a request to `url` it
    /// admitted left the browser ([`page_value::NavigationGate::sending`]);
    /// nothing on a page with no gate.
    pub(crate) async fn sent(&self, url: &str) {
        if let Some(gate) = self.value().gate() {
            gate.sending(url).await;
        }
    }

    /// Tells the page's navigation gate that a request to `url` it
    /// admitted answered `latency` after it was sent
    /// ([`page_value::NavigationGate::answered`]); nothing on a page with no
    /// gate.
    pub(crate) async fn answered(&self, url: &str, latency: Duration) {
        if let Some(gate) = self.value().gate() {
            gate.answered(url, latency).await;
        }
    }

    /// The Run's clock attached to this page when carrying a value.
    pub(crate) fn clock(&self) -> Option<Clock> {
        self.waits.as_ref().map(|waits| waits.clock())
    }

    /// The page's injected clock (the Run's clock when carrying a value, or
    /// its browser's injected clock otherwise).
    pub(crate) fn run_clock(&self) -> Clock {
        self.waits
            .as_ref()
            .map_or_else(|| self.browser.clock, |waits| waits.clock())
    }

    /// Checks this page's per-page closed author shadow-root cache for
    /// `(target, context)`, registering child `target` with [`PageReader`] first
    /// so DOM/frame/detach events invalidate entries immediately.
    pub(crate) fn check_closed_shadow(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        mode: SyncMode,
    ) -> ClosedShadowDecision {
        if let Some(session) = target {
            self.page_reader.watch_session(session);
        }
        let key = ClosedShadowKey {
            session: target.map_or_else(|| self.session.0.clone(), |s| s.0.clone()),
            context,
        };
        self.page_reader
            .closed_shadow()
            .check(&key, mode, self.run_clock().now())
    }

    /// Records the registered `(host_backend_id, root_backend_id)` pairs into
    /// this page's closed author shadow-root cache unless invalidated in flight.
    pub(crate) fn record_closed_shadow(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        pairs: std::collections::BTreeSet<(i64, i64)>,
        resync: &ClosedShadowResync,
    ) {
        let key = ClosedShadowKey {
            session: target.map_or_else(|| self.session.0.clone(), |s| s.0.clone()),
            context,
        };
        self.page_reader
            .closed_shadow()
            .record(key, pairs, resync, self.run_clock().now());
    }

    /// A mandatory Permit for one hop of a navigation through its Session's
    /// proxy, once the proxy's limits admit it (ADRs 0053 and 0088); `Ok(None)`
    /// only on a page without a proxy, and for a hop to `url` that
    /// `proxy.bypass` sends around the proxy. The wait counts against no
    /// deadline of the page, and its lease check holds the lease through it.
    ///
    /// # Errors
    ///
    /// `run_state_unavailable` ("withheld unsent") when the proxy Politeness
    /// store failed to open or cannot grant a Permit, or cancellation if the
    /// Session or Run ended while waiting.
    pub(crate) async fn proxy_permit(&self, url: &str) -> Result<Option<ProxyPermit>, CallError> {
        let Some(proxy) = self
            .egress
            .proxy
            .as_deref()
            .filter(|proxy| !proxy.bypasses(url))
        else {
            return Ok(None);
        };
        let waiting = self.waits.as_ref().map(PermitWaits::begin);
        let holding = self.value().lease().map(|lease| lease.permit_wait(url));
        let permit = proxy.permit().await;
        drop((holding, waiting));
        permit.map(Some)
    }

    /// Whether a navigation call waits on the page now.
    pub(crate) fn navigation_waits(&self) -> bool {
        self.navigating.borrow().count > 0
    }

    /// Watches the originating navigation on this page for cancellation,
    /// timeout, or superseding navigation (#4914).
    pub(crate) fn watch_navigation(&self) -> NavigationGuard {
        let mut navigating = self.navigating.subscribe();
        let mut started = self.started.subscribe();
        let captured = navigating.borrow_and_update().stack.last().cloned();
        let started_at = *started.borrow_and_update();
        NavigationGuard {
            captured,
            started_at,
            navigating,
            started,
        }
    }

    /// Remaining deadline of the navigation captured by `nav` (or `None` when
    /// that call explicitly set `timeout: null`), falling back to the Run's
    /// default `timeout.navigation` only when `nav` originated outside a
    /// waiting navigation call (#4914).
    pub(crate) fn remaining_navigation_deadline(
        &self,
        nav: &NavigationGuard,
    ) -> Option<RemainingDeadline> {
        let Some((_, active)) = nav.captured.as_ref() else {
            return Some(RemainingDeadline {
                deadline: self.browser.deadlines.navigation.clone(),
                spent: self.spent,
            });
        };
        let deadline = active.deadline.as_ref()?.clone();
        let total_elapsed = self
            .run_clock()
            .now()
            .saturating_duration_since(active.started_at);
        let excluded_now = self
            .waits
            .as_ref()
            .map_or(Duration::ZERO, |waits| waits.excluded_elapsed());
        let excluded_delta = excluded_now.saturating_sub(active.excluded_at_start);
        let active_elapsed = total_elapsed.saturating_sub(excluded_delta);
        Some(RemainingDeadline {
            deadline,
            spent: active.prior_spent.saturating_add(active_elapsed),
        })
    }

    /// The Run's default `timeout.navigation` deadline for this page.
    pub(crate) fn default_navigation_deadline(&self) -> &Deadline {
        &self.browser.deadlines.navigation
    }

    /// Suspends the page's navigation deadline and holds its crawl-handler
    /// lease while an operation excluded from `timeout.navigation` and
    /// `timeout.handler` (such as the Challenge ladder, ADRs 0080 and 0093)
    /// runs. Both resume when the returned guard drops.
    pub(crate) fn begin_excluded_wait(&self, url: &str) -> ExcludedWait {
        ExcludedWait {
            _permit: self.waits.as_ref().map(PermitWaits::begin),
            _lease: self.value().lease().map(|lease| lease.permit_wait(url)),
        }
    }

    /// This page's driver for a call that spent `spent` of its own deadline
    /// before its work began, waiting for the page's `Runtime` (ADR 0019),
    /// which its navigation deadlines count.
    pub(crate) fn having_spent(&self, spent: Duration) -> Cow<'_, Self> {
        if spent.is_zero() {
            return Cow::Borrowed(self);
        }
        let mut page = self.clone();
        page.spent = spent;
        Cow::Owned(page)
    }

    /// The page's action deadline, its Run's `timeout.action`.
    pub(crate) fn action_deadline(&self) -> &Deadline {
        &self.browser.deadlines.action
    }

    /// Runs `future` within the page's navigation deadline, its Run's
    /// `timeout.navigation`, the page's waits for its gate's and its
    /// proxy's permits not counted.
    ///
    /// # Errors
    ///
    /// `deadline_exceeded` naming `timeout.navigation` and `waited_for`
    /// once the deadline passed first; it counts as elapsed the time the
    /// deadline counted, its permit waits left out (ADRs 0080 and 0093).
    pub(crate) async fn within_navigation_deadline<F: Future>(
        &self,
        waited_for: WaitedFor,
        future: F,
    ) -> Result<F::Output, CallError> {
        Box::pin(self.within(Some(&self.browser.deadlines.navigation), waited_for, future)).await
    }

    /// The deadline of a navigation whose call's own `timeout` is
    /// `timeout`: its Run's `timeout.navigation` when absent
    /// ([`Deadline::of_call`]).
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a `timeout` of 0, naming `timeout.navigation`
    /// at the run layer from the call's argument.
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080): absent, `null` or a duration"
    )]
    pub(crate) fn navigation_deadline(
        &self,
        timeout: Option<Option<u64>>,
    ) -> Result<Option<Deadline>, CallError> {
        Deadline::of_call(
            &self.browser.deadlines.navigation,
            &TIMEOUT_NAVIGATION,
            timeout,
        )
    }

    /// Runs `future` within `deadline`, the page's waits for its gate's and
    /// its proxy's permits not counted; with no deadline, until it ends.
    ///
    /// # Errors
    ///
    /// `deadline_exceeded` naming the deadline's setting and `waited_for`
    /// once the deadline passed first; it counts as elapsed the time the
    /// deadline counted, its permit waits left out (ADRs 0080 and 0093).
    pub(crate) async fn within<F: Future>(
        &self,
        deadline: Option<&Deadline>,
        waited_for: WaitedFor,
        future: F,
    ) -> Result<F::Output, CallError> {
        let Some(deadline) = deadline else {
            return Ok(future.await);
        };
        let limit = deadline.duration();
        let left = limit.saturating_sub(self.spent);
        let done = match &self.waits {
            Some(waits) => waits.within(left, future).await.ok(),
            None if left.is_zero() => None,
            None => tokio::time::timeout(left, future).await.ok(),
        };
        done.ok_or_else(|| deadline.exceeded(waited_for, limit))
    }

    /// Closes the page's target, as the engine closes a page of its own
    /// once it is done with it; a target gone already has nothing to close.
    pub(crate) async fn close(&self) {
        if let Err(failure) = self
            .browser
            .send_unleased(
                None,
                &target::CloseTargetParams {
                    target_id: self.frame.clone(),
                },
            )
            .await
        {
            tracing::debug!(%failure, "the engine's page was gone already");
        }
        self.browser.state.hidden.closed(&self.context, &self.frame);
    }

    /// Asks the page to close as a person closing its tab does: its
    /// `beforeunload` handlers run first, and it closes once they let it.
    ///
    /// # Errors
    ///
    /// The code of `operation` when the page cannot be asked.
    pub(crate) async fn close_running_before_unload(
        &self,
        operation: &'static str,
    ) -> Result<(), CallError> {
        self.browser
            .send(
                Some(&self.session),
                &page::CloseParams {},
                &Call::Action { operation },
            )
            .await
            .map(drop)
    }

    /// Navigates the page to `about:blank` during release (`spare_page: blank`,
    /// ADR 0143), sending `Page.navigate` unleased so a released attempt's
    /// ended lease does not withhold it.
    pub(crate) async fn navigate_blank(&self) -> Result<(), Failure> {
        self.browser
            .send_unleased(
                Some(&self.session),
                &page::NavigateParams {
                    url: "about:blank".to_owned(),
                    referrer: None,
                    transition_type: None,
                    frame_id: None,
                    referrer_policy: None,
                },
            )
            .await
            .map(drop)
    }

    /// The events of the page's target, from when this answers, which its
    /// page's reader hands on.
    pub(crate) fn events(&self) -> Subscription {
        self.page_reader.events_on(&self.session)
    }

    /// Its page's reader's task, which hands each event on to the page's
    /// parts and, given `origins`, watches the origins its documents show:
    /// spawned once, where the page is taken in. A later call's ends at
    /// once.
    pub(crate) fn reading(&self, origins: Option<&Origins>) -> impl Future<Output = ()> + use<> {
        self.page_reader
            .reading(origins.cloned().map(Origins::watcher))
    }

    /// Sends `params` on the page's target as one of the commands that open the page: a failure raises
    /// `browser_launch_failed` or `page_crashed`.
    pub(crate) async fn opening_command<C: Command>(
        &self,
        params: &C,
    ) -> Result<C::Returns, CallError> {
        let result = self
            .browser
            .send(Some(&self.session), params, &self.browser.opening())
            .await;
        if result.is_ok() && C::METHOD == fetch::EnableParams::METHOD {
            self.browser.handoff_pre_adopt_fetch(&self.session);
        }
        result
    }

    /// Queues `params` on the page's target in strict wire order as one of the
    /// commands that open the page without waiting for its reply, so
    /// back-to-back opening commands pipeline in order even under queue
    /// backpressure (#4054).
    pub(crate) async fn start_opening_command<C>(
        &self,
        params: &C,
    ) -> Result<Started<C::Returns>, CallError>
    where
        C: Command,
        C::Returns: Send + 'static,
    {
        self.browser
            .start(Some(&self.session), params, &self.browser.opening())
            .await
    }

    /// Awaits a pipelined opening command started with
    /// [`Self::start_opening_command`], retrying on [`Refusal::PageNotActive`]
    /// (#2328) and returning `(returned, retried)`.
    pub(crate) async fn finish_opening_command<C>(
        &self,
        started: Started<C::Returns>,
        params: &C,
    ) -> Result<(C::Returns, bool), CallError>
    where
        C: Command,
    {
        self.browser
            .finish(
                Some(&self.session),
                params,
                started,
                &self.browser.opening(),
            )
            .await
    }

    /// Sends `commands` on the page's target as one burst, which goes out
    /// whole or not at all, within the deadline of `call`, recorded in the
    /// Run trace; a failure raises the code of `call`: the CDP module's
    /// primitives' commands.
    pub(crate) async fn burst<C: Command>(
        &self,
        commands: &[C],
        call: &Call,
    ) -> Result<(), CallError> {
        self.browser
            .burst(Some(&self.session), commands, call)
            .await
    }

    /// Sends `params` on the page's target within the deadline of `call`,
    /// recorded in the Run trace; a failure raises the code of `call`.
    pub(crate) async fn command_for<C: Command>(
        &self,
        params: &C,
        call: &Call,
    ) -> Result<C::Returns, CallError> {
        self.browser.send(Some(&self.session), params, call).await
    }

    /// Queues `params` on the page's target without waiting for a reply, for
    /// cancel-safe drop cleanup (releasing a held button or key mid-dwell).
    pub(crate) fn send_best_effort<C: Command>(&self, params: &C) -> bool {
        self.browser.send_best_effort(Some(&self.session), params)
    }

    /// Queues a zero-argument `Runtime.callFunctionOn` on `object_id` on
    /// `session` (or the page's own target when `None`) without waiting for a
    /// reply, for cancel-safe / post-settlement best-effort cleanup (#4783).
    pub(crate) fn call_handle_no_args_best_effort(
        &self,
        session: Option<&TargetSession>,
        object_id: &str,
        function: &str,
    ) -> bool {
        let cmd =
            world::call_handle_no_args_typed::<serde::de::IgnoredAny>(object_id, function, false);
        self.browser
            .send_best_effort(Some(session.unwrap_or(&self.session)), &cmd)
    }

    /// Queues `Runtime.callFunctionOn` in `context` on `session` without
    /// waiting for a reply, for best-effort cleanup on a child frame (#4783).
    pub(crate) fn call_in_best_effort(
        &self,
        session: &TargetSession,
        context: runtime::ExecutionContextId,
        function: &str,
    ) -> bool {
        let cmd = world::call_typed::<_, serde::de::IgnoredAny>(function, &(), context);
        self.browser.send_best_effort(Some(session), &cmd)
    }

    /// Sets a browser cookie on this page's Session via CDP `Network.setCookie`,
    /// used by Hook `page.set_cookie` callbacks (ADR 0088, issue 954).
    ///
    /// # Errors
    ///
    /// Returns the CDP failure translated for `operation`.
    pub(crate) async fn set_cookie(
        &self,
        name: String,
        value: String,
        url: Option<String>,
        domain: Option<String>,
        path: Option<String>,
        operation: &'static str,
    ) -> Result<(), CallError> {
        let call = crate::errors::Call::Action { operation };
        let params = network::SetCookieParams {
            name,
            value,
            url,
            domain,
            path,
            secure: None,
            http_only: None,
            same_site: None,
            expires: None,
            priority: None,
            source_scheme: None,
            source_port: None,
            partition_key: None,
        };
        let _ = self.command_for(&params, &call).await?;
        Ok(())
    }

    /// Sends `params` on the page's target, recorded in the Run trace,
    /// answering the failure itself: the interception's commands, whose
    /// request may be gone.
    pub(crate) async fn command<C: Command>(&self, params: &C) -> Result<C::Returns, Failure> {
        let result = self.browser.try_send(Some(&self.session), params).await;
        if result.is_ok() && C::METHOD == fetch::EnableParams::METHOD {
            self.browser.handoff_pre_adopt_fetch(&self.session);
        }
        result
    }

    /// Sends `params` on the page's target without checking the page's
    /// in-memory lease, for local-only browser cleanup (such as failing a
    /// paused `Fetch.requestPaused` request with `Fetch.failRequest` after
    /// lease end so no paused request stalls in Chromium and zero bytes reach
    /// the network, upholding #761 / ADR 0089).
    pub(crate) async fn command_unleased<C: Command>(
        &self,
        params: &C,
    ) -> Result<C::Returns, Failure> {
        self.browser
            .send_unleased(Some(&self.session), params)
            .await
    }

    /// The cookies of the page's browser context, as the browser holds them
    /// now, asked of the browser: a shared or service worker's target
    /// answers no `Network.getCookies`.
    pub(crate) async fn context_cookies(&self) -> Result<Vec<network::Cookie>, Failure> {
        self.browser
            .try_send(
                None,
                &storage::GetCookiesParams {
                    browser_context_id: Some(self.context.clone()),
                },
            )
            .await
            .map(|found| found.cookies)
    }

    /// The Error code `failure` raises from `call`, naming how the browser
    /// ended when it was lost.
    pub(crate) async fn raised(&self, call: &Call, failure: &Failure) -> CallError {
        self.browser.failed(call, failure).await
    }

    /// This page's driver with each command it sends counted on `row` as
    /// well, as a guarded action's attempt counts its commands by its kind
    /// and a guard's check its own (ADR 0140's C3).
    pub(crate) fn counting(&self, row: Row) -> Self {
        let mut page = self.clone();
        page.browser = page.browser.with_counting(row);
        page
    }

    /// The Counted work of the page's Run.
    pub(crate) fn work(&self) -> &CountedWork {
        &self.browser.work
    }

    /// Whether this page runs on an engine-managed local CDP WebSocket server
    /// (Lightpanda, issue 1653) rather than Chromium.
    pub(crate) fn is_local_cdp(&self) -> bool {
        self.browser.local_cdp
    }

    /// Marks the start of a navigation the engine sends on the page, and
    /// answers whether the engine started another after it since: a
    /// navigation the browser cancelled for that one is superseded.
    pub(crate) fn navigation_started(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let mut generation = 0;
        self.started.send_modify(|started| {
            *started += 1;
            generation = *started;
        });
        let started = Arc::clone(&self.started);
        move || *started.borrow() > generation
    }

    /// Marks that an engine navigation actually started a cross-document load
    /// in the browser (never called for `#hash`, `javascript:`, or refused
    /// `page.goto`), so `settle_gesture` only flags `superseded_before_start`
    /// on a real superseding cross-document navigation (#4783).
    pub(crate) fn cross_document_navigation_started(&self) {
        self.cross_document_started.send_modify(|started| {
            *started += 1;
        });
    }

    /// A navigation call waiting on the page from now until it is dropped:
    /// a request the navigation gate refuses meanwhile raises from it, and
    /// sub-operations inherit its remaining `deadline` (#4914).
    pub(crate) fn navigation_waiting(&self, deadline: Option<&Deadline>) -> NavigationCall<'_> {
        let active = ActiveNavigation {
            deadline: deadline.cloned(),
            started_at: self.run_clock().now(),
            prior_spent: self.spent,
            excluded_at_start: self
                .waits
                .as_ref()
                .map_or(Duration::ZERO, |waits| waits.excluded_elapsed()),
        };
        NavigationCall::start(&self.navigating, active)
    }

    /// Runs `command`, a command the page's target answers, and answers
    /// once every event the browser sent before that answer is handed on.
    pub(crate) async fn after_events<T>(&self, command: impl Future<Output = T>) -> T {
        self.page_reader.after_events(command).await
    }

    /// The isolated worlds registry shared across this page and its
    /// out-of-process frames, scoped to this driver's target session.
    pub(crate) fn worlds(&self) -> &PageWorlds {
        self.child_worlds
            .as_ref()
            .unwrap_or_else(|| self.page_reader.worlds())
    }

    /// The driver of the page's child target on `session`: its commands go
    /// there, and it shares everything else with the page's, so its page's
    /// main frame is never one of its own frames.
    pub(crate) fn on_child(&self, session: TargetSession) -> Self {
        self.page_reader.watch_session(&session);
        let child_worlds = Some(self.page_reader.worlds().for_session(session.0.clone()));
        Self {
            session,
            child_worlds,
            ..self.clone()
        }
    }

    /// Opens a per-loan target correlation scope so only tabs created by this
    /// Lent page via [`Self::create_lent_target`] are taken under the Session's
    /// `Fetch` interception and `NavigationGate` before running (ADR 0056,
    /// ADR 0089).
    pub(crate) fn begin_lent_targets(&self) -> LentTargetsGuard {
        let handler = self.popup_handler.lock().clone();
        self.browser
            .state
            .popups
            .begin_lent(&self.context, TargetId(self.frame.clone()), handler)
    }

    /// Sends a library-initiated `Target.createTarget` on a Lent page and
    /// correlates the returned `targetId` with `Popups` so only this loan's
    /// created tab enters the Session's `Fetch` interception and
    /// `NavigationGate`, leaving concurrent tabs opened by other owners in a
    /// Borrowed browser's default context untouched (ADR 0056, ADR 0089).
    ///
    /// Whenever `!self.is_local_cdp()`, unconditionally awaits adoption
    /// (`handle_popup_attach` installing `Fetch`/`NavigationGate` on the new
    /// target) before returning `Ok(CreatedLentTarget)` — including for
    /// `"about:blank"` or `{}` creations — so an immediate
    /// `Target.attachToTarget` + `Runtime.evaluate("fetch(...)")` cannot
    /// outrace interception (ADR 0089 D3). Stores the queued `Target.createTarget`
    /// reply and [`popups::LentCreateGuard`] synchronously into `pending_slot`
    /// right after [`Browser::start_raw`] queues the RPC so a cancellation or
    /// lease cut before the reply or mid-adoption still learns the exact
    /// `targetId`, closes parked attaches via `CloseLentTab`, and closes the
    /// tab during teardown without touching other owners' tabs. Any non-blank
    /// initial URL is navigated separately via
    /// [`Self::start_lent_target_navigate`] so slow Politeness permit waits
    /// never head-of-line block the Lent WebSocket loop (#775).
    pub(crate) async fn create_and_adopt_lent_target(
        &self,
        scope: &LentTargetsGuard,
        params: serde_json::Value,
        call: &Call,
        pending_slot: &mut Option<PendingLentCreate>,
    ) -> Result<CreatedLentTarget, CallError> {
        let create = scope.begin_create();
        let reply = self
            .browser
            .start_raw(None, "Target.createTarget".to_owned(), params, call)
            .await?;
        *pending_slot = Some(PendingLentCreate {
            create: Some(create),
            reply: Some(reply),
            target_id: None,
            browser: self.browser.clone(),
        });
        let result = pending_slot
            .as_mut()
            .expect("invariant: pending_slot populated above")
            .reply
            .as_mut()
            .expect("invariant: pending_slot reply populated above")
            .await;
        let created_target = result
            .as_ref()
            .ok()
            .and_then(|answer| answer.get("targetId"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let adopted_rx = {
            let pending = pending_slot
                .as_mut()
                .expect("invariant: pending_slot populated above");
            pending.reply = None;
            pending.target_id.clone_from(&created_target);
            pending
                .create
                .take()
                .expect("invariant: pending_slot create guard populated above")
                .finish(created_target.clone())
        };
        let answer = match result {
            Ok(answer) => answer,
            Err(error) => {
                if let Some(pending) = pending_slot.take() {
                    pending.disarm();
                }
                return Err(error);
            }
        };
        let adopted_session = if self.is_local_cdp() {
            None
        } else {
            let adopted = if let Some(rx) = adopted_rx {
                let limit = self.browser.deadlines.command_limit(call);
                tokio::select! {
                    biased;
                    () = self.browser.closing.cancelled() => None,
                    awaited = tokio::time::timeout(limit, rx) => awaited.ok().and_then(Result::ok).flatten(),
                }
            } else {
                None
            };
            let Some(adopted) = adopted else {
                if let Some(target_id) = created_target
                    && self
                        .browser
                        .send_unleased(None, &target::CloseTargetParams { target_id })
                        .await
                        .is_ok_and(|closed| closed.success)
                    && let Some(pending) = pending_slot.take()
                {
                    pending.disarm();
                }
                return Err(CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    "lent target was not adopted before returning to caller",
                ));
            };
            Some(AdoptedLentSession(adopted))
        };
        Ok(CreatedLentTarget {
            answer,
            target_id: created_target,
            adopted_session,
        })
    }

    /// Queues the initial `Page.navigate` for a newly created and adopted Lent
    /// tab on `adopted_session` in submission order (`start_raw_ordered`) under
    /// `Call::Navigation` (`UNBOUNDED` command limit), returning a future that
    /// resolves to `answer` on success or closes `target_id` unleased and
    /// propagates the navigation error on failure (ADR 0089; #775).
    pub(crate) async fn start_lent_target_navigate(
        &self,
        adopted_session: &AdoptedLentSession,
        target_id: Option<String>,
        url: String,
        answer: serde_json::Value,
    ) -> Result<RawCdpReply, CallError> {
        let nav_call = Call::Navigation { url: url.clone() };
        let params = serde_json::json!({ "url": url });
        match self
            .browser
            .start_raw(
                Some(&adopted_session.0),
                "Page.navigate".to_owned(),
                params,
                &nav_call,
            )
            .await
        {
            Ok(reply) => {
                let browser = self.browser.clone();
                Ok(Box::pin(async move {
                    match reply.await {
                        Ok(_) => Ok(answer),
                        Err(error) => {
                            if let Some(target_id) = target_id {
                                let _ = browser
                                    .send_unleased(None, &target::CloseTargetParams { target_id })
                                    .await;
                            }
                            Err(error)
                        }
                    }
                }))
            }
            Err(error) => {
                if let Some(target_id) = target_id {
                    let _ = self
                        .browser
                        .send_unleased(None, &target::CloseTargetParams { target_id })
                        .await;
                }
                Err(error)
            }
        }
    }

    /// Hands the popups of this page's Session in its browser context to
    /// `handler` and remembers `handler` on the page for `LentTab` routing.
    pub(crate) fn follow_popups(&self, handler: OnPopup) {
        *self.popup_handler.lock() = Some(Arc::clone(&handler));
        self.browser
            .state
            .popups
            .follow(&self.context, self.session_key, handler);
    }

    /// The driver of a prepared popup or lent tab target on this page's
    /// browser; its Session's proxy is the one [`Self::with_egress`] gives it.
    pub(crate) fn attach_popup(&self, attached: AttachedTarget) -> Self {
        let (session, context, target_id) = attached.into_parts();
        Self::new(
            self.browser.detached(),
            session,
            SessionEgress::default(),
            context,
            target_id,
            self.session_key,
        )
    }

    /// The browser's ID and weak handle, kept by a Session's interception to
    /// wrap attached workers without retaining evicted or stopped browsers.
    pub(crate) fn worker_browser(&self) -> (BrowserId, WeakBrowser) {
        (self.browser.id(), self.browser.downgrade())
    }

    /// The driver of a service or shared worker attached on `browser`: only
    /// its Session's interception sends commands on it, and no navigation,
    /// gesture or document is its. Its Session's proxy and relay are the ones
    /// [`Self::with_egress`] gives it. Returns `None` if `browser` has been
    /// dropped or does not match `attached`.
    pub(crate) fn service_worker(browser: &WeakBrowser, attached: AttachedTarget) -> Option<Self> {
        let shared = browser.upgrade_shared()?;
        if shared.id != attached.browser_id() {
            return None;
        }
        let (session, context, target_id) = attached.into_parts();
        Some(Self::new(
            Browser::from_shared(shared),
            session,
            SessionEgress::default(),
            context,
            target_id,
            SessionKey(0),
        ))
    }

    /// Its Session's proxy and egress relay, shared.
    pub(crate) fn egress_handle(&self) -> SessionEgress {
        self.egress.clone()
    }

    /// This driver with its Session's `egress`, whose challenges it
    /// answers: a service worker's requests reach the proxy, or the relay,
    /// of the context its pages are in.
    pub(crate) fn with_egress(mut self, egress: SessionEgress) -> Self {
        Arc::make_mut(&mut self.shared).egress = egress;
        self
    }

    /// Chooses, once for the page's browser context, what becomes of the
    /// service workers of its sites (ADR 0121); a later choice for the same
    /// context changes nothing. `block`, or a context that shows another
    /// user agent than the browser's own, turns on the browser's own
    /// interception of workers' scripts first, so their fetch can fail or
    /// send the context's.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses that
    /// interception.
    pub(crate) async fn service_workers(&self, choice: ServiceWorkers) -> Result<(), CallError> {
        let browser = &self.browser;
        if matches!(choice, ServiceWorkers::Block)
            || browser
                .state
                .service_workers
                .shown(browser.identity.as_ref(), Some(&self.context))
                .is_some()
        {
            browser.enable_worker_scripts(&browser.opening()).await?;
        }
        browser
            .state
            .service_workers
            .record_context(&self.context, choice);
        Ok(())
    }

    /// Hands, once for the page's browser context, the shared workers of
    /// its sites to `handler` before they run; a later handler for the same
    /// context changes nothing.
    pub(crate) fn shared_workers(&self, handler: OnWorker) {
        self.browser
            .state
            .service_workers
            .record_shared(&self.context, handler);
    }

    /// Has, once for the page's browser context, each of its service and
    /// shared workers show those of `values` a worker reads before it runs;
    /// later values for the same context change nothing.
    pub(crate) fn emulate_in_context_workers(&self, values: Emulated) {
        self.browser
            .state
            .service_workers
            .record_mask(&self.context, values);
    }

    /// Has the worker this driver drives show those of `values` a worker reads,
    /// its user agent, time zone and core count, from now on, within a deadline
    /// of opening a page.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave some of the values set.
    pub(crate) async fn emulate_worker_opening(&self, values: &Emulated) -> Result<(), CallError> {
        self.browser
            .emulate_worker_opening(&self.session, values)
            .await
    }
}

/// Whether `events`, which ended, ended because the browser detached its
/// target, rather than with the connection: the commands in flight on that
/// target failed with it before it ended, so their answers say what ended
/// the call.
pub(crate) fn detached(events: &mut Subscription) -> bool {
    events.ended() == Some(SubscriptionEnd::Detached)
}

#[cfg(test)]
mod lent_tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_cdp::SessionId as TargetSession;
    use goodfetch_cdp::generated::{fetch, target};
    use goodfetch_test_support::runtime;
    use serde_json::{Value, json};
    use tokio::sync::Notify;

    use super::popups::SessionKey;
    use super::{AttachedTarget, Browser, OnPopup, PageDriver, PopupHandler, replay};
    use crate::cdp::TargetId;
    use crate::errors::Call;
    use crate::sync::{AtomicBool, Ordering};

    fn browser_answer(cmd: &Value, result: &Value) -> Value {
        json!({ "id": cmd["id"], "result": result })
    }

    fn session_answer(cmd: &Value, result: &Value) -> Value {
        json!({ "id": cmd["id"], "sessionId": cmd["sessionId"], "result": result })
    }

    fn session_error(cmd: &Value, message: &str) -> Value {
        json!({
            "id": cmd["id"],
            "sessionId": cmd["sessionId"],
            "error": { "code": -32000, "message": message },
        })
    }

    fn noopener_attached_event(target_id: &str, session_id: &str) -> target::AttachedToTargetEvent {
        target::AttachedToTargetEvent {
            session_id: session_id.to_owned(),
            target_info: target::TargetInfo {
                target_id: target_id.to_owned(),
                r#type: "page".to_owned(),
                title: String::new(),
                url: "about:blank".to_owned(),
                attached: true,
                opener_id: Some(replay::FRAME.to_owned()),
                can_access_opener: false,
                opener_frame_id: None,
                parent_frame_id: None,
                parent_id: None,
                browser_context_id: Some("context".to_owned()),
                subtype: None,
                embedder_data: None,
            },
            waiting_for_debugger: true,
        }
    }

    struct TestPopupHandler {
        opener_page: PageDriver,
        enable_real_fetch: bool,
        take_in_result: bool,
        hold_before_fetch: Option<Arc<Notify>>,
        entered_take_in: Arc<Notify>,
        fetch_enabled: Arc<AtomicBool>,
    }

    impl PopupHandler for TestPopupHandler {
        fn holds(&self, opener: TargetId) -> Pin<Box<dyn Future<Output = bool> + Send>> {
            let matches = opener.0 == replay::FRAME;
            Box::pin(async move { matches })
        }

        fn take_in(
            &self,
            target: AttachedTarget,
            _opener: TargetId,
        ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
            let page = self.opener_page.attach_popup(target);
            let enable_real_fetch = self.enable_real_fetch;
            let take_in_result = self.take_in_result;
            let hold_before_fetch = self.hold_before_fetch.clone();
            let entered_take_in = Arc::clone(&self.entered_take_in);
            let fetch_enabled = Arc::clone(&self.fetch_enabled);
            Box::pin(async move {
                entered_take_in.notify_one();
                if let Some(gate) = hold_before_fetch {
                    gate.notified().await;
                }
                if enable_real_fetch {
                    let params = fetch::EnableParams {
                        patterns: Some(vec![fetch::RequestPattern {
                            url_pattern: Some("*".to_owned()),
                            resource_type: None,
                            request_stage: Some(fetch::RequestStage::Request),
                        }]),
                        handle_auth_requests: None,
                    };
                    if page.opening_command(&params).await.is_ok() {
                        fetch_enabled.store(true, Ordering::Release);
                    }
                }
                take_in_result
            })
        }

        fn take_in_lent(
            &self,
            _target: AttachedTarget,
            _lent_page: TargetId,
        ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
            let ok = self.take_in_result;
            Box::pin(async move { ok })
        }
    }

    fn run_rejected_about_blank_create_target(
        target_id: &str,
        session_id: &str,
        close_success: bool,
    ) -> (
        Result<super::CreatedLentTarget, super::CallError>,
        Option<String>,
        Vec<serde_json::Value>,
    ) {
        runtime().block_on(async {
            let ((connection, driver), mut played) = replay::connected();
            let page = PageDriver::played(connection);
            let scope = page.begin_lent_targets();
            let browser = page.browser.clone();
            let call = Call::Action {
                operation: "page.lend",
            };

            let (_, (res, remaining_target), commands) = tokio::join!(
                driver.run(),
                async {
                    let mut pending_slot = None;
                    let res = page
                        .create_and_adopt_lent_target(
                            &scope,
                            json!({ "url": "about:blank" }),
                            &call,
                            &mut pending_slot,
                        )
                        .await;
                    let remaining_target = pending_slot
                        .as_mut()
                        .and_then(super::PendingLentCreate::take_settled_target_id);
                    drop(scope);
                    drop(page);
                    (res, remaining_target)
                },
                async {
                    let create_cmd = played.command().await;
                    assert_eq!(create_cmd["method"], json!("Target.createTarget"));
                    played
                        .send(&[browser_answer(
                            &create_cmd,
                            &json!({ "targetId": target_id }),
                        )])
                        .await;

                    // Simulate handle_popup_attach rejecting adoption after Target.createTarget returned.
                    let info = target::TargetInfo {
                        target_id: target_id.to_owned(),
                        r#type: "page".to_owned(),
                        title: String::new(),
                        url: "about:blank".to_owned(),
                        attached: true,
                        opener_id: None,
                        can_access_opener: false,
                        opener_frame_id: None,
                        parent_frame_id: None,
                        parent_id: None,
                        browser_context_id: Some("context".to_owned()),
                        subtype: None,
                        embedder_data: None,
                    };
                    // Resolve attach and send None (adoption rejected).
                    let disp = tokio::time::timeout(
                        Duration::from_secs(2),
                        browser.state.popups.resolve_attach(
                            &info,
                            &TargetSession(session_id.to_owned()),
                            true,
                        ),
                    )
                    .await
                    .expect("resolve_attach completes");
                    if let super::popups::AttachDisposition::LentTab { adopted, .. } = disp {
                        let _ = adopted.send(None);
                    }

                    // Because adoption failed, create_and_adopt_lent_target must close target_id before returning Err.
                    let close_cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                        .await
                        .expect("create_and_adopt_lent_target must close rejected blank target");
                    played
                        .send(&[browser_answer(
                            &close_cmd,
                            &json!({ "success": close_success }),
                        )])
                        .await;
                    drop(played);
                    vec![create_cmd, close_cmd]
                }
            );
            (res, remaining_target, commands)
        })
    }

    /// `create_and_adopt_lent_target` with `about:blank` must wait for
    /// `adopted_rx` before returning `Ok`, and on adoption rejection (`None`)
    /// must close `created_target`, clear `created_slot`, and return `Err`.
    #[test]
    fn create_lent_target_about_blank_awaits_adoption_and_closes_on_rejection() {
        let (res, remaining_target, commands) =
            run_rejected_about_blank_create_target("T-BLANK", "S-BLANK", true);

        assert!(
            res.is_err(),
            "about:blank create_and_adopt_lent_target must fail closed when adoption is rejected"
        );
        assert_eq!(
            remaining_target, None,
            "pending_slot must clear once rejected target closed cleanly"
        );
        assert_eq!(commands[1]["method"], json!("Target.closeTarget"));
        assert_eq!(commands[1]["params"]["targetId"], json!("T-BLANK"));
    }

    /// When adoption rejection rollback sends `Target.closeTarget` and the
    /// browser answers `{ "success": false }`, `create_and_adopt_lent_target`
    /// must keep `pending_slot` armed with the created target ID so teardown or
    /// drop cleanup retries closing it instead of disarming it early (#775).
    #[test]
    fn create_lent_target_keeps_pending_slot_armed_when_rollback_close_returns_false() {
        let (res, remaining_target, commands) =
            run_rejected_about_blank_create_target("T-CLOSE-FALSE", "S-CLOSE-FALSE", false);

        assert!(
            res.is_err(),
            "create_and_adopt_lent_target must fail closed when adoption is rejected"
        );
        assert_eq!(
            remaining_target.as_deref(),
            Some("T-CLOSE-FALSE"),
            "pending_slot must remain armed when Target.closeTarget returns success: false"
        );
        assert_eq!(commands[1]["method"], json!("Target.closeTarget"));
        assert_eq!(commands[1]["params"]["targetId"], json!("T-CLOSE-FALSE"));
    }

    /// Phase 1 (`create_and_adopt_lent_target`) + Phase 2
    /// (`start_lent_target_navigate`) queues `Page.navigate` non-blockingly
    /// via `start_raw_ordered` under `Call::Navigation`, propagates CDP errors
    /// when its future resolves, and closes `created_target` on error.
    #[test]
    fn create_lent_target_propagates_navigate_error_and_closes_target() {
        runtime().block_on(async {
            let ((connection, driver), mut played) = replay::connected();
            let page = PageDriver::played(connection);
            let scope = page.begin_lent_targets();
            let browser = page.browser.clone();
            let call = Call::Action {
                operation: "page.lend",
            };
            // Register a dummy popup handler so `resolve_attach` yields `LentTab`.
            let handler: OnPopup = Arc::new(TestPopupHandler {
                opener_page: page.clone(),
                enable_real_fetch: false,
                take_in_result: true,
                hold_before_fetch: None,
                entered_take_in: Arc::new(Notify::new()),
                fetch_enabled: Arc::new(AtomicBool::new(false)),
            });
            browser
                .state
                .popups
                .follow(&"context".to_owned(), SessionKey(1), handler);

            let (_, (queued_before_reply, res), commands) = tokio::join!(
                driver.run(),
                async {
                    let mut pending_slot = None;
                    let created = page
                        .create_and_adopt_lent_target(
                            &scope,
                            json!({ "url": "about:blank" }),
                            &call,
                            &mut pending_slot,
                        )
                        .await
                        .expect("phase 1 create+adopt succeeds");
                    assert_eq!(created.target_id.as_deref(), Some("T-NAV"));
                    assert_eq!(
                        pending_slot
                            .as_mut()
                            .and_then(super::PendingLentCreate::take_settled_target_id)
                            .as_deref(),
                        Some("T-NAV")
                    );
                    if let Some(pending) = pending_slot.take() {
                        pending.disarm();
                    }
                    let adopted_session = created.adopted_session.expect("adopted session");
                    let reply = page
                        .start_lent_target_navigate(
                            &adopted_session,
                            created.target_id,
                            "http://access.test/corpus/article".to_owned(),
                            created.answer,
                        )
                        .await
                        .expect("phase 2 queues Page.navigate non-blockingly");
                    // `start_lent_target_navigate` returned before Chrome replied to `Page.navigate`.
                    let queued_before_reply = true;
                    let res = reply.await;
                    drop(scope);
                    drop(page);
                    (queued_before_reply, res)
                },
                async {
                    let create_cmd = played.command().await;
                    assert_eq!(create_cmd["method"], json!("Target.createTarget"));
                    played
                        .send(&[browser_answer(&create_cmd, &json!({ "targetId": "T-NAV" }))])
                        .await;

                    let info = target::TargetInfo {
                        target_id: "T-NAV".to_owned(),
                        r#type: "page".to_owned(),
                        title: String::new(),
                        url: "about:blank".to_owned(),
                        attached: true,
                        opener_id: None,
                        can_access_opener: false,
                        opener_frame_id: None,
                        parent_frame_id: None,
                        parent_id: None,
                        browser_context_id: Some("context".to_owned()),
                        subtype: None,
                        embedder_data: None,
                    };
                    let disp = browser
                        .state
                        .popups
                        .resolve_attach(&info, &TargetSession("S-NAV".to_owned()), true)
                        .await;
                    match disp {
                        super::popups::AttachDisposition::LentTab { adopted, .. } => {
                            let _ = adopted.send(Some(TargetSession("S-NAV".to_owned())));
                        }
                        _ => panic!("expected LentTab disposition"),
                    }

                    let nav_cmd = played.command().await;
                    assert_eq!(nav_cmd["method"], json!("Page.navigate"));
                    assert_eq!(nav_cmd["sessionId"], json!("S-NAV"));
                    played
                        .send(&[session_error(&nav_cmd, "Cannot navigate to invalid URL")])
                        .await;

                    // Must close T-NAV after Page.navigate returns Err!
                    let close_cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                        .await
                        .expect(
                            "start_lent_target_navigate must close target when Page.navigate errors",
                        );
                    played
                        .send(&[browser_answer(&close_cmd, &json!({ "success": true }))])
                        .await;
                    drop(played);
                    vec![create_cmd, nav_cmd, close_cmd]
                }
            );

            assert!(queued_before_reply);
            assert!(
                res.is_err(),
                "start_lent_target_navigate must propagate Page.navigate Err, got {res:?}"
            );
            assert_eq!(commands[2]["method"], json!("Target.closeTarget"));
            assert_eq!(commands[2]["params"]["targetId"], json!("T-NAV"));
        });
    }

    /// Structurally proves `Call::Navigation` is exempt from `timeout.action`
    /// (`Deadlines::command_limit` returns `UNBOUNDED` for `Call::Navigation`
    /// while `Call::Action` uses `timeout.action`) with zero real-time sleeps
    /// (ADR 0089; #775).
    #[test]
    fn deadlines_command_limit_exempts_navigation_from_action_timeout() {
        let deadlines = super::Deadlines {
            launch: super::Deadline::of_resolved(None, &super::TIMEOUT_LAUNCH),
            navigation: super::Deadline::of_resolved(None, &super::TIMEOUT_NAVIGATION),
            action: super::Deadline::of_resolved(None, &super::TIMEOUT_ACTION),
            close: super::Deadline::of_resolved(None, &super::TIMEOUT_CLOSE),
        };
        assert_eq!(
            deadlines.command_limit(&Call::Navigation {
                url: "https://site.test/slow".to_owned(),
            }),
            super::UNBOUNDED
        );
        assert_eq!(
            deadlines.command_limit(&Call::Action {
                operation: "page.lend",
            }),
            deadlines.action.duration()
        );
        assert_ne!(deadlines.action.duration(), super::UNBOUNDED);
    }

    /// On a `noopener` popup whose Session installs real `Fetch.enable`,
    /// pre-adopt `Fetch` must stay active across `prepare_page` and into
    /// `handler.take_in` (never calling `Fetch.disable` before handoff),
    /// aborting any `Fetch.requestPaused` arriving during that window.
    #[test]
    fn prepare_noopener_popup_keeps_fetch_until_interception_handoff_with_zero_gap() {
        runtime().block_on(async {
            let ((connection, driver), mut played) = replay::connected();
            let opener_page = PageDriver::played(connection);
            let browser = Browser::from_shared(Arc::clone(&opener_page.browser.shared));
            let hold_before_fetch = Arc::new(Notify::new());
            let entered_take_in = Arc::new(Notify::new());
            let fetch_enabled = Arc::new(AtomicBool::new(false));
            let handler: OnPopup = Arc::new(TestPopupHandler {
                opener_page: opener_page.clone(),
                enable_real_fetch: true,
                take_in_result: true,
                hold_before_fetch: Some(Arc::clone(&hold_before_fetch)),
                entered_take_in: Arc::clone(&entered_take_in),
                fetch_enabled: Arc::clone(&fetch_enabled),
            });
            browser
                .state
                .popups
                .follow(&"context".to_owned(), SessionKey(1), handler);

            let (_, (), methods) = tokio::join!(
                driver.run(),
                async {
                    browser
                        .clone()
                        .handle_popup_attach(noopener_attached_event("P-NOOP", "S-NOOP"))
                        .await;
                    drop(browser);
                    drop(opener_page);
                },
                async {
                    let mut methods = Vec::new();
                    let mut released_take_in = false;
                    let mut sent_late_pause = false;
                    let mut late_pause_aborted = false;
                    loop {
                        let cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                            .await
                            .expect("expected next CDP command");
                        let method = cmd["method"].as_str().unwrap_or("").to_owned();
                        methods.push(method.clone());

                        if method == "Fetch.failRequest"
                            && cmd["params"]["requestId"] == json!("req-late-gap")
                        {
                            late_pause_aborted = true;
                            played.send(&[session_answer(&cmd, &json!({}))]).await;
                            // Now let take_in proceed to install real Fetch.enable.
                            if !released_take_in {
                                released_take_in = true;
                                hold_before_fetch.notify_one();
                            }
                            continue;
                        }

                        played.send(&[session_answer(&cmd, &json!({}))]).await;

                        if method == "Runtime.runIfWaitingForDebugger" {
                            // Emit initial document navigation pause right after unpause.
                            played
                                .send(&[json!({
                                    "method": "Fetch.requestPaused",
                                    "sessionId": "S-NOOP",
                                    "params": {
                                        "requestId": "req-init",
                                        "request": {
                                            "url": "http://access.test/popup",
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "VeryHigh",
                                            "referrerPolicy": "strict-origin-when-cross-origin"
                                        },
                                        "frameId": "P-NOOP",
                                        "resourceType": "Document"
                                    }
                                })])
                                .await;
                        }

                        // Once take_in has started (after prepare_page), inject a late Fetch.requestPaused
                        // BEFORE real Fetch.enable runs: pre-adopt Fetch must still abort it!
                        if !sent_late_pause && method == "Emulation.setDeviceMetricsOverride" {
                            // Wait until handler.take_in has actually been entered (post-prepare_page).
                            tokio::time::timeout(
                                Duration::from_secs(2),
                                entered_take_in.notified(),
                            )
                            .await
                            .expect("handler.take_in must be entered after prepare_page");
                            sent_late_pause = true;
                            played
                                .send(&[json!({
                                    "method": "Fetch.requestPaused",
                                    "sessionId": "S-NOOP",
                                    "params": {
                                        "requestId": "req-late-gap",
                                        "request": {
                                            "url": "http://1.access-policy.test/late-race",
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "High",
                                            "referrerPolicy": "strict-origin-when-cross-origin"
                                        },
                                        "frameId": "P-NOOP",
                                        "resourceType": "Fetch"
                                    }
                                })])
                                .await;
                        }

                        if method == "Page.navigate" {
                            assert_eq!(cmd["params"]["url"], json!("http://access.test/popup"));
                            break;
                        }
                    }
                    assert!(
                        late_pause_aborted,
                        "late Fetch.requestPaused during take_in before real Fetch.enable must be aborted"
                    );
                    drop(played);
                    methods
                }
            );

            assert!(
                fetch_enabled.load(Ordering::Acquire),
                "handler.take_in must have installed real Fetch.enable"
            );
            assert!(
                !methods.iter().any(|m| m == "Fetch.disable"),
                "Fetch.disable must NEVER be called when Session interception takes over Fetch.enable (zero gap): {methods:?}"
            );
        });
    }

    /// On a clean relayed `noopener` popup (`needs_fetch == false`, no real
    /// `Fetch.enable` during `take_in`), `Fetch.disable` must run under
    /// `run_aborting_pre_adopt_fetch` and fail closed on error (closing the
    /// popup target and never replaying `Page.navigate`).
    #[test]
    fn prepare_noopener_popup_fails_closed_when_clean_relayed_fetch_disable_errors() {
        runtime().block_on(async {
            let ((connection, driver), mut played) = replay::connected();
            let opener_page = PageDriver::played(connection);
            let browser = Browser::from_shared(Arc::clone(&opener_page.browser.shared));
            let handler: OnPopup = Arc::new(TestPopupHandler {
                opener_page: opener_page.clone(),
                enable_real_fetch: false,
                take_in_result: true,
                hold_before_fetch: None,
                entered_take_in: Arc::new(Notify::new()),
                fetch_enabled: Arc::new(AtomicBool::new(false)),
            });
            browser
                .state
                .popups
                .follow(&"context".to_owned(), SessionKey(1), handler);

            let (_, (), methods) = tokio::join!(
                driver.run(),
                async {
                    browser
                        .clone()
                        .handle_popup_attach(noopener_attached_event("P-FAIL-DIS", "S-FAIL-DIS"))
                        .await;
                    drop(browser);
                    drop(opener_page);
                },
                async {
                    let mut methods = Vec::new();
                    let mut saw_close = false;
                    let mut paused_during_disable_aborted = false;
                    loop {
                        let Ok(cmd) =
                            tokio::time::timeout(Duration::from_secs(2), played.command()).await
                        else {
                            break;
                        };
                        let method = cmd["method"].as_str().unwrap_or("").to_owned();
                        methods.push(method.clone());

                        if method == "Fetch.disable" {
                            // Emit a Fetch.requestPaused while Fetch.disable is in flight, then fail Fetch.disable.
                            played
                                .send(&[
                                    json!({
                                        "method": "Fetch.requestPaused",
                                        "sessionId": "S-FAIL-DIS",
                                        "params": {
                                            "requestId": "req-during-disable",
                                            "request": {
                                                "url": "http://1.access-policy.test/during-disable",
                                                "method": "GET",
                                                "headers": {},
                                                "initialPriority": "High",
                                                "referrerPolicy": "strict-origin-when-cross-origin"
                                            },
                                            "frameId": "P-FAIL-DIS",
                                            "resourceType": "Fetch"
                                        }
                                    }),
                                    session_error(&cmd, "Fetch.disable failed"),
                                ])
                                .await;
                            continue;
                        }

                        if method == "Fetch.failRequest"
                            && cmd["params"]["requestId"] == json!("req-during-disable")
                        {
                            paused_during_disable_aborted = true;
                            played.send(&[session_answer(&cmd, &json!({}))]).await;
                            continue;
                        }

                        if method == "Target.closeTarget" {
                            assert_eq!(cmd["params"]["targetId"], json!("P-FAIL-DIS"));
                            saw_close = true;
                            played
                                .send(&[browser_answer(&cmd, &json!({ "success": true }))])
                                .await;
                            break;
                        }

                        played.send(&[session_answer(&cmd, &json!({}))]).await;

                        if method == "Runtime.runIfWaitingForDebugger" {
                            played
                                .send(&[json!({
                                    "method": "Fetch.requestPaused",
                                    "sessionId": "S-FAIL-DIS",
                                    "params": {
                                        "requestId": "req-init-2",
                                        "request": {
                                            "url": "http://access.test/popup-2",
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "VeryHigh",
                                            "referrerPolicy": "strict-origin-when-cross-origin"
                                        },
                                        "frameId": "P-FAIL-DIS",
                                        "resourceType": "Document"
                                    }
                                })])
                                .await;
                        }
                    }
                    assert!(
                        paused_during_disable_aborted,
                        "Fetch.requestPaused during Fetch.disable must be aborted: {methods:?}"
                    );
                    assert!(
                        saw_close,
                        "Fetch.disable failure must fail closed and close popup target: {methods:?}"
                    );
                    drop(played);
                    methods
                }
            );

            assert!(
                !methods.iter().any(|m| m == "Page.navigate"),
                "must NOT replay Page.navigate after Fetch.disable error: {methods:?}"
            );
        });
    }

    /// When `handler.take_in` rejects a `noopener` popup (`false`), pre-adopt
    /// `Fetch` must never be disabled before `Target.closeTarget` closes it.
    #[test]
    fn prepare_noopener_popup_never_disables_fetch_before_closing_rejected_popup() {
        runtime().block_on(async {
            let ((connection, driver), mut played) = replay::connected();
            let opener_page = PageDriver::played(connection);
            let browser = Browser::from_shared(Arc::clone(&opener_page.browser.shared));
            let handler: OnPopup = Arc::new(TestPopupHandler {
                opener_page: opener_page.clone(),
                enable_real_fetch: false,
                take_in_result: false,
                hold_before_fetch: None,
                entered_take_in: Arc::new(Notify::new()),
                fetch_enabled: Arc::new(AtomicBool::new(false)),
            });
            browser
                .state
                .popups
                .follow(&"context".to_owned(), SessionKey(1), handler);

            let (_, (), methods) = tokio::join!(
                driver.run(),
                async {
                    browser
                        .clone()
                        .handle_popup_attach(noopener_attached_event("P-REJ", "S-REJ"))
                        .await;
                    drop(browser);
                    drop(opener_page);
                },
                async {
                    let mut methods = Vec::new();
                    loop {
                        let cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                            .await
                            .expect("expected next CDP command");
                        let method = cmd["method"].as_str().unwrap_or("").to_owned();
                        methods.push(method.clone());
                        if method == "Target.closeTarget" {
                            assert_eq!(cmd["params"]["targetId"], json!("P-REJ"));
                            played
                                .send(&[browser_answer(&cmd, &json!({ "success": true }))])
                                .await;
                            break;
                        }
                        played.send(&[session_answer(&cmd, &json!({}))]).await;
                    }
                    drop(played);
                    methods
                }
            );

            assert!(
                !methods.iter().any(|m| m == "Fetch.disable"),
                "Fetch.disable must never run before closing a rejected noopener popup: {methods:?}"
            );
            assert!(
                methods.iter().any(|m| m == "Target.closeTarget"),
                "rejected noopener popup must be closed via Target.closeTarget: {methods:?}"
            );
        });
    }

    fn lent_attached_event(target_id: &str, session_id: &str) -> target::AttachedToTargetEvent {
        target::AttachedToTargetEvent {
            session_id: session_id.to_owned(),
            target_info: target::TargetInfo {
                target_id: target_id.to_owned(),
                r#type: "page".to_owned(),
                title: String::new(),
                url: "about:blank".to_owned(),
                attached: true,
                opener_id: None,
                can_access_opener: false,
                opener_frame_id: None,
                parent_frame_id: None,
                parent_id: None,
                browser_context_id: Some("context".to_owned()),
                subtype: None,
                embedder_data: None,
            },
            waiting_for_debugger: true,
        }
    }

    /// Cancelling `create_and_adopt_lent_target` mid-`Target.createTarget`
    /// AFTER Chromium emitted `Target.attachedToTarget` (parking both the loan
    /// tab and a concurrent other-owner tab inside `Popups::resolve_attach`)
    /// leaves the queued reply + `LentCreateGuard` inside `PendingLentCreate`.
    /// Running `pending.resolve_abandoned().await` reads the exact `targetId`,
    /// delivers `CloseLentTab` -> `Target.closeTarget("T-PRE-CANCEL")` without
    /// ever calling `let_go_target` or `take_in_lent` on it, while waking the
    /// concurrent `"other-owner-tab"` with `LetGo` (ADR 0056, ADR 0089; #775).
    #[test]
    fn create_lent_target_pre_reply_cancel_resolves_abandoned_and_closes_exact_tab() {
        struct CountingLentHandler {
            called: Arc<AtomicBool>,
        }
        impl PopupHandler for CountingLentHandler {
            fn holds(&self, _opener: TargetId) -> Pin<Box<dyn Future<Output = bool> + Send>> {
                Box::pin(async { false })
            }
            fn take_in(
                &self,
                _target: AttachedTarget,
                _opener: TargetId,
            ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
                Box::pin(async { false })
            }
            fn take_in_lent(
                &self,
                _target: AttachedTarget,
                _lent_page: TargetId,
            ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
                self.called.store(true, Ordering::SeqCst);
                Box::pin(async { true })
            }
        }

        runtime().block_on(async {
            let ((connection, driver), mut played) = replay::connected();
            let page = PageDriver::played(connection);
            let browser = Browser::from_shared(Arc::clone(&page.browser.shared));
            let take_in_lent_called = Arc::new(AtomicBool::new(false));
            let handler: OnPopup = Arc::new(CountingLentHandler {
                called: Arc::clone(&take_in_lent_called),
            });
            browser
                .state
                .popups
                .follow(&"context".to_owned(), SessionKey(1), Arc::clone(&handler));
            let scope = page.begin_lent_targets();
            let call = Call::Action {
                operation: "page.lend",
            };

            let cancel_create = Arc::new(Notify::new());
            let cancel_for_player = Arc::clone(&cancel_create);
            let create_cancelled = Arc::new(Notify::new());
            let cancelled_for_player = Arc::clone(&create_cancelled);

            let (_, (resolved_tid, (), ()), observed) = tokio::join!(
                driver.run(),
                async {
                    let loan_attach = browser
                        .clone()
                        .handle_popup_attach(lent_attached_event("T-PRE-CANCEL", "S-LOAN"));
                    let other_attach = browser
                        .clone()
                        .handle_popup_attach(lent_attached_event("T-OTHER", "S-OTHER"));

                    let (resolved, (), ()) = tokio::join!(
                        async {
                            let mut pending_slot = None;
                            {
                                let create_fut = page.create_and_adopt_lent_target(
                                    &scope,
                                    json!({ "url": "about:blank" }),
                                    &call,
                                    &mut pending_slot,
                                );
                                tokio::select! {
                                    biased;
                                    () = cancel_create.notified() => {}
                                    _ = create_fut => panic!("create_and_adopt_lent_target must stay pending until cancelled"),
                                }
                            }
                            create_cancelled.notify_one();
                            let pending = pending_slot
                                .take()
                                .expect("PendingLentCreate must survive Stage 1a cancellation");
                            assert!(
                                pending.reply.is_some(),
                                "pre-reply cancel must retain queued RawCdpReply"
                            );
                            pending.resolve_abandoned().await
                        },
                        loan_attach,
                        other_attach,
                    );
                    drop(scope);
                    drop(browser);
                    drop(page);
                    (resolved, (), ())
                },
                async {
                    let create_cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                        .await
                        .expect("Target.createTarget queued");
                    assert_eq!(create_cmd["method"], json!("Target.createTarget"));

                    // Give both `handle_popup_attach` tasks a chance to park in `resolve_lent_attach`.
                    for _ in 0..8 {
                        tokio::task::yield_now().await;
                    }
                    // Cancel Stage 1a BEFORE Chrome answers `Target.createTarget`.
                    cancel_for_player.notify_one();
                    cancelled_for_player.notified().await;

                    // Now Chrome answers `Target.createTarget` with `"T-PRE-CANCEL"`.
                    played
                        .send(&[browser_answer(
                            &create_cmd,
                            &json!({ "targetId": "T-PRE-CANCEL" }),
                        )])
                        .await;

                    let mut commands = Vec::new();
                    let mut saw_close_loan = false;
                    let mut saw_other_resume = false;
                    let mut saw_other_detach = false;
                    while !(saw_close_loan && saw_other_resume && saw_other_detach) {
                        let cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                            .await
                            .expect("expected CloseLentTab and LetGo commands");
                        let method = cmd["method"].as_str().unwrap_or_default().to_owned();
                        let sid = cmd["sessionId"].as_str().map(str::to_owned);
                        commands.push((method.clone(), sid.clone(), cmd["params"].clone()));
                        if method == "Target.closeTarget"
                            && cmd["params"]["targetId"] == json!("T-PRE-CANCEL")
                        {
                            saw_close_loan = true;
                            played
                                .send(&[browser_answer(&cmd, &json!({ "success": true }))])
                                .await;
                        } else if method == "Runtime.runIfWaitingForDebugger"
                            && sid.as_deref() == Some("S-OTHER")
                        {
                            saw_other_resume = true;
                            played.send(&[session_answer(&cmd, &json!({}))]).await;
                        } else if method == "Target.detachFromTarget"
                            && cmd["params"]["sessionId"] == json!("S-OTHER")
                        {
                            saw_other_detach = true;
                            played.send(&[browser_answer(&cmd, &json!({}))]).await;
                        } else {
                            let reply = if sid.is_some() {
                                session_answer(&cmd, &json!({}))
                            } else {
                                browser_answer(&cmd, &json!({}))
                            };
                            played.send(&[reply]).await;
                        }
                    }
                    drop(played);
                    commands
                }
            );

            assert_eq!(resolved_tid.as_deref(), Some("T-PRE-CANCEL"));
            assert!(
                !take_in_lent_called.load(Ordering::SeqCst),
                "abandoned lent tab must never enter take_in_lent"
            );
            assert!(
                !observed.iter().any(|(m, sid, p)| {
                    (m == "Runtime.runIfWaitingForDebugger" && sid.as_deref() == Some("S-LOAN"))
                        || (m == "Target.detachFromTarget" && p["sessionId"] == json!("S-LOAN"))
                }),
                "abandoned lent tab must never be resumed or let go: {observed:?}"
            );
        });
    }

    /// Cancelling `create_and_adopt_lent_target` mid-adoption (Stage 1b, after
    /// `Target.createTarget` replied and `handle_popup_attach` started
    /// `prepare_page`) closes `adopted_rx`; `handle_popup_attach` detects
    /// `adopted.is_closed()`, skips `handler.take_in_lent` and `resume_target`,
    /// and closes the target via `Target.closeTarget`, while `PendingLentCreate`
    /// still exposes `take_settled_target_id()` for teardown safety (#775).
    #[test]
    fn create_lent_target_mid_adoption_cancel_aborts_handle_popup_attach_and_closes_tab() {
        runtime().block_on(async {
            let ((connection, driver), mut played) = replay::connected();
            let page = PageDriver::played(connection);
            let browser = Browser::from_shared(Arc::clone(&page.browser.shared));
            let take_in_lent_called = Arc::new(AtomicBool::new(false));
            let handler: OnPopup = Arc::new(TestPopupHandler {
                opener_page: page.clone(),
                enable_real_fetch: false,
                take_in_result: true,
                hold_before_fetch: None,
                entered_take_in: Arc::new(Notify::new()),
                fetch_enabled: Arc::clone(&take_in_lent_called),
            });
            browser
                .state
                .popups
                .follow(&"context".to_owned(), SessionKey(1), handler);
            let scope = page.begin_lent_targets();
            let call = Call::Action {
                operation: "page.lend",
            };

            let cancel_adopt = Arc::new(Notify::new());
            let cancel_for_player = Arc::clone(&cancel_adopt);
            let adopt_cancelled = Arc::new(Notify::new());
            let cancelled_for_player = Arc::clone(&adopt_cancelled);

            let (_, (settled_tid, ()), observed) = tokio::join!(
                driver.run(),
                async {
                    let loan_attach = browser
                        .clone()
                        .handle_popup_attach(lent_attached_event("T-MID-CANCEL", "S-MID"));

                    let (settled, ()) = tokio::join!(
                        async {
                            let mut pending_slot = None;
                            {
                                let create_fut = page.create_and_adopt_lent_target(
                                    &scope,
                                    json!({ "url": "about:blank" }),
                                    &call,
                                    &mut pending_slot,
                                );
                                tokio::select! {
                                    biased;
                                    () = cancel_adopt.notified() => {}
                                    _ = create_fut => panic!("create_and_adopt_lent_target must stay pending until cancelled"),
                                }
                            }
                            adopt_cancelled.notify_one();
                            let tid = pending_slot
                                .as_mut()
                                .and_then(super::PendingLentCreate::take_settled_target_id);
                            drop(pending_slot);
                            tid
                        },
                        loan_attach,
                    );
                    drop(scope);
                    drop(browser);
                    drop(page);
                    (settled, ())
                },
                async {
                    let create_cmd = played.command().await;
                    assert_eq!(create_cmd["method"], json!("Target.createTarget"));
                    played
                        .send(&[browser_answer(
                            &create_cmd,
                            &json!({ "targetId": "T-MID-CANCEL" }),
                        )])
                        .await;

                    // Wait for `handle_popup_attach` to enter `prepare_page`, cancel Stage 1b
                    // while `prepare_page` is in flight, then finish answering `prepare_page` commands.
                    let mut cancelled = false;
                    let mut observed = Vec::new();
                    loop {
                        let cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                            .await
                            .expect("expected prepare_page or closeTarget command");
                        let method = cmd["method"].as_str().unwrap_or_default().to_owned();
                        observed.push((method.clone(), cmd["params"].clone()));
                        if !cancelled {
                            cancelled = true;
                            cancel_for_player.notify_one();
                            cancelled_for_player.notified().await;
                        }
                        if method == "Target.closeTarget" {
                            assert_eq!(cmd["params"]["targetId"], json!("T-MID-CANCEL"));
                            played
                                .send(&[browser_answer(&cmd, &json!({ "success": true }))])
                                .await;
                            break;
                        }
                        let reply = if cmd.get("sessionId").is_some() {
                            session_answer(&cmd, &json!({}))
                        } else {
                            browser_answer(&cmd, &json!({}))
                        };
                        played.send(&[reply]).await;
                    }
                    drop(played);
                    observed
                }
            );

            assert_eq!(settled_tid.as_deref(), Some("T-MID-CANCEL"));
            assert!(
                !observed
                    .iter()
                    .any(|(m, _)| m == "Runtime.runIfWaitingForDebugger"),
                "mid-adoption cancelled tab must never be resumed: {observed:?}"
            );
            assert!(
                observed.iter().any(|(m, _)| m == "Target.closeTarget"),
                "mid-adoption cancelled tab must be closed via Target.closeTarget: {observed:?}"
            );
        });
    }
}
