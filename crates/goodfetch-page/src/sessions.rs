//! The engine's Sessions and their pages (spec #577, ticket #697; ADRs
//! 0021, 0078, 0092 and 0102). Each Session is its own browser context, with
//! its own cookies and storage, in a browser of its Run's browser pool
//! (`pool`; ADR 0037 / SA-09, SA-10): the Run's default Session, which its
//! first `run.new_page` opens with the Run's settings and every later one
//! shares, and the Sessions `run.new_session` opens. A Session is `Open`
//! once opened and `Closed` once `session.close` closed it: its pages and
//! its context close, its pages' admissions go back to the Resource
//! governor, and a later call on it or one of its pages raises `closed`,
//! while closing it again changes nothing. Each page holds one admission of
//! the governor's `browser_page` kind while it is open (ADR 0040). Each
//! Session draws its identity seed from the Run's `Entropy` when it opens,
//! kept in run state for the Fingerprint method that seeds a browser with
//! it, so recycling never changes it (ADRs 0040 and 0059).
//!
//! The Run's state keeps each Session it opened, whether it is closed, and
//! (for a fresh Session) its cookies and `localStorage` sealed under the
//! Run's data key, so a start resuming the Run under its ID, in this engine
//! or another, finds its Sessions under the same IDs: the first call that
//! reaches the resumed Run reopens them from its run state, each restoring
//! its kept cookies and `localStorage` into its browser context on its next
//! page (ADRs 0092 and 0102). A Session's ID names its Run, so a call naming
//! a Session of a Run this engine has not reached yet reaches it. When the
//! Run stops, its Sessions, its pages and its browsers go with it.
//!
//! Each Session and each page changes state only through its table
//! (`lifecycle`, spec #594, ADR 0128), and every call on it runs through it
//! (`life`). Each page is followed until it ends without the engine closing
//! its browser (ADR 0113): a target the browser destroyed is closed in the
//! browser, and emits `close`, its Session and other pages staying; a
//! crashed renderer, or a browser that exited non-zero or by a signal,
//! crashes the page, which emits `crash` and counts in Usage (ADR 0040), and
//! the browser's crash crashes its Session too; a browser that exited with
//! status 0 quit, which ends its Session. Closing a Session ends its calls
//! in flight with `call_cancelled` naming the program; a crashed Session's
//! close releases what is left and leaves it `Crashed`.
//!
//! Size: one table, each live Run's Sessions with their page-opening,
//! closing, and run-reach lifecycle; Session opening (`opening`), persistence,
//! Saved identity export, cookies, and `page_sessions` encoding (`persistence`),
//! Session-level lend primitives (`lend`), the membership index (`index`),
//! per-Session held pages (`session_pages`), Spare pages (`spare`), page ends
//! (`ends`), and lifecycle tables (`life`, `lifecycle`) live in their own
//! submodules.

mod charset_refetch;
mod ends;
mod hop;
mod index;
pub(crate) mod lend;
mod life;
pub(crate) mod lifecycle;
mod memory;
mod opening;
mod persistence;
mod recovery_report;
mod robots_txt;
pub(crate) mod session_pages;
mod spare;
mod spare_store;
#[cfg(test)]
mod tests;
mod warm_up;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use goodfetch_engine::browser_cache::{PinnedArtifact, Pins};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::governor::{PageHold, Permit};
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::ledger::{ChargeError, Refusal as LedgerRefusal, Reservation};
use goodfetch_engine::live_view::{ControlTimings, LiveViewControlObserver};
use goodfetch_engine::run::{limit_not_understood, limit_reached, strict_http_browser_required};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::{RunStateError, RunStateTables, SecretColumn, run_row};
use goodfetch_engine::runs::RunError;
use goodfetch_engine::settings::{RunSettings, Values, get_or_default, value_as};
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_engine::{
    CallContext, CallError, RunIndex, RunOfCall, SessionSettingsAnswer, SessionSettingsInfo,
};
use goodfetch_identity_profile::IdentitySeed;
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::connection::{CLOSED, ClosedValue};
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::live_view::{
    CONTROL_IDLE_RELEASE, CONTROL_IDLE_WARNING, CONTROL_REQUEST_TIMEOUT,
    ENABLED as LIVE_VIEW_ENABLED, LIVE_VIEW_CONTROL_TAKEN, LiveViewTier, SessionWindowFocused,
    TIER as LIVE_VIEW_TIER,
};
use goodfetch_protocol::page::session::{SESSION_NEW_PAGE, SessionRecoveryReport};
use goodfetch_protocol::page::{
    ACTION_FORCE, DEFAULT_TEST_ID_ATTRIBUTE, LOCATOR_TEST_ID_ATTRIBUTE, PageId, PageOpened,
    RUN_NEW_PAGE, SessionId,
};
use goodfetch_protocol::run::{Lifecycle, RUN_ENDED, RUN_NOT_FOUND, RunDetails, RunId};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SETTING_INVALID, SettingInvalidDetails,
    SettingLimit, SettingsLayer, TIMEOUT_ACTION, TIMEOUT_NAVIGATION, TIMEOUT_WAIT,
};
use goodfetch_protocol::usage::REQUESTS;
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;
use tracing::Instrument as _;

use crate::sync::AsyncMutex as Mutex;

use self::index::{HeldPages, Index};
pub(crate) use self::lend::{
    LendQuarantine, LendRestorationOutcome, LendTeardownGate, LendTeardownGuard,
};
use self::lend::{
    drain_active_lend, drain_download_watchers, page_quarantined_error, session_quarantined_error,
};
use self::life::{Ending, PageLife, SessionLife, session_closed};
pub(crate) use self::lifecycle::PageEvent;
use self::lifecycle::{Attributes, Owner, PageEffect, SessionEffect, SessionEvent, Source};
use self::opening::reopen::{ReopenDeps, accepted_consent_domains_from_audit, reopened_session};
pub(crate) use self::opening::settings::no_certificate_exception_on;
use self::opening::settings::{
    Opener, extractor_installed, page_settings, session_plans, validate_strict_replay_override,
};
pub use self::opening::setup::open_signing_plan;
use self::opening::setup::{forget_cached, mark_egress};
use self::opening::source::{named_source, opening_source};
use self::opening::{HeldSettings, SessionPlans};
use self::persistence::{
    delete_default_session, is_sync_off, persist_recorded_source_background, recorded_sessions,
    recorded_settings,
};
pub(crate) use self::persistence::{
    insert_remote_session, mark_session_closed, max_session_position,
};
use self::recovery_report::SessionRecoveryLedger;
pub(crate) use self::recovery_report::{PersistContext, SessionRecoveryReportPart};
use crate::access_mode::{BrowserFamily, SessionIdentityPlan, SessionSettings};
use crate::approvals::{Approvals, SourceDomains};
use crate::browser_run::BrowserRun;
use crate::cdp::borrowed::CdpUrl;
use crate::cdp::carried::Carried;
use crate::cdp::driver::{
    AttachedTarget, OnPopup, PageDriver, PopupHandler, SessionEgress, Visibility,
    counted_as_opening,
};
use crate::cdp::launch::{Launcher, Window};
use crate::cdp::live_view::WatchedTabs;
use crate::cdp::{CREATE_TARGET, TargetId};
use crate::consent::Consent;
use crate::dialogs::Dialogs;
use crate::document_request::{DocumentRequest, Unread};
use crate::egress_relay::{self, EgressRelay};
use crate::emulation::SessionEmulation;
pub(crate) use crate::errors::page_closed;
use crate::errors::{invalid_transition, run_stopped};
use crate::fingerprint_method::FingerprintPlan;
use crate::hiding::SessionHiding;
use crate::human_input;
use crate::interception::{EngineRequests, Interception, RunPowers, SessionInterception};
use crate::page_events;
use crate::page_functions::Injections;
use crate::page_owner::PageOwner;
use crate::page_value::{
    HandlerPages, HeldPlace, Observer, PageOpening, PageValue, PooledSession, Reader,
    ReleaseOptions,
};
use crate::pool::{InBrowser, OpenBudget, Pool, Seat};
use crate::proxy::{self, SessionProxy};
use crate::recovery::{Checking, Declared};

/// What the page crate adds to every run file: each Session the Run opened,
/// by its position among them, whether it is the Run's default Session,
/// whether it is closed, its own settings, as a JSON object by key, its
/// identity seed, its 64 bits as SQLite's signed integer, its source metadata
/// (`source`, null when absent), and, for a fresh Session, its kept cookies
/// and `localStorage` (`state`, null when empty or closed). Both [`SOURCE`]
/// and [`SESSION_STATE`] are sealed under the Run's data key.
pub(crate) const TABLES: RunStateTables = RunStateTables {
    name: "page-sessions",
    statements: &[
        "CREATE TABLE IF NOT EXISTS page_sessions (position INTEGER NOT NULL PRIMARY KEY, is_default INTEGER NOT NULL, closed INTEGER NOT NULL, settings TEXT NOT NULL, identity_seed INTEGER NOT NULL, source BLOB, state BLOB) STRICT",
    ],
};

/// A Session's `source` is secret: a `cdp_url` names the one browser it
/// reaches and may carry its provider's access token.
const SOURCE: SecretColumn = SecretColumn {
    table: "page_sessions",
    column: "source",
};

/// A Session's `state` is secret: its cookies and `localStorage` may hold
/// login tokens and session identifiers (ADRs 0092, 0102).
const SESSION_STATE: SecretColumn = SecretColumn {
    table: "page_sessions",
    column: "state",
};

/// What separates a Session's Run ID from its position in its ID; a
/// position is digits alone, so the last one splits the ID.
const SESSION_MARK: &str = ".session-";

/// The engine's Sessions and their pages, which every call of every
/// Connection shares. Clones share them.
#[derive(Clone)]
pub(crate) struct Sessions {
    owner: goodfetch_engine::sync::OwnerSlot,
    /// The unified synchronous membership table of live Runs, open Sessions
    /// and pages, crashed/ended pages, panicked Sessions, and borrowed-browser
    /// claims (ADR 0146; spec #5114).
    index: Index,
    /// Lock-free monotonic counter of Page IDs allocated to opened pages and
    /// reused Spare pages (ADR 0146; spec #5114).
    page_ids_given: Arc<crate::sync::AtomicU64>,
    pins: Vec<PinnedArtifact>,
    /// How each Run's browsers start.
    launcher: Launcher,
    interception: Interception,
    /// The Consent prompt runner every page starts.
    consent: Consent,
    /// The open dialogs' slots, which each page's reader of its dialogs
    /// opens.
    dialogs: Dialogs,
    /// Shared Human pause approval registry for model / Recipe runs (ADR 0056; #745).
    approvals: Approvals,
    /// What each page carries for the Product that hands pages to
    /// handlers: its value and its response observer (ADR 0087).
    handler_pages: Arc<dyn HandlerPages>,
    /// Per-Run ledger of unconfirmed Session recovery entries for
    /// [`SessionRecoveryReportPart`] (#4785).
    recovery_ledger: SessionRecoveryLedger,
}

fn once_lock_opt<T>(value: Option<T>) -> std::sync::OnceLock<T> {
    let cell = std::sync::OnceLock::new();
    if let Some(value) = value {
        let _ = cell.set(value);
    }
    cell
}

fn borrowed_browser_key(target: &BorrowedTarget) -> Option<String> {
    if let Some(dir) = &target.running_browser_key {
        return Some(format!("running_browser:{}", dir.display()));
    }
    // Only a specific browser-instance endpoint (`/devtools/browser/<id>`)
    // represents one shared browser instance; a provider endpoint (such as
    // `https://connect.browserbase.com` or `ws://provider/connect`) spawns a
    // browser per Session and is governed by `ProviderLimits` instead
    // (ADRs 0053, 0056, 0088).
    if target.cdp_url.is_browser_instance() {
        Some(format!(
            "cdp_url:{}",
            target.cdp_url.address().trim_end_matches('/')
        ))
    } else {
        None
    }
}

/// A live Run's Sessions.
struct RunSessions {
    /// Its browsers, which its Sessions share.
    pool: Pool,
    /// The highest position a Session of the Run took.
    last: u32,
    /// The position of its default Session, set once it opened: the call
    /// that opens it holds the Run's other first pages until it has.
    default: Arc<OnceCell<u32>>,
    /// The positions of its closed Sessions.
    closed: BTreeSet<u32>,
    /// The position of each Session a crawl's Session pool opened, by the
    /// pool's own ID for it, set once it opened.
    pooled: BTreeMap<SessionId, Arc<OnceCell<u32>>>,
    /// The position of each Session opened for a borrowed browser context
    /// (`run.borrow()`, ADR 0089), keyed by `BrowserContextID`.
    borrowed_contexts: BTreeMap<String, u32>,
    /// Cursory's human-like input shapes loaded once per Run (ADR 0035, 0140).
    human_input: Arc<OnceCell<human_input::Plan>>,
    /// In-flight Spare-page eviction count shared across the Run's Sessions
    /// so async closes do not trigger over-eviction (ADR 0143; #2182).
    evicting_spares: EvictingSpares,
    /// Reference-counted gate held by live Run-owned lent-page download
    /// watchers across all Sessions (including Sessions closed before the Run
    /// ends) so `leave_with` waits for Borrowed browsers to restore
    /// `Browser.setDownloadBehavior` before `pool.stop()` disconnects (#806).
    download_watchers: LendTeardownGate,
    /// Per-Run Wall allowance state shared across every Session of this Run
    /// (ADR 0052; #1071).
    walls: crate::wall_state::RunWalls,
}

/// Grouped Borrowed-browser claim and external-driver state on [`Session`]
/// (ADR 0146; #5212).
struct BorrowedState {
    /// Engine-wide borrowed browser claim key held by this Session until close
    /// (set eagerly for `running_browser` and `/devtools/browser/<id>` `cdp_url`,
    /// or lazily once an `http(s)://` `cdp_url` reaches a single browser).
    borrowed_browser_key: crate::sync::Mutex<Option<String>>,
    /// Set once a Borrowed browser Session has claimed any underlying single
    /// browser instance and activated its external-driver guard (or confirmed
    /// none is required).
    borrowed_browser_verified: std::sync::OnceLock<()>,
    /// Serializes lazy borrowed-browser claim and external-driver activation so
    /// concurrent calls on a reopened Session cannot interleave or drive a
    /// `reopen_failed` handle.
    borrowed_claim_lock: crate::sync::AsyncMutex<()>,
    /// Keeps the Run's Effect window aware when this Session runs on a shared
    /// Borrowed browser (`running_browser` or non-exclusive `cdp_url`; ADR 0106).
    external_driver: tokio::sync::OnceCell<goodfetch_engine::runs::ExternalDriverGuard>,
}

impl BorrowedState {
    fn new(borrowed_browser_key: Option<String>) -> Self {
        Self {
            borrowed_browser_key: crate::sync::Mutex::new(borrowed_browser_key),
            borrowed_browser_verified: std::sync::OnceLock::new(),
            borrowed_claim_lock: crate::sync::AsyncMutex::new(()),
            external_driver: tokio::sync::OnceCell::new(),
        }
    }
}

/// Grouped post-lend lifecycle, teardown gate, and quarantine state on
/// [`Session`] (ADR 0089, ADR 0146; #5212).
struct SessionLendState {
    /// Whether this Session was ever lent via `page.lend()` (ADR 0089).
    was_lent: std::sync::OnceLock<()>,
    /// The current pooled endpoint's revocation and cleanup, awaited before
    /// retirement even if its owner already discarded the handler's Page.
    close_lend: crate::sync::Mutex<Option<crate::page_value::Opening<'static, ()>>>,
    /// Session-wide gate held while a Lent page's detach cleanup and
    /// restoration run so concurrent calls on sibling tabs or the Session wait
    /// until restoration completes (ADR 0089; #921, #4786).
    lend_teardown: LendTeardownGate,
    /// Set when shared browser-context restoration after a Lent page attach
    /// failed or was cancelled, quarantining the shared Session across all tabs
    /// and `session.save_identity` until restoration succeeds or the Session
    /// closes (#4786).
    lend_quarantine: Arc<crate::sync::Mutex<Option<LendQuarantine>>>,
}

impl SessionLendState {
    fn new(was_lent: bool) -> Self {
        let lent = std::sync::OnceLock::new();
        if was_lent {
            let _ = lent.set(());
        }
        Self {
            was_lent: lent,
            close_lend: crate::sync::Mutex::new(None),
            lend_teardown: LendTeardownGate::new(),
            lend_quarantine: Arc::new(crate::sync::Mutex::new(None)),
        }
    }
}

/// Grouped Session persistence, consent acceptance, recovery report, and
/// recorded source metadata state on [`Session`] (ADR 0146; #5212).
struct SessionPersistenceState {
    /// The cookies and `localStorage` last persisted to `page_sessions.state`
    /// alongside the latest browser observation, serialized per Session so
    /// concurrent navigations cannot overwrite newer state with older state.
    saved_state: Arc<Mutex<SavedState>>,
    /// Consent-set cookies and `localStorage` entries recorded per registrable
    /// domain during this Session (ADR 0048; #2380): dropped on `save_identity`
    /// if outside the saving Run's `consent.domains` without touching login
    /// cookies or other session state.
    accepted_consent: Arc<Mutex<crate::consent_walls::ConsentAcceptedState>>,
    /// Most recent unconfirmed recovery record for this Session, persisted in
    /// `page_sessions.source` when storage is healthy so restarts retain it
    /// (#4785).
    unconfirmed_recovery: Arc<crate::sync::Mutex<Option<SessionRecoveryReport>>>,
    /// Whether this Session's Run uses `run_state.batch.sync: off`, computed
    /// once when the Session opens so state updates use `write_deferred` with
    /// zero per-click sync/transaction overhead (ADR 0140, #4785).
    defer_state_writes: bool,
    /// Immutable open-time source metadata kept so dynamic updates (such as
    /// `was_lent`, `accepted_consent`, or approved `source_domains`) can
    /// re-seal `page_sessions.source` cleanly without losing open-time fields
    /// (#4784).
    recorded_source_base: RecordedSourceBase,
}

/// Shared construction payload used by all four Session opening paths
/// (`new_session`, `open_held_with_settings`, `open_relayed_session`, and
/// `reopened_session`) so [`Session::build`] is the single place that
/// assembles a [`Session`] (#5212).
struct SessionBuild {
    owner: TaskOwner,
    evicting_spares: EvictingSpares,
    download_watchers: LendTeardownGate,
    run: Arc<BrowserRun>,
    position: u32,
    seat: Seat,
    settings: Values,
    page_check: Option<Arc<Declared>>,
    #[expect(
        clippy::option_option,
        reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
    )]
    own_source: Option<Option<SessionSource>>,
    life: SessionLife,
    egress: SessionEgress,
    reopen_failed: Option<CallError>,
    held_frames: bool,
    fingerprint: Option<FingerprintPlan>,
    human_input: Option<human_input::Plan>,
    interception: Arc<SessionInterception>,
    run_index: RunIndex,
    is_profile_directory: bool,
    borrowed_source: Option<&'static str>,
    borrowed_browser_key: Option<String>,
    identity: SessionIdentityInit,
    lend: SessionLendState,
    pool_id: Option<SessionId>,
    window: Window,
    reimport_source: Option<(SessionSource, SettingsLayer)>,
    persistence: SessionPersistenceState,
    holds_login: bool,
    saved_identity_pin: Option<goodfetch_engine::saved_identities::SavedIdentityPin>,
}

/// One Session this engine holds: opening, open, or crashed.
struct Session {
    /// Its owner, a child of its Run's, under which its pages' owners run
    /// (ADR 0146).
    owner: TaskOwner,
    /// Its pages, which it holds until it ends.
    pages: HeldPages,
    /// Spare browser pages held between crawl requests (ADR 0143; #2182).
    spares: spare_store::SessionSpares,
    /// Kept hidden browser-fetch hop pages held between HTTP hops (ADR 0143; #3266).
    hop_pages: hop::SessionHopPages,
    /// Its Run's shared in-flight Spare-page eviction count.
    evicting_spares: EvictingSpares,
    run: Arc<BrowserRun>,
    position: u32,
    /// Its seat in its Run's browser pool.
    seat: Seat,
    /// Its own settings, which its pages take over the Run's.
    settings: Values,
    /// Its compiled Page check (`session.page_check`), compiled once when the
    /// Session opens so every page and navigation reuses it (ADR 0140's C4).
    page_check: Option<Arc<Declared>>,
    /// Its own `source` argument (`None` inherits the Run's `session.source`,
    /// `Some(None)` clears it to `null`, `Some(Some(source))` sets it; ADR
    /// 0083, issue #3082).
    #[expect(
        clippy::option_option,
        reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
    )]
    own_source: Option<Option<SessionSource>>,
    /// Where it is, through its table.
    life: SessionLife,
    /// Its one proxy, if it has one.
    proxy: Option<Arc<SessionProxy>>,
    /// The egress relay its browser reaches the network through, unless
    /// `security.raw_cdp_egress_proxy` is off or it is on a Borrowed
    /// browser.
    relay: Option<Arc<EgressRelay>>,
    /// Domain-bound HTTP authentication credentials loaded once when the
    /// Session opens (ADR 0092, ticket #733).
    http_credentials: Option<Arc<crate::cdp::driver::HttpCredentials>>,
    /// Set once its Provenance records how its network is held: by its
    /// egress relay, or by interception alone.
    egress_marked: OnceCell<()>,
    /// Why a Session reopened from run state cannot open a page or use its
    /// browser context, such as a proxy that did not open or a Borrowed
    /// browser owned by another Run: raised by every Session operation while
    /// the Run's other Sessions go on.
    reopen_failed: std::sync::OnceLock<CallError>,
    /// On a Borrowed browser, the main frames of every page it held, whose
    /// popups alone are its own; none elsewhere, where its browser context
    /// holds only its pages.
    held_frames: Option<HeldFrames>,
    /// Its marks of main-world injections in Provenance, each once.
    injections: Injections,
    /// How its pages mask their browser's fingerprint, when it is
    /// `stealth` (ADR 0035).
    fingerprint: Option<FingerprintPlan>,
    /// How its pages shape the engine's own gestures when `stealth.human_input`
    /// is on (ADR 0035).
    human_input: Option<human_input::Plan>,
    /// The live hiding its pages share: the clicks' lifted rules and its
    /// pages under live hiding.
    hiding: Arc<SessionHiding>,
    /// Per-Session Run trace Timeline capture stage built once at open;
    /// `None` when `trace.keep: never` so action paths send zero commands.
    trace_capture: Option<crate::cdp::TraceCaptureStage>,
    /// Its side of the interception: its routes, its pages' pending
    /// navigations, its lookups and its signer.
    interception: Arc<SessionInterception>,
    /// How many calls listen to its `page` event.
    page_listeners: session_pages::PageListeners,
    /// The engine's Run index, where its pages' consent walls are recorded
    /// for "Needs you".
    run_index: RunIndex,
    /// Whether this Session was opened on a user's Profile directory in place
    /// (ADR 0056; ticket #737): `session.save_identity` refuses it with
    /// `session_not_savable`.
    is_profile_directory: bool,
    /// When this Session runs on a Borrowed browser (`cdp_url`,
    /// `running_browser`, or `client_browser`, ADRs 0056, 0089, 0092), names
    /// its source kind so `session.save_identity` refuses it with
    /// `session_not_savable` and names the import that works instead.
    borrowed_source: Option<&'static str>,
    /// Borrowed-browser ownership claim and external-driver state.
    borrowed: BorrowedState,
    /// The browser family this Session runs on (Chromium, Firefox, WebKit).
    browser_family: BrowserFamily,
    /// The Access mode this Session opened under (ADR 0035).
    access_mode: crate::access_mode::AccessMode,
    /// The Identity profile seed this Session uses (ADR 0035).
    identity_seed: IdentitySeed,
    /// Effective User-Agent recorded on `save_identity`, when known.
    effective_user_agent: Option<String>,
    /// Effective BCP 47 locale for this Session (recorded on `save_identity`).
    effective_locale: Option<String>,
    /// Effective IANA timezone ID for this Session (recorded on `save_identity`).
    effective_timezone: Option<String>,
    /// Machine binding inherited from a machine-bound import or Saved identity
    /// (ADR 0056).
    machine_binding: Option<String>,
    /// Whether this Session inherited `was_lent: true` from a reused Saved
    /// identity (ADR 0089; story 8-57). Kept separate from `lend.was_lent` so
    /// pooled lend reservation (`lend.was_lent.get().is_none()`) is unaffected.
    saved_was_lent: bool,
    /// Effective `stealth.identity.*` narrowing active when this Session
    /// opened (ADR 0035; story 8-52), persisted on `session.save_identity`.
    identity_narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    /// The serving identity the crawl must reserve, distinct from the
    /// browser's own position in the Run.
    pool_id: Option<SessionId>,
    /// The browser window mode resolved when the Session opened (ADRs 0048,
    /// 0129), reused by Human pause channel detection so policy lives in one
    /// place (`placement`).
    window: Window,
    /// Re-importable source metadata (`state_file`, `cookie_header`,
    /// `saved_identity`, or `installed_browser`) kept for lost-login recovery
    /// Step 2 (ADR 0006; ticket #747).
    reimport_source: Option<(SessionSource, SettingsLayer)>,
    /// Post-lend lifecycle, teardown gate, and quarantine state.
    lend: SessionLendState,
    /// Its Run's shared reference-counted gate held by live Run-owned
    /// lent-page download watchers so `leave_with` waits for Borrowed browsers
    /// to restore `Browser.setDownloadBehavior` before `pool.stop()`
    /// disconnects, even after this Session has closed (#806).
    download_watchers: LendTeardownGate,
    /// Per-Session reference-counted gate held by this Session's live
    /// lent-page download watchers so single-Session `cdp_url` disconnects in
    /// `session_ended` restore `Browser.setDownloadBehavior` before closing
    /// the WebSocket (#806).
    own_download_watchers: LendTeardownGate,
    /// Signalled in `session_ended` right before a single-Session `cdp_url`
    /// connection closes so this Session's live download watchers restore
    /// `Browser.setDownloadBehavior` before the WebSocket disconnects (#806).
    browser_disconnect: tokio_util::sync::CancellationToken,
    /// Durable state persistence, consent scope, recovery report, and source metadata.
    persistence: SessionPersistenceState,
    /// Live view control ownership for this Session: notifies each page's
    /// Consent prompt runner (ADR 0048) and holds `PageHold::Person` on the
    /// Session's open pages while a person holds control (ADRs 0040, 0122).
    live_view_control: Arc<SessionLiveViewControl>,
    /// Active-use pin keeping this Session's Saved identity alive in the
    /// per-major store while the Session remains open, refreshed and released
    /// on Session end (ADR 0035; #1047).
    saved_identity_pin:
        crate::sync::Mutex<Option<goodfetch_engine::saved_identities::SavedIdentityPin>>,
    /// Pending run-state cleanup armed while this unreturned Session runs
    /// `session.warm_up.urls` and cleared once warm-up succeeds, so a Run
    /// stop/pause (`leave_with`) mid-warm-up closes or deletes its
    /// `page_sessions` row before `run.state` closes (ADR 0035; #1047).
    warm_up_abort: crate::sync::Mutex<Option<warm_up::WarmUpAbortCleanup>>,
}

/// Tracks Live view control ownership for one Session (ADRs 0040, 0048, 0122).
struct SessionLiveViewControl {
    holder: tokio::sync::watch::Sender<Option<String>>,
    holds: crate::sync::Mutex<BTreeMap<PageId, crate::pool::Hold>>,
}

impl Default for SessionLiveViewControl {
    fn default() -> Self {
        let (holder, _) = tokio::sync::watch::channel(None);
        Self {
            holder,
            holds: crate::sync::Mutex::new(BTreeMap::new()),
        }
    }
}

impl SessionLiveViewControl {
    /// Subscribes to Live view control holder changes (`Some(person)` while a
    /// person holds control, `None` otherwise).
    fn subscribe(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.holder.subscribe()
    }

    /// Marks `holder` as holding control of the Session and acquires
    /// `PageHold::Person` on every currently open page in `pages` that is not
    /// already held.
    fn take(&self, holder: &str, pages: &HeldPages) {
        self.holder.send_replace(Some(holder.to_owned()));
        let open = pages.all();
        let mut new_holds = Vec::new();
        for (page_id, page) in open {
            let already_held = self.holds.lock().contains_key(&page_id);
            if !already_held {
                new_holds.push((page_id, page.hold(PageHold::Person)));
            }
        }
        let mut inserted = Vec::new();
        let mut dropped = Vec::new();
        {
            let mut guard = self.holds.lock();
            if self.holder.borrow().is_some() {
                for (page_id, hold) in new_holds {
                    inserted.push(page_id.clone());
                    if let Some(prev) = guard.insert(page_id, hold) {
                        dropped.push(prev);
                    }
                }
            } else {
                dropped.extend(new_holds.into_iter().map(|(_, hold)| hold));
            }
        }
        drop(dropped);
        for page_id in inserted {
            if pages.get(&page_id).is_none() {
                self.page_closed(&page_id);
            }
        }
    }

    /// Acquires `PageHold::Person` for a newly opened page when a person
    /// already holds control of this Session.
    pub(super) fn hold_if_controlled(&self, page_id: &PageId, page: &OpenPage) {
        if self.holder.borrow().is_none() {
            return;
        }
        let hold = page.hold(PageHold::Person);
        let redundant = {
            let mut guard = self.holds.lock();
            if self.holder.borrow().is_some() {
                guard.insert(page_id.clone(), hold)
            } else {
                Some(hold)
            }
        };
        drop(redundant);
    }

    /// Drops any `PageHold::Person` for a page that just closed.
    pub(super) fn page_closed(&self, page_id: &PageId) {
        let removed = self.holds.lock().remove(page_id);
        drop(removed);
    }

    /// Clears control ownership and drops all `PageHold::Person` holds for
    /// this Session outside the lock.
    pub(super) fn release(&self) {
        self.holder.send_replace(None);
        let drained = std::mem::take(&mut *self.holds.lock());
        drop(drained);
    }
}

/// Forwards Live view control ownership changes to a Session's
/// [`SessionLiveViewControl`] without extending the Session's lifetime.
struct SessionControlObserver(Weak<Session>);

impl LiveViewControlObserver for SessionControlObserver {
    fn control_taken(&self, holder: &str) {
        if let Some(session) = self.0.upgrade() {
            session.live_view_control.take(holder, &session.pages);
        }
    }

    fn control_released(&self) {
        if let Some(session) = self.0.upgrade() {
            session.live_view_control.release();
        }
    }
}

/// Builds the Run ID, control-lock timings, and control-ownership observer
/// registered with [`WatchedTabs`] when `open` opens.
fn live_view_open_registration(
    open: &Arc<Session>,
) -> (RunId, ControlTimings, Arc<dyn LiveViewControlObserver>) {
    let run_id = open.run.identity.id().clone();
    let settings = SessionSettings::new(
        &open.settings,
        open.run.identity.settings().map(RunSettings::resolved),
    );
    let timings = ControlTimings {
        idle_warning: value_as(
            &CONTROL_IDLE_WARNING,
            settings.scoped(&CONTROL_IDLE_WARNING).0,
        ),
        idle_release: value_as(
            &CONTROL_IDLE_RELEASE,
            settings.scoped(&CONTROL_IDLE_RELEASE).0,
        ),
        request_timeout: value_as(
            &CONTROL_REQUEST_TIMEOUT,
            settings.scoped(&CONTROL_REQUEST_TIMEOUT).0,
        ),
    };
    let observer: Arc<dyn LiveViewControlObserver> =
        Arc::new(SessionControlObserver(Arc::downgrade(open)));
    (run_id, timings, observer)
}

impl Session {
    /// Refreshes `last_used_at` for this Session's Saved identity (when any)
    /// and releases its active-use pin once the timestamp update commits so
    /// inactivity is measured from when the Session closed rather than when it
    /// opened (ADR 0035; #1047).
    pub(super) async fn release_saved_identity_pin(&self) {
        let pin = self.saved_identity_pin.lock().take();
        if let Some(pin) = pin {
            if let Some(name) = self
                .persistence
                .recorded_source_base
                .saved_identity_name
                .clone()
            {
                let now = self.run.identity.clock().wall();
                if let Err(error) = self
                    .run
                    .engine
                    .saved_identities()
                    .touch_last_used(name.clone(), now)
                    .await
                {
                    tracing::debug!(
                        saved_identity = %name,
                        %error,
                        "could not refresh last_used_at while releasing Saved identity pin"
                    );
                }
            }
            drop(pin);
        }
    }

    /// Refuses reuse of this Session when shared post-lend restoration is
    /// uncertain (#4786).
    pub(super) fn check_usable(&self, session: &SessionId) -> Result<(), CallError> {
        if let Some(quarantine) = self.lend.lend_quarantine.lock().as_ref() {
            return Err(session_quarantined_error(session, &quarantine.reason));
        }
        Ok(())
    }

    /// Whether this Session was ever lent to external code, either in this Run
    /// or in a prior Run captured by its Saved identity (ADR 0089; story 8-57).
    fn ever_lent(&self) -> bool {
        self.saved_was_lent || self.lend.was_lent.get().is_some()
    }

    /// Single shared [`Session`] constructor used by all four opening paths
    /// (`new_session`, `open_held_with_settings`, `open_relayed_session`, and
    /// `reopened_session`) (#5212).
    fn build(build: SessionBuild) -> Self {
        let state_owner = build.owner.state_owner();
        let pages = HeldPages::owned(state_owner.clone());
        if build.holds_login {
            pages.mark_login_held();
        }
        let trace_capture = crate::cdp::TraceCaptureStage::for_run(&build.run.trace);
        Self {
            pages,
            spares: spare_store::SessionSpares::owned(state_owner.clone()),
            hop_pages: hop::SessionHopPages::owned(state_owner),
            evicting_spares: build.evicting_spares,
            owner: build.owner,
            run: build.run,
            position: build.position,
            seat: build.seat,
            settings: build.settings,
            page_check: build.page_check,
            own_source: build.own_source,
            life: build.life,
            proxy: build.egress.proxy,
            egress_marked: OnceCell::new(),
            relay: build.egress.relay,
            http_credentials: build.egress.http_credentials,
            reopen_failed: once_lock_opt(build.reopen_failed),
            held_frames: build.held_frames.then(HeldFrames::default),
            injections: Injections::default(),
            fingerprint: build.fingerprint,
            human_input: build.human_input,
            hiding: Arc::default(),
            trace_capture,
            interception: build.interception,
            page_listeners: session_pages::PageListeners::default(),
            run_index: build.run_index,
            is_profile_directory: build.is_profile_directory,
            borrowed_source: build.borrowed_source,
            borrowed: BorrowedState::new(build.borrowed_browser_key),
            browser_family: build.identity.browser_family,
            access_mode: build.identity.access_mode,
            identity_seed: build.identity.seed,
            effective_user_agent: build.identity.effective_user_agent,
            effective_locale: build.identity.effective_locale,
            effective_timezone: build.identity.effective_timezone,
            machine_binding: build.identity.machine_binding,
            saved_was_lent: build.identity.saved_was_lent,
            identity_narrowing: build.identity.narrowing,
            pool_id: build.pool_id,
            window: build.window,
            reimport_source: build.reimport_source,
            lend: build.lend,
            download_watchers: build.download_watchers,
            own_download_watchers: LendTeardownGate::new(),
            browser_disconnect: tokio_util::sync::CancellationToken::new(),
            persistence: build.persistence,
            live_view_control: Arc::default(),
            saved_identity_pin: crate::sync::Mutex::new(build.saved_identity_pin),
            warm_up_abort: crate::sync::Mutex::new(None),
        }
    }

    /// Constructs a newly opened [`Session`] shared by `new_session` and
    /// `open_held_with_settings`, seeding `saved_state`, `recorded_source_base`,
    /// and login-held state from `resolved`.
    fn open_fresh(
        init: OpenSessionInit,
        resolved: &ResolvedSource,
        context: &CallContext,
    ) -> Arc<Self> {
        let opened = &resolved.opened;
        let borrowed = opened.borrowed();
        let carried = opened.carried();
        let saved_state = carried.map_or_else(Arc::default, |carried| {
            Arc::new(Mutex::new(SavedState::seeded(carried.clone())))
        });
        let recorded_source_base = RecordedSourceBase::from_resolved(resolved);
        let saved_identity_pin = opened.saved_identity().map(|saved| {
            saved
                .pin
                .lock()
                .take()
                .unwrap_or_else(|| context.engine().saved_identities().pin(&saved.name))
        });
        let defer_state_writes = is_sync_off(&init.run);
        let is_profile_directory = opened.profile().is_some();
        let borrowed_source = borrowed.map(|target| target.source_kind);
        let holds_login = carried.is_some() || is_profile_directory || borrowed_source.is_some();
        Arc::new(Self::build(SessionBuild {
            owner: init.owner,
            evicting_spares: init.evicting_spares,
            download_watchers: init.download_watchers,
            run: init.run,
            position: init.position,
            seat: init.seat,
            settings: init.settings,
            page_check: init.page_check,
            own_source: init.own_source,
            life: init.life,
            egress: init.egress,
            reopen_failed: None,
            held_frames: borrowed.is_some(),
            fingerprint: init.fingerprint,
            human_input: init.human_input,
            interception: init.interception,
            run_index: context.engine().run_index().clone(),
            is_profile_directory,
            borrowed_source,
            borrowed_browser_key: init.borrowed_browser_key,
            identity: init.identity,
            lend: SessionLendState::new(false),
            pool_id: init.pool_id,
            window: init.window,
            reimport_source: resolved.reimport_source.clone(),
            persistence: SessionPersistenceState {
                saved_state,
                accepted_consent: Arc::new(Mutex::new(
                    crate::consent_walls::ConsentAcceptedState::default(),
                )),
                unconfirmed_recovery: Arc::new(crate::sync::Mutex::new(None)),
                defer_state_writes,
                recorded_source_base,
            },
            holds_login,
            saved_identity_pin,
        }))
    }
}

/// Inputs for resolving open-time identity metadata shared across
/// `new_session` and `open_held_with_settings`.
#[derive(Clone, Copy)]
struct SessionIdentityContext<'a> {
    browser_family: BrowserFamily,
    identity: &'a SessionIdentityPlan,
    seed: IdentitySeed,
    fingerprint: Option<&'a FingerprintPlan>,
    emulation: &'a SessionEmulation,
    has_proxy: bool,
    opened: &'a OpenedSource,
    host_zone: &'a str,
}

/// Resolved identity metadata carried into a newly opened [`Session`].
struct SessionIdentityInit {
    browser_family: BrowserFamily,
    access_mode: crate::access_mode::AccessMode,
    seed: IdentitySeed,
    effective_user_agent: Option<String>,
    effective_locale: Option<String>,
    effective_timezone: Option<String>,
    machine_binding: Option<String>,
    saved_was_lent: bool,
    narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
}

impl SessionIdentityInit {
    fn resolve(ctx: SessionIdentityContext<'_>) -> Self {
        let saved = ctx.opened.saved_identity();
        let saved_narrowing = saved.and_then(|s| s.narrowing.as_ref());
        let narrowing = crate::identity_binding::effective_narrowing(ctx.identity, saved_narrowing);
        let saved_was_lent = saved.is_some_and(|s| s.was_lent);
        let effective_locale = ctx.emulation.locale.clone();
        let effective_timezone = ctx
            .emulation
            .timezone_id
            .clone()
            .or_else(|| Some(ctx.host_zone.to_owned()));
        let effective_user_agent = ctx
            .fingerprint
            .and_then(FingerprintPlan::user_agent)
            .map(str::to_owned)
            .or_else(|| saved.and_then(|s| s.user_agent.clone()));
        let machine_binding = if ctx.has_proxy {
            None
        } else {
            ctx.opened.machine_binding().map(str::to_owned)
        };
        Self {
            browser_family: ctx.browser_family,
            access_mode: ctx.identity.mode,
            seed: ctx.seed,
            effective_user_agent,
            effective_locale,
            effective_timezone,
            machine_binding,
            saved_was_lent,
            narrowing,
        }
    }
}

/// Owned fields handed into [`Session::open_fresh`].
struct OpenSessionInit {
    owner: TaskOwner,
    evicting_spares: EvictingSpares,
    download_watchers: LendTeardownGate,
    run: Arc<BrowserRun>,
    position: u32,
    seat: Seat,
    settings: Values,
    page_check: Option<Arc<Declared>>,
    #[expect(
        clippy::option_option,
        reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
    )]
    own_source: Option<Option<SessionSource>>,
    life: SessionLife,
    egress: SessionEgress,
    fingerprint: Option<FingerprintPlan>,
    human_input: Option<human_input::Plan>,
    interception: Arc<SessionInterception>,
    borrowed_browser_key: Option<String>,
    identity: SessionIdentityInit,
    pool_id: Option<SessionId>,
    window: Window,
}

/// Persisted `profile_directory` descriptor retained in `page_sessions.source`
/// so `run.resume` reopens the Session on the same Profile directory in place
/// rather than launching an empty browser (#4748, #4784).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct RecordedProfileDirectory {
    path: String,
    browser: goodfetch_protocol::settings::session_source::BrowserName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chromium_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layer: Option<SettingsLayer>,
}

/// Immutable open-time source metadata retained on [`Session`] so
/// `page_sessions.source` can be re-sealed when dynamic metadata changes
/// (#4784).
#[derive(Clone)]
struct RecordedSourceBase {
    borrowed: Option<BorrowedTarget>,
    profile_directory: Option<RecordedProfileDirectory>,
    saved_identity_name: Option<String>,
    saved_access_mode: Option<String>,
    saved_browser_family: Option<String>,
    saved_was_lent: bool,
    saved_proxy_binding: Option<goodfetch_protocol::session_export::SavedProxyBinding>,
    identity_narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    presented_browser: crate::consent::gpc::PresentedBrowser,
    source_locale: Option<String>,
    source_timezone_id: Option<String>,
    source_user_agent: Option<String>,
}

impl Default for RecordedSourceBase {
    fn default() -> Self {
        Self {
            borrowed: None,
            profile_directory: None,
            saved_identity_name: None,
            saved_access_mode: None,
            saved_browser_family: None,
            saved_was_lent: false,
            saved_proxy_binding: None,
            identity_narrowing: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            source_locale: None,
            source_timezone_id: None,
            source_user_agent: None,
        }
    }
}

impl RecordedSourceBase {
    fn from_resolved(resolved: &ResolvedSource) -> Self {
        let opened = &resolved.opened;
        let source_locale = opened
            .saved_identity()
            .and_then(|s| s.locale.clone())
            .or_else(|| opened.imported().and_then(|i| i.locale.clone()));
        let source_timezone_id = opened
            .saved_identity()
            .and_then(|s| s.timezone_id.clone())
            .or_else(|| opened.imported().and_then(|i| i.timezone_id.clone()));
        let source_user_agent = opened.saved_identity().and_then(|s| s.user_agent.clone());
        Self {
            borrowed: opened.borrowed().cloned(),
            profile_directory: opened.profile().map(|profile| RecordedProfileDirectory {
                path: profile.path.to_string_lossy().into_owned(),
                browser: profile.browser,
                chromium_profile: profile.chromium_profile.clone(),
                layer: resolved.source_layer,
            }),
            saved_identity_name: opened.saved_identity().map(|s| s.name.clone()),
            saved_access_mode: opened.saved_identity().map(|s| s.access_mode.clone()),
            saved_browser_family: opened.saved_identity().map(|s| s.browser_family.clone()),
            saved_was_lent: opened.saved_identity().is_some_and(|s| s.was_lent),
            saved_proxy_binding: opened
                .saved_identity()
                .and_then(|s| s.proxy_binding.clone()),
            identity_narrowing: opened.saved_identity().and_then(|s| s.narrowing.clone()),
            presented_browser: resolved.presented_browser,
            source_locale,
            source_timezone_id,
            source_user_agent,
        }
    }
}

/// The `localStorage` accumulated across origins a Session has visited,
/// keeping the last durable snapshot confirmed in `page_sessions.state`
/// distinct from the latest browser observation (#4784).
#[derive(Default)]
struct SavedState {
    storage: BTreeMap<String, Vec<(String, String)>>,
    /// Departed origins whose live `localStorage` has not yet been durably
    /// captured (#4784, #4785), surviving transient capture failures,
    /// `A -> B -> C` chains, tab close, and session-wide captures.
    pending_departed: BTreeSet<String>,
    /// Snapshot last confirmed written to `page_sessions.state` in SQLite.
    last_durable: Carried,
    /// Latest snapshot observed from the live browser context.
    latest_observation: Carried,
}

impl SavedState {
    fn seeded(initial: Carried) -> Self {
        Self {
            storage: initial.storage_map(),
            pending_departed: BTreeSet::new(),
            last_durable: initial.clone(),
            latest_observation: initial,
        }
    }
}

/// On a Borrowed browser, the main frames of every page a Session held:
/// only their popups are the Session's, since the person's own windows share
/// its browser context (ADR 0056).
#[derive(Clone, Default)]
struct HeldFrames(Arc<crate::sync::AsyncMutex<BTreeSet<TargetId>>>);

/// What a Session does with the page targets its browser context's pages
/// open: in a browser context of its own, each is its popup; on a Borrowed
/// browser, only one a page it held opened.
struct SessionPopups {
    sessions: Sessions,
    session: SessionId,
    /// On a Borrowed browser, the frames it held.
    held: Option<HeldFrames>,
}

impl PopupHandler for SessionPopups {
    fn holds(&self, opener: TargetId) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let held = self.held.clone();
        Box::pin(async move {
            match held {
                Some(held) => held.0.lock().await.contains(&opener),
                None => true,
            }
        })
    }

    fn take_in(
        &self,
        target: AttachedTarget,
        opener: TargetId,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let (sessions, session) = (self.sessions.clone(), self.session.clone());
        Box::pin(async move { sessions.popup(&session, target, &opener, true).await })
    }

    fn take_in_lent(
        &self,
        target: AttachedTarget,
        lent_page: TargetId,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let (sessions, session) = (self.sessions.clone(), self.session.clone());
        Box::pin(async move { sessions.popup(&session, target, &lent_page, false).await })
    }
}

impl Session {
    /// Error raised when a weak handle to `session` can no longer be upgraded
    /// because the Session was closed and dropped.
    pub(super) fn closed_error(session: &SessionId) -> CallError {
        session_closed(session)
    }

    /// Opens a page of this Session that the engine drives itself, apart from
    /// the Session's pages (ADR 0020, ADR 0040).
    pub(super) async fn open_engine_page(
        &self,
        value: &PageValue,
        work: EngineWork,
    ) -> Result<EnginePage, CallError> {
        let races = match work {
            EngineWork::ArrivingDocument => true,
            EngineWork::Request => {
                self.interception.navigation_pending()
                    || self.pages.find(|page| page.life.navigating()).is_some()
            }
        };
        if let Some(failed) = self.reopen_failed.get() {
            return Err(failed.clone());
        }
        self.life.call().await?;
        lease_holds(value)?;
        let clock = self.run.identity.clock();
        let mut budget = OpenBudget::new(page_open_deadline(&self.run.identity), clock);
        let (driver, in_browser) =
            match Box::pin(self.seat.new_engine_page(races, &mut budget)).await {
                Ok(opened) => opened,
                Err(error) => return Err(self.life.settled(error).await),
            };
        Ok(EnginePage {
            driver: driver
                .with_value(value.clone(), self.run.identity.clock())
                .with_progress(self.run.progress.clone(), self.run.identity.clock()),
            in_browser: Some(in_browser),
            owner: TaskStarter::clone(&self.owner),
            document_continued: false,
            isolated: false,
            retained_body_bytes: 0,
        })
    }

    /// Whether this Session serves an engine page for `value` now, with no
    /// wait: it is open and serves calls, and `value`'s lease holds.
    pub(super) fn serves_value(&self, value: &PageValue) -> bool {
        self.reopen_failed.get().is_none() && self.life.serves() && lease_holds(value).is_ok()
    }

    /// Whether this Session runs on a non-exclusive Borrowed browser and
    /// therefore requires an active external-driver guard on its Run's Effect
    /// send window once claimed (ADR 0106).
    fn needs_external_driver(&self) -> bool {
        self.persistence
            .recorded_source_base
            .borrowed
            .as_ref()
            .is_some_and(|target| !target.cdp_url.exclusive)
    }

    fn take_borrowed_browser_key(&self) -> Option<String> {
        self.borrowed.borrowed_browser_key.lock().take()
    }

    fn take_borrowed_browser_key_on_drop(&self) -> Option<String> {
        self.borrowed
            .borrowed_browser_key
            .lock_on_drop()
            .and_then(|mut slot| slot.take())
    }

    /// Ensures the Run's Effect send window holds an external-driver guard for
    /// this non-exclusive Borrowed browser Session, coalescing concurrent
    /// callers so `begin_external_driver` runs at most once and only after
    /// borrowed-browser ownership has been claimed (ADR 0106).
    async fn ensure_external_driver(&self) -> Result<(), CallError> {
        if let Some(failed) = self.reopen_failed.get() {
            return Err(failed.clone());
        }
        if !self.needs_external_driver() {
            return Ok(());
        }
        self.borrowed
            .external_driver
            .get_or_try_init(|| async {
                if let Some(failed) = self.reopen_failed.get() {
                    return Err(failed.clone());
                }
                self.run
                    .send_window
                    .begin_external_driver("borrowed_browser")
                    .await
            })
            .await
            .map(drop)
    }
}

/// A fresh Session a program opened, in a browser the engine launched.
const FRESH: Attributes = Attributes {
    source: Source::Launched,
    owner: Owner::Program,
};

/// A Session a program opened on a Borrowed browser, from a `cdp_url`.
const BORROWED: Attributes = Attributes {
    source: Source::Borrowed,
    owner: Owner::Program,
};

/// A Session a program opened on a Profile directory used in place (ADR 0056).
const IN_PLACE_PROFILE: Attributes = Attributes {
    source: Source::InPlaceProfileDirectory,
    owner: Owner::Program,
};

/// A fresh Session a crawl's Session pool opened, in a browser the engine
/// launched.
const POOL: Attributes = Attributes {
    source: Source::Launched,
    owner: Owner::Pool,
};

/// A Session a crawl's Session pool opened on a Borrowed browser.
const POOL_BORROWED: Attributes = Attributes {
    source: Source::Borrowed,
    owner: Owner::Pool,
};

/// A Session a crawl's Session pool opened on a Profile directory used in
/// place (ADR 0056): never rotated or retired by the pool.
const POOL_IN_PLACE_PROFILE: Attributes = Attributes {
    source: Source::InPlaceProfileDirectory,
    owner: Owner::Pool,
};

/// Which caller role a page opens under: an interactive caller (`run.new_page`
/// / `session.new_page`), Foxhound's crawl browser-tier pool
/// (`BrowserPages::open`), or a Session's temporary warm-up pass
/// (`session.warm_up.urls`, ADR 0035).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageRole {
    /// Interactive caller page: opened visible (`Visibility::Visible`).
    Interactive,
    /// Crawl browser-tier pool page: opened visible (`Visibility::Visible`) so
    /// `window.innerHeight` and `IntersectionObserver` work, while headless,
    /// non-stealth, engine-launched pool Sessions suppress `/favicon.ico` in
    /// interception (#2100), and may reuse a Spare page held by the Session
    /// first when `reuse_spare` is true (ADR 0143; #2182).
    Pool { reuse_spare: bool },
    /// Temporary warm-up page browsed when a Session opens with
    /// `session.warm_up.urls` set (ADR 0035; #1047): never publishes
    /// `SESSION_PAGE`, rejects and closes popups it opens before they run,
    /// and closes before the Session is handed to its caller.
    WarmUp,
}

/// The Provenance action of a Session held to the policy by interception
/// alone.
const INTERCEPTION_ONLY: &str = "interception_only";

/// The Provenance action of a Session whose browser reaches the network
/// through its egress relay.
const EGRESS_RELAY: &str = "egress_relay";

/// One page this engine holds: open, or crashed. Shared behind an `Arc` so
/// every page call's lookup bumps one reference count instead of cloning its
/// fields (case C3-4).
#[derive(Clone)]
pub(crate) struct OpenPage(Arc<OpenPageInner>);

impl std::ops::Deref for OpenPage {
    type Target = OpenPageInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// The state of an [`OpenPage`].
/// Whether a page's browser window is directly visible to a person (#1067).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageVisibility {
    /// Headful window or Borrowed browser where a person can see and act on the page.
    Visible,
    /// Headless browser (including headless Linux Xvfb).
    Headless,
}

impl PageVisibility {
    pub(crate) const fn is_visible(self) -> bool {
        matches!(self, Self::Visible)
    }
}

pub(crate) use crate::consent_walls::ConsentAcceptedState;

/// Holds an [`OpenPage`]'s governor `browser_page` admission, either owned by
/// the page until drop or borrowed from a caller's [`HeldPlace`] during
/// warm-up so the permit returns to the caller once the temporary warm-up tab
/// closes (ADR 0140 C7; #1047, #2178).
pub(super) struct PageAdmission {
    permit: crate::sync::Mutex<Option<Permit>>,
    return_to: Option<HeldPlace>,
}

impl PageAdmission {
    pub(super) fn owned(permit: Permit) -> Self {
        Self {
            permit: crate::sync::Mutex::new(Some(permit)),
            return_to: None,
        }
    }

    pub(super) fn borrowed(permit: Permit, return_to: HeldPlace) -> Self {
        Self {
            permit: crate::sync::Mutex::new(Some(permit)),
            return_to: Some(return_to),
        }
    }

    pub(super) fn set_spare(&self, spare: bool) {
        if let Some(permit) = self.permit.lock().as_ref() {
            permit.set_spare(spare);
        }
    }

    /// Synchronously returns a borrowed permit to its [`HeldPlace`] once the
    /// warm-up page has closed, without waiting for background watchers to
    /// drop [`OpenPage`].
    pub(super) fn return_to_held(&self) {
        if let Some(return_to) = &self.return_to
            && let Some(permit) = self.permit.lock().take()
        {
            return_to.put_back(permit);
        }
    }
}

impl Drop for PageAdmission {
    fn drop(&mut self) {
        if let Some(return_to) = &self.return_to
            && let Some(mut slot) = self.permit.lock_on_drop()
            && let Some(permit) = slot.take()
        {
            return_to.put_back_on_drop(permit);
        }
    }
}

#[derive(Clone)]
pub(crate) struct OpenPageInner {
    pub(crate) run: Arc<BrowserRun>,
    /// Its Session.
    pub(crate) session: SessionId,
    /// Its own settings, which it takes over its Session's and its Run's.
    pub(crate) settings: Values,
    /// Resolved `locator.test_id_attribute` for this page, snapshotted once
    /// when the page opened (page -> Session -> Run -> `"data-testid"`), so
    /// locator reads never look up settings per call (ADRs 0085 and 0140).
    pub(crate) test_id_attribute: Arc<str>,
    /// Resolved `action.force` for this page, snapshotted once when the page
    /// opened (page -> Session -> Run -> `false`), so locator actions never
    /// look up settings per call (ADRs 0023, 0085 and 0140).
    pub(crate) action_force: bool,
    pub(crate) driver: PageDriver,
    /// Its owner (ADR 0146), which a click's input passes through.
    pub(crate) owner: PageOwner,
    /// Where it is, through its table: each call on it runs through it.
    pub(crate) life: PageLife,
    /// Its Run's `timeout.action` and where it was set.
    pub(crate) action_timeout: (SettingLimit, Duration),
    /// Its Run's clock.
    pub(crate) clock: Clock,
    /// How its Session's pages are judged: its Page check, when it declares
    /// one, and whether it may hold a login.
    pub(crate) page_check: Arc<Checking>,
    /// Its Session's marks of main-world injections in Provenance.
    pub(crate) injections: Injections,
    /// Its human-like input state when its Session is `stealth` with
    /// `stealth.human_input` on (ADR 0035).
    pub(crate) human_input: Option<human_input::PageHumanInput>,
    /// The browser family this page's Session runs on.
    pub(crate) browser_family: BrowserFamily,
    /// Consent-set cookies and `localStorage` entries recorded for this
    /// Session, shared with `consent_verdict` for `consent.on_wall: ask`
    /// Human pauses (ADR 0048; #2380).
    pub(crate) accepted_consent: Arc<Mutex<crate::consent_walls::ConsentAcceptedState>>,
    /// The Session's proxy, when any, used to check sticky-exit stability for
    /// Wall refetch eligibility (ADR 0052).
    pub(crate) proxy: Option<Arc<SessionProxy>>,
    /// Whether the Session opened in `access_mode: identified` (ADR 0052).
    pub(crate) identified: bool,
    /// Whether the Session runs on a Profile directory in place or a Borrowed
    /// browser, which counts as logged in to every site for Wall refetch
    /// eligibility (ADRs 0052 and 0056).
    pub(crate) always_logged_in: bool,
    /// Whether the Session runs a headful browser window (or a Borrowed
    /// browser) where a person can see and act on the page directly (#1067).
    pub(crate) visibility: PageVisibility,
    /// The role this page was opened under (`Interactive`, `Pool`, or
    /// `WarmUp`); popups opened by a `PageRole::WarmUp` tab are rejected and
    /// closed before running.
    role: PageRole,
    /// Its admission of the governor's `browser_page` kind, given back once
    /// the page leaves and no call holds it (or returned to a borrowed
    /// [`HeldPlace`] after warm-up).
    pub(super) admission: Arc<PageAdmission>,
    /// Its place among its browser's open pages, left at the same moment.
    in_browser: Arc<InBrowser>,
    /// Number of popups opened by this page that are currently open (ADR 0143).
    #[expect(
        clippy::disallowed_types,
        reason = "per-page open-popup count, never locked or held across `.await` (ADR 0060)"
    )]
    open_popups: Arc<std::sync::atomic::AtomicU32>,
    /// When this page is a popup, decrements its opener's `open_popups` on drop.
    _popup_of: Option<Arc<PopupOfOpener>>,
    /// The `Page.addScriptToEvaluateOnNewDocument` identifier for
    /// `js_injection`'s fingerprint script, so re-apply after a Lent page
    /// detaches replaces it without duplicating scripts (#921).
    pub(crate) fingerprint_script: Arc<crate::sync::Mutex<Option<String>>>,
    /// Session-wide gate blocking subsequent engine actions on any page of the
    /// Session while a Lent page's detach cleanup and restoration are running
    /// (ADR 0089; #921, #4786).
    pub(crate) lend_teardown: LendTeardownGate,
    /// Reference-counted gate tracking live Run-owned lent-page download
    /// watchers for this Run so Run end waits for Borrowed-browser
    /// `Browser.setDownloadBehavior` restoration before closing connections.
    pub(crate) download_watchers: LendTeardownGate,
    /// Per-Session gate tracking live lent-page download watchers started from
    /// this Session so single-Session `cdp_url` closes drain restoration
    /// before closing the WebSocket (#806).
    pub(crate) own_download_watchers: LendTeardownGate,
    /// Signalled before a single-Session `cdp_url` closes its WebSocket on
    /// `session.close` so live download watchers on that browser restore
    /// `Browser.setDownloadBehavior` before disconnecting (#806).
    pub(crate) browser_disconnect: tokio_util::sync::CancellationToken,
    /// Shared reference to the owning Session's post-lend quarantine (#4786).
    pub(super) session_quarantine: Arc<crate::sync::Mutex<Option<LendQuarantine>>>,
    /// Last web origin (`http://` or `https://`) captured on this page, so
    /// cross-origin navigations triggered by clicks or scripts refresh the
    /// departed origin's `localStorage` without adding a capture per click
    /// (#4784).
    pub(crate) last_origin: Arc<crate::sync::Mutex<Option<String>>>,
    /// Per-Session Timeline capture stage (`None` when `trace.keep: never`).
    pub(crate) trace_capture: Option<crate::cdp::TraceCaptureStage>,
    /// Shared Live view screencast frame slot reused by Timeline capture when
    /// a viewer is watching this tab.
    pub(crate) latest_frame: crate::cdp::LatestFrame,
}

impl OpenPage {
    /// Refuses reuse of this Page if either its shared Session or this Page
    /// alone is quarantined after incomplete lend restoration (#4786).
    pub(super) fn check_usable(&self, page_id: &PageId) -> Result<(), CallError> {
        if let Some(quarantine) = self.session_quarantine.lock().as_ref() {
            return Err(session_quarantined_error(&self.session, &quarantine.reason));
        }
        if let Some(reason) = self.owner.lend_quarantine_reason() {
            return Err(page_quarantined_error(&self.session, page_id, &reason));
        }
        Ok(())
    }
}

/// Decrements a page's active popup count when a popup it opened closes.
pub(super) struct PopupOfOpener(
    #[expect(
        clippy::disallowed_types,
        reason = "per-page open-popup count decremented on drop, never locked (ADR 0060)"
    )]
    Arc<std::sync::atomic::AtomicU32>,
);

impl Drop for PopupOfOpener {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "per-page open-popup count, never locked or held across `.await` (ADR 0060)"
)]
pub(super) fn new_popup_counter() -> Arc<std::sync::atomic::AtomicU32> {
    Arc::new(std::sync::atomic::AtomicU32::new(0))
}

/// Shared counter tracking how many Spare-page evictions of a Run are
/// currently closing asynchronously before their governor `Permit` drops.
#[derive(Clone, Default)]
pub(super) struct EvictingSpares(
    #[expect(
        clippy::disallowed_types,
        reason = "single per-Run atomic in-flight eviction count, never locked or held across `.await` (ADR 0060)"
    )]
    Arc<std::sync::atomic::AtomicU32>,
);

impl EvictingSpares {
    pub(super) fn count(&self) -> u32 {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn begin(&self) -> EvictingGuard {
        self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        EvictingGuard(self.clone())
    }
}

/// Decrements [`EvictingSpares`] once the evicted Spare page's `Permit` drops.
pub(super) struct EvictingGuard(EvictingSpares);

impl Drop for EvictingGuard {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Whether a governor sample's `(level, source)` represents memory pressure
/// (`Memory` or `HostMemory` at `Pressure` or `Critical`, ADR 0143).
pub(super) fn is_memory_pressure(
    level: goodfetch_protocol::governor::GovernorLevel,
    source: Option<goodfetch_protocol::governor::PressureSource>,
) -> bool {
    matches!(
        level,
        goodfetch_protocol::governor::GovernorLevel::Pressure
            | goodfetch_protocol::governor::GovernorLevel::Critical
    ) && matches!(
        source,
        Some(
            goodfetch_protocol::governor::PressureSource::Memory
                | goodfetch_protocol::governor::PressureSource::HostMemory
        )
    )
}

impl OpenPage {
    pub(super) fn new(inner: OpenPageInner) -> Self {
        Self(Arc::new(inner))
    }

    /// Returns a copy of this handle with `owner` and `page_check` replaced
    /// for a reused page's next request.
    pub(super) fn for_next_request(&self, owner: PageOwner, page_check: Arc<Checking>) -> Self {
        Self(Arc::new(OpenPageInner {
            owner,
            page_check,
            ..(*self.0).clone()
        }))
    }

    /// The original observation time of this page's current document, if known.
    pub(crate) fn observed_at(&self) -> Option<std::time::SystemTime> {
        self.owner.observed_at(&self.clock)
    }

    /// Its governor `browser_page` admission.
    pub(super) fn admission(&self) -> &PageAdmission {
        &self.admission
    }

    /// Whether any popup opened by this page is still open.
    pub(super) fn has_open_popup(&self) -> bool {
        self.open_popups.load(std::sync::atomic::Ordering::Acquire) > 0
    }

    /// Records one popup opened by this page until the returned guard drops.
    pub(super) fn track_popup(&self) -> Arc<PopupOfOpener> {
        self.open_popups
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Arc::new(PopupOfOpener(Arc::clone(&self.open_popups)))
    }
}

impl OpenPage {
    /// Live Wall refetch eligibility computed from Session state (ADR 0052).
    pub(crate) fn refetch_eligibility(
        &self,
        holds_login: bool,
    ) -> crate::wall_state::RefetchEligibility {
        crate::wall_state::RefetchEligibility {
            logged_in: holds_login || self.always_logged_in,
            identified: self.identified,
            exit_kept: self.proxy.as_deref().is_none_or(SessionProxy::keeps_exit),
        }
    }

    /// Its lease, when a handler's page: the attempt whose commands it
    /// sends for the request it serves now (ADR 0106's window).
    pub(crate) fn lease(&self) -> Option<Arc<dyn LeaseCheck>> {
        self.driver.value().lease().cloned()
    }

    /// Holds the page's browser from being recycled or shed until the
    /// returned hold drops (ADR 0040): used by Human pauses, Live view, and
    /// raw CDP attach.
    pub(crate) fn hold(&self, by: PageHold) -> crate::pool::Hold {
        self.in_browser.hold(by)
    }

    /// Marks sent each body of the page's attempt, or of its Run outside
    /// any attempt, that nothing was sent for yet, before `command`, which
    /// may change the page or a site, goes out (ADR 0106).
    ///
    /// # Errors
    ///
    /// `run_state_unavailable` when the mark could not be written:
    /// `command` must not go out.
    pub(crate) async fn sending(&self, command: &str) -> Result<(), CallError> {
        self.run
            .send_window
            .sending(self.lease().as_deref(), command)
            .await
    }
}

// The Run a raw call names by a page or a Session, whose trace records it
// (ADR 0099).
impl RunOfCall for Sessions {
    fn page_run<'a>(
        &'a self,
        page_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
        let found = self.index.page_run(&PageId(page_id.to_owned()));
        Box::pin(std::future::ready(found))
    }

    fn session_run(&self, session_id: &str) -> Option<RunId> {
        parse_session_id(&SessionId(session_id.to_owned())).map(|(run_id, _)| run_id)
    }

    fn session_settings<'a>(
        &'a self,
        session_id: &'a str,
        context: &'a CallContext,
    ) -> SessionSettingsAnswer<'a> {
        Box::pin(async move {
            let session = SessionId(session_id.to_owned());
            let open = match self.session(&session, context).await {
                Ok(open) => open,
                Err(error) => return Some(Err(error)),
            };
            if let Err(error) = open.life.call().await {
                return Some(Err(error));
            }
            Some(Ok(SessionSettingsInfo {
                run_id: open.run.identity.id().clone(),
                settings: open.settings.clone(),
                source: open.own_source.clone(),
            }))
        })
    }
}

/// The ID of the Session at `position` of the Run `run`.
fn session_id(run: &RunId, position: u32) -> SessionId {
    SessionId(format!("{run}{SESSION_MARK}{position}"))
}

/// The Run and the position a Session's ID names, if it is one the engine
/// gives.
fn parse_session_id(session: &SessionId) -> Option<(RunId, u32)> {
    let (run, position) = session.0.rsplit_once(SESSION_MARK)?;
    if position.is_empty() || !position.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((RunId::parse(run).ok()?, position.parse().ok()?))
}

/// The identity and the powers of `run` its pages' events take (ADR 0145).
pub(crate) fn events_run(run: &BrowserRun) -> page_events::RunPowers {
    page_events::RunPowers {
        identity: run.identity.clone(),
        files: run.files.clone(),
        secrets: run.keys.secrets().clone(),
        trace: run.trace.clone(),
        progress: Some(run.progress.clone()),
        navigation_provenance: run.navigation_provenance.clone(),
        purpose: run.purpose,
    }
}

/// The identity and the powers of `run` its pages' interception takes
/// (ADR 0145).
pub(crate) fn interception_run(run: &BrowserRun) -> RunPowers {
    RunPowers::new(
        run.identity.clone(),
        run.state.clone(),
        run.trace.clone(),
        run.warnings.clone(),
        run.keys.secrets().clone(),
        run.governor.clone(),
    )
    .with_charging(run.charging.clone())
    .with_blocking_off(run.engine.blocking_off().clone())
}

/// The identity and the powers of `run` a Session's egress relay takes
/// (ADR 0145), its tasks starting on `tasks`, the Session's owner's
/// (ADR 0146).
fn relay_run(run: &BrowserRun, tasks: &TaskStarter) -> egress_relay::RunPowers {
    egress_relay::RunPowers {
        identity: run.identity.starting_on(tasks),
        trace: run.trace.clone(),
        refusals: run.engine.refusals(),
    }
}

/// The identity and the powers of `run` a Session's proxy takes (ADR
/// 0145), its tasks starting on `tasks`, the Session's owner's (ADR 0146).
fn proxy_run(run: &BrowserRun, tasks: &TaskStarter) -> proxy::RunPowers {
    proxy::RunPowers {
        identity: run.identity.starting_on(tasks),
        secrets: run.keys.secrets().clone(),
        politeness: run.politeness.clone(),
        charging: run.charging.clone(),
        refusals: run.engine.refusals(),
        plugins: Arc::clone(&run.plugins),
    }
}

/// The failure of a read or write of `run`'s state.
pub(crate) fn unavailable(
    run: &BrowserRun,
    error: &impl std::fmt::Display,
    context: &CallContext,
) -> CallError {
    goodfetch_engine::run::run_error(
        RunError::Unavailable {
            run_id: run.identity.id().clone(),
            folder: run.identity.folder().to_owned(),
            error: error.to_string(),
        },
        context,
    )
}

/// The failure of a read or write of `run`'s state when the cause is a
/// [`RunStateError`]: a clean Run stop that closed the writer after
/// `write_last` raises [`run_stopped`] instead of `run_state_unavailable`
/// (ADR 0113), while writer panics and storage/fencing errors still surface as
/// `run_state_unavailable`.
pub(crate) fn unavailable_state(
    run: &BrowserRun,
    error: &RunStateError,
    context: &CallContext,
) -> CallError {
    if matches!(error, RunStateError::Closed)
        && run.identity.owner().is_cancelled()
        && run.state.is_stopped_cleanly()
    {
        return run_stopped(&run.identity);
    }
    unavailable(run, error, context)
}

/// Reserves one `requests` Usage unit for a network navigation on `run`,
/// refusing with `limit_reached` when the Run's Limit is exhausted (ADRs 0041
/// and 0046, issue 3416).
pub(crate) async fn reserve_request(
    run: &BrowserRun,
    context: &CallContext,
) -> Result<Reservation, CallError> {
    run.charging
        .reserve(REQUESTS, None, 1)
        .await
        .map_err(|error| match error {
            ChargeError::Refused(LedgerRefusal::Reached(reached)) => limit_reached(&reached),
            ChargeError::Refused(LedgerRefusal::NotUnderstood(limit)) => {
                limit_not_understood(*limit)
            }
            ChargeError::Refused(
                refusal @ (LedgerRefusal::LeadUnreachable(_) | LedgerRefusal::Ledger(_)),
            ) => unavailable(run, &refusal, context),
            ChargeError::State(error) => unavailable_state(run, &error, context),
        })
}

/// Settles a navigation's `requests` reservation at 0 for a Response cache hit
/// and 1 for a live network fetch (ADR 0046, issue 803).
pub(crate) async fn settle_request(
    run: &BrowserRun,
    reservation: Option<Reservation>,
    cache_hit: bool,
) {
    if let Some(reservation) = reservation {
        let _ = run
            .charging
            .settle(reservation, u64::from(!cache_hit))
            .await;
    }
}

/// Refuses to open a page whose value's lease ended, before any command
/// leaves for it, the one that opens its target included (ADR 0087): the
/// lease check's own error.
fn lease_holds(value: &PageValue) -> Result<(), CallError> {
    match value.lease() {
        Some(lease) => lease
            .check()
            .map_err(|ended| lease.withheld(ended, CREATE_TARGET)),
        None => Ok(()),
    }
}

impl Sessions {
    /// Returns the most recently opened active page belonging to `run`, if any,
    /// for capturing visual frames and DOM snapshots on declared Effects
    /// (ADRs 0031 and 0145).
    pub(crate) fn active_page_for_run(&self, run: &RunId) -> Option<(PageId, OpenPage)> {
        self.index.pages_of(run).into_iter().last()
    }

    /// Admits a `BrowserPage` permit from `run`'s Resource governor (ADR 0040):
    /// fast-paths when capacity is free, otherwise evicts the Run's oldest Spare
    /// page if one exists (`session_waited`, ADR 0143), names the wait on the
    /// lease without renewing it, logs at `info`, emits
    /// `governor.waiting_for_admission` so Clients can distinguish governor
    /// throttling from a hang (FQ107), and re-checks the lease once admitted.
    pub(in crate::sessions) async fn admit_browser_page(
        &self,
        run: &BrowserRun,
        value: &PageValue,
        events: &goodfetch_engine::events::Events,
        evicting: &EvictingSpares,
    ) -> Result<goodfetch_engine::governor::Permit, CallError> {
        if let Some(permit) = run.governor.share().try_admit(WorkKind::BrowserPage) {
            return Ok(permit);
        }
        // Evict the Run's oldest Spare page (if any) so another Session waiting
        // for a browser page gets its place once that Spare page finishes
        // closing (ADR 0143; #2182).
        let _ = self.evict_oldest_spare(
            run.identity.id(),
            spare::SpareCloseReason::SessionWaited,
            evicting,
        );
        let cancel = run.identity.owner().child_token();
        let stopped = || {
            CallError::new(
                &RUN_NOT_FOUND,
                format!(
                    "The Run `{}` stopped while waiting for Resource governor admission.",
                    run.identity.id()
                ),
                &RunDetails {
                    run_id: run.identity.id().clone(),
                    path: None,
                },
            )
        };
        // Wait out the governor's initial startup sample (`system_info().is_none()`
        // and `target == 0`) before announcing a pressure wait. Once the first
        // sample arrives, a `target == 0` under `floor = 0` memory pressure still
        // announces `waiting_for_admission`.
        if run.governor.system_info().is_none()
            && run.governor.share().usage(WorkKind::BrowserPage).1 == 0
        {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(stopped()),
                () = run.governor.share().turn(WorkKind::BrowserPage) => {}
                () = run.governor.wait_for_first_sample() => {}
            }
            if let Some(permit) = run.governor.share().try_admit(WorkKind::BrowserPage) {
                return Ok(permit);
            }
        }
        let _waiting = value
            .lease()
            .map(|lease| lease.admission_wait(WorkKind::BrowserPage));
        let info = run.governor.waiting_info(WorkKind::BrowserPage);
        tracing::info!(
            run_id = %run.identity.id(),
            work_kind = %info.work_kind.as_str(),
            level = ?info.level,
            in_use = info.in_use,
            target = info.target,
            "waiting for Resource governor admission to open a browser page"
        );
        events
            .publish(
                &goodfetch_protocol::governor::WAITING_FOR_ADMISSION,
                Some(run.identity.id().as_str()),
                &info,
            )
            .await;
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(stopped()),
            permit = run.governor.share().admit(WorkKind::BrowserPage) => permit,
        };
        lease_holds(value)?;
        Ok(permit)
    }
}

/// What the engine opens a page of its own in a Session for
/// ([`Sessions::engine_page`]), which says what a move of the Session then
/// would race: storage a program's navigation has yet to write is not carried
/// (ADR 0040).
#[derive(Clone, Copy, Debug)]
pub(crate) enum EngineWork {
    /// A request the program or a crawl sent: a move races any navigation
    /// in flight on the Session's pages, from its call to its page's `load`.
    Request,
    /// Reading for a document that just arrived in one of the Session's
    /// pages, whose scripts may still be writing, whether or not its
    /// navigation call has answered: a move always races them.
    ArrivingDocument,
}

/// A page of a Session that the engine drives itself
/// ([`Sessions::engine_page`]): closed, and its place in its browser given
/// back, once its caller closes it or drops it, a cancelled call's
/// included, so no tab stays open in the Session's browser. It is a child
/// of its Session's owner, which reads its events and runs its close when
/// it is dropped: nothing of it runs on the Run.
pub(crate) struct EnginePage {
    driver: PageDriver,
    /// Its place in its browser, until it closes.
    in_browser: Option<InBrowser>,
    /// Its Session's owner, which its close runs on when it is dropped.
    owner: TaskStarter,
    /// Whether `browser_fetch` continued a document response into Blink, so
    /// teardown must stop Blink's parser and block paused subresources before
    /// `Target.closeTarget` detaches `Fetch` (issue 1636).
    document_continued: bool,
    /// Whether `CdpPage::isolate_opening` has already run on this page
    /// (ADR 0143; #3266).
    isolated: bool,
    /// Cumulative decoded body bytes retained in Chromium's durable message
    /// buffer across reused hops on this page (#4467).
    retained_body_bytes: u64,
}

impl EnginePage {
    /// Its driver.
    pub(crate) fn driver(&self) -> &PageDriver {
        &self.driver
    }

    /// Its driver and a mutable flag set by `browser_fetch` once a document
    /// response is handed to Blink (and cleared if the target is lost first).
    pub(crate) fn fetch_parts(&mut self) -> (&PageDriver, &mut bool) {
        (&self.driver, &mut self.document_continued)
    }

    /// Shares `other`'s permit-wait tracker with this engine page's driver so
    /// verification permit waits also suspend `other`'s navigation deadline
    /// (ADR 0093, #4914).
    pub(crate) fn share_waits_of(&mut self, other: &PageDriver) {
        self.driver.share_waits_of(other);
    }

    /// Its driver, document-continued flag, and whether `isolate_opening` has
    /// already run on this kept hop page (ADR 0143; #3266).
    pub(crate) fn hop_fetch_parts(&mut self) -> (&PageDriver, &mut bool, &mut bool) {
        (
            &self.driver,
            &mut self.document_continued,
            &mut self.isolated,
        )
    }

    /// Records decoded body bytes read from this hop page so `release_hop_page`
    /// closes the target once cumulative retained bytes reach its ceiling
    /// (#4467).
    pub(crate) fn record_retained_body(&mut self, bytes: usize) {
        self.retained_body_bytes = self
            .retained_body_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }

    /// Closes it now, stopping subresources first if a document was handed to
    /// Blink.
    pub(crate) async fn close(mut self) {
        if self.in_browser.is_some() {
            if self.document_continued {
                crate::cdp::CdpPage::of(&self.driver)
                    .stop_subresources()
                    .await;
                self.document_continued = false;
            }
            self.driver.close().await;
            drop(self.in_browser.take());
        }
    }

    /// Fails `paused` with `AbortReason::Aborted` and closes this page in the
    /// background, used when a pending browser-fetch body is dropped unread
    /// (issue 1632).
    pub(crate) fn close_failing(mut self, paused: crate::cdp::PausedId) {
        if let Some(in_browser) = self.in_browser.take() {
            let driver = self.driver.clone();
            self.owner.spawn(async move {
                let _ = crate::cdp::CdpPage::of(&driver)
                    .fail(
                        &paused,
                        goodfetch_protocol::page::route::AbortReason::Aborted,
                    )
                    .await;
                driver.close().await;
                drop(in_browser);
            });
        }
    }
}

impl Drop for EnginePage {
    fn drop(&mut self) {
        if let Some(in_browser) = self.in_browser.take() {
            let driver = self.driver.clone();
            let stop = self.document_continued;
            self.owner.spawn(async move {
                if stop {
                    crate::cdp::CdpPage::of(&driver).stop_subresources().await;
                }
                driver.close().await;
                drop(in_browser);
            });
        }
    }
}

/// Verifies that machine Live view settings permit the `window` tier
/// (`live_view.enabled == true` and `live_view.tier != "screencast"`).
async fn check_focus_window_settings(
    settings: &goodfetch_engine::settings::Settings,
) -> Result<(), CallError> {
    let machine = settings.snapshot().await;
    let resolved = machine.resolved().map_err(|error| {
        CallError::new(
            &SETTING_INVALID,
            format!("Live view settings cannot be resolved: {error}"),
            &SettingInvalidDetails {
                key: LIVE_VIEW_ENABLED.name.to_owned(),
                layer: None,
                reason: error.to_string(),
                limit: None,
                fix: Some(
                    "fix the invalid machine configuration or Operator policy file and retry"
                        .to_owned(),
                ),
            },
        )
    })?;
    let live_view_enabled: bool = get_or_default(Some(resolved), &LIVE_VIEW_ENABLED);
    if !live_view_enabled {
        let layer = resolved
            .effective(&LIVE_VIEW_ENABLED)
            .map_or(SettingsLayer::Default, |effective| effective.layer);
        return Err(CallError::new(
            &CAPABILITY_UNAVAILABLE,
            "Live view is disabled (`live_view.enabled = false`), so `session focus-window` is unavailable",
            &CapabilityUnavailableDetails {
                key: LIVE_VIEW_ENABLED.name.to_owned(),
                layer,
                kind: "live_view".to_owned(),
                fix: "set `live_view.enabled = true`".to_owned(),
            },
        ));
    }
    let live_view_tier: &str = get_or_default(Some(resolved), &LIVE_VIEW_TIER);
    if live_view_tier == "screencast" {
        let layer = resolved
            .effective(&LIVE_VIEW_TIER)
            .map_or(SettingsLayer::Default, |effective| effective.layer);
        return Err(CallError::new(
            &CAPABILITY_UNAVAILABLE,
            "Live view tier is set to `screencast` (`live_view.tier = \"screencast\"`), which disables the `window` tier",
            &CapabilityUnavailableDetails {
                key: LIVE_VIEW_TIER.name.to_owned(),
                layer,
                kind: "live_view".to_owned(),
                fix: "set `live_view.tier = \"auto\"` to allow the `window` tier".to_owned(),
            },
        ));
    }
    Ok(())
}

impl Sessions {
    /// The engine's Sessions, whose browsers `launcher` starts from `pins`,
    /// under `interception`, their pages' open dialogs in `dialogs`, each page's
    /// value and response observer from `handler_pages`.
    pub(crate) fn new(
        (pins, launcher): (Vec<PinnedArtifact>, Launcher),
        interception: Interception,
        dialogs: Dialogs,
        approvals: Approvals,
        handler_pages: Arc<dyn HandlerPages>,
    ) -> Self {
        let owner = goodfetch_engine::sync::OwnerSlot::new();
        let state_owner = owner.state_owner();
        Self {
            owner,
            index: Index::owned(state_owner),
            page_ids_given: Arc::new(crate::sync::AtomicU64::new(0)),
            pins,
            launcher,
            interception,
            consent: Consent::default(),
            dialogs,
            approvals,
            handler_pages,
            recovery_ledger: SessionRecoveryLedger::default(),
        }
    }

    /// Returns the Run [`ReportPart`](goodfetch_engine::runs::ReportPart)
    /// emitting `session_recovery`, `session_recovery_unconfirmed`, and
    /// `needs_review` whenever a Session has unconfirmed recovery (#4785).
    pub(crate) fn recovery_report_part(&self) -> SessionRecoveryReportPart {
        SessionRecoveryReportPart(self.recovery_ledger.clone())
    }

    /// Its open Sessions' tabs, as the Live view watches them.
    pub(crate) fn watched(&self) -> WatchedTabs {
        self.index.watched()
    }

    /// The owner of the open page `page_id`, if it is open.
    pub(crate) fn page_owner(&self, page_id: &PageId) -> Option<PageOwner> {
        self.index.page(page_id).map(|page| page.owner.clone())
    }

    /// The wait until no init script of the open page `page_id` is on its way
    /// in or out; none while none is, or for a page that is not open.
    pub(crate) fn page_settling(
        &self,
        page_id: &PageId,
    ) -> Option<impl Future<Output = ()> + Send + use<>> {
        self.page_owner(page_id)?.init_scripts_settling()
    }

    /// The wait until no `page.on` of the open page `page_id` sent before now
    /// is still turning `Runtime` on; none while none is, or for a page that
    /// is not open.
    pub(crate) fn page_arming(
        &self,
        page_id: &PageId,
    ) -> Option<impl Future<Output = ()> + Send + use<>> {
        self.page_owner(page_id)?.events_arming()
    }

    /// The request a Session's browser sends for a document, read from
    /// the build it would launch, pinned or installed, for `run`.
    pub(crate) async fn document_request(
        &self,
        run: &RunIdentity,
    ) -> Result<Option<DocumentRequest>, Unread> {
        DocumentRequest::of_browser(&self.pins, run).await
    }

    fn browser_pins(&self, context: &CallContext) -> Pins {
        Pins {
            pinned_by: PinnedBy {
                product: context.identity().product,
                product_version: context.identity().product_version.clone(),
            },
            artifacts: self.pins.clone(),
        }
    }

    /// Whether a browser can be started for `run` without downloading a
    /// missing build into the Browser cache (ADR 0048; issue 1638).
    pub(crate) async fn browser_available(&self, run: &BrowserRun, context: &CallContext) -> bool {
        if run.identity.is_strict_http() {
            return false;
        }
        crate::cdp::launch::is_installed(
            &run.identity,
            &self.launcher,
            context.engine().home(),
            &self.browser_pins(context),
        )
        .await
    }

    fn claim_reached_borrowed_browser(&self, open: &Session) -> Result<(), CallError> {
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        if open.borrowed.borrowed_browser_verified.get().is_some() {
            return Ok(());
        }
        if let Some(reached_key) = open.seat.reached_browser_key() {
            let mut key_slot = open.borrowed.borrowed_browser_key.lock();
            if let Some(failed) = open.reopen_failed.get() {
                return Err(failed.clone());
            }
            if key_slot.is_none() {
                let key = self.index.claim_borrowed_key(
                    open.run.identity.id(),
                    reached_key.to_owned(),
                    open.borrowed_source.unwrap_or("cdp_url"),
                )?;
                *key_slot = Some(key);
            }
        }
        Ok(())
    }

    fn release_borrowed_browser_key(&self, open: &Session) {
        if let Some(key) = open.take_borrowed_browser_key() {
            self.index
                .release_borrowed_browser(open.run.identity.id(), &key);
        }
    }

    async fn rollback_opened_session(
        &self,
        session: &SessionId,
        open: &Session,
        release_borrowed_key: bool,
        close_seat: bool,
    ) {
        let borrowed_key = release_borrowed_key
            .then(|| open.take_borrowed_browser_key())
            .flatten();
        self.index.session_ended(session, open, borrowed_key, false);
        open.interception.close();
        if close_seat {
            open.seat.close().await;
        }
        open.seat.release_provider_permit().await;
        open.release_saved_identity_pin().await;
        open.owner.stop().await;
    }

    /// Ensures a Borrowed browser Session has claimed any single browser
    /// instance it reaches (including lazily discovered `http(s)://`
    /// `cdp_url` endpoints) and activated its external-driver guard before any
    /// Session operation reads or mutates `open.seat`. On `browser_borrowed`
    /// conflict or external-driver failure, permanently fails the Session and
    /// closes/disconnects `open.seat` so no unclaimed handle remains usable.
    async fn ensure_borrowed_browser_claimed(&self, open: &Session) -> Result<(), CallError> {
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        if open.persistence.recorded_source_base.borrowed.is_none()
            || open.borrowed.borrowed_browser_verified.get().is_some()
        {
            return Ok(());
        }
        let _guard = open.borrowed.borrowed_claim_lock.lock().await;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        if open.borrowed.borrowed_browser_verified.get().is_some() {
            return Ok(());
        }
        let needs_claim = open.borrowed.borrowed_browser_key.lock().is_none();
        if needs_claim {
            if let Err(error) = open.seat.open().await {
                if let Some(failed) = open.reopen_failed.get() {
                    return Err(failed.clone());
                }
                return Err(open.life.settled(error).await);
            }
            if let Err(error) = self.claim_reached_borrowed_browser(open) {
                let _ = open.reopen_failed.set(error.clone());
                open.seat.close().await;
                open.seat.release_provider_permit().await;
                return Err(error);
            }
        }
        if let Err(error) = open.ensure_external_driver().await {
            let _ = open.reopen_failed.set(error.clone());
            self.release_borrowed_browser_key(open);
            open.seat.close().await;
            open.seat.release_provider_permit().await;
            return Err(error);
        }
        let _ = open.borrowed.borrowed_browser_verified.set(());
        Ok(())
    }

    /// Opens a page in the default Session of the live Run `run_id`, opened
    /// now when the Run has none; `closed` once it is closed.
    pub(crate) async fn new_default_page(
        &self,
        run_id: &RunId,
        settings: &Map<String, Value>,
        attempt: Option<&goodfetch_protocol::page::PageAttempt>,
        context: &CallContext,
    ) -> Result<PageOpened, CallError> {
        let run = live(run_id, context).await?;
        if run.identity.is_strict_http() {
            return Err(strict_http_browser_required(RUN_NEW_PAGE.name));
        }
        let page_own = page_settings(settings, &run, context)?;
        validate_strict_replay_override(&run, &[&page_own], None, context).await?;
        let named = named_source(&run, None, None, context);
        let (identity, emulation) =
            session_plans(&Values::default(), &run.identity, named.as_ref(), context)?;
        let opened = opening_source(
            &run,
            &Values::default(),
            named,
            &self.pins,
            &self.approvals,
            context,
        )
        .await?;
        self.reach(&run, context).await?;
        let run = self.share_run_walls(&run);
        let default = self.index.default_session_cell(&run.identity)?;
        let position = *default
            .get_or_try_init(|| {
                self.open_held(
                    &run,
                    &opened,
                    SessionPlans {
                        identity: &identity,
                        emulation: &emulation,
                    },
                    Opener::Default,
                    context,
                )
            })
            .await?;
        if self.index.check_session_closed(&run.identity, position)? {
            return Err(CallError::new(
                &CLOSED,
                format!(
                    "the default Session of the Run `{}` is closed: open a Session of its own with `run.new_session`",
                    run.identity.id()
                ),
                &json!({ "session_id": session_id(run.identity.id(), position) }),
            ));
        }
        let session = session_id(run.identity.id(), position);
        Box::pin(self.new_page(
            &session,
            settings,
            &HeldPlace::default(),
            PageOpening::from_attempt(attempt),
            context,
        ))
        .await
    }

    /// Opens a page in the Session `session`, once the governor admits one
    /// more browser page, or in the place `held` if it holds one; `closed`
    /// when the Session is closed.
    pub(crate) async fn new_page(
        &self,
        session: &SessionId,
        settings: &Map<String, Value>,
        held: &HeldPlace,
        opening: PageOpening<'_>,
        context: &CallContext,
    ) -> Result<PageOpened, CallError> {
        self.open_page(
            session,
            settings,
            held,
            PageRole::Interactive,
            opening,
            context,
        )
        .await
    }

    /// Opens a page in `session`, reusing a Spare page held by `session` first
    /// when `role` is [`PageRole::Pool`] with `reuse_spare: true` (ADR 0143; #2182).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(session_id = %session.0, page_id = tracing::field::Empty))]
    async fn open_page(
        &self,
        session: &SessionId,
        settings: &Map<String, Value>,
        held: &HeldPlace,
        role: PageRole,
        opening: PageOpening<'_>,
        context: &CallContext,
    ) -> Result<PageOpened, CallError> {
        let open = self.session(session, context).await?;
        if open.run.identity.is_strict_http() {
            return Err(strict_http_browser_required(SESSION_NEW_PAGE.name));
        }
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        let settings = page_settings(settings, &open.run, context)?;
        validate_strict_replay_override(&open.run, &[&open.settings, &settings], None, context)
            .await?;
        let settings = extractor_installed(settings, &open.run, context).await?;
        open.lend.lend_teardown.wait().await;
        open.life.call().await?;
        open.check_usable(session)?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        let run = Arc::clone(&open.run);
        if let Some(proxy) = &open.proxy {
            proxy.warn_if_outlived(&run.warnings, session).await;
        }
        let value = self
            .handler_pages
            .value(run.identity.id(), session, opening);
        lease_holds(&value)?;
        if matches!(role, PageRole::Pool { reuse_spare: true }) {
            let reader = self
                .handler_pages
                .reader(run.identity.id(), session, opening);
            let observer = self
                .handler_pages
                .observer(run.identity.id(), session, opening);
            if let Some(page) = self
                .try_take_spare_page(session, &open, &value, reader, observer)
                .await?
            {
                // The Spare page already holds its governor admission; drop
                // any extra pre-admitted permit carried in `held`.
                drop(held.take());
                tracing::Span::current().record("page_id", page.0.as_str());
                mark_egress(&open, session).await;
                return Ok(PageOpened {
                    page_id: page,
                    session_id: session.clone(),
                });
            }
        }
        let admission = match held.take() {
            Some(permit) if role == PageRole::WarmUp => {
                Arc::new(PageAdmission::borrowed(permit, held.clone()))
            }
            Some(permit) => Arc::new(PageAdmission::owned(permit)),
            None => Arc::new(PageAdmission::owned(
                self.admit_browser_page(&run, &value, context.events(), &open.evicting_spares)
                    .await?,
            )),
        };
        let open_session = Arc::clone(&open);
        let clock = run.identity.clock();
        let mut budget = OpenBudget::new(page_open_deadline(&run.identity), clock);
        // Interactive and pool pages both open visible (`Visibility::Visible`)
        // so `window.innerHeight` and `IntersectionObserver` work; only
        // engine-only `browser_fetch` hops open `Visibility::Hidden` (#1608,
        // #2100).
        // The whole non-launch opening of a page — making or moving its
        // Session's browser context (with recycle carry-over), creating and
        // preparing its target, and taking it into the Session — is bounded
        // by `timeout.navigation`, while bringing up a browser stays under
        // `timeout.launch` (ADR 0080, #2683, #2813).
        // A Session closed while the page waited, or whose browser went
        // under it, raises what its table says now (#697, S8, S9).
        let (driver, in_browser) =
            match Box::pin(open.seat.new_page(Visibility::Visible, &mut budget)).await {
                Ok(opened) => opened,
                Err(error) => return Err(open_session.life.settled(error).await),
            };
        let driver = driver
            .with_value(value, clock)
            .with_progress(run.progress.clone(), clock)
            .with_reader(
                self.handler_pages
                    .reader(run.identity.id(), session, opening),
            );
        // Its set-up is the rest of its opening (ADR 0140's C7).
        let adopting = session_pages::Adopting {
            observer: self
                .handler_pages
                .observer(run.identity.id(), session, opening),
            settings,
            open,
            page: session_pages::Unadopted::new(driver, in_browser, Arc::clone(&run)),
            admission,
            role,
            events: context.events().clone(),
            popup_of: None,
        };
        let adopted = match Box::pin(budget.within(counted_as_opening(
            run.identity.metrics().counted_work(),
            self.take_in(adopting),
        )))
        .await
        {
            Ok(result) => result?,
            Err(timeout) => return Err(open_session.life.settled(timeout).await),
        };
        // Post-registration popup wiring and `SESSION_PAGE` publication run
        // outside `budget` so a committed page never returns
        // `deadline_exceeded`.
        let page = Box::pin(self.finish_adopt(adopted, role != PageRole::WarmUp)).await;
        tracing::Span::current().record("page_id", page.0.as_str());
        mark_egress(&open_session, session).await;
        Ok(PageOpened {
            page_id: page,
            session_id: session.clone(),
        })
    }

    /// Closes the Session `session`: its pages and its browser context
    /// close, and its pages' admissions go back; a Session closed already,
    /// or ended with its Run, stays as it is (ADR 0078).
    /// Returns the live [`BrowserRun`] for `run_id`.
    pub(crate) async fn live_run(
        &self,
        run_id: &RunId,
        context: &CallContext,
    ) -> Result<Arc<BrowserRun>, CallError> {
        live(run_id, context).await
    }

    /// Returns the shared [`RunUploads`](crate::uploads::RunUploads) registry
    /// for `run`, creating it lazily (seeded past any prior staged directories
    /// on disk after `run.resume`) and removing `<run_folder>/uploads/` when
    /// the Run ends (ADRs 0056 and 0085).
    pub(crate) async fn run_uploads(&self, run: &Arc<BrowserRun>) -> crate::uploads::RunUploads {
        let run_id = run.identity.id().clone();
        if let Some(existing) = self.index.run_uploads(&run_id) {
            return existing;
        }
        let fresh = crate::uploads::RunUploads::open(&run.identity).await;
        let (uploads, created) = self.index.get_or_insert_run_uploads(run_id, fresh);
        if created {
            let index = self.index.clone();
            let identity = run.identity.clone();
            let stopping = run.identity.owner().child_token();
            run.identity.spawn(async move {
                stopping.cancelled().await;
                if index.remove_run_uploads_if_unreached(identity.id()) {
                    crate::uploads::remove_run_uploads_dir(&identity).await;
                }
            });
        }
        uploads
    }

    /// Unregisters one `run.borrow()` relayed browser from `session` when that
    /// borrow call ends so sibling borrows keep driving the Session.
    pub(crate) fn release_relayed_browser(
        &self,
        session: &SessionId,
        browser: &Arc<crate::cdp::driver::BorrowedBrowser>,
    ) {
        if let Some(open) = self.index.session(session) {
            open.seat.release_relayed_browser(browser);
        }
    }

    /// Attaches an existing page target in a borrowed Session (`run.borrow(page)`).
    pub(crate) async fn attach_relayed_page(
        &self,
        session: &SessionId,
        browser: Arc<crate::cdp::driver::BorrowedBrowser>,
        target_id: String,
        context: &CallContext,
    ) -> Result<PageId, CallError> {
        let open = self.session(session, context).await?;
        open.life.call().await?;
        let run = Arc::clone(&open.run);
        let settings = page_settings(&Map::new(), &run, context)?;
        let value = self
            .handler_pages
            .value(run.identity.id(), session, PageOpening::Program);
        lease_holds(&value)?;
        let admission = self
            .admit_browser_page(&run, &value, context.events(), &open.evicting_spares)
            .await?;
        let (driver, in_browser) = match open.seat.attach_existing_page_on(browser, target_id).await
        {
            Ok(opened) => opened,
            Err(error) => return Err(open.life.settled(error).await),
        };
        let driver = driver
            .with_value(value, run.identity.clock())
            .with_progress(run.progress.clone(), run.identity.clock())
            .with_reader(self.handler_pages.reader(
                run.identity.id(),
                session,
                PageOpening::Program,
            ));
        let open_session = Arc::clone(&open);
        let page = counted_as_opening(
            run.identity.metrics().counted_work(),
            self.adopt(session_pages::Adopting {
                observer: self.handler_pages.observer(
                    run.identity.id(),
                    session,
                    PageOpening::Program,
                ),
                settings,
                open,
                page: session_pages::Unadopted::new(driver, in_browser, Arc::clone(&run)),
                admission: Arc::new(PageAdmission::owned(admission)),
                role: PageRole::Interactive,
                events: context.events().clone(),
                popup_of: None,
            }),
        )
        .await?;
        mark_egress(&open_session, session).await;
        Ok(page)
    }

    /// Brings a headful desktop browser Session's real window to the front
    /// (the Live view `window` tier, ADR 0031) and records the takeover in
    /// the Audit log.
    pub(crate) async fn focus_window(
        &self,
        session_id: &SessionId,
        context: &CallContext,
    ) -> Result<SessionWindowFocused, CallError> {
        let open = self.session(session_id, context).await?;
        open.life.call().await?;
        check_focus_window_settings(open.run.engine.settings()).await?;
        if !session_pages::is_visible_headful(
            open.borrowed_source.is_some(),
            open.window,
            cfg!(target_os = "linux"),
            open.run.engine.host_has_display(),
        ) {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Session `{}` has no visible headful desktop browser window; `session focus-window` brings a headful desktop browser window to the front",
                    session_id.0
                ),
            ));
        }
        let Some((page_id, page)) = open.pages.newest() else {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Session `{}` has no open page to bring to the front",
                    session_id.0
                ),
            ));
        };
        page.driver.bring_to_front().await?;
        let origin = goodfetch_engine::audit::Origin {
            actor: goodfetch_protocol::audit::Actor::Person {
                name: open.run.engine.person().to_owned(),
            },
            surface: Some(context.surface()),
            layer: None,
            run_id: Some(open.run.identity.id().clone()),
        };
        let now = jiff::Timestamp::try_from(open.run.identity.point_in_time())
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        let details = json!({
            "session_id": session_id.0,
            "page_id": page_id.0,
            "tier": "window",
            "forced": false,
        });
        if let Err(error) = open
            .run
            .engine
            .audit()
            .record(&origin, &LIVE_VIEW_CONTROL_TAKEN, details, now)
            .await
        {
            tracing::warn!(%error, session_id = %session_id.0, "could not record window control takeover in Audit log");
        }
        Ok(SessionWindowFocused {
            session_id: session_id.clone(),
            page_id,
            tier: LiveViewTier::Window,
        })
    }

    pub(crate) async fn close(
        &self,
        session: &SessionId,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let open = match self.session(session, context).await {
            Ok(open) => open,
            Err(error) => {
                return if self.was_closed(session) || ended_with_its_run(session, context).await {
                    Ok(())
                } else {
                    Err(error)
                };
            }
        };
        let effect = open.life.apply(SessionEvent::Close, None)?;
        self.end_session(&open, session, effect, context).await
    }

    /// Opens a page in the Session a crawl's Session pool names `pooled`
    /// in the live Run `run_id`, opening that Session first when it has no
    /// browser context yet: from its source, `Some(None)` for a fresh one,
    /// or else from the Run's `session.source` (ADR 0093), its egress relay
    /// bound to the rotation position the pool gave it. The Session is the
    /// pool's (ADR 0088): only [`Sessions::retire`] ends it, besides its
    /// Run; `closed` once it is retired.
    pub(crate) async fn new_pool_page(
        &self,
        run_id: &RunId,
        pooled: &PooledSession,
        reuse_spare: bool,
        opening: PageOpening<'_>,
        context: &CallContext,
    ) -> Result<PageOpened, CallError> {
        let session = self.pool_session(run_id, pooled, opening, context).await?;
        Box::pin(self.open_page(
            &session,
            &Map::new(),
            &pooled.place,
            PageRole::Pool { reuse_spare },
            opening,
            context,
        ))
        .await
    }

    /// Whether the pooled Session `pooled` names in `run_id` has already
    /// opened its browser context (spec #600; ADR 0102).
    pub(crate) fn is_pool_session_open(&self, run_id: &RunId, pooled: &PooledSession) -> bool {
        self.index.is_pool_session_open(run_id, &pooled.id)
    }

    /// The Session a crawl's Session pool names `pooled` in the live Run
    /// `run_id`, opened as [`Sessions::new_pool_page`] opens it when it has
    /// no browser context yet.
    pub(crate) async fn pool_session(
        &self,
        run_id: &RunId,
        pooled: &PooledSession,
        opening: PageOpening<'_>,
        context: &CallContext,
    ) -> Result<SessionId, CallError> {
        let run = live(run_id, context).await?;
        if run.identity.is_strict_http() {
            return Err(strict_http_browser_required("browser.open_session"));
        }
        self.reach(&run, context).await?;
        let run = self.share_run_walls(&run);
        let cell = self.index.pool_session_cell(&run.identity, &pooled.id)?;
        let position = *cell
            .get_or_try_init(|| async {
                let named =
                    named_source(&run, pooled.source.clone(), pooled.source_origin, context);
                let own = self
                    .handler_pages
                    .session_settings(run_id, &pooled.id, opening);
                let (identity, emulation) =
                    session_plans(&own, &run.identity, named.as_ref(), context)?;
                let source =
                    opening_source(&run, &own, named, &self.pins, &self.approvals, context).await?;
                self.open_held_with_settings(
                    &run,
                    &source,
                    SessionPlans {
                        identity: &identity,
                        emulation: &emulation,
                    },
                    HeldSettings {
                        own: &own,
                        own_source: pooled.source.clone(),
                    },
                    Opener::Pool {
                        id: pooled.id.clone(),
                        address_ordinal: pooled.address_ordinal,
                        proxy_kind: pooled.proxy_kind,
                        local_cdp: pooled.local_cdp.clone(),
                        place: pooled.place.clone(),
                    },
                    context,
                )
                .await
            })
            .await?;
        Ok(session_id(run.identity.id(), position))
    }

    /// What a call on the Session `session`, which the index no longer
    /// names, raises: the `engine_panicked` of the panic that closed it,
    /// until its Run ends, or else `closed`.
    fn closed_session(&self, session: &SessionId) -> CallError {
        self.index
            .panic_of(session)
            .unwrap_or_else(|| session_closed(session))
    }

    /// The Run of the open Session `session` and its own settings, which
    /// its pages take over the Run's; `closed` once it closed.
    pub(crate) fn own_settings(
        &self,
        session: &SessionId,
    ) -> Result<(Arc<BrowserRun>, Values), CallError> {
        self.index
            .session(session)
            .map(|open| (Arc::clone(&open.run), open.settings.clone()))
            .ok_or_else(|| self.closed_session(session))
    }

    /// Whether the open Session `session` runs on a Profile directory used in
    /// place or a Borrowed browser, exempting it from Session pool rotation and
    /// retirement (ADR 0056).
    pub(crate) fn is_exempt_from_pool_rotation(&self, session: &SessionId) -> bool {
        self.index
            .session(session)
            .is_some_and(|open| open.is_profile_directory || open.borrowed_source.is_some())
    }

    /// The side of the interception the open Session `session` holds.
    ///
    /// # Errors
    ///
    /// `closed` when the Session is closed, or its Run ended.
    pub(crate) fn interception_of(
        &self,
        session: &SessionId,
    ) -> Result<Arc<SessionInterception>, CallError> {
        let open = self
            .index
            .session(session)
            .ok_or_else(|| self.closed_session(session))?;
        open.check_usable(session)?;
        Ok(Arc::clone(&open.interception))
    }

    /// Retires the Session a crawl's Session pool names `pooled` in the
    /// Run `run_id` (spec #594's `Retire`): its pages and its browser
    /// context close, as `session.close` closes them, and the pool opens
    /// its replacement as a new Session. A Session the pool never opened a
    /// browser context for, one already closing or closed (a `Retire`
    /// racing a `Close`) and a Run no longer live change nothing.
    ///
    /// # Errors
    ///
    /// `internal`, for a Session the table does not let the pool retire,
    /// such as one on a Borrowed browser.
    pub(crate) async fn retire(
        &self,
        run_id: &RunId,
        pooled: &SessionId,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let Some(position) = self.index.pool_session_position(run_id, pooled) else {
            return Ok(());
        };
        let session = session_id(run_id, position);
        let Some(open) = self.index.session(&session) else {
            return Ok(());
        };
        drain_active_lend(&open).await?;
        let effect = open.life.apply(SessionEvent::Retire, None)?;
        self.end_session(&open, &session, effect, context).await
    }

    /// Ends the Session `open`, whose table answered `effect` to its
    /// `Close` or its `Retire`: its pages, then its browser context, close.
    async fn end_session(
        &self,
        open: &Arc<Session>,
        session: &SessionId,
        effect: SessionEffect,
        context: &CallContext,
    ) -> Result<(), CallError> {
        self.end_session_with(open, session, effect, &Ending::Closed(ClosedValue::Session))
            .await?
            .map_err(|error| unavailable_state(&open.run, &error, context))
    }

    /// Ends the Session `open`, whose table answered `effect` to its
    /// `Close`, its `Retire` or a panic of one of its owner's tasks: its
    /// pages end by `ending`, then its browser context closes. Answers
    /// whether its run state recorded its end.
    async fn end_session_with(
        &self,
        open: &Arc<Session>,
        session: &SessionId,
        effect: SessionEffect,
        ending: &Ending,
    ) -> Result<Result<(), RunStateError>, CallError> {
        if let Some(proxy) = &open.proxy {
            proxy.warn_if_outlived(&open.run.warnings, session).await;
        }
        let crashed = match effect {
            // Already closing or closed: `close()` changes nothing (C).
            SessionEffect::Nothing => return Ok(Ok(())),
            SessionEffect::AbandonOpen
            | SessionEffect::CloseChildren
            | SessionEffect::EndAttachAndClose => false,
            // A crashed Session releases what is left and stays `Crashed`
            // (S22).
            SessionEffect::Release => true,
            SessionEffect::Serve
            | SessionEffect::Wait
            | SessionEffect::Opened
            | SessionEffect::FailOpen
            | SessionEffect::Lend
            | SessionEffect::EndAttach
            | SessionEffect::Quit
            | SessionEffect::Crash
            | SessionEffect::Suspend
            | SessionEffect::EndAttachAndSuspend
            | SessionEffect::Unreachable
            | SessionEffect::Resume
            | SessionEffect::Reopen => {
                return Err(invalid_transition(
                    "session",
                    &format!("{:?}", open.life.state()),
                    &format!("Close or Retire (effect {effect:?})"),
                ));
            }
        };
        if !crashed && let Err(error) = drain_active_lend(open).await {
            tracing::warn!(%error, "timed out draining active lend during session close");
        }
        let mut closing = Vec::new();
        // Calls in flight on its pages end first (S7, P8); a crashed page
        // releases what is left (P33).
        for (_, page) in open.pages.all() {
            match page.life.end(ending)? {
                PageEffect::Close => closing.push(page),
                effect => self.page_ended(&open.run, &page.life, effect).await,
            }
        }
        // Drain every Spare page and kept hop page of the Session before
        // disposing its browser context so none is accepted after retirement
        // starts and each Spare records `session_retired` (ADR 0143; #2182, #3266).
        let spares = open.spares.end();
        for spare in &spares {
            spare::record_spare_close(
                &open.run,
                &spare.page.session,
                &spare.last_page_id,
                spare::SpareCloseReason::SessionRetired,
            );
            spare_store::close_spare_parts(spare);
            let _ = spare.page.life.end(ending);
        }
        let hop_pages = open.hop_pages.end();
        for kept in hop_pages {
            hop::cancel_kept_hop(&kept);
            if kept.document_continued {
                crate::cdp::CdpPage::of(&kept.driver)
                    .stop_subresources()
                    .await;
            }
            kept.driver.close().await;
            drop(kept);
        }
        open.seat.close().await;
        for page in &closing {
            // The context's disposal destroyed each target: the close the
            // engine sent is confirmed (P29).
            let effect = page.life.end(&Ending::Destroyed)?;
            self.page_ended(&open.run, &page.life, effect).await;
        }
        for spare in spares {
            let _ = spare.page.life.end(&Ending::Destroyed);
            drop(spare);
        }
        if crashed {
            open.release_saved_identity_pin().await;
            open.owner.stop().await;
            forget_cached(open, session).await;
            return Ok(Ok(()));
        }
        open.life.apply(SessionEvent::ChildrenClosed, None)?;
        let ended = self.session_ended(open, session).await;
        // Its owner stops last, waiting for every task it and its pages
        // started (ADR 0146).
        open.owner.stop().await;
        forget_cached(open, session).await;
        Ok(ended)
    }

    /// The Session `session` ended: it leaves, whatever pages it still
    /// held go, and its run state records it closed. A Session of a
    /// crawl's Session pool, which the run file never records, writes
    /// nothing: at `batch`, its retirement is no barrier that commits the
    /// crawl's open batch (#2168). If an unreturned `Opener::Default`
    /// Session ends mid-warm-up (for example on `BrowserQuit`,
    /// `Sessions::close`, or a Session task panic), delete its aborted
    /// `is_default = 1` row instead of marking it closed so a concurrent
    /// `StopReason::Pause` before `abort_warm_up_session` never leaves
    /// `run.resume` with a closed or resurrected default Session. Persist
    /// the run-state deletion/closure BEFORE clearing `open.warm_up_abort`,
    /// unindexing `open`, or awaiting external teardown (`flush_and_prune_page_provenance`,
    /// `release_provider_permit`, `release_saved_identity_pin`) so a
    /// concurrent `StopReason::Pause` racing an untracked caller cannot
    /// close `run.state` after `open` leaves `self.index` and lose the
    /// write (ADR 0035; #1047).
    async fn session_ended(
        &self,
        open: &Session,
        session: &SessionId,
    ) -> Result<(), RunStateError> {
        let warm_up_abort = *open.warm_up_abort.lock();
        let delete_default = matches!(
            warm_up_abort,
            Some(warm_up::WarmUpAbortCleanup::DeleteDefault(_))
        );
        let persisted = if open.life.pooled() {
            Ok(())
        } else if let Some(warm_up::WarmUpAbortCleanup::DeleteDefault(position)) = warm_up_abort {
            open.run
                .state
                .write(move |connection| delete_default_session(connection, position))
                .await
        } else {
            let position = open.position;
            open.run
                .state
                .write(move |connection| mark_session_closed(connection, position))
                .await
        };
        if persisted.is_ok() {
            let _ = open.warm_up_abort.lock().take();
        }
        let borrowed_key = open.take_borrowed_browser_key();
        self.index
            .session_ended(session, open, borrowed_key, !delete_default);
        // Its pages go once the membership table no longer names it: a page
        // kept meanwhile is among them. Close owners first to fence
        // `consent::listen`, drop each `OpenPage` (releasing its governor
        // `Permit` and `InBrowser`) outside all locks, then flush any pending
        // provenance and prune/tombstone each page.
        let ended_pages = open.pages.end();
        let mut ended_page_ids = Vec::with_capacity(ended_pages.len());
        for (page_id, page) in ended_pages {
            page.owner.close_parts();
            ended_page_ids.push(page_id);
        }
        for page_id in &ended_page_ids {
            crate::recovery::flush_and_prune_page_provenance(&open.run, page_id).await;
        }
        open.interception.close();
        if open.seat.closes_connection_on_session_end() {
            open.browser_disconnect.cancel();
            if let Err(error) =
                drain_download_watchers(&open.run.identity, &open.own_download_watchers).await
            {
                tracing::warn!(
                    %error,
                    "timed out draining lent download watchers before closing cdp_url connection"
                );
            }
        }
        open.seat.release_provider_permit().await;
        open.release_saved_identity_pin().await;
        persisted
    }

    /// Tears down an unreturned Session whose warm-up failed or was cancelled,
    /// without requiring a [`CallContext`]. Applies `cleanup` unconditionally
    /// to `runs.closed` (when the Run is still tracked) and `page_sessions`,
    /// even if a concurrent `BrowserQuit`, `BrowserCrash`, Session task panic,
    /// or Run stop/pause (`leave_with`) already removed the Session from
    /// `self.index` (ADR 0035; #1047).
    async fn abort_warm_up_session(
        &self,
        session: &SessionId,
        run: &Arc<BrowserRun>,
        cleanup: warm_up::WarmUpAbortCleanup,
    ) {
        if let Some(open) = self.index.session(session) {
            if let Ok(effect) = open.life.apply(SessionEvent::Close, None) {
                let _ = self
                    .end_session_with(
                        &open,
                        session,
                        effect,
                        &Ending::Closed(ClosedValue::Session),
                    )
                    .await;
            }
            let record_closed = matches!(cleanup, warm_up::WarmUpAbortCleanup::MarkClosed(_));
            let removed = self.index.session_ended(
                session,
                &open,
                open.take_borrowed_browser_key(),
                record_closed,
            );
            if removed {
                let ended_pages = open.pages.end();
                for (_, page) in ended_pages {
                    page.owner.close_parts();
                }
                open.interception.close();
                open.seat.release_provider_permit().await;
                open.owner.stop().await;
            }
            open.release_saved_identity_pin().await;
        }
        {
            let mut entries = self.index.entries();
            if let Some(runs) = entries.runs.get_mut(run.identity.id()) {
                cleanup.apply_in_memory(runs);
            }
        }
        cleanup.persist_in_run_state(run).await;
    }

    /// Opens a page of the open Session `session` that the engine drives
    /// itself, apart from the Session's pages: no call names it, no route
    /// or event of theirs sees it, and it holds no admission of the
    /// governor's. The browser-fetch tier sends `page.request` from one,
    /// in the Session's browser context, so its cookies are the Session's
    /// (ADR 0020). It carries `value`, the value of the page it acts for.
    /// It closes once its caller is done with it, or drops it; `closed`
    /// when the Session is. It counts toward its browser's limits, and moves
    /// the Session off a recycled browser unless a move would race what
    /// `work` says (ADR 0040).
    pub(crate) async fn engine_page(
        &self,
        session: &SessionId,
        value: &PageValue,
        work: EngineWork,
    ) -> Result<EnginePage, CallError> {
        let open = self
            .index
            .session(session)
            .ok_or_else(|| self.closed_session(session))?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        open.open_engine_page(value, work).await
    }

    /// Starts a robots.txt Provenance reading for a `page.request` response on
    /// `page` when the Run's `site_preferences.read_robots_txt_for_navigation`
    /// is on (ADR 0086).
    pub(crate) fn read_robots_txt_for_response(
        &self,
        page: &OpenPage,
        steps: EngineRequests,
        url: &str,
    ) {
        let open = self
            .index
            .session(&page.session)
            .map_or_else(Weak::new, |open| Arc::downgrade(&open));
        robots_txt::Reader::read_for_response(
            open,
            page.owner.subscribe_page_id(),
            &page.session,
            &page.driver.value(),
            &page.run,
            &page.owner,
            steps,
            url,
        );
    }

    /// Hands the page targets the pages of `driver`'s browser context open
    /// to the Session `session`, `open`, which on a Borrowed browser now
    /// holds `driver`'s main frame too.
    async fn follow_popups(&self, session: &SessionId, open: &Session, driver: &PageDriver) {
        if let Some(held) = &open.held_frames {
            held.0.lock().await.insert(driver.target());
        }
        let popups: OnPopup = Arc::new(SessionPopups {
            sessions: self.clone(),
            session: session.clone(),
            held: open.held_frames.clone(),
        });
        driver.follow_popups(popups);
    }

    /// Returns a hidden engine page for a browser-fetch HTTP hop on `session`,
    /// reusing a kept hop page from `open.hop_pages` when `reuse` is true and
    /// one is healthy, or opening a fresh hidden engine page otherwise
    /// (ADR 0143; #3266).
    pub(crate) async fn hop_engine_page(
        &self,
        session: &SessionId,
        value: &PageValue,
        reuse: bool,
    ) -> Result<EnginePage, CallError> {
        let open = self
            .index
            .session(session)
            .ok_or_else(|| self.closed_session(session))?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        hop::hop_engine_page(&open, value, reuse).await
    }

    /// Releases a hidden hop page after a browser-fetch HTTP hop finished
    /// cleanly with a whole body: keeps it on `session`'s `hop_pages` when
    /// `options.reuse` is true and the page, Session, and browser are healthy,
    /// or closes it detached otherwise (ADR 0143; #3266).
    pub(crate) fn release_hop_page(
        &self,
        session: &SessionId,
        engine_page: EnginePage,
        options: ReleaseOptions,
    ) {
        let Some(open) = self.index.session(session) else {
            drop(engine_page);
            return;
        };
        hop::release_hop_page(&open, engine_page, options);
    }

    /// Releases a crawl handler's browser page `page_id` back to its Session
    /// as a Spare page when `options` and the page's health allow it,
    /// otherwise closes it off the caller's path (ADR 0143; #2182).
    pub(crate) async fn release_pool_page(&self, page_id: &PageId, options: ReleaseOptions) {
        let Some(page) = self.index.page(page_id) else {
            return;
        };
        let Some(open) = self.index.session(&page.session) else {
            return;
        };
        if (open.lend.was_lent.get().is_some()
            || open.lend.lend_teardown.active()
            || open.lend.close_lend.lock().is_some())
            && let Err(error) = drain_active_lend(&open).await
        {
            tracing::warn!(
                %error,
                page_id = %page_id.0,
                "timed out draining active lend on handler page release"
            );
        }
        let healthy = options.reuse
            && options.healthy
            && open.lend.was_lent.get().is_none()
            && page.life.open()
            && !page.driver.is_lost()
            && !page.in_browser.is_held()
            && !page.owner.has_open_dialog()
            && !page.has_open_popup()
            && open.life.serves()
            && !page.in_browser.is_recycled()
            && !page.owner.started_download();
        if !healthy {
            if options.reuse && options.healthy && page.in_browser.is_recycled() {
                spare::record_spare_close(
                    &open.run,
                    &page.session,
                    page_id,
                    spare::SpareCloseReason::BrowserRecycled,
                );
            }
            self.close_page_detached(page_id);
            return;
        }
        // Check governor demand right now: if memory is under pressure, the
        // Run owes browser pages, or another Session of this Run is waiting,
        // close immediately instead of holding a Spare page.
        if let Some(reason) = spare::release_demand_reason(&open) {
            spare::record_spare_close(&open.run, &page.session, page_id, reason);
            let guard = open.evicting_spares.begin();
            self.close_page_detached_inner(page_id, Some(guard));
            return;
        }
        if page.life.release_to_spare().is_err() {
            self.close_page_detached(page_id);
            return;
        }
        // Remove the released Page ID from open-page membership synchronously
        // so any subsequent call on the old Page ID immediately raises `closed`.
        // Reset per-request PageOwner state (including fencing Consent prompt
        // walls once via `new_document()`) BEFORE draining/pruning Provenance
        // so an idle `SparePageMode::Live` document cannot race a late outcome.
        let _ = self.index.remove_page(page_id);
        page.owner.clear_for_release();
        let pruned = open.run.navigation_provenance.drain_and_prune_page(page_id);
        spare::park_spare_page(&open, &page, page_id, options, pruned);
    }

    /// Tries to take the newest healthy Spare page from `open` (`session`) for
    /// its next request carrying `value`, `reader`, and `observer` (ADR 0143).
    /// Returns `Some(new_page_id)` on reuse, or `None` when no usable Spare
    /// page is available so the caller opens a fresh page target.
    async fn try_take_spare_page(
        &self,
        session: &SessionId,
        open: &Arc<Session>,
        value: &PageValue,
        reader: Option<Reader>,
        observer: Option<Observer>,
    ) -> Result<Option<PageId>, CallError> {
        let page_check = open.checking(value.page_check())?;
        let needs_fetch = value.gate().is_some() || reader.is_some() || observer.is_some();
        let Some((spare, next)) =
            spare::take_ready_spare(open, &self.page_ids_given, needs_fetch).await
        else {
            return Ok(None);
        };
        let owner = spare
            .page
            .owner
            .activate_for_request(next.clone(), observer);
        let renamed = spare.page.for_next_request(owner, Arc::clone(&page_check));
        spare
            .page
            .life
            .renamed(next.clone(), value.lease().cloned());
        open.interception.replace_worker_value(value.clone());
        spare.page.driver.replace_value(value.clone());
        spare.page.driver.replace_reader(reader);
        if !open.pages.hold(next.clone(), renamed) {
            spare::close_spare_page(
                open,
                spare,
                Some(spare::SpareCloseReason::SessionRetired),
                None,
            );
            return Ok(None);
        }
        if !self.index.kept(&next, (session, open)) {
            let _ = open.pages.remove(&next);
            spare::close_spare_page(
                open,
                spare,
                Some(spare::SpareCloseReason::SessionRetired),
                None,
            );
            return Ok(None);
        }
        spare.page.in_browser.record_request_served();
        Ok(Some(next))
    }

    /// Admits a page the browser already opened, such as a popup, without
    /// waiting: within the Run's share when it can; over it, the Run's
    /// oldest Spare page gives its place, as for a page a Session waits for
    /// (ADR 0143), and the page is admitted meanwhile.
    fn admit_open_page(
        &self,
        run: &BrowserRun,
        evicting: &EvictingSpares,
    ) -> goodfetch_engine::governor::Permit {
        let share = run.governor.share();
        share.try_admit(WorkKind::BrowserPage).unwrap_or_else(|| {
            let _ = self.evict_oldest_spare(
                run.identity.id(),
                spare::SpareCloseReason::SessionWaited,
                evicting,
            );
            share.admit_existing(WorkKind::BrowserPage)
        })
    }

    /// Evicts the oldest Spare page across all Sessions of `run_id` with
    /// `reason`, returning `true` if one was evicted.
    fn evict_oldest_spare(
        &self,
        run_id: &RunId,
        reason: spare::SpareCloseReason,
        evicting: &EvictingSpares,
    ) -> bool {
        let sessions = self.index.sessions_of(run_id);
        let oldest = sessions
            .into_iter()
            .filter_map(|(_, open)| {
                let order = open.spares.oldest_order()?;
                Some((order, open))
            })
            .min_by_key(|(order, _)| *order);
        let Some((order, open)) = oldest else {
            return false;
        };
        let Some(spare) = open.spares.take_by_order(order) else {
            return false;
        };
        let guard = evicting.begin();
        spare::close_spare_page(&open, spare, Some(reason), Some(guard));
        true
    }

    /// Watches the Run's governor pressure, owed browser-page count, and
    /// browser pool recycling so Spare pages close promptly under memory
    /// pressure, governor demand, or browser recycling (ADR 0143; #2182).
    fn watch_spares(&self, run: &Arc<BrowserRun>, pool: &Pool, evicting: EvictingSpares) {
        let sessions = self.clone();
        let run_owned = Arc::clone(run);
        let mut pressure = run.governor.share().sample_pressure();
        let mut recycled = pool.recycled();
        let stopping = run.identity.owner().child_token();
        let run_id = run.identity.id().clone();
        let span = run.identity.span().clone();
        run.identity.spawn(
            async move {
                let share = run_owned.governor.share();
                let evict_for_memory_pressure = || {
                    for (_, open) in sessions.index.sessions_of(&run_id) {
                        for spare in open.spares.take_all() {
                            let guard = evicting.begin();
                            spare::close_spare_page(
                                &open,
                                spare,
                                Some(spare::SpareCloseReason::MemoryPressure),
                                Some(guard),
                            );
                        }
                        for kept in open.hop_pages.take_all() {
                            hop::close_kept_hop_page(&open, kept);
                        }
                    }
                };
                loop {
                    tokio::select! {
                        biased;
                        () = stopping.cancelled() => return,
                        changed = pressure.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            let (level, source) = *pressure.borrow_and_update();
                            if is_memory_pressure(level, source) {
                                evict_for_memory_pressure();
                            }
                        }
                        () = share.owes_more() => {
                            let (level, source) = *pressure.borrow();
                            if is_memory_pressure(level, source) {
                                evict_for_memory_pressure();
                                continue;
                            }
                            let owed = share.owes_detail();
                            let mut already = evicting.count();
                            let total = owed.total();
                            while already < total {
                                let reason = if already < owed.for_lowered_target {
                                    spare::SpareCloseReason::LoweredCount
                                } else {
                                    spare::SpareCloseReason::OtherRun
                                };
                                if !sessions.evict_oldest_spare(&run_id, reason, &evicting) {
                                    break;
                                }
                                already += 1;
                            }
                        }
                        changed = recycled.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            let _ = *recycled.borrow_and_update();
                            for (_, open) in sessions.index.sessions_of(&run_id) {
                                for spare in open.spares.take_recycled() {
                                    spare::close_spare_page(
                                        &open,
                                        spare,
                                        Some(spare::SpareCloseReason::BrowserRecycled),
                                        None,
                                    );
                                }
                                for kept in open.hop_pages.take_recycled() {
                                    hop::close_kept_hop_page(&open, kept);
                                }
                            }
                        }
                    }
                }
            }
            .instrument(span),
        );
    }

    /// Returns the page's snapshotted `locator.test_id_attribute`, or the
    /// default `"data-testid"` if the page is no longer open.
    pub(crate) fn test_id_attribute(&self, page_id: &PageId) -> Arc<str> {
        self.index.page(page_id).map_or_else(
            || Arc::from(DEFAULT_TEST_ID_ATTRIBUTE),
            |page| Arc::clone(&page.test_id_attribute),
        )
    }

    /// The open page `page_id` without waiting on lend teardown or checking
    /// quarantine, for close and enclosing-lease inspection (#4786).
    pub(crate) fn page_raw(&self, page_id: &PageId) -> Option<OpenPage> {
        self.index.page(page_id)
    }

    /// Returns the engine-adopted main CDP session and attached OOPIF sessions
    /// for every live [`OpenPage`] in `session` whose target ID is in
    /// `owned_targets` (ADR 0089; #806).
    pub(crate) fn owned_page_sessions_and_oopifs(
        &self,
        session: &SessionId,
        owned_targets: &BTreeSet<String>,
    ) -> Vec<crate::cdp::TargetSession> {
        let Some(open) = self.index.session(session) else {
            return Vec::new();
        };
        let mut sessions = Vec::new();
        for (_, page) in open.pages.all() {
            if owned_targets.contains(page.driver.main_frame()) {
                sessions.push(page.driver.main_document_key().0);
                for oopif in page.driver.worlds().oopifs() {
                    sessions.push(crate::cdp::TargetSession(oopif.session));
                }
            }
        }
        sessions
    }

    /// The open page `page_id` for closing/teardown paths, bypassing lend
    /// teardown wait and post-lend quarantine so a quarantined Page or Session
    /// can always be closed (#4786).
    pub(super) fn page_for_close(&self, page_id: &PageId) -> Result<OpenPage, CallError> {
        self.index.page_or_ended(page_id)
    }

    /// The page `page_id` this engine holds; `page_crashed` again for a
    /// crashed one a close released, else `closed`. Waits if a Lent page's
    /// Session-wide detach cleanup and restoration are in progress so the next
    /// engine action on any tab of the Session always runs after restoration,
    /// and rejects reuse if the shared Session or this Page is quarantined
    /// (ADR 0089; #921, #4786).
    pub(crate) async fn page(&self, page_id: &PageId) -> Result<OpenPage, CallError> {
        if let Some(page) = self.index.page(page_id) {
            page.lend_teardown.wait().await;
            if let Some(page) = self.index.page(page_id) {
                page.check_usable(page_id)?;
                return Ok(page);
            }
        }
        // A page that ends goes into the ended pages atomically as it leaves
        // open-page membership, so one no longer held is found there.
        Err(self.index.crashed_or_closed(page_id))
    }

    /// The open Session `session`, reaching its Run first when this engine
    /// has not yet; `closed` when it is closed or its Run is not live.
    async fn session(
        &self,
        session: &SessionId,
        context: &CallContext,
    ) -> Result<Arc<Session>, CallError> {
        if let Some(open) = self.index.session(session) {
            return Ok(open);
        }
        let Some((run_id, _)) = parse_session_id(session) else {
            return Err(session_closed(session));
        };
        let Ok(run) = context.runs().live(run_id).await else {
            return Err(session_closed(session));
        };
        let run = BrowserRun::of(&run, context.engine());
        self.reach(&run, context).await?;
        self.index
            .session(session)
            .ok_or_else(|| self.closed_session(session))
    }

    /// Whether `session` names a closed Session of a Run this engine holds.
    fn was_closed(&self, session: &SessionId) -> bool {
        let Some((run_id, position)) = parse_session_id(session) else {
            return false;
        };
        self.index.is_session_closed(&run_id, position)
    }

    /// Attaches the reached Run's shared [`RunWalls`](crate::wall_state::RunWalls)
    /// to `run` so refetch stops and cleared-session tracking span every
    /// Session of the Run (ADR 0052).
    fn share_run_walls(&self, run: &Arc<BrowserRun>) -> Arc<BrowserRun> {
        match self.index.run_walls(run.identity.id()) {
            Some(walls) => run.with_walls(walls),
            None => Arc::clone(run),
        }
    }

    /// Reaches the live Run `run`: its Sessions, reopened from its run state
    /// the first time this engine reaches it, leave when it stops. The run
    /// state is read, and each reopened Session's proxy opened, outside the
    /// table's lock, so no other Run's call waits on them; a call that
    /// reached the Run first in the meantime keeps its own.
    async fn reach(&self, run: &Arc<BrowserRun>, context: &CallContext) -> Result<(), CallError> {
        if self.index.has_run(run.identity.id()) {
            return Ok(());
        }
        let recorded = recorded_sessions(run, context).await?;
        let (pool, losses) = self.new_pool(run, context);
        let evicting_spares = EvictingSpares::default();
        let download_watchers = LendTeardownGate::new();
        let mut runs = RunSessions {
            pool: pool.clone(),
            last: 0,
            default: Arc::new(OnceCell::new()),
            closed: BTreeSet::new(),
            pooled: BTreeMap::new(),
            borrowed_contexts: BTreeMap::new(),
            human_input: Arc::new(OnceCell::new()),
            evicting_spares: evicting_spares.clone(),
            download_watchers: download_watchers.clone(),
            walls: run.walls.clone(),
        };
        let audit_consent_domains = accepted_consent_domains_from_audit(run, context).await;
        let mut reopened = Vec::new();
        for entry in recorded {
            runs.last = runs.last.max(entry.position);
            if entry.is_default {
                runs.default = Arc::new(OnceCell::new_with(Some(entry.position)));
            }
            if entry.closed {
                runs.closed.insert(entry.position);
                continue;
            }
            let settings = recorded_settings(&entry.settings, run, context)?;
            let mut open = reopened_session(
                ReopenDeps {
                    run,
                    pool: &pool,
                    human_cell: &runs.human_input,
                    evicting_spares: &evicting_spares,
                    download_watchers: &download_watchers,
                    approvals: &self.approvals,
                    pins: &self.pins,
                },
                entry.position,
                entry.seed,
                settings,
                entry.source,
                entry.state,
                &audit_consent_domains,
                context,
            )
            .await?;
            // Read the unpublished Session's durable saved state synchronously
            // before publishing so the membership lock never wraps an `.await`.
            let carried_non_empty = Arc::get_mut(&mut open.persistence.saved_state)
                .is_some_and(|saved| !saved.get_mut().last_durable.is_empty());
            if open.is_profile_directory || open.borrowed_source.is_some() || carried_non_empty {
                open.pages.mark_login_held();
            }
            reopened.push(open);
        }
        let Some(registered) = self.index.reach_run(run.identity.id(), runs, reopened) else {
            return Ok(());
        };
        let mut needs_external_driver = Vec::new();
        for (session, open, claimed_for_external_driver) in registered {
            if let Some(report) = open.persistence.unconfirmed_recovery.lock().clone() {
                self.recovery_ledger.record(run.identity.id(), report);
            }
            self.watch_session(session, &open);
            if claimed_for_external_driver {
                needs_external_driver.push(open);
            }
        }
        for open in needs_external_driver {
            let _guard = open.borrowed.borrowed_claim_lock.lock().await;
            if open.reopen_failed.get().is_none()
                && open.borrowed.borrowed_browser_verified.get().is_none()
            {
                match open.ensure_external_driver().await {
                    Ok(()) => {
                        let _ = open.borrowed.borrowed_browser_verified.set(());
                    }
                    Err(error) => {
                        let _ = open.reopen_failed.set(error);
                        self.release_borrowed_browser_key(&open);
                    }
                }
            }
        }
        self.follow_losses(&run.identity, losses);
        self.leave_with(run);
        self.end_pages_past_their_cap(run);
        self.watch_spares(run, &pool, evicting_spares);
        Ok(())
    }

    /// A browser pool of its own for `run`, whose browsers the engine's
    /// launcher starts from its pins, and the losses of its browsers.
    fn new_pool(
        &self,
        run: &Arc<BrowserRun>,
        context: &CallContext,
    ) -> (Pool, tokio::sync::mpsc::Receiver<crate::pool::BrowserLoss>) {
        Pool::new(
            Arc::clone(run),
            self.launcher.clone(),
            context.engine().home().clone(),
            self.browser_pins(context),
        )
    }

    /// Takes the Run's Sessions and pages out once it stops, warning the
    /// Run of each Session that outlived its proxy's sticky lifetime, then
    /// stops its browsers' owners.
    fn leave_with(&self, run: &Arc<BrowserRun>) {
        let sessions = self.clone();
        let identity = run.identity.clone();
        let stopping = identity.owner().child_token();
        let run_id = identity.id().clone();
        run.identity.spawn(async move {
            stopping.cancelled().await;
            let index::RunEnded {
                runs,
                had_uploads,
                ended,
            } = sessions.index.run_ended(&run_id);
            // Each Session ends with its Run: one that outlived its proxy's
            // sticky lifetime is named in the Run report, which is written
            // once the Run's tasks, this one among them, have ended (ADR
            // 0021's #882 note).
            for (session, open) in &ended {
                if let Some(proxy) = &open.proxy {
                    proxy.warn_if_outlived(&open.run.warnings, session).await;
                }
            }
            // Drain any active or mid-teardown page lends while pages and the
            // browser connection (especially a Borrowed `cdp_url` browser that
            // outlives the Run) are still alive so `Target.closeTarget` and
            // `wait_for_targets_closed` finish before pages, owners, or pool
            // connections close.
            for (_, open) in &ended {
                if let Err(error) = drain_active_lend(open).await {
                    tracing::warn!(%error, "timed out draining active lend at run end");
                }
            }
            // Their pages go once the membership table no longer names them: a
            // page kept meanwhile is among them. Close owners first to fence
            // `consent::listen`, drop each `OpenPage` (releasing its governor
            // `Permit` and `InBrowser`) outside all locks, then flush any
            // pending provenance and prune/tombstone each page.
            for (_, open) in &ended {
                let ended_pages = open.pages.end();
                let mut ended_page_ids = Vec::with_capacity(ended_pages.len());
                for (page_id, page) in ended_pages {
                    page.owner.close_parts();
                    ended_page_ids.push(page_id);
                }
                for page_id in &ended_page_ids {
                    crate::recovery::flush_and_prune_page_provenance(&open.run, page_id).await;
                }
                for spare in open.spares.end() {
                    spare_store::close_spare_parts(&spare);
                    drop(spare);
                }
                for kept in open.hop_pages.end() {
                    hop::cancel_kept_hop(&kept);
                    drop(kept);
                }
                open.interception.close();
                open.release_saved_identity_pin().await;
            }
            // Their owners, cancelled with the Run's, are waited for here,
            // once their pages' parts have gone: a stop of the Run waits for
            // this task, never for a child owner's.
            for (_, open) in &ended {
                open.owner.stop().await;
            }
            // Any unreturned Session still in warm-up when the Run stopped or
            // paused must be marked closed (or its default row deleted) before
            // the Run's state writer closes so `run.resume` never resurrects it.
            for (_, open) in &ended {
                let cleanup = open.warm_up_abort.lock().take();
                if let Some(cleanup) = cleanup {
                    cleanup.persist_in_run_state(&open.run).await;
                }
            }
            drop(ended);
            // The browsers' owners, beside the Sessions' (ADR 0146), stop
            // last: drain any Run-owned lent download watchers (including
            // watchers from Sessions already closed before Run end, #806)
            // before disconnecting Borrowed browsers, so each launched
            // browser is gone and each Borrowed one's connection ended cleanly
            // before the Run report is written.
            if let Some(runs) = runs {
                if let Err(error) =
                    drain_download_watchers(&identity, &runs.download_watchers).await
                {
                    tracing::warn!(%error, "timed out draining lent download watchers at run end");
                }
                runs.pool.stop().await;
            }
            if had_uploads {
                crate::uploads::remove_run_uploads_dir(&identity).await;
            }
        });
    }
}

/// Resolves `locator.test_id_attribute` once from page -> Session -> Run ->
/// default (`data-testid`), snapshotted onto `OpenPage`.
pub(super) fn resolve_test_id_attribute(
    page: &Values,
    session: &Values,
    identity: &RunIdentity,
) -> Arc<str> {
    fn pick(values: &Values) -> Option<&str> {
        values
            .get(LOCATOR_TEST_ID_ATTRIBUTE.name)
            .and_then(Value::as_str)
            .filter(|attr| goodfetch_engine::settings::is_valid_html_attribute(attr))
    }
    let resolved = pick(page)
        .or_else(|| pick(session))
        .or_else(|| {
            identity
                .settings()
                .map(|settings| settings.resolved().get::<&str>(&LOCATOR_TEST_ID_ATTRIBUTE))
                .filter(|attr| goodfetch_engine::settings::is_valid_html_attribute(attr))
        })
        .unwrap_or(DEFAULT_TEST_ID_ATTRIBUTE);
    Arc::from(resolved)
}

/// Resolves `action.force` once from page -> Session -> Run -> default
/// (`false`), snapshotted onto `OpenPage`.
pub(super) fn resolve_action_force(
    page: &Values,
    session: &Values,
    identity: &RunIdentity,
) -> bool {
    fn pick(values: &Values) -> Option<bool> {
        values.get(ACTION_FORCE.name).and_then(Value::as_bool)
    }
    pick(page)
        .or_else(|| pick(session))
        .or_else(|| {
            identity
                .settings()
                .map(|settings| settings.resolved().get::<bool>(&ACTION_FORCE))
        })
        .unwrap_or(false)
}

/// What a Session's imported source resolved to when the Session opened (ADR 0056).
struct ImportedSession {
    carried: Carried,
    locale: Option<String>,
    timezone_id: Option<String>,
    machine_binding: String,
    warnings: Vec<crate::cdp::import::ImportWarning>,
}

/// A Borrowed browser resolved from `cdp_url` or `running_browser` (ADR 0056).
#[derive(Clone, Debug)]
struct BorrowedTarget {
    cdp_url: CdpUrl,
    /// When set, shares one consented connection per Run per user data
    /// directory (`running_browser`, ADR 0056; ticket #742).
    running_browser_key: Option<std::path::PathBuf>,
    /// The `session.source` kind (`"cdp_url"` or `"running_browser"`).
    source_kind: &'static str,
}

enum OpenedSource {
    Fresh,
    Borrowed(BorrowedTarget),
    Carried(Carried),
    Imported(Box<ImportedSession>),
    ProfileDirectory(crate::profile_directory::ProfileDirectory),
    SavedIdentity(Box<crate::saved_identity::LoadedForSession>),
}

impl OpenedSource {
    fn borrowed(&self) -> Option<&BorrowedTarget> {
        match self {
            Self::Borrowed(target) => Some(target),
            Self::Fresh
            | Self::Carried(_)
            | Self::Imported(_)
            | Self::ProfileDirectory(_)
            | Self::SavedIdentity(_) => None,
        }
    }

    fn carried(&self) -> Option<&Carried> {
        match self {
            Self::Carried(carried) => Some(carried),
            Self::Imported(imported) => Some(&imported.carried),
            Self::SavedIdentity(saved) => Some(&saved.carried),
            Self::Fresh | Self::Borrowed(_) | Self::ProfileDirectory(_) => None,
        }
    }

    fn imported(&self) -> Option<&ImportedSession> {
        match self {
            Self::Imported(imported) => Some(imported),
            Self::Fresh
            | Self::Borrowed(_)
            | Self::Carried(_)
            | Self::ProfileDirectory(_)
            | Self::SavedIdentity(_) => None,
        }
    }

    fn profile(&self) -> Option<&crate::profile_directory::ProfileDirectory> {
        match self {
            Self::ProfileDirectory(profile) => Some(profile),
            Self::Fresh
            | Self::Borrowed(_)
            | Self::Carried(_)
            | Self::Imported(_)
            | Self::SavedIdentity(_) => None,
        }
    }

    fn saved_identity(&self) -> Option<&crate::saved_identity::LoadedForSession> {
        match self {
            Self::SavedIdentity(saved) => Some(saved),
            Self::Fresh
            | Self::Borrowed(_)
            | Self::Carried(_)
            | Self::Imported(_)
            | Self::ProfileDirectory(_) => None,
        }
    }

    fn machine_binding(&self) -> Option<&str> {
        match self {
            Self::SavedIdentity(saved) => saved.machine_binding.as_deref(),
            Self::Imported(imported) => Some(&imported.machine_binding),
            Self::Fresh | Self::Borrowed(_) | Self::Carried(_) | Self::ProfileDirectory(_) => None,
        }
    }

    fn import_warnings(&self, pins: &[PinnedArtifact]) -> Vec<crate::cdp::import::ImportWarning> {
        match self {
            Self::Imported(imported) => imported.warnings.clone(),
            Self::SavedIdentity(saved) => crate::cdp::import::family_mismatch_warning(
                &saved.browser_family,
                crate::cdp::import::running_browser_family(pins),
            )
            .into_iter()
            .collect(),
            Self::Fresh | Self::Borrowed(_) | Self::Carried(_) | Self::ProfileDirectory(_) => {
                Vec::new()
            }
        }
    }
}

/// Audit metadata carried alongside a resolved Session source so successful
/// Session openings write one `login_imported` or `login_borrowed` entry
/// through `audit` (ADRs 0056 and 0140; ticket #745).
struct LoginAudit {
    kind: &'static goodfetch_protocol::catalog::SharedTypeValue,
    source_kind: &'static str,
    layer: SettingsLayer,
    domains: Vec<String>,
}

/// The resolved Session source together with its parsed navigation domain
/// bounds, presented browser identity, and Audit metadata (ADRs 0048, 0056;
/// tickets #745, #758).
struct ResolvedSource {
    opened: OpenedSource,
    source_domains: Option<Arc<SourceDomains>>,
    login_audit: Option<LoginAudit>,
    presented_browser: crate::consent::gpc::PresentedBrowser,
    reimport_source: Option<(SessionSource, SettingsLayer)>,
    source_layer: Option<SettingsLayer>,
}

/// The live Run `run_id`; `run_ended` for one that ended `finished`, which
/// takes no new work (ADR 0102), and `run_not_found` for any other.
async fn live(run_id: &RunId, context: &CallContext) -> Result<Arc<BrowserRun>, CallError> {
    let error = match context.runs().live(run_id.clone()).await {
        Ok(run) => return Ok(BrowserRun::of(&run, context.engine())),
        Err(error) => error,
    };
    let details = RunDetails {
        run_id: run_id.clone(),
        path: None,
    };
    if finished(run_id, context).await {
        return Err(CallError::new(
            &RUN_ENDED,
            format!(
                "The Run `{run_id}` ended `finished` and takes no new work: start a Run under a new Run ID."
            ),
            &details,
        ));
    }
    Err(CallError::new(
        &RUN_NOT_FOUND,
        format!("No live Run has the Run ID `{run_id}`: {error}"),
        &details,
    ))
}

/// Whether `session` names a Session of a Run that is no longer live but
/// whose committed state records it: the Session ended with its Run.
async fn ended_with_its_run(session: &SessionId, context: &CallContext) -> bool {
    let Some((run_id, position)) = parse_session_id(session) else {
        return false;
    };
    if context.runs().live(run_id.clone()).await.is_ok() {
        return false;
    }
    let Ok(mut reader) = context.runs().reader(run_id).await else {
        return false;
    };
    reader
        .read(move |connection| {
            connection
                .prepare_cached("SELECT count(*) FROM page_sessions WHERE position = ?1")?
                .query_row([position], |row| row.get::<_, i64>(0))
        })
        .await
        .is_ok_and(|recorded| recorded > 0)
}

/// Whether the Run `run_id`'s committed state says it ended `finished`.
async fn finished(run_id: &RunId, context: &CallContext) -> bool {
    let Ok(mut reader) = context.runs().reader(run_id.clone()).await else {
        return false;
    };
    reader
        .read(run_row::lifecycle)
        .await
        .is_ok_and(|lifecycle| lifecycle == Lifecycle::Finished)
}

/// The `timeout.wait` of the Run `identity` names, an app-state wait's
/// deadline.
fn wait_deadline(identity: &RunIdentity) -> Deadline {
    Deadline::of_resolved(
        identity.settings().map(RunSettings::resolved),
        &TIMEOUT_WAIT,
    )
}

/// The `timeout.navigation` of the Run `identity` names, bounding the whole
/// non-launch opening of a page (context creation, recycle carry-over, target
/// creation/preparation, and adoption; ADR 0080, #2683, #2813).
fn page_open_deadline(identity: &RunIdentity) -> Deadline {
    Deadline::of_resolved(
        identity.settings().map(RunSettings::resolved),
        &TIMEOUT_NAVIGATION,
    )
}

/// The `timeout.action` of the Run `identity` names, with where it was
/// set.
fn action_timeout(identity: &RunIdentity) -> (SettingLimit, Duration) {
    let action = Deadline::of_resolved(
        identity.settings().map(RunSettings::resolved),
        &TIMEOUT_ACTION,
    );
    (action.limit().clone(), action.duration())
}

#[cfg(test)]
mod favicon_suppression_tests {
    use super::lend::{LendTeardownGate, drain_lend_state};
    use super::opening::settings::{Opener, pool_suppresses_favicon};
    use super::{BorrowedTarget, CdpUrl, HeldPlace, SettingsLayer};
    use crate::access_mode::AccessMode;
    use crate::live_run::LiveRun;
    use goodfetch_engine::egress::CdpUrlOrigin;
    use goodfetch_engine::settings::Values;
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::{Map, json};

    fn pool_opener() -> Opener {
        Opener::Pool {
            id: goodfetch_protocol::page::SessionId("session-1".to_owned()),
            address_ordinal: None,
            proxy_kind: None,
            local_cdp: None,
            place: HeldPlace::default(),
        }
    }

    fn borrowed_target() -> BorrowedTarget {
        BorrowedTarget {
            cdp_url: CdpUrl {
                url: "http://127.0.0.1:9222".to_owned(),
                headers: std::collections::BTreeMap::new(),
                exclusive: false,
                origin: CdpUrlOrigin {
                    layer: SettingsLayer::Run,
                    acting_for_model: false,
                },
            },
            running_browser_key: None,
            source_kind: "cdp_url",
        }
    }

    #[test]
    fn pool_suppresses_favicon_only_for_headless_non_stealth_engine_launched_pool_sessions() {
        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, engine) = LiveRun::start_with_settings(&env, Map::new()).await;
            let run = &live.run;
            let own = Values::default();
            let borrowed = borrowed_target();

            assert!(pool_suppresses_favicon(
                &pool_opener(),
                &own,
                run,
                AccessMode::Standard,
                None
            ));
            assert!(pool_suppresses_favicon(
                &pool_opener(),
                &own,
                run,
                AccessMode::Identified,
                None
            ));
            assert!(!pool_suppresses_favicon(
                &pool_opener(),
                &own,
                run,
                AccessMode::Stealth,
                None
            ));
            assert!(!pool_suppresses_favicon(
                &pool_opener(),
                &own,
                run,
                AccessMode::Standard,
                Some(&borrowed)
            ));
            assert!(!pool_suppresses_favicon(
                &Opener::Default,
                &own,
                run,
                AccessMode::Standard,
                None
            ));

            drop(live);
            engine.await;

            // Headful pool Session does not suppress `/favicon.ico`.
            let headful_env = TestEnv::new();
            let headful_settings =
                Map::from_iter([("browser".to_owned(), json!({ "headless": false }))]);
            let (headful_live, headful_engine) =
                LiveRun::start_with_settings(&headful_env, headful_settings).await;
            assert!(!pool_suppresses_favicon(
                &pool_opener(),
                &own,
                &headful_live.run,
                AccessMode::Standard,
                None
            ));
            drop(headful_live);
            headful_engine.await;
        });
    }

    #[test]
    fn drain_lend_state_waits_for_publication_closes_bound_lend_and_awaits_teardown() {
        use tokio::sync::oneshot;

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let gate = LendTeardownGate::new();
            let close_lend: crate::sync::Mutex<Option<crate::page_value::Opening<'static, ()>>> =
                crate::sync::Mutex::new(None);
            let (started_tx, mut started_rx) = oneshot::channel::<()>();
            let (release_close_tx, release_close_rx) = oneshot::channel::<()>();
            let (finished_tx, mut finished_rx) = oneshot::channel::<()>();

            // Simulate `begin_lend` holding the publication guard while binding
            // the lend handle (including on non-pooled / `cdp_url` sessions).
            let publishing = gate.begin();
            let teardown_gate = gate.clone();
            *close_lend.lock() = Some(Box::pin(async move {
                let _teardown = teardown_gate.begin();
                let _ = started_tx.send(());
                let _ = release_close_rx.await;
                let _ = finished_tx.send(());
            }));

            let tasks = tokio_util::task::TaskTracker::new();
            let drain = tasks.spawn({
                let gate = gate.clone();
                async move {
                    drain_lend_state(&gate, &close_lend).await;
                    assert!(
                        close_lend.lock().is_none(),
                        "drain must take and run close_lend"
                    );
                }
            });
            tasks.close();

            // While `publishing` is held, drain must wait before invoking close.
            tokio::task::yield_now().await;
            assert!(
                matches!(
                    started_rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ),
                "drain must not start close_lend while publication guard is held"
            );

            drop(publishing);
            started_rx.await.expect("close_lend starts once published");
            assert!(!drain.is_finished());

            let _ = release_close_tx.send(());
            drain.await.expect("drain task");
            tasks.wait().await;
            assert!(
                finished_rx.try_recv().is_ok(),
                "close_lend must finish before drain returns"
            );
            assert!(!gate.active());
        });
    }
}

#[cfg(test)]
mod engine_page_close_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::{Map, json};
    use tokio::sync::oneshot;

    use super::{
        EnginePage, InBrowser, Launcher, PageDriver, PinnedBy, Pins, Pool, Seat, SessionEgress,
        SessionEmulation, Window,
    };
    use crate::cdp::driver::replay;
    use crate::cdp::launch::LaunchMode;
    use crate::live_run::LiveRun;
    use crate::pool::{BrowserPlacement, SeatPlacement};

    fn test_in_browser(
        live: &LiveRun,
        driver: &PageDriver,
    ) -> (Seat, goodfetch_engine::tasks::TaskOwner, InBrowser) {
        let (pool, _losses) = Pool::new(
            Arc::clone(&live.run),
            Launcher::Executable,
            live.run.engine.home().clone(),
            Pins {
                pinned_by: PinnedBy {
                    product: Product::Foxhound,
                    product_version: ProductVersion::parse("0.0.0")
                        .expect("valid test product version"),
                },
                artifacts: Vec::new(),
            },
        );
        let seat_owner = live.run.identity.owner().child();
        let seat = Seat::new(
            &pool,
            SeatPlacement {
                placement: BrowserPlacement::Shared,
                window: Window::of(true),
                mode: LaunchMode::Standard,
            },
            SessionEgress::default(),
            SessionEmulation::default(),
            (*seat_owner).clone(),
        );
        let in_browser = seat.popup_in(0, driver);
        (seat, seat_owner, in_browser)
    }

    fn run_cancelled_close<F, Fut, T>(server: F) -> T
    where
        F: FnOnce(replay::Played, oneshot::Sender<()>, oneshot::Receiver<()>) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, engine) = LiveRun::start_with_settings(&env, Map::new()).await;
            let owner = live.run.identity.owner().child();

            let ((connection, conn_driver), played) = replay::connected();
            let driver = PageDriver::played(connection);
            let (seat, seat_owner, in_browser) = test_in_browser(&live, &driver);
            let page = EnginePage {
                driver,
                in_browser: Some(in_browser),
                owner: (*owner).clone(),
                document_continued: true,
                isolated: true,
                retained_body_bytes: 0,
            };

            let (cancel_at_tx, cancel_at_rx) = oneshot::channel::<()>();
            let (dropped_tx, dropped_rx) = oneshot::channel::<()>();

            let ((), (), result) = tokio::join!(
                async move {
                    let _ = conn_driver.run().await;
                },
                async {
                    {
                        let close = page.close();
                        tokio::pin!(close);
                        tokio::select! {
                            biased;
                            () = &mut close => {
                                panic!("EnginePage::close completed before cancellation point");
                            }
                            res = cancel_at_rx => {
                                res.expect("server reached cancellation point");
                            }
                        }
                    }
                    let _ = dropped_tx.send(());
                    owner.stop().await;
                    drop(seat);
                    seat_owner.stop().await;
                },
                server(played, cancel_at_tx, dropped_rx),
            );

            drop(live);
            engine.await;
            result
        })
    }

    /// Dropping `EnginePage::close()` while `stop_subresources()` is pending on
    /// `Page.stopLoading` must leave `document_continued` set so `Drop` still
    /// sends both `Page.stopLoading` and `Network.setBlockedURLs(["*"])` before
    /// `Target.closeTarget` (issue 1636; #689).
    #[test]
    fn close_cancelled_mid_stop_subresources_runs_stop_and_block_in_drop() {
        let (drop_stop, drop_block, drop_close) = run_cancelled_close(
            |mut played, cancel_at_tx, dropped_rx| async move {
                // 1. First `Page.stopLoading` from `EnginePage::close()` — hold unanswered
                //    until the caller cancels `close()`.
                let first_stop = tokio::time::timeout(Duration::from_secs(2), played.command())
                    .await
                    .expect("expected initial Page.stopLoading from close()");
                assert_eq!(first_stop["method"], json!("Page.stopLoading"));
                let _ = cancel_at_tx.send(());
                dropped_rx.await.expect("caller cancelled close()");

                // 2. `EnginePage::drop` must re-run `stop_subresources()` (`Page.stopLoading`
                //    then `Network.setBlockedURLs(["*"])`) BEFORE `Target.closeTarget`.
                let drop_stop = tokio::time::timeout(Duration::from_secs(2), played.command())
                    .await
                    .expect("timed out waiting for Page.stopLoading from Drop");
                assert_eq!(
                    drop_stop["method"],
                    json!("Page.stopLoading"),
                    "Drop must send Page.stopLoading first after cancel mid-stop_subresources; got {drop_stop}"
                );
                played.send(&[replay::answer(&drop_stop, json!({}))]).await;

                let drop_block = tokio::time::timeout(Duration::from_secs(2), played.command())
                    .await
                    .expect("timed out waiting for Network.setBlockedURLs from Drop");
                assert_eq!(
                    drop_block["method"],
                    json!("Network.setBlockedURLs"),
                    "Drop must send Network.setBlockedURLs before Target.closeTarget; got {drop_block}"
                );
                assert_eq!(drop_block["params"]["urls"], json!(["*"]));
                played.send(&[replay::answer(&drop_block, json!({}))]).await;

                let drop_close = tokio::time::timeout(Duration::from_secs(2), played.command())
                    .await
                    .expect("timed out waiting for Target.closeTarget from Drop");
                assert_eq!(
                    drop_close["method"],
                    json!("Target.closeTarget"),
                    "Drop must send Target.closeTarget after stop_subresources; got {drop_close}"
                );
                played
                    .send(&[json!({ "id": drop_close["id"], "result": { "success": true } })])
                    .await;
                drop(played);
                (drop_stop, drop_block, drop_close)
            },
        );

        assert_eq!(drop_stop["method"], json!("Page.stopLoading"));
        assert_eq!(drop_block["method"], json!("Network.setBlockedURLs"));
        assert_eq!(drop_close["method"], json!("Target.closeTarget"));
    }

    /// Dropping `EnginePage::close()` AFTER `stop_subresources()` completed
    /// (while `Target.closeTarget` is pending) must skip duplicate
    /// `stop_subresources()` in `Drop` and send `Target.closeTarget` directly.
    #[test]
    fn close_cancelled_during_target_close_skips_duplicate_stop_subresources_in_drop() {
        let drop_cmd = run_cancelled_close(|mut played, cancel_at_tx, dropped_rx| async move {
            let stop = tokio::time::timeout(Duration::from_secs(2), played.command())
                .await
                .expect("expected Page.stopLoading");
            assert_eq!(stop["method"], json!("Page.stopLoading"));
            played.send(&[replay::answer(&stop, json!({}))]).await;

            let block = tokio::time::timeout(Duration::from_secs(2), played.command())
                .await
                .expect("expected Network.setBlockedURLs");
            assert_eq!(block["method"], json!("Network.setBlockedURLs"));
            played.send(&[replay::answer(&block, json!({}))]).await;

            // Hold the first Target.closeTarget until caller cancels `close()`.
            let first_close = tokio::time::timeout(Duration::from_secs(2), played.command())
                .await
                .expect("expected initial Target.closeTarget");
            assert_eq!(first_close["method"], json!("Target.closeTarget"));
            let _ = cancel_at_tx.send(());
            dropped_rx.await.expect("caller cancelled close()");

            // `Drop` must go straight to `Target.closeTarget` without repeating `stop_subresources()`.
            let next = tokio::time::timeout(Duration::from_secs(2), played.command())
                .await
                .expect("expected Target.closeTarget from Drop");
            played
                .send(&[json!({ "id": next["id"], "result": { "success": true } })])
                .await;
            drop(played);
            next
        });

        assert_eq!(
            drop_cmd["method"],
            json!("Target.closeTarget"),
            "Drop after completed stop_subresources must not resend Page.stopLoading or Network.setBlockedURLs"
        );
    }
}
