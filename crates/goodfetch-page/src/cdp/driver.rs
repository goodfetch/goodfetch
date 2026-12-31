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

/// Shared owner-lifecycle methods for `LocalBrowser` and `BorrowedBrowser`.
macro_rules! impl_browser_owner_methods {
    () => {
        /// The starting side of the browser's owner, whose tasks end with it.
        pub(crate) fn tasks(&self) -> &TaskStarter {
            &self.owner
        }

        pub(super) fn has_panicked(&self) -> bool {
            self.owner.has_panicked()
        }

        pub(super) fn treat_as_crashed(&self) {
            self.state.panicked.cancel();
        }

        pub(super) async fn wait_for_panic(
            &self,
            stopping: CancellationToken,
        ) -> Option<Option<String>> {
            wait_for_owner_panic(&self.owner, stopping).await
        }
    };
}

mod borrowed;
mod browser;
mod browser_targets;
mod carry;
pub(crate) mod cdp_response;
mod emulation;
mod ending;
mod gestures;
mod hidden_pages;
pub(super) mod identity;
#[cfg(test)]
mod lent_tests;
mod local;
pub(crate) mod navigation;
mod page;
mod page_ops;
mod page_reader;
mod permit_waits;
mod popups;
#[cfg(test)]
pub(crate) mod replay;
mod service_workers;
mod session;
mod targets;
#[cfg(test)]
mod tests;
pub(crate) mod world;

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use goodfetch_cdp::generated::{
    browser as cdp_browser, emulation as cdp_emulation, network, target,
};
use goodfetch_cdp::{
    Answer, Connection, SessionId as TargetSession, Subscription, SubscriptionEnd,
};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::tasks::{self, TaskOwner, TaskStarter};
use goodfetch_protocol::page::BrowserExit;
use goodfetch_protocol::settings::{
    TIMEOUT_ACTION, TIMEOUT_CLOSE, TIMEOUT_LAUNCH, TIMEOUT_NAVIGATION,
};
use tokio::sync::{OnceCell, watch};
use tokio_util::sync::CancellationToken;

use crate::sync::{Mutex as SyncMutex, Ordering, StaticAtomicU64};

pub(crate) use self::borrowed::{BorrowedBrowser, BorrowedSource};
pub(crate) use self::carry::{CookieOp, Origins};
pub(crate) use self::ending::{ENDING_KNOWN_WITHIN, Lost};
pub(crate) use self::gestures::{GestureSettled, GestureWatch};
use self::hidden_pages::HiddenPages;
pub(crate) use self::local::LocalBrowser;
pub(crate) use self::navigation::{Arrived, ArrivedDocument, browser_id, hop_id};
pub(crate) use self::page::{NavigationGuard, OtherCodeGuard, RawCdpTarget, RemainingDeadline};
use self::page_reader::PageReader;
pub(crate) use self::page_reader::{ClosedShadowDecision, SyncMode};
use self::permit_waits::PermitWaits;
use self::popups::SessionKey;
pub(crate) type LentTargetsGuard = self::popups::LentTargetsGuard<OnPopup>;
pub(crate) use self::session::Behind;
pub(crate) use self::targets::{mouse_event, pointer_click};
use super::{FrameId, TargetId};
use crate::egress_relay::EgressRelay;
use crate::emulation::SessionEmulation;
use crate::errors::Call;
use crate::page_value::{self, PageValue};
use crate::page_worlds::PageWorlds;
use crate::proxy::SessionProxy;
use identity::Identity;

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
    context: cdp_browser::BrowserContextID,
    target_id: target::TargetID,
}

impl AttachedTarget {
    fn new(
        browser_id: BrowserId,
        session: TargetSession,
        context: cdp_browser::BrowserContextID,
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
    pub(super) fn into_parts(
        self,
    ) -> (
        TargetSession,
        cdp_browser::BrowserContextID,
        target::TargetID,
    ) {
        (self.session, self.context, self.target_id)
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
    fn upgrade_shared(&self) -> Option<Arc<BrowserShared>> {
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

impl BrowserState {
    fn with_tasks(tasks: TaskStarter) -> Self {
        Self {
            tasks: Some(tasks),
            ..Self::default()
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
    context: OnceCell<cdp_browser::BrowserContextID>,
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
    context: cdp_browser::BrowserContextID,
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
        context: cdp_browser::BrowserContextID,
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

/// Whether `events`, which ended, ended because the browser detached its
/// target, rather than with the connection: the commands in flight on that
/// target failed with it before it ended, so their answers say what ended
/// the call.
pub(crate) fn detached(events: &mut Subscription) -> bool {
    events.ended() == Some(SubscriptionEnd::Detached)
}
