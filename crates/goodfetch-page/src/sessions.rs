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
//! Size: one table, each live Run's Sessions with their opening, closing
//! and reopening from run state, each of which reads and changes that table
//! under its one lock; the index of the Sessions and their pages, from ID
//! to handle, and the pages each Session holds itself (ADR 0146), a page's
//! end and the tables of states are in their own modules.

mod charset_refetch;
mod ends;
mod held_pages;
mod hop;
mod index;
mod life;
pub(crate) mod lifecycle;
mod memory;
mod recovery_report;
mod robots_txt;
pub(crate) mod session_pages;
mod spare;
mod spare_store;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use goodfetch_engine::browser_cache::{PinnedArtifact, Pins};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::egress::CdpUrlOrigin;
use goodfetch_engine::governor::{PageHold, Permit};
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::ledger::ChargeError;
use goodfetch_engine::local_addresses::Unavailable;
use goodfetch_engine::request_signing::{KeyError, RequestSigner};
use goodfetch_engine::response_cache::Caching;
use goodfetch_engine::run::{session_source_policy, strict_http_browser_required};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_key::Sealed;
use goodfetch_engine::run_state::{RunStateError, RunStateTables, SecretColumn, run_row};
use goodfetch_engine::runs::{self, RunError, RunKeyError};
use goodfetch_engine::secrets::Purpose;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::{
    RunSettings, SessionSourcePolicy, SettingsError, Values, check_recipe_entry_in_product,
    check_session_source_policy, get_or_default, setting, value_as,
};
use goodfetch_engine::settings_error::{settings_error, settings_error_for_recipe};
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_engine::{
    CALLER, CallContext, CallError, RunIndex, RunOfCall, SessionSettingsAnswer, SessionSettingsInfo,
};
use goodfetch_extractor::BuiltIn;
use goodfetch_identity_profile::IdentitySeed;
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::catalog::{Authority, SettingScope};
use goodfetch_protocol::connection::{CLOSED, CancelledBy, ClosedValue, WaitedFor};
use goodfetch_protocol::egress::{EGRESS_LOCAL_ADDRESSES, LocalAddressFailure};
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::live_view::{
    ENABLED as LIVE_VIEW_ENABLED, LIVE_VIEW_CONTROL_TAKEN, LiveViewTier, SessionWindowFocused,
    TIER as LIVE_VIEW_TIER,
};
use goodfetch_protocol::page::access_mode::{IDENTIFIED_SIGNATURE_AGENT, IDENTIFIED_SIGNING_KEY};
use goodfetch_protocol::page::borrow::RUN_BORROW;
use goodfetch_protocol::page::proxy::PROXY_PROVIDER;
use goodfetch_protocol::page::session::{
    NewSessionParams, RUN_NEW_SESSION, SESSION_NEW_PAGE, SessionOpened, SessionPersistenceStage,
    SessionRecoveryReport, SessionStateSummary,
};
use goodfetch_protocol::page::{
    ACTION_FORCE, BROWSER_HEADLESS, CONTENT_EXTRACTOR, CONTENT_EXTRACTORS,
    DEFAULT_TEST_ID_ATTRIBUTE, LOCATOR_TEST_ID_ATTRIBUTE, PageId, PageOpened, RUN_NEW_PAGE,
    SessionId,
};
use goodfetch_protocol::run::{Lifecycle, RUN_ENDED, RUN_NOT_FOUND, RunDetails, RunId};
use goodfetch_protocol::setting_scopes;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, RunOrigin, SESSION_SOURCE,
    SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer, TIMEOUT_ACTION,
    TIMEOUT_CLOSE, TIMEOUT_NAVIGATION, TIMEOUT_WAIT,
};
use goodfetch_protocol::tls::{
    CERTIFICATE_EXCEPTION_UNSUPPORTED, CertificateExceptionUnsupportedDetails,
    TLS_ACCEPT_INVALID_CERTS, TLS_TRUSTED_CAS,
};
use goodfetch_protocol::usage::PROXY_BYTES;
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;
use tracing::Instrument as _;

use crate::sync::AsyncMutex as Mutex;

use self::held_pages::HeldPages;
use self::index::{Index, RelayedOpen};
use self::life::{Ending, PageLife, SessionLife, session_closed};
pub(crate) use self::lifecycle::PageEvent;
use self::lifecycle::{
    Attributes, Owner, PageEffect, SessionEffect, SessionEvent, SessionState, Source,
};
pub(crate) use self::recovery_report::{PersistContext, SessionRecoveryReportPart};
use self::recovery_report::{
    SessionRecoveryLedger, persistence_failed_error, provenance_entry, upsert_recovery_report,
};
use crate::access_mode::{
    self, BrowserFamily, Refusal, SessionIdentityPlan, SessionSettings, SigningPlan,
};
use crate::approvals::{
    ApprovalAction, ApprovalWait, Approvals, SourceDomains, approval_action_for_source,
    caller_actor_label, record_login_audit, record_saved_identity_domains_widened,
    source_requires_approval, widened_identity_domains,
};
use crate::browser_run::BrowserRun;
use crate::cdp::borrowed::{CdpUrl, resolve_of};
use crate::cdp::carried::Carried;
use crate::cdp::driver::{
    AttachedTarget, OnPopup, PageDriver, PopupHandler, SessionEgress, Visibility,
    counted_as_opening,
};
use crate::cdp::launch::{LaunchMode, Launcher, Window};
use crate::cdp::live_view::WatchedTabs;
use crate::cdp::{CREATE_TARGET, TargetId};
use crate::consent::Consent;
use crate::consent::gpc::GpcPlan;
use crate::dialogs::Dialogs;
use crate::document_request::{DocumentRequest, Unread};
use crate::egress_relay::{self, EgressRelay};
use crate::emulation::{self, SessionEmulation};
pub(crate) use crate::errors::page_closed;
use crate::errors::{cancelled, invalid_transition, run_stopped};
use crate::fingerprint_method::FingerprintPlan;
use crate::hiding::SessionHiding;
use crate::human_input;
use crate::interception::{
    EngineRequests, HeldBrowser, Interception, Lookups, RunPowers, SessionInterception,
};
use crate::page_events;
use crate::page_functions::Injections;
use crate::page_owner::PageOwner;
use crate::page_value::{
    HandlerPages, HeldPlace, Observer, PageOpening, PageValue, PooledSession, Reader,
    ReleaseOptions,
};
use crate::pool::{
    BrowserPlacement, InBrowser, LocalFailure, OpenBudget, Placement, Pool, Seat, SeatPlacement,
};
use crate::proxy::{self, Opening, SessionProxy};
use crate::recovery::{Checking, Declared};
use crate::trace;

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
        "CREATE TABLE IF NOT EXISTS pool_session_state (pool_id TEXT NOT NULL PRIMARY KEY, state BLOB NOT NULL) STRICT",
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

/// A crawl pool Session's `state` is secret: its cookies and `localStorage`
/// may hold login tokens and session identifiers across a crawl resume
/// (ADRs 0056, 0092, 0102; #1615).
const POOL_SESSION_STATE: SecretColumn = SecretColumn {
    table: "pool_session_state",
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
    /// Pool Session IDs retired in this Run, preventing late or racing opens
    /// from re-registering a retired pool Session (#1615).
    pooled_retired: BTreeSet<SessionId>,
    /// Position of each pool Session once registered in `entries.sessions`,
    /// allowing `retire` to clean up even if an in-flight open cancelled after
    /// registration before resolving its `OnceCell` (#1615).
    pooled_positions: BTreeMap<SessionId, u32>,
    /// Sealed cookie, `localStorage`, and identity state loaded from
    /// `pool_session_state` when the Run is reached, restored when each pool
    /// Session opens its browser context on resume (ADRs 0056, 0092; #1615).
    pooled_states: BTreeMap<SessionId, Sealed>,
    /// The position of each Session opened for a borrowed browser context
    /// (`run.borrow()`, ADR 0089), keyed by `BrowserContextID`.
    borrowed_contexts: BTreeMap<String, u32>,
    /// Cursory's human-like input shapes loaded once per Run (ADR 0035, 0140).
    human_input: Arc<OnceCell<human_input::Plan>>,
    /// In-flight Spare-page eviction count shared across the Run's Sessions
    /// so async closes do not trigger over-eviction (ADR 0143; #2182).
    evicting_spares: EvictingSpares,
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
    /// Whether this Session was ever lent via `page.lend()` (ADR 0089).
    was_lent: std::sync::OnceLock<()>,
    /// Whether this Session inherited `was_lent: true` from a reused Saved
    /// identity (ADR 0089; story 8-57). Kept separate from `was_lent` so
    /// pooled lend reservation (`was_lent.get().is_none()`) is unaffected.
    saved_was_lent: bool,
    /// Effective `stealth.identity.*` narrowing active when this Session
    /// opened (ADR 0035; story 8-52), persisted on `session.save_identity`.
    identity_narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    /// The serving identity the crawl must reserve, distinct from the
    /// browser's own position in the Run.
    pool_id: Option<SessionId>,
    /// Optional source identity metadata persisted alongside cookies/storage
    /// in `pool_session_state` so `InstalledBrowser` (`locale`, `timezone_id`,
    /// `machine_binding`) and `SavedIdentity` pool Sessions survive `run.resume`
    /// without re-reading disk (ADRs 0035, 0056, 0092; #1615).
    pool_identity: Option<PersistedPoolIdentity>,
    /// Lock-free mirror of whether this pooled Session currently holds saved
    /// cookie/storage/identity state, read on navigation detection without
    /// locking `saved_state` (#1615).
    pool_has_saved_state: crate::sync::AtomicBool,
    /// The current pooled endpoint's revocation and cleanup, awaited before
    /// retirement even if its owner already discarded the handler's Page.
    close_lend: crate::sync::Mutex<Option<crate::page_value::Opening<'static, ()>>>,
    /// Keeps the Run's Effect window aware when this Session runs on a shared
    /// Borrowed browser (`running_browser` or non-exclusive `cdp_url`; ADR 0106).
    external_driver: tokio::sync::OnceCell<goodfetch_engine::runs::ExternalDriverGuard>,
    /// Consent-set cookies and `localStorage` entries recorded per registrable
    /// domain during this Session (ADR 0048; #2380): dropped on `save_identity`
    /// if outside the saving Run's `consent.domains` without touching login
    /// cookies or other session state.
    accepted_consent: Arc<Mutex<crate::consent_walls::ConsentAcceptedState>>,
    /// The browser window mode resolved when the Session opened (ADRs 0048,
    /// 0129), reused by Human pause channel detection so policy lives in one
    /// place (`placement`).
    window: Window,
    /// Re-importable source metadata (`state_file`, `cookie_header`,
    /// `saved_identity`, or `installed_browser`) kept for lost-login recovery
    /// Step 2 (ADR 0006; ticket #747).
    reimport_source: Option<(SessionSource, SettingsLayer)>,
    /// Immutable open-time source metadata kept so dynamic updates (such as
    /// `was_lent`, `accepted_consent`, or approved `source_domains`) can
    /// re-seal `page_sessions.source` cleanly without losing open-time fields
    /// (#4784).
    recorded_source_base: RecordedSourceBase,
    /// The cookies and `localStorage` last persisted to `page_sessions.state`
    /// alongside the latest browser observation, serialized per Session so
    /// concurrent navigations cannot overwrite newer state with older state.
    saved_state: Arc<Mutex<SavedState>>,
    /// Session-wide gate held while a Lent page's detach cleanup and
    /// restoration run so concurrent calls on sibling tabs or the Session wait
    /// until restoration completes (ADR 0089; #921, #4786).
    lend_teardown: LendTeardownGate,
    /// Set when shared browser-context restoration after a Lent page attach
    /// failed or was cancelled, quarantining the shared Session across all tabs
    /// and `session.save_identity` until restoration succeeds or the Session
    /// closes (#4786).
    lend_quarantine: Arc<crate::sync::Mutex<Option<LendQuarantine>>>,
    /// Whether this Session's Run uses `run_state.batch.sync: off`, computed
    /// once when the Session opens so state updates use `write_deferred` with
    /// zero per-click sync/transaction overhead (ADR 0140, #4785).
    defer_state_writes: bool,
    /// Most recent unconfirmed recovery record for this Session, persisted in
    /// `page_sessions.source` when storage is healthy so restarts retain it
    /// (#4785).
    unconfirmed_recovery: Arc<crate::sync::Mutex<Option<SessionRecoveryReport>>>,
    /// Live view control ownership for this Session: notifies each page's
    /// Consent prompt runner (ADR 0048) and holds `PageHold::Person` on the
    /// Session's open pages while a person holds control (ADRs 0040, 0122).
    live_view_control: Arc<SessionLiveViewControl>,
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
struct SessionControlObserver(std::sync::Weak<Session>);

impl goodfetch_engine::live_view::LiveViewControlObserver for SessionControlObserver {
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

/// Notifies [`WatchedTabs`] that `session` opened, attaching its Run ID,
/// control-lock timings, and control-ownership observer strictly outside
/// all membership locks.
fn notify_session_opened(
    watched: &crate::cdp::live_view::WatchedTabs,
    session: &SessionId,
    open: &Arc<Session>,
) {
    use goodfetch_engine::live_view::{ControlTimings, LiveViewControlObserver};
    use goodfetch_engine::settings::{RunSettings, value_as};
    use goodfetch_protocol::live_view::{
        CONTROL_IDLE_RELEASE, CONTROL_IDLE_WARNING, CONTROL_REQUEST_TIMEOUT,
    };

    let run_id = open.run.identity.id().clone();
    let settings = crate::access_mode::SessionSettings::new(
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
    watched.session_opened_with(session, Some(run_id), Some(timings), Some(observer));
}

impl Session {
    /// Refuses reuse of this Session when shared post-lend restoration is
    /// uncertain (#4786).
    pub(super) fn check_usable(&self, session: &SessionId) -> Result<(), CallError> {
        if let Some(quarantine) = self.lend_quarantine.lock().as_ref() {
            return Err(session_quarantined_error(session, &quarantine.reason));
        }
        Ok(())
    }

    /// Whether this Session was ever lent to external code, either in this Run
    /// or in a prior Run captured by its Saved identity (ADR 0089; story 8-57).
    fn ever_lent(&self) -> bool {
        self.saved_was_lent || self.was_lent.get().is_some()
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
            let initial = if init.initial_state_durable {
                SavedState::seeded(carried.clone())
            } else {
                SavedState::unpersisted(carried.clone())
            };
            Arc::new(Mutex::new(initial))
        });
        let recorded_source_base = RecordedSourceBase::from_resolved(resolved);
        let trace_capture = crate::cdp::TraceCaptureStage::for_run(&init.run.trace);
        let defer_state_writes = is_sync_off(&init.run);
        let pool_identity = init
            .pool_id
            .as_ref()
            .and_then(|_| PersistedPoolIdentity::from_opened(opened));
        let has_initial_pool_state = init.pool_id.is_some()
            && (init.initial_state_durable
                || carried.is_some_and(|carried| !carried.is_empty())
                || pool_identity.is_some());
        let open = Arc::new(Self {
            pages: HeldPages::owned(init.owner.state_owner()),
            spares: spare_store::SessionSpares::owned(init.owner.state_owner()),
            hop_pages: hop::SessionHopPages::owned(init.owner.state_owner()),
            evicting_spares: init.evicting_spares,
            owner: init.owner,
            run: init.run,
            position: init.position,
            seat: init.seat,
            settings: init.settings,
            page_check: init.page_check,
            own_source: init.own_source,
            life: init.life,
            proxy: init.egress.proxy,
            egress_marked: OnceCell::new(),
            relay: init.egress.relay,
            http_credentials: init.egress.http_credentials,
            reopen_failed: std::sync::OnceLock::new(),
            held_frames: borrowed.map(|_| HeldFrames::default()),
            injections: Injections::default(),
            fingerprint: init.fingerprint,
            human_input: init.human_input,
            hiding: Arc::default(),
            trace_capture,
            interception: init.interception,
            page_listeners: session_pages::PageListeners::default(),
            run_index: context.engine().run_index().clone(),
            is_profile_directory: opened.profile().is_some(),
            borrowed_source: borrowed.map(|target| target.source_kind),
            borrowed_browser_verified: std::sync::OnceLock::new(),
            borrowed_claim_lock: crate::sync::AsyncMutex::new(()),
            borrowed_browser_key: crate::sync::Mutex::new(init.borrowed_browser_key),
            browser_family: init.identity.browser_family,
            access_mode: init.identity.access_mode,
            identity_seed: init.identity.seed,
            effective_user_agent: init.identity.effective_user_agent,
            effective_locale: init.identity.effective_locale,
            effective_timezone: init.identity.effective_timezone,
            machine_binding: init.identity.machine_binding,
            was_lent: std::sync::OnceLock::new(),
            saved_was_lent: init.identity.saved_was_lent,
            identity_narrowing: init.identity.narrowing,
            pool_id: init.pool_id,
            pool_identity,
            pool_has_saved_state: crate::sync::AtomicBool::new(has_initial_pool_state),
            close_lend: crate::sync::Mutex::new(None),
            external_driver: tokio::sync::OnceCell::new(),
            accepted_consent: Arc::new(Mutex::new(
                crate::consent_walls::ConsentAcceptedState::default(),
            )),
            window: init.window,
            reimport_source: resolved.reimport_source.clone(),
            recorded_source_base,
            saved_state,
            lend_teardown: LendTeardownGate::new(),
            lend_quarantine: Arc::new(crate::sync::Mutex::new(None)),
            defer_state_writes,
            unconfirmed_recovery: Arc::new(crate::sync::Mutex::new(None)),
            live_view_control: Arc::default(),
        });
        if carried.is_some() || open.is_profile_directory || open.borrowed_source.is_some() {
            open.pages.mark_login_held();
        }
        open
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
    /// Whether `resolved.opened.carried()` has already been durably written
    /// to SQLite (`page_sessions.state` or restored from `pool_session_state`).
    initial_state_durable: bool,
}

/// Reason a Session or Page is quarantined after incomplete lend restoration
/// (#4786).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LendQuarantine {
    pub(crate) reason: String,
}

/// Scope of an incomplete or failed post-lend restoration (#4786).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LendRestorationScope {
    /// Shared browser-context settings (such as permissions) could not be
    /// confirmed restored, quarantining the whole Session.
    Shared,
    /// Shared browser-context settings were confirmed restored, and only the
    /// lent Page's own overrides (emulation or fingerprint) failed to restore.
    PageLocal,
}

impl LendRestorationScope {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::PageLocal => "page_local",
        }
    }
}

/// Truthful result of restoring Session and Page state when a Lent page's
/// attach ends (#4786).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LendRestorationOutcome {
    /// Shared settings and (when the Page is still open) Page-local overrides
    /// were confirmed restored.
    Restored,
    /// Restoration failed at `scope`.
    Failed {
        scope: LendRestorationScope,
        error: String,
    },
    /// Restoration was cancelled before finishing at `scope`.
    Cancelled { scope: LendRestorationScope },
}

impl LendRestorationOutcome {
    /// Whether restoration fully succeeded.
    pub(crate) const fn reapplied(&self) -> bool {
        matches!(self, Self::Restored)
    }

    /// Whether the shared Session is quarantined as a result of this outcome.
    pub(crate) const fn session_quarantined(&self) -> bool {
        matches!(
            self,
            Self::Failed {
                scope: LendRestorationScope::Shared,
                ..
            } | Self::Cancelled {
                scope: LendRestorationScope::Shared,
            }
        )
    }

    /// Whether only the lent Page is quarantined as a result of this outcome.
    pub(crate) const fn page_quarantined(&self) -> bool {
        matches!(
            self,
            Self::Failed {
                scope: LendRestorationScope::PageLocal,
                ..
            } | Self::Cancelled {
                scope: LendRestorationScope::PageLocal,
            }
        )
    }

    /// Converts a non-restored outcome into the caller-facing [`CallError`].
    pub(crate) fn to_call_error(&self, session: &SessionId, page_id: &PageId) -> Option<CallError> {
        match self {
            Self::Restored => None,
            Self::Failed {
                scope: LendRestorationScope::Shared,
                error,
            } => Some(session_quarantined_error(session, error)),
            Self::Failed {
                scope: LendRestorationScope::PageLocal,
                error,
            } => Some(page_quarantined_error(session, page_id, error)),
            Self::Cancelled {
                scope: LendRestorationScope::Shared,
            } => Some(session_quarantined_error(
                session,
                "restoration was cancelled before shared settings were confirmed",
            )),
            Self::Cancelled {
                scope: LendRestorationScope::PageLocal,
            } => Some(page_quarantined_error(
                session,
                page_id,
                "restoration was cancelled before page-local overrides were confirmed",
            )),
        }
    }
}

fn session_quarantined_error(session: &SessionId, reason: &str) -> CallError {
    CallError::new(
        &goodfetch_protocol::page::lend::SESSION_RESERVED,
        format!(
            "session `{}` is quarantined because shared settings could not be confirmed restored after lending ({reason}); retry `cdp_endpoint.close` to restore it or call `session.close`",
            session.0
        ),
        &goodfetch_protocol::page::lend::SessionReservedDetails {
            session_id: session.clone(),
        },
    )
}

fn page_quarantined_error(session: &SessionId, page_id: &PageId, reason: &str) -> CallError {
    CallError::new(
        &goodfetch_protocol::page::lend::SESSION_RESERVED,
        format!(
            "page `{}` in session `{}` is quarantined because its page-local overrides could not be confirmed restored after lending ({reason}); sibling pages remain usable, or retry `cdp_endpoint.close` / close this page",
            page_id.0, session.0
        ),
        &goodfetch_protocol::page::lend::SessionReservedDetails {
            session_id: session.clone(),
        },
    )
}

/// Ensures that dropping a restoration future mid-await leaves the appropriate
/// scope quarantined so no caller can reuse uncertain state (#4786).
struct RestoreCancelGuard {
    session_quarantine: Arc<crate::sync::Mutex<Option<LendQuarantine>>>,
    page_quarantine: Option<Arc<crate::sync::Mutex<Option<LendQuarantine>>>>,
    scope: LendRestorationScope,
    armed: bool,
}

impl RestoreCancelGuard {
    fn new(
        session_quarantine: Arc<crate::sync::Mutex<Option<LendQuarantine>>>,
        page_quarantine: Option<Arc<crate::sync::Mutex<Option<LendQuarantine>>>>,
    ) -> Self {
        Self {
            session_quarantine,
            page_quarantine,
            scope: LendRestorationScope::Shared,
            armed: true,
        }
    }

    fn shared_confirmed(&mut self) {
        self.scope = LendRestorationScope::PageLocal;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RestoreCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match self.scope {
            LendRestorationScope::Shared => {
                if let Some(mut slot) = self.session_quarantine.lock_on_drop() {
                    *slot = Some(LendQuarantine {
                        reason: "restoration cancelled before shared settings were confirmed"
                            .to_owned(),
                    });
                }
            }
            LendRestorationScope::PageLocal => {
                if let Some(page_quarantine) = &self.page_quarantine
                    && let Some(mut slot) = page_quarantine.lock_on_drop()
                {
                    *slot = Some(LendQuarantine {
                        reason: "restoration cancelled before page-local overrides were confirmed"
                            .to_owned(),
                    });
                }
            }
        }
    }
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

/// Saved-identity metadata stored inside [`PersistedPoolIdentity::SavedIdentity`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PersistedSavedIdentity {
    name: String,
    access_mode: String,
    browser_family: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_agent: Option<String>,
    identity_seed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timezone_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proxy_binding: Option<goodfetch_protocol::session_export::SavedProxyBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine_binding: Option<String>,
    #[serde(default)]
    was_lent: bool,
}

/// Source identity metadata persisted alongside cookies/storage inside
/// `pool_session_state.state` so resumed crawl pool Sessions preserve
/// `InstalledBrowser` identity (`locale`, `timezone_id`, `machine_binding`)
/// and survive `SavedIdentity` deletion on disk (ADRs 0035, 0056, 0092; #1615).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PersistedPoolIdentity {
    Imported {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locale: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone_id: Option<String>,
        machine_binding: String,
    },
    SavedIdentity(Box<PersistedSavedIdentity>),
}

impl PersistedPoolIdentity {
    fn from_opened(opened: &OpenedSource) -> Option<Self> {
        match opened {
            OpenedSource::Imported(imported) => Some(Self::Imported {
                locale: imported.locale.clone(),
                timezone_id: imported.timezone_id.clone(),
                machine_binding: imported.machine_binding.clone(),
            }),
            OpenedSource::SavedIdentity(saved) => {
                Some(Self::SavedIdentity(Box::new(PersistedSavedIdentity {
                    name: saved.name.clone(),
                    access_mode: saved.access_mode.clone(),
                    browser_family: saved.browser_family.clone(),
                    user_agent: saved.user_agent.clone(),
                    identity_seed: saved.identity_seed.0,
                    locale: saved.locale.clone(),
                    timezone_id: saved.timezone_id.clone(),
                    proxy_binding: saved.proxy_binding.clone(),
                    narrowing: saved.narrowing.clone(),
                    machine_binding: saved.machine_binding.clone(),
                    was_lent: saved.was_lent,
                })))
            }
            OpenedSource::Fresh
            | OpenedSource::Borrowed(_)
            | OpenedSource::Carried(_)
            | OpenedSource::ProfileDirectory(_) => None,
        }
    }
}

/// Sealed JSON envelope persisted in `pool_session_state.state`: flattened
/// [`Carried`] cookies/storage plus optional [`PersistedPoolIdentity`].
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct PersistedPoolSessionState {
    #[serde(flatten)]
    carried: Carried,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<PersistedPoolIdentity>,
}

/// The `localStorage` accumulated across origins a Session has visited,
/// keeping the last durable snapshot confirmed in `page_sessions.state`
/// distinct from the latest browser observation (#4784).
struct SavedState {
    storage: BTreeMap<String, Vec<(String, String)>>,
    /// Departed origins whose live `localStorage` has not yet been durably
    /// captured (#4784, #4785), surviving transient capture failures,
    /// `A -> B -> C` chains, tab close, and session-wide captures.
    pending_departed: BTreeSet<String>,
    /// Snapshot last confirmed written to `page_sessions.state` or
    /// `pool_session_state` in SQLite, or `None` while a write is in flight or
    /// was cancelled/failed with unknown on-disk state (#4784, #1615).
    last_durable: Option<Carried>,
    /// Non-sensitive summary of the last snapshot SQLite actually confirmed
    /// writing, preserved across in-flight, cancelled, or failed writes so
    /// `SessionRecoveryReport.last_durable` stays truthful (#4785, #1615).
    last_confirmed_durable_summary: SessionStateSummary,
    /// Latest snapshot observed from the live browser context.
    latest_observation: Carried,
    /// Last `document.cookie` string observed inline per origin on pooled
    /// navigations, used to skip `Storage.getCookies` when unchanged (#1615).
    last_visible_cookies: BTreeMap<String, String>,
    /// Whether a `pool_session_state` row currently exists in SQLite for this
    /// pooled Session (true when restored or inserted, false when deleted or
    /// never persisted), so retirement deletes persisted rows (including
    /// metadata-only `InstalledBrowser` rows) while cookieless pools still
    /// perform zero commits (#1615, #2168).
    has_persisted_row: bool,
}

impl Default for SavedState {
    fn default() -> Self {
        Self {
            storage: BTreeMap::new(),
            pending_departed: BTreeSet::new(),
            last_durable: Some(Carried::default()),
            last_confirmed_durable_summary: SessionStateSummary::default(),
            latest_observation: Carried::default(),
            last_visible_cookies: BTreeMap::new(),
            has_persisted_row: false,
        }
    }
}

impl SavedState {
    fn seeded(initial: Carried) -> Self {
        let summary = initial.summary();
        Self {
            storage: initial.storage_map(),
            pending_departed: BTreeSet::new(),
            last_durable: Some(initial.clone()),
            last_confirmed_durable_summary: summary,
            latest_observation: initial,
            last_visible_cookies: BTreeMap::new(),
            has_persisted_row: true,
        }
    }

    /// Seeds observed state from `initial` before SQLite confirms its first
    /// durable write, keeping `last_durable` empty until `write_session_state`
    /// succeeds (ADR 0092; #4785, #1615).
    fn unpersisted(initial: Carried) -> Self {
        Self {
            storage: initial.storage_map(),
            pending_departed: BTreeSet::new(),
            last_durable: Some(Carried::default()),
            last_confirmed_durable_summary: SessionStateSummary::default(),
            latest_observation: initial,
            last_visible_cookies: BTreeMap::new(),
            has_persisted_row: false,
        }
    }

    /// Invalidates `last_durable` before awaiting a SQLite write so a
    /// cancelled or failed write never lets a subsequent revert falsely
    /// short-circuit, while preserving `last_confirmed_durable_summary` for
    /// `SessionRecoveryReport` (#4785, #1615).
    fn begin_write(&mut self) {
        if let Some(previous) = self.last_durable.take() {
            self.last_confirmed_durable_summary = previous.summary();
        }
    }

    /// Records `durable` as the confirmed on-disk snapshot after SQLite
    /// acknowledges the write (#4785, #1615).
    fn confirm_write(&mut self, durable: Carried) {
        self.last_confirmed_durable_summary = durable.summary();
        self.last_durable = Some(durable);
    }

    fn last_durable_summary(&self) -> SessionStateSummary {
        self.last_durable.as_ref().map_or_else(
            || self.last_confirmed_durable_summary.clone(),
            Carried::summary,
        )
    }

    fn has_durable_state(&self) -> bool {
        self.last_durable
            .as_ref()
            .is_some_and(|carried| !carried.is_empty())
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
        self.recorded_source_base
            .borrowed
            .as_ref()
            .is_some_and(|target| !target.cdp_url.exclusive)
    }

    fn take_borrowed_browser_key(&self) -> Option<String> {
        self.borrowed_browser_key.lock().take()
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
        self.external_driver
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

/// Whether a page opens for an interactive caller (`run.new_page` /
/// `session.new_page`) or for Foxhound's crawl browser-tier pool
/// (`BrowserPages::open`).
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
}

/// Whether a Foxhound browser-tier pool Session suppresses Chromium's implicit
/// `/favicon.ico` subresource probes in interception (#2100).
///
/// Headless, non-stealth, engine-launched pool Sessions suppress default
/// `/favicon.ico` requests so pool pages stay visible (`Visibility::Visible`,
/// keeping `window.innerHeight` and `IntersectionObserver` functional) without
/// sending spurious favicon traffic to target sites. Headful, `stealth`,
/// Borrowed-browser, and interactive (`Opener::Default`) Sessions leave
/// `/favicon.ico` untouched.
fn pool_suppresses_favicon(
    opener: &Opener,
    own: &Values,
    run: &BrowserRun,
    access_mode: crate::access_mode::AccessMode,
    borrowed: Option<&BorrowedTarget>,
) -> bool {
    if !matches!(opener, Opener::Pool { .. })
        || access_mode == crate::access_mode::AccessMode::Stealth
        || borrowed.is_some()
    {
        return false;
    }
    let settings = SessionSettings::new(own, run.identity.settings().map(RunSettings::resolved));
    value_as(&BROWSER_HEADLESS, settings.scoped(&BROWSER_HEADLESS).0)
}

/// Who opens a Session no `run.new_session` call opens.
enum Opener {
    /// The Run's first `run.new_page`: its default Session, kept in run
    /// state.
    Default,
    /// A crawl's Session pool, which keeps its Sessions itself: a resumed
    /// Run reopens none of them, the pool opening each again at its next
    /// page. Its egress relay binds the rotation position the pool gave
    /// it, when it gave one.
    Pool {
        id: SessionId,
        address_ordinal: Option<u64>,
        proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
        local_cdp: Option<String>,
    },
}

impl Opener {
    fn proxy_kind(&self) -> Option<goodfetch_protocol::page::proxy::ProxyKind> {
        match self {
            Self::Pool { proxy_kind, .. } => *proxy_kind,
            Self::Default => None,
        }
    }

    fn address_ordinal(&self, position: u32) -> u64 {
        match self {
            Self::Pool {
                address_ordinal: Some(ordinal),
                ..
            } => *ordinal,
            Self::Default | Self::Pool { .. } => rotation_ordinal(position),
        }
    }

    fn local_cdp(&self) -> Option<&str> {
        match self {
            Self::Pool { local_cdp, .. } => local_cdp.as_deref(),
            Self::Default => None,
        }
    }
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
    /// Its admission of the governor's `browser_page` kind, given back once
    /// the page leaves and no call holds it.
    admission: Arc<Permit>,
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
    /// Shared reference to the owning Session's post-lend quarantine (#4786).
    pub(super) session_quarantine: Arc<crate::sync::Mutex<Option<LendQuarantine>>>,
    /// Page-local post-lend quarantine set when shared restoration succeeded
    /// and only this Page's overrides failed or were cancelled (#4786).
    pub(super) page_quarantine: Arc<crate::sync::Mutex<Option<LendQuarantine>>>,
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
        if let Some(quarantine) = self.page_quarantine.lock().as_ref() {
            return Err(page_quarantined_error(
                &self.session,
                page_id,
                &quarantine.reason,
            ));
        }
        Ok(())
    }
}

/// Reference-counted gate held while a Lent page's detach cleanup and
/// restoration run so any concurrent or subsequent engine action on the
/// Session (including sibling tabs) waits until restoration finishes
/// (ADR 0089; #921, #4786).
#[derive(Clone)]
pub(crate) struct LendTeardownGate {
    tx: Arc<tokio::sync::watch::Sender<usize>>,
}

/// Releases one hold on [`LendTeardownGate`] when dropped, even on task
/// cancellation.
pub(crate) struct LendTeardownGuard {
    tx: Arc<tokio::sync::watch::Sender<usize>>,
}

/// Roll back the transition if binding fails or is cancelled. Teardown paths
/// (`retire`, `session.close`, and Run end) wait for publication and close any
/// bound lend so loan cleanup finishes before pages and browsers stop.
pub(crate) struct StartingLend {
    session: Arc<Session>,
    _publishing: LendTeardownGuard,
    reservation: Option<crate::page_value::LendCommit>,
    bound: bool,
}

impl StartingLend {
    pub(crate) fn bound(&mut self, close: impl Future<Output = ()> + Send + 'static) {
        *self.session.close_lend.lock() = Some(Box::pin(close));
        self.bound = true;
    }

    pub(crate) async fn commit(&mut self, context: &CallContext) -> Result<(), CallError> {
        if let Some(reservation) = self.reservation.take() {
            reservation
                .await
                .map_err(|error| unavailable_state(&self.session.run, &error, context))?;
        }
        let _ = self.session.was_lent.set(());
        Ok(())
    }
}

impl Drop for StartingLend {
    fn drop(&mut self) {
        if !self.bound {
            let _ = self.session.life.apply(SessionEvent::AttachEnded, None);
        }
    }
}

impl Drop for LendTeardownGuard {
    fn drop(&mut self) {
        self.tx.send_modify(|active| {
            *active = active.saturating_sub(1);
        });
    }
}

impl LendTeardownGate {
    pub(super) fn new() -> Self {
        let (tx, _) = tokio::sync::watch::channel(0);
        Self { tx: Arc::new(tx) }
    }

    pub(crate) fn begin(&self) -> LendTeardownGuard {
        self.tx.send_modify(|active| *active += 1);
        LendTeardownGuard {
            tx: Arc::clone(&self.tx),
        }
    }

    fn active(&self) -> bool {
        *self.tx.borrow() != 0
    }

    pub(crate) async fn wait(&self) {
        if !self.active() {
            return;
        }
        let mut rx = self.tx.subscribe();
        if *rx.borrow() == 0 {
            return;
        }
        let _ = rx.wait_for(|active| *active == 0).await;
    }
}

/// Waits for any in-flight lend publication or detach cleanup on `open`,
/// closes an active lend handle if present, and waits until teardown completes
/// (bounded by `timeout.close`).
async fn drain_active_lend(open: &Session) -> Result<(), CallError> {
    if !open.lend_teardown.active()
        && open.was_lent.get().is_none()
        && open.close_lend.lock().is_none()
    {
        return Ok(());
    }
    let run = &open.run.identity;
    let deadline = Deadline::of_resolved(run.settings().map(RunSettings::resolved), &TIMEOUT_CLOSE);
    deadline
        .within(
            &run.clock(),
            WaitedFor::ANSWER,
            drain_lend_state(&open.lend_teardown, &open.close_lend),
        )
        .await
}

async fn drain_lend_state(
    gate: &LendTeardownGate,
    close_lend: &crate::sync::Mutex<Option<crate::page_value::Opening<'static, ()>>>,
) {
    gate.wait().await;
    let close = close_lend.lock().take();
    if let Some(close) = close {
        close.await;
    }
    gate.wait().await;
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
    pub(super) fn admission(&self) -> &Permit {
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
        if let Some(in_browser) = self.in_browser.take() {
            if self.document_continued {
                crate::cdp::CdpPage::of(&self.driver)
                    .stop_subresources()
                    .await;
            }
            self.driver.close().await;
            drop(in_browser);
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

    /// Opens a Session of the live Run `params` names, from its own source,
    /// else the Run's, under its own settings: its browser context is made
    /// now, launching the Run's browser when no Session has.
    #[expect(
        clippy::too_many_lines,
        reason = "opens a Session across settings, access mode, emulation, egress, proxy, relay, and pool seating"
    )]
    pub(crate) async fn new_session(
        &self,
        mut params: NewSessionParams,
        context: &CallContext,
    ) -> Result<SessionOpened, CallError> {
        self.owner.bind(context.engine().owner().state_owner());
        let run = live(&params.run_id, context).await?;
        if run.identity.is_strict_http() {
            return Err(strict_http_browser_required(RUN_NEW_SESSION.name));
        }
        let own_source = params
            .source
            .as_ref()
            .map(|inner| inner.as_ref().map(SessionSource::redacted));
        let source_override = params
            .source
            .as_ref()
            .and_then(|inner| inner.as_ref())
            .cloned();
        let named = checked_new_source(&run, &mut params, context)?;
        let settings = self
            .session_settings_for(&run, &params.settings, source_override.as_ref(), context)
            .await?;
        let page_check = Declared::of(&run.identity, &settings)?.map(Arc::new);
        let browser_family = BrowserFamily::of(named.as_ref().map(|n| &n.source));
        let (identity, mut emulation) =
            session_plans(&settings, &run.identity, named.as_ref(), context)?;
        let (resolved_source, gpc) =
            opening_source_and_gpc(&settings, &run, named, &self.pins, &self.approvals, context)
                .await?;
        let opened = &resolved_source.opened;
        if let Some(saved) = opened.saved_identity() {
            crate::saved_identity::check_access_mode(saved, identity.mode)?;
            if emulation.locale.is_none() {
                emulation.locale = saved.locale.clone();
            }
            if emulation.timezone_id.is_none() {
                emulation.timezone_id = saved.timezone_id.clone();
            }
        }
        if let Some(imported) = opened.imported() {
            if emulation.locale.is_none() {
                emulation.locale = imported.locale.clone();
            }
            if emulation.timezone_id.is_none() {
                emulation.timezone_id = imported.timezone_id.clone();
            }
        }
        if let Some(profile) = opened.profile()
            && emulation.locale.is_none()
        {
            emulation.locale = profile.locale.clone();
        }
        let seed = match opened.saved_identity() {
            Some(saved) => saved.identity_seed,
            None => IdentitySeed(run.entropy.fork().await.next_u64()),
        };
        let browser_family = browser_family_for_resolved(&resolved_source, browser_family);
        let saved_narrowing = opened
            .saved_identity()
            .and_then(|saved| saved.narrowing.as_ref());
        let fingerprint =
            fingerprint_of(&run, &settings, &identity, seed, saved_narrowing, context).await?;
        let runtime_already_allowed = identity
            .profile
            .as_ref()
            .is_some_and(|p| p.runtime == crate::access_mode::RuntimeDomain::Allowed);
        let borrowed = opened.borrowed();
        let carried = opened.carried();
        no_local_address_on(&run, &settings, source_of(borrowed))?;
        no_certificate_exception_on(
            &run,
            &settings,
            source_of(borrowed),
            borrowed.map_or("launched", |target| target.source_kind),
        )?;
        let signing = open_signing(&run, identity.signing.as_ref(), context).await?;
        self.reach(&run, context).await?;
        let (position, pool, human_cell) = self.index.take_position(&run.identity)?;
        let human_input = human_input_of(&human_cell, &run, &identity, context).await;
        let owner = run.identity.owner().child();
        let requested_provider = requested_proxy_provider(&run, &settings);
        let reuse_sticky = opened.saved_identity().and_then(|saved| {
            crate::identity_binding::sticky_session_for_reuse(
                saved.proxy_binding.as_ref(),
                requested_provider.as_deref(),
            )
        });
        let proxy = open_proxy(
            (&run, &owner),
            &settings,
            context,
            position,
            None,
            reuse_sticky,
        )
        .await?;
        let relay = match async {
            no_proxy_under(borrowed, proxy.as_deref())?;
            if let Some(saved) = opened.saved_identity() {
                let actual_proxy = proxy.as_deref().map(SessionProxy::binding);
                crate::saved_identity::check_proxy_binding(saved, actual_proxy.as_ref())?;
                crate::saved_identity::check_machine_binding(
                    saved.machine_binding.as_deref(),
                    proxy.is_some(),
                    run.identity.id(),
                    context,
                )
                .await?;
            }
            let relay = open_relay(
                RelayOwner {
                    run: &run,
                    tasks: &owner,
                },
                &settings,
                proxy.as_ref(),
                borrowed.is_some(),
                &pool,
                rotation_ordinal(position),
                context,
            )
            .await?;
            if let Some(saved) = opened.saved_identity() {
                crate::saved_identity::audit_reused(saved, run.identity.id(), context).await?;
            }
            Ok(relay)
        }
        .await
        {
            Ok(relay) => relay,
            Err(error) => {
                owner.stop().await;
                return Err(error);
            }
        };
        let http_credentials = http_credentials_of(&run, &settings);
        let attributes = if borrowed.is_some() {
            BORROWED
        } else if opened.profile().is_some() {
            IN_PLACE_PROFILE
        } else {
            FRESH
        };
        let saved_identity_name = opened.saved_identity().map(|s| s.name.as_str());
        let session_identity = SessionIdentityInit::resolve(SessionIdentityContext {
            browser_family,
            identity: &identity,
            seed,
            fingerprint: fingerprint.as_ref(),
            emulation: &emulation,
            has_proxy: proxy.is_some(),
            opened,
            host_zone: context.engine().host_zone(),
        });
        // It goes into the table under the lock, while its Run is there:
        // once the Run stops, its clean-up has taken the Run out, and a
        // Session put in after it would hold the Run forever (#1763).
        let session = session_id(run.identity.id(), position);
        let seat_placement =
            placement(&run, &settings, fingerprint.as_ref(), gpc, opened.profile());
        let window = seat_placement.window;
        let life = SessionLife::new(session.clone(), attributes, SessionState::Opening);
        let interception = Arc::new(session_interception(SessionInterceptionParams {
            session: &session,
            run: &run,
            borrowed,
            relayed: relay.is_some(),
            signing,
            send_gpc_header: gpc.header_only(),
            identified: identity.mode == crate::access_mode::AccessMode::Identified,
            own_settings: settings.clone(),
            source_domains: resolved_source.source_domains.clone(),
            saved_identity_name,
            approvals: Some((&self.approvals, context)),
            proxy: proxy.as_deref(),
            fingerprint: fingerprint.as_ref(),
            emulation: &emulation,
        }));
        let seat = open_seat(
            &pool,
            borrowed,
            carried,
            seat_placement,
            egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
            emulation,
            TaskStarter::clone(&owner),
        );
        let (open, ()) = self.index.open_session(
            &run.identity,
            &session,
            None,
            borrowed,
            |runs, borrowed_browser_key| {
                let open = Session::open_fresh(
                    OpenSessionInit {
                        owner,
                        evicting_spares: runs.evicting_spares.clone(),
                        run: Arc::clone(&run),
                        position,
                        seat,
                        settings: settings.clone(),
                        page_check,
                        own_source,
                        life: life.clone(),
                        egress: SessionEgress {
                            proxy,
                            relay,
                            http_credentials,
                        },
                        fingerprint,
                        human_input,
                        interception,
                        borrowed_browser_key,
                        identity: session_identity,
                        pool_id: None,
                        window,
                        initial_state_durable: true,
                    },
                    &resolved_source,
                    context,
                );
                (open, ())
            },
        )?;
        self.watch_session(session.clone(), &open);
        self.seat_and_record(
            OpenedSeat {
                run: &run,
                open: &open,
                session: &session,
                life: &life,
                row: SessionRow::opened(position, seed),
                settings: &settings,
                resolved: &resolved_source,
                gpc,
                runtime_already_allowed,
            },
            context,
        )
        .await
    }

    fn claim_reached_borrowed_browser(&self, open: &Session) -> Result<(), CallError> {
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        if open.borrowed_browser_verified.get().is_some() {
            return Ok(());
        }
        if let Some(reached_key) = open.seat.reached_browser_key() {
            let mut key_slot = open.borrowed_browser_key.lock();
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
        if open.recorded_source_base.borrowed.is_none()
            || open.borrowed_browser_verified.get().is_some()
        {
            return Ok(());
        }
        let _guard = open.borrowed_claim_lock.lock().await;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        if open.borrowed_browser_verified.get().is_some() {
            return Ok(());
        }
        let needs_claim = open.borrowed_browser_key.lock().is_none();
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
        let _ = open.borrowed_browser_verified.set(());
        Ok(())
    }

    /// Opens the browser context of `open`, transitions its lifecycle to
    /// `Open`, writes its run-state record, and emits its opening marks and
    /// warnings.
    async fn seat_and_record(
        &self,
        seat: OpenedSeat<'_>,
        context: &CallContext,
    ) -> Result<SessionOpened, CallError> {
        let OpenedSeat {
            run,
            open,
            session,
            life,
            row,
            settings,
            resolved,
            gpc,
            runtime_already_allowed,
        } = seat;
        if let Err(error) = open.seat.open().await {
            life.open_failed(error.clone())?;
            self.index
                .session_ended(session, open, open.take_borrowed_browser_key(), false);
            open.interception.close();
            open.seat.release_provider_permit().await;
            open.owner.stop().await;
            return Err(error);
        }
        if let Err(error) = self.claim_reached_borrowed_browser(open) {
            life.open_failed(error.clone())?;
            self.index.session_ended(session, open, None, false);
            open.interception.close();
            open.seat.close().await;
            open.seat.release_provider_permit().await;
            open.owner.stop().await;
            return Err(error);
        }
        if let Err(error) = open.ensure_external_driver().await {
            life.open_failed(error.clone())?;
            self.index
                .session_ended(session, open, open.take_borrowed_browser_key(), false);
            open.interception.close();
            open.seat.close().await;
            open.seat.release_provider_permit().await;
            open.owner.stop().await;
            return Err(error);
        }
        if open.recorded_source_base.borrowed.is_some() {
            let _ = open.borrowed_browser_verified.set(());
        }
        match life.apply(SessionEvent::SourceReady, None)? {
            SessionEffect::Opened => {}
            // A `close()` while it opened abandoned the open (S3).
            _ => return Err(cancelled(CancelledBy::Program, ClosedValue::Session)),
        }
        if let Err(error) = self
            .record(
                run,
                row,
                RecordedSettings {
                    settings,
                    own_source: open.own_source.as_ref(),
                },
                resolved,
                open.machine_binding.as_deref(),
                context,
            )
            .await
        {
            let closing = matches!(
                life.apply(SessionEvent::Close, None),
                Ok(SessionEffect::AbandonOpen
                    | SessionEffect::CloseChildren
                    | SessionEffect::EndAttachAndClose)
            );
            self.index
                .session_ended(session, open, open.take_borrowed_browser_key(), false);
            open.interception.close();
            open.seat.close().await;
            open.seat.release_provider_permit().await;
            if closing {
                let _ = life.apply(SessionEvent::ChildrenClosed, None);
            }
            open.owner.stop().await;
            return Err(error);
        }
        mark_opened_session(run, open, session).await;
        if let Some(saved) = resolved.opened.saved_identity() {
            crate::identity_binding::record_reuse(
                run,
                session,
                &saved.name,
                saved.was_lent,
                open.access_mode,
                runtime_already_allowed,
            )
            .await;
        }
        warn_gpc(run, session, gpc).await;
        warn_import(run, session, &resolved.opened, &self.pins).await;
        audit_opened_source(resolved.login_audit.as_ref(), run, session, context).await;
        Ok(SessionOpened {
            session_id: session.clone(),
        })
    }

    /// Reads a new Run-level Session's own settings, checks strict-replay
    /// invariants when applicable, and checks its extractor.
    async fn session_settings_for(
        &self,
        run: &Arc<BrowserRun>,
        raw: &Map<String, Value>,
        source_override: Option<&SessionSource>,
        context: &CallContext,
    ) -> Result<Values, CallError> {
        let own = own_settings(raw, run, context)?;
        validate_strict_replay_override(run, &[&own], source_override, context).await?;
        extractor_installed(own, run, context).await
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
        let default = self.index.default_session_cell(&run.identity)?;
        let position = *default
            .get_or_try_init(|| {
                self.open_held(
                    &run,
                    &opened,
                    (&identity, &emulation),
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

    /// Opens the default Session of `run`, or a Session its crawl's Session
    /// pool holds, as `opener` says, on the Borrowed browser at `borrowed`
    /// if there is one, with the `identity` it opens with: signing as it
    /// plans when it is `identified`, masking its fingerprint when it is
    /// `stealth`; and answers its position: its signing key is resolved,
    /// and its proxy and the default Session's record in run state are
    /// opened and written, outside the table's lock.
    async fn open_held(
        &self,
        run: &Arc<BrowserRun>,
        resolved: &ResolvedSource,
        plans: (&SessionIdentityPlan, &SessionEmulation),
        opener: Opener,
        context: &CallContext,
    ) -> Result<u32, CallError> {
        self.open_held_with_settings(
            run,
            resolved,
            SessionPlans {
                identity: plans.0,
                emulation: plans.1,
            },
            HeldSettings {
                own: &Values::default(),
                own_source: None,
                restored_from_state: false,
            },
            opener,
            context,
        )
        .await
    }

    /// [`Self::open_held`] carrying `own`, the Label-scoped Session settings
    /// (such as `secrets.placeholders`, ADR 0093) that a pool Session takes
    /// over its Run's settings, and its optional `own_source`.
    #[expect(
        clippy::too_many_lines,
        reason = "opens a held default or pool Session across identity, egress, proxy, relay, and pool seating"
    )]
    async fn open_held_with_settings(
        &self,
        run: &Arc<BrowserRun>,
        resolved: &ResolvedSource,
        plans: SessionPlans<'_>,
        held_settings: HeldSettings<'_>,
        opener: Opener,
        context: &CallContext,
    ) -> Result<u32, CallError> {
        let SessionPlans {
            identity,
            emulation,
        } = plans;
        let HeldSettings {
            own,
            own_source,
            restored_from_state,
        } = held_settings;
        let own_source = own_source.map(|inner| inner.map(|source| source.redacted()));
        let source = &resolved.opened;
        let borrowed = source.borrowed();
        let carried = source.carried();
        let mut emulation = emulation.clone();
        if let Some(saved) = source.saved_identity() {
            crate::saved_identity::check_access_mode(saved, identity.mode)?;
            if emulation.locale.is_none() {
                emulation.locale = saved.locale.clone();
            }
            if emulation.timezone_id.is_none() {
                emulation.timezone_id = saved.timezone_id.clone();
            }
        }
        if let Some(imported) = source.imported() {
            if emulation.locale.is_none() {
                emulation.locale = imported.locale.clone();
            }
            if emulation.timezone_id.is_none() {
                emulation.timezone_id = imported.timezone_id.clone();
            }
        }
        if let Some(profile) = source.profile()
            && emulation.locale.is_none()
        {
            emulation.locale = profile.locale.clone();
        }
        no_local_address_on(run, own, source_of(borrowed))?;
        no_certificate_exception_on(
            run,
            own,
            source_of(borrowed),
            borrowed.map_or("launched", |target| target.source_kind),
        )?;
        let page_check = Declared::of(&run.identity, own)?.map(Arc::new);
        let signing = open_signing(run, identity.signing.as_ref(), context).await?;
        let seed = match source.saved_identity() {
            Some(saved) => saved.identity_seed,
            None => IdentitySeed(run.entropy.fork().await.next_u64()),
        };
        let browser_family = browser_family_for_resolved(resolved, BrowserFamily::Chromium);
        let saved_narrowing = source
            .saved_identity()
            .and_then(|saved| saved.narrowing.as_ref());
        let fingerprint =
            fingerprint_of(run, own, identity, seed, saved_narrowing, context).await?;
        let runtime_already_allowed = identity
            .profile
            .as_ref()
            .is_some_and(|p| p.runtime == crate::access_mode::RuntimeDomain::Allowed);
        let gpc = GpcPlan::of_presented(
            own,
            run.identity.settings().map(RunSettings::resolved),
            resolved.presented_browser,
            borrowed.is_some(),
        );
        let (position, pool, human_cell) = self.index.take_position(&run.identity)?;
        let human_input = human_input_of(&human_cell, run, identity, context).await;
        let owner = run.identity.owner().child();
        let requested_provider = requested_proxy_provider(run, own);
        let reuse_sticky = source.saved_identity().and_then(|saved| {
            crate::identity_binding::sticky_session_for_reuse(
                saved.proxy_binding.as_ref(),
                requested_provider.as_deref(),
            )
        });
        let proxy = open_proxy(
            (run, &owner),
            own,
            context,
            position,
            opener.proxy_kind(),
            reuse_sticky,
        )
        .await?;
        let address_ordinal = opener.address_ordinal(position);
        let local_cdp = opener.local_cdp().map(str::to_owned);
        let relay = match async {
            no_proxy_under(borrowed, proxy.as_deref())?;
            if let Some(saved) = source.saved_identity() {
                let actual_proxy = proxy.as_deref().map(SessionProxy::binding);
                crate::saved_identity::check_proxy_binding(saved, actual_proxy.as_ref())?;
                crate::saved_identity::check_machine_binding(
                    saved.machine_binding.as_deref(),
                    proxy.is_some(),
                    run.identity.id(),
                    context,
                )
                .await?;
            }
            if let Some(imported) = source.imported() {
                crate::saved_identity::check_machine_binding(
                    Some(imported.machine_binding.as_str()),
                    proxy.is_some(),
                    run.identity.id(),
                    context,
                )
                .await?;
            }
            // A pool Session's relay binds the position its pool gave it, which
            // its HTTP requests leave from too (ADR 0044's #682 note).
            let relay = open_relay(
                RelayOwner { run, tasks: &owner },
                own,
                proxy.as_ref(),
                borrowed.is_some() || local_cdp.is_some(),
                &pool,
                address_ordinal,
                context,
            )
            .await?;
            if !restored_from_state && let Some(saved) = source.saved_identity() {
                crate::saved_identity::audit_reused(saved, run.identity.id(), context).await?;
            }
            Ok(relay)
        }
        .await
        {
            Ok(relay) => relay,
            Err(error) => {
                owner.stop().await;
                return Err(error);
            }
        };
        let http_credentials = http_credentials_of(run, own);
        let saved_identity_name = source.saved_identity().map(|s| s.name.as_str());
        let session_identity = SessionIdentityInit::resolve(SessionIdentityContext {
            browser_family,
            identity,
            seed,
            fingerprint: fingerprint.as_ref(),
            emulation: &emulation,
            has_proxy: proxy.is_some(),
            opened: source,
            host_zone: context.engine().host_zone(),
        });
        let seat_placement = placement(run, own, fingerprint.as_ref(), gpc, source.profile());
        let window = seat_placement.window;
        let seat = match (borrowed, local_cdp) {
            (None, Some(ws_url)) => Seat::local_cdp(&pool, ws_url, TaskStarter::clone(&owner)),
            _ => open_seat(
                &pool,
                borrowed,
                carried,
                seat_placement,
                egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                emulation.clone(),
                TaskStarter::clone(&owner),
            ),
        };
        if let Opener::Default = opener {
            self.record(
                run,
                SessionRow::the_default(position, seed),
                RecordedSettings {
                    settings: own,
                    own_source: own_source.as_ref(),
                },
                resolved,
                session_identity.machine_binding.as_deref(),
                context,
            )
            .await?;
        }
        let attributes = match (&opener, borrowed.is_some(), source.profile().is_some()) {
            (Opener::Default, true, _) => BORROWED,
            (Opener::Default, false, true) => IN_PLACE_PROFILE,
            (Opener::Default, false, false) => FRESH,
            (Opener::Pool { .. }, true, _) => POOL_BORROWED,
            (Opener::Pool { .. }, false, true) => POOL_IN_PLACE_PROFILE,
            (Opener::Pool { .. }, false, false) => POOL,
        };
        let session = session_id(run.identity.id(), position);
        // The Run may have stopped while its record was written: a Session
        // goes into the table only while its Run is there, under the lock
        // its clean-up takes it out under (#1763).
        let suppress_favicon = pool_suppresses_favicon(&opener, own, run, identity.mode, borrowed);
        let interception = Arc::new(
            session_interception(SessionInterceptionParams {
                session: &session,
                run,
                borrowed,
                relayed: relay.is_some(),
                signing,
                send_gpc_header: gpc.header_only(),
                identified: identity.mode == crate::access_mode::AccessMode::Identified,
                own_settings: own.clone(),
                source_domains: resolved.source_domains.clone(),
                saved_identity_name,
                approvals: Some((&self.approvals, context)),
                proxy: proxy.as_deref(),
                fingerprint: fingerprint.as_ref(),
                emulation: &emulation,
            })
            .with_suppress_favicon(suppress_favicon),
        );
        let pool_id_for_open = match &opener {
            Opener::Pool { id, .. } => Some(id.clone()),
            Opener::Default => None,
        };
        let is_pool_opener = pool_id_for_open.is_some();
        let mut owner = Some(owner);
        let (held, ()) = match self.index.open_session(
            &run.identity,
            &session,
            pool_id_for_open.as_ref(),
            borrowed,
            |runs, borrowed_browser_key| {
                let held = Session::open_fresh(
                    OpenSessionInit {
                        owner: owner
                            .take()
                            .expect("invariant: open_session invokes build once"),
                        evicting_spares: runs.evicting_spares.clone(),
                        run: Arc::clone(run),
                        position,
                        seat,
                        settings: own.clone(),
                        page_check,
                        own_source,
                        life: SessionLife::new(session.clone(), attributes, SessionState::Open),
                        egress: SessionEgress {
                            proxy,
                            relay,
                            http_credentials,
                        },
                        fingerprint,
                        human_input,
                        interception,
                        borrowed_browser_key,
                        identity: session_identity,
                        pool_id: pool_id_for_open.clone(),
                        window,
                        initial_state_durable: !is_pool_opener || restored_from_state,
                    },
                    resolved,
                    context,
                );
                (held, ())
            },
        ) {
            Ok(registered) => registered,
            Err(error) => {
                if let Some(owner) = owner {
                    owner.stop().await;
                }
                return Err(error);
            }
        };
        self.watch_session(session.clone(), &held);
        if is_pool_opener
            && !restored_from_state
            && should_persist_session(&held)
            && pool_id_for_open
                .as_ref()
                .is_none_or(|id| !self.index.is_pool_retired(run.identity.id(), id))
            && let Some(initial) = source.carried()
            && (!initial.is_empty() || held.pool_identity.is_some())
        {
            let mut saved = held.saved_state.lock().await;
            if let Err(stage) = write_session_state(&held, initial.clone(), &mut saved).await {
                tracing::warn!(
                    run_id = %run.identity.id(),
                    session_id = %session.0,
                    ?stage,
                    "could not persist initial pool Session state"
                );
            }
        }
        let claimed_key = held.borrowed_browser_key.lock().is_some();
        if claimed_key {
            let _guard = held.borrowed_claim_lock.lock().await;
            if let Err(error) = held.ensure_external_driver().await {
                let _ = held.reopen_failed.set(error.clone());
                self.index
                    .session_ended(&session, &held, held.take_borrowed_browser_key(), false);
                held.interception.close();
                held.owner.stop().await;
                return Err(error);
            }
            let _ = held.borrowed_browser_verified.set(());
        }
        if let Some(fingerprint) = &held.fingerprint {
            fingerprint.chosen(run, &session).await;
        }
        if !restored_from_state && let Some(saved) = source.saved_identity() {
            crate::identity_binding::record_reuse(
                run,
                &session,
                &saved.name,
                saved.was_lent,
                held.access_mode,
                runtime_already_allowed,
            )
            .await;
        }
        warn_gpc(run, &session, gpc).await;
        warn_import(run, &session, source, &self.pins).await;
        audit_opened_source(resolved.login_audit.as_ref(), run, &session, context).await;
        if let Some(human_input) = &held.human_input {
            human_input.chosen(run, &session).await;
        }
        Ok(position)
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
        open.lend_teardown.wait().await;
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
            Some(held) => held,
            None => {
                self.admit_browser_page(&run, &value, context.events(), &open.evicting_spares)
                    .await?
            }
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
        let page = Box::pin(self.finish_adopt(adopted)).await;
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

    /// Opens or joins the Session of `run_id` mapped to `browser_context_id`
    /// on a `run.borrow()` relayed browser (ADRs 0056 and 0089).
    #[expect(
        clippy::too_many_lines,
        reason = "opens a relayed Session, wiring interception, emulation, and state tracking in one flow"
    )]
    pub(crate) async fn open_relayed_session(
        &self,
        run_id: &RunId,
        browser: Arc<crate::cdp::driver::BorrowedBrowser>,
        browser_context_id: String,
        is_default_context: bool,
        context: &CallContext,
    ) -> Result<SessionId, CallError> {
        let run = live(run_id, context).await?;
        if run.identity.is_strict_http() {
            return Err(strict_http_browser_required(RUN_BORROW.name));
        }
        self.reach(&run, context).await?;

        if let Some((session_id, open)) = self
            .index
            .borrowed_context_session(run.identity.id(), &browser_context_id)
            && !open.seat.is_borrowed_stopped()
        {
            open.seat.add_relayed_browser(browser);
            return Ok(session_id);
        }

        let settings = own_settings(&Map::new(), &run, context)?;
        no_certificate_exception_on(&run, &settings, Source::Borrowed, "client_browser")?;
        let page_check = Declared::of(&run.identity, &settings)?.map(Arc::new);
        let owner = run.identity.owner().child();
        let context_id = browser_context_id.clone();
        let relayed_browser = Arc::clone(&browser);
        let (session, open) = match self.index.open_relayed_session(
            &run.identity,
            browser_context_id,
            |position, session, runs| {
                let seat = Seat::relayed(
                    &runs.pool,
                    relayed_browser,
                    Some((context_id, is_default_context)),
                    SessionEgress::default(),
                    TaskStarter::clone(&owner),
                );
                let life = SessionLife::new(session.clone(), BORROWED, SessionState::Opening);
                let interception = Arc::new(session_interception(SessionInterceptionParams {
                    session,
                    run: &run,
                    borrowed: None,
                    relayed: false,
                    signing: None,
                    send_gpc_header: false,
                    identified: false,
                    own_settings: settings.clone(),
                    source_domains: None,
                    saved_identity_name: None,
                    approvals: Some((&self.approvals, context)),
                    proxy: None,
                    fingerprint: None,
                    emulation: &SessionEmulation::borrowed(),
                }));
                let state_owner = owner.state_owner();
                Arc::new(Session {
                    owner,
                    pages: HeldPages::owned(state_owner.clone()),
                    spares: spare_store::SessionSpares::owned(state_owner.clone()),
                    hop_pages: hop::SessionHopPages::owned(state_owner),
                    evicting_spares: runs.evicting_spares.clone(),
                    run: Arc::clone(&run),
                    position,
                    seat,
                    settings,
                    page_check,
                    own_source: None,
                    life,
                    proxy: None,
                    egress_marked: OnceCell::new(),
                    relay: None,
                    http_credentials: None,
                    reopen_failed: std::sync::OnceLock::new(),
                    held_frames: Some(HeldFrames::default()),
                    injections: Injections::default(),
                    fingerprint: None,
                    human_input: None,
                    hiding: Arc::default(),
                    trace_capture: crate::cdp::TraceCaptureStage::for_run(&run.trace),
                    interception,
                    page_listeners: session_pages::PageListeners::default(),
                    run_index: context.engine().run_index().clone(),
                    is_profile_directory: false,
                    borrowed_source: Some("client_browser"),
                    borrowed_browser_key: crate::sync::Mutex::new(None),
                    borrowed_browser_verified: std::sync::OnceLock::new(),
                    borrowed_claim_lock: crate::sync::AsyncMutex::new(()),
                    browser_family: BrowserFamily::Chromium,
                    access_mode: crate::access_mode::AccessMode::Standard,
                    identity_seed: IdentitySeed(0),
                    effective_user_agent: None,
                    effective_locale: None,
                    effective_timezone: None,
                    machine_binding: None,
                    was_lent: std::sync::OnceLock::new(),
                    saved_was_lent: false,
                    identity_narrowing: None,
                    pool_id: None,
                    pool_identity: None,
                    pool_has_saved_state: crate::sync::AtomicBool::new(false),
                    close_lend: crate::sync::Mutex::new(None),
                    external_driver: tokio::sync::OnceCell::new(),
                    accepted_consent: Arc::new(Mutex::new(
                        crate::consent_walls::ConsentAcceptedState::default(),
                    )),
                    window: Window::Headful,
                    reimport_source: None,
                    recorded_source_base: RecordedSourceBase::default(),
                    saved_state: Arc::default(),
                    lend_teardown: LendTeardownGate::new(),
                    lend_quarantine: Arc::new(crate::sync::Mutex::new(None)),
                    defer_state_writes: is_sync_off(&run),
                    unconfirmed_recovery: Arc::new(crate::sync::Mutex::new(None)),
                    live_view_control: Arc::default(),
                })
            },
        )? {
            RelayedOpen::Existing(id, open) => {
                open.seat.add_relayed_browser(browser);
                return Ok(id);
            }
            RelayedOpen::Opened(session, open) => (session, open),
        };
        open.pages.mark_login_held();
        self.watch_session(session.clone(), &open);
        if let Err(error) = open.seat.open().await {
            let _ = open.life.open_failed(error.clone());
            self.index.session_ended(&session, &open, None, false);
            open.owner.stop().await;
            return Err(error);
        }
        open.life.apply(SessionEvent::SourceReady, None)?;
        mark_egress(&open, &session).await;
        Ok(session)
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
                admission,
                events: context.events().clone(),
                popup_of: None,
            }),
        )
        .await?;
        mark_egress(&open_session, session).await;
        Ok(page)
    }

    /// Checks that `open` is savable (neither a Profile directory in place nor
    /// a Borrowed browser) and waits for a person's approval when called by a
    /// model or Recipe run (ADRs 0056 and 0092; ticket #745).
    async fn check_savable_and_approve(
        &self,
        open: &Session,
        session_id: &SessionId,
        name: &str,
        context: &CallContext,
    ) -> Result<(Option<String>, Vec<String>), CallError> {
        if open.is_profile_directory {
            return Err(CallError::new(
                &goodfetch_protocol::page::session::SESSION_NOT_SAVABLE,
                "A Session opened on a Profile directory in place cannot be saved directly as a Saved identity; export or import via `state_file` instead (ADR 0092).",
                &goodfetch_protocol::page::session::SessionNotSavableDetails {
                    source: "profile_directory".to_owned(),
                    alternative: "state_file".to_owned(),
                },
            ));
        }
        if let Some(source) = open.borrowed_source {
            let alternative = if source == "running_browser" {
                "installed_browser"
            } else {
                "state_file"
            };
            return Err(CallError::new(
                &goodfetch_protocol::page::session::SESSION_NOT_SAVABLE,
                format!(
                    "A Session on a Borrowed browser (`{source}`) cannot be saved directly as a Saved identity; import via `{alternative}` instead (ADRs 0056, 0092)."
                ),
                &goodfetch_protocol::page::session::SessionNotSavableDetails {
                    source: source.to_owned(),
                    alternative: alternative.to_owned(),
                },
            ));
        }
        if let Some(quarantine) = open.lend_quarantine.lock().as_ref() {
            return Err(CallError::new(
                &goodfetch_protocol::page::session::SESSION_NOT_SAVABLE,
                format!(
                    "A Session whose shared settings could not be confirmed restored after lending cannot be saved as a Saved identity ({}); restore it via `cdp_endpoint.close` or close the Session instead (#4786).",
                    quarantine.reason
                ),
                &goodfetch_protocol::page::session::SessionNotSavableDetails {
                    source: "lent_restoration_uncertain".to_owned(),
                    alternative: "close_session".to_owned(),
                },
            ));
        }
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        let existing_domains =
            crate::saved_identity::existing_identity_domains(name, context).await;
        let is_recipe_run = open.run.identity.is_recipe_run();
        if context.acts_for_model() || is_recipe_run {
            let mut carried_preview = match capture_session_carried(open).await {
                Ok(carried) => carried,
                Err(_) => open.saved_state.lock().await.latest_observation.clone(),
            };
            drop_unapproved_consent_domains(open, &mut carried_preview).await;
            let domains: Vec<String> = carried_preview.domains().into_iter().collect();
            let added_domains = widened_identity_domains(&existing_domains, &domains);
            let person = self
                .approvals
                .wait_for_approval(ApprovalWait {
                    action: ApprovalAction::SaveIdentity {
                        session_id: session_id.clone(),
                        name: name.to_owned(),
                        domains,
                        added_domains,
                    },
                    actor: caller_actor_label(context, is_recipe_run),
                    run: Some(&open.run),
                    engine: context.engine(),
                    cancellation: context.child_cancellation(),
                })
                .await?;
            return Ok((Some(person), existing_domains));
        }
        Ok((None, existing_domains))
    }

    async fn fail_save_identity(
        &self,
        open: &Session,
        name: &str,
        stage: SessionPersistenceStage,
        now: std::time::SystemTime,
        max_unused_age: Option<Duration>,
        context: &CallContext,
    ) -> CallError {
        let persist = PersistContext::without_input(
            goodfetch_protocol::page::session::SESSION_SAVE_IDENTITY.name,
        );
        let (last_durable, latest_observation) = state_summaries(open).await;
        let retained = retained_saved_identity(context, name, now, max_unused_age).await;
        self.record_persistence_failure(
            open,
            persist,
            stage,
            last_durable,
            latest_observation,
            retained,
        )
        .await
    }

    /// Saves a Session's login as a named Saved identity (`session.save_identity`,
    /// ADRs 0035, 0048, 0089, 0092 and 0142; tickets #736, #737, #4785): refuses
    /// a Profile directory used in place or a Borrowed browser with
    /// `session_not_savable`, withholds unsafe saves when consent scope is
    /// unconfirmed, maps capture/encryption/storage failures to non-retryable
    /// `session_persistence_failed` while retaining any prior usable Saved
    /// identity intact, and emits zero raw credentials in errors, traces, or
    /// recovery reports.
    pub(crate) async fn save_identity(
        &self,
        session_id: &SessionId,
        name: &str,
        context: &CallContext,
    ) -> Result<goodfetch_protocol::page::session::IdentitySaved, CallError> {
        let name = crate::saved_identity::validate_name(name)?;
        let open = self.session(session_id, context).await?;
        open.lend_teardown.wait().await;
        open.life.call().await?;
        let (approved_by, existing_domains) = self
            .check_savable_and_approve(&open, session_id, &name, context)
            .await?;
        let now = std::time::SystemTime::from(context.engine().clock().timestamp());
        let max_unused_age = context.runs().saved_identity_max_unused_age().await;
        let Ok(mut carried) = capture_session_carried(&open).await else {
            return Err(self
                .fail_save_identity(
                    &open,
                    &name,
                    SessionPersistenceStage::Capture,
                    now,
                    max_unused_age,
                    context,
                )
                .await);
        };
        if open.accepted_consent.lock().await.has_unconfirmed_scope() {
            return Err(self
                .fail_save_identity(
                    &open,
                    &name,
                    SessionPersistenceStage::ConsentScope,
                    now,
                    max_unused_age,
                    context,
                )
                .await);
        }
        drop_unapproved_consent_domains(&open, &mut carried).await;
        let info = self
            .persist_saved_identity_record(&open, &name, &carried, now, max_unused_age, context)
            .await?;
        drop_unapproved_saved_identity_cache(&open, &name).await;
        goodfetch_engine::group::retain_saved_identity_writeback(context.engine(), name.clone())
            .await;

        crate::saved_identity::audit(
            context,
            Some(open.run.identity.id().clone()),
            &goodfetch_protocol::page::identity::SAVED_IDENTITY_SAVED,
            json!({
                "name": name,
                "access_mode": info.access_mode,
                "cookie_count": info.cookie_count,
                "origin_count": info.origin_count,
                "was_lent": info.was_lent,
                "machine_bound": info.machine_bound,
                "proxy_bound": info.proxy_bound,
            }),
        )
        .await?;
        let widened = widened_identity_domains(&existing_domains, &info.domains);
        if !widened.is_empty() {
            let person = approved_by.unwrap_or_else(|| context.person());
            record_saved_identity_domains_widened(
                context.engine(),
                Some(open.run.identity.id().clone()),
                &person,
                &name,
                &existing_domains,
                &info.domains,
                &widened,
            )
            .await;
        }

        Ok(goodfetch_protocol::page::session::IdentitySaved { name })
    }

    async fn persist_saved_identity_record(
        &self,
        open: &Session,
        name: &str,
        carried: &Carried,
        now: std::time::SystemTime,
        max_unused_age: Option<Duration>,
        context: &CallContext,
    ) -> Result<goodfetch_protocol::page::identity::SavedIdentityInfo, CallError> {
        let (cookie_count, origin_count) = carried.counts();
        let domains = carried.domains();
        let domain_expiries = carried.domain_expiries();
        let Ok(payload_bytes) = carried.to_bytes() else {
            return Err(self
                .fail_save_identity(
                    open,
                    name,
                    SessionPersistenceStage::Encryption,
                    now,
                    max_unused_age,
                    context,
                )
                .await);
        };
        let Ok((key_ref, kek)) = context
            .runs()
            .saved_identity_save_kek(Some(open.run.identity.id()))
            .await
        else {
            return Err(self
                .fail_save_identity(
                    open,
                    name,
                    SessionPersistenceStage::Encryption,
                    now,
                    max_unused_age,
                    context,
                )
                .await);
        };
        let new_identity = self
            .build_new_saved_identity(
                open,
                name.to_owned(),
                SavedIdentityInventory {
                    domains,
                    domain_expiries,
                    cookie_count,
                    origin_count,
                },
                payload_bytes,
            )
            .await;
        match context
            .engine()
            .saved_identities()
            .save(new_identity, key_ref.to_string(), kek, now, max_unused_age)
            .await
        {
            Ok(info) => Ok(info),
            Err(
                error @ goodfetch_engine::saved_identities::StoreError::State(
                    RunStateError::Format { .. },
                ),
            ) => Err(crate::saved_identity::store_error(&error)),
            Err(error) => {
                let stage = match error {
                    goodfetch_engine::saved_identities::StoreError::Crypto(_) => {
                        SessionPersistenceStage::Encryption
                    }
                    goodfetch_engine::saved_identities::StoreError::State(_)
                    | goodfetch_engine::saved_identities::StoreError::Lock { .. }
                    | goodfetch_engine::saved_identities::StoreError::Corrupt { .. }
                    | goodfetch_engine::saved_identities::StoreError::ResponseCache { .. } => {
                        SessionPersistenceStage::Storage
                    }
                };
                Err(self
                    .fail_save_identity(open, name, stage, now, max_unused_age, context)
                    .await)
            }
        }
    }

    async fn build_new_saved_identity(
        &self,
        open: &Session,
        name: String,
        inventory: SavedIdentityInventory,
        payload_bytes: Vec<u8>,
    ) -> goodfetch_engine::saved_identities::NewSavedIdentity {
        let SavedIdentityInventory {
            domains,
            domain_expiries,
            cookie_count,
            origin_count,
        } = inventory;
        let user_agent = match open.effective_user_agent.clone() {
            Some(ua) => Some(ua),
            None => self
                .document_request(&open.run.identity)
                .await
                .ok()
                .flatten()
                .and_then(|request| request.user_agent().map(str::to_owned)),
        };
        goodfetch_engine::saved_identities::NewSavedIdentity {
            name,
            access_mode: open.access_mode.as_str().to_owned(),
            identity_seed: open.identity_seed.0,
            browser_family: open.browser_family.as_str().to_owned(),
            user_agent,
            locale: open.effective_locale.clone(),
            timezone_id: open.effective_timezone.clone(),
            proxy_binding: open.proxy.as_deref().map(SessionProxy::binding),
            narrowing: open.identity_narrowing.clone(),
            machine_binding: open.machine_binding.clone(),
            preserve_existing_machine_binding: true,
            was_lent: open.ever_lent(),
            source_kind: None,
            domains,
            domain_expiries,
            cookie_count,
            origin_count,
            payload_plaintext: secrecy::zeroize::Zeroizing::new(payload_bytes),
        }
    }

    /// Returns the Session's source domain bounds, if any, failing with
    /// `closed` when the Session is no longer open (ADR 0092; #746).
    pub(crate) async fn source_domains_of(
        &self,
        session_id: &SessionId,
        context: &CallContext,
    ) -> Result<Option<Arc<SourceDomains>>, CallError> {
        let open = self.session(session_id, context).await?;
        open.life.call().await?;
        Ok(open.interception.source_domains().cloned())
    }

    /// Reads the Session's cookies from its browser context (ADR 0092; #746).
    pub(crate) async fn get_cookies(
        &self,
        session_id: &SessionId,
        context: &CallContext,
    ) -> Result<Vec<goodfetch_protocol::page::storage::Cookie>, CallError> {
        let open = self.session(session_id, context).await?;
        if open.run.identity.is_strict_http() {
            return Err(strict_http_browser_required(
                goodfetch_protocol::page::storage::SESSION_COOKIES.name,
            ));
        }
        open.lend_teardown.wait().await;
        open.life.call().await?;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        open.check_usable(session_id)?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        open.seat.get_cookies().await
    }

    /// Adds cookies to the Session's browser context (ADR 0092; #746).
    pub(crate) async fn add_cookies(
        &self,
        session_id: &SessionId,
        cookies: Vec<goodfetch_protocol::page::storage::NewCookie>,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let open = self.session(session_id, context).await?;
        if open.run.identity.is_strict_http() {
            return Err(strict_http_browser_required(
                goodfetch_protocol::page::storage::SESSION_ADD_COOKIES.name,
            ));
        }
        open.lend_teardown.wait().await;
        open.life.call().await?;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        open.check_usable(session_id)?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        open.seat.add_cookies(cookies).await?;
        let persist = PersistContext::without_input(
            goodfetch_protocol::page::storage::SESSION_ADD_COOKIES.name,
        );
        self.capture_and_persist_session(&open, persist).await
    }

    /// Clears matching cookies from the Session's browser context (ADR 0092; #746).
    pub(crate) async fn clear_cookies<F>(
        &self,
        session_id: &SessionId,
        clear_all: bool,
        should_delete: F,
        context: &CallContext,
    ) -> Result<(), CallError>
    where
        F: Fn(&goodfetch_protocol::page::storage::Cookie) -> bool + Sync,
    {
        let open = self.session(session_id, context).await?;
        if open.run.identity.is_strict_http() {
            return Err(strict_http_browser_required(
                goodfetch_protocol::page::storage::SESSION_CLEAR_COOKIES.name,
            ));
        }
        open.lend_teardown.wait().await;
        open.life.call().await?;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        open.check_usable(session_id)?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        open.seat.clear_cookies(clear_all, should_delete).await?;
        let persist = PersistContext::without_input(
            goodfetch_protocol::page::storage::SESSION_CLEAR_COOKIES.name,
        );
        self.capture_and_persist_session(&open, persist).await
    }

    /// Whether `session_id` was opened from a re-importable source
    /// (`state_file`, `cookie_header`, `saved_identity`, or
    /// `installed_browser`; ADR 0006, ticket #747).
    pub(crate) fn has_reimportable_source(&self, session_id: &SessionId) -> bool {
        self.index
            .session(session_id)
            .is_some_and(|open| open.reimport_source.is_some())
    }

    /// Re-imports fresh cookies and storage from the Session's source and
    /// applies them into the live browser context (Recovery ladder Step 2;
    /// ADR 0006, 0056, tickets #747 and #1079). Returns `Ok(false)` when the
    /// Session has no re-importable source. For a Client acting for a model,
    /// an Integration, or a Recipe run, waits in a `human_pause` for a
    /// person's `approve_reimport` before re-importing.
    pub(crate) async fn reimport_source(
        &self,
        session_id: &SessionId,
        page_id: Option<&PageId>,
        context: &CallContext,
    ) -> Result<bool, CallError> {
        let open = self.session(session_id, context).await?;
        if open.run.identity.is_strict_http() {
            return Err(strict_http_browser_required("session.reimport_source"));
        }
        open.lend_teardown.wait().await;
        open.life.call().await?;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        open.check_usable(session_id)?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        let Some((source, layer)) = open.reimport_source.clone() else {
            return Ok(false);
        };
        let acting_for_model = context.acts_for_model();
        let is_recipe_run = open.run.identity.is_recipe_run();
        if acting_for_model || is_recipe_run {
            let domains = match &source {
                SessionSource::CookieHeader { domain, .. } => vec![domain.clone()],
                SessionSource::SavedIdentity { name } => {
                    crate::saved_identity::existing_identity_domains(name, context).await
                }
                other => other.domains().to_vec(),
            };
            self.approvals
                .wait_for_approval(ApprovalWait {
                    action: ApprovalAction::ReimportLogin {
                        session_id: session_id.clone(),
                        page_id: page_id.cloned(),
                        source_kind: source.kind(),
                        domains,
                        target: format!("Session `{}`", session_id.0),
                    },
                    actor: caller_actor_label(context, is_recipe_run),
                    run: Some(&open.run),
                    engine: context.engine(),
                    cancellation: context.child_cancellation(),
                })
                .await?;
        }
        let opened = open_validated_source(
            &open.run,
            source,
            layer,
            acting_for_model,
            &self.pins,
            context,
        )
        .await?;
        let Some(carried) = opened.carried() else {
            return Ok(false);
        };
        open.seat.restore_carried(carried).await?;
        {
            let mut saved = open.saved_state.lock().await;
            for (origin, items) in carried.storage_map() {
                if items.is_empty() {
                    continue;
                }
                let entry = saved.storage.entry(origin).or_default();
                for (key, value) in items {
                    if let Some((_, existing)) = entry.iter_mut().find(|(k, _)| k == &key) {
                        *existing = value;
                    } else {
                        entry.push((key, value));
                    }
                }
            }
            let mut merged = crate::cdp::carried::Carried::from_captured_storage(
                carried.clone(),
                saved
                    .storage
                    .iter()
                    .map(|(origin, items)| (origin.clone(), items.clone()))
                    .collect(),
            );
            merged.inherit_extra_storage_from(&saved.latest_observation);
            saved.latest_observation = merged;
        }
        let persist = PersistContext::without_input("session.reimport_source");
        self.capture_and_persist_session(&open, persist).await?;
        Ok(true)
    }

    async fn capture_and_persist_session(
        &self,
        open: &Session,
        persist: PersistContext,
    ) -> Result<(), CallError> {
        if !should_persist_session(open) {
            return Ok(());
        }
        let Ok(carried) = Box::pin(capture_session_carried(open)).await else {
            let (last_durable, latest_observation) = state_summaries(open).await;
            return Err(self
                .record_persistence_failure(
                    open,
                    persist,
                    SessionPersistenceStage::Capture,
                    last_durable,
                    latest_observation,
                    None,
                )
                .await);
        };
        Box::pin(self.persist_carried(open, carried, persist)).await
    }

    async fn persist_carried(
        &self,
        open: &Session,
        carried: Carried,
        persist: PersistContext,
    ) -> Result<(), CallError> {
        if !should_persist_session(open) {
            return Ok(());
        }
        if open.accepted_consent.lock().await.has_unconfirmed_scope() {
            let (last_durable, latest_observation) = state_summaries(open).await;
            return Err(self
                .record_persistence_failure(
                    open,
                    persist,
                    SessionPersistenceStage::ConsentScope,
                    last_durable,
                    latest_observation,
                    open.recorded_source_base.saved_identity_name.clone(),
                )
                .await);
        }
        let mut to_persist = carried;
        drop_unapproved_consent_domains(open, &mut to_persist).await;
        let mut saved = open.saved_state.lock().await;
        if !open.life.serves() {
            return Ok(());
        }
        match write_session_state(open, to_persist, &mut saved).await {
            Ok(()) => {
                saved.last_visible_cookies.clear();
                Ok(())
            }
            Err(stage) => {
                let last_durable = saved.last_durable_summary();
                let latest_observation = saved.latest_observation.summary();
                drop(saved);
                Err(self
                    .record_persistence_failure(
                        open,
                        persist,
                        stage,
                        last_durable,
                        latest_observation,
                        None,
                    )
                    .await)
            }
        }
    }

    /// Records an unconfirmed recovery on `open` and `self.recovery_ledger`,
    /// emits a non-sensitive `session_persistence_failed` entry in
    /// `trace/provenance.jsonl`, persists updated metadata to
    /// `page_sessions.source` when storage is healthy, and returns the typed
    /// non-retryable `SESSION_PERSISTENCE_FAILED` error (#4785).
    async fn record_persistence_failure(
        &self,
        open: &Session,
        persist: PersistContext,
        stage: SessionPersistenceStage,
        last_durable: SessionStateSummary,
        latest_observation: SessionStateSummary,
        saved_identity_retained: Option<String>,
    ) -> CallError {
        let sid = session_id(open.run.identity.id(), open.position);
        let (effective_input_dispatched, effective_retained) = {
            let previous = open.unconfirmed_recovery.lock();
            let dispatched = persist.input_dispatched
                || previous.as_ref().is_some_and(|prev| prev.input_dispatched);
            let retained = saved_identity_retained.or_else(|| {
                previous
                    .as_ref()
                    .and_then(|p| p.saved_identity_retained.clone())
            });
            (dispatched, retained)
        };
        let report = SessionRecoveryReport {
            session_id: sid.clone(),
            recovery_confirmed: false,
            stage,
            operation: persist.operation.to_owned(),
            input_dispatched: effective_input_dispatched,
            last_durable,
            latest_observation,
            saved_identity_retained: effective_retained.clone(),
        };
        *open.unconfirmed_recovery.lock() = Some(report.clone());
        self.recovery_ledger
            .record(open.run.identity.id(), report.clone());
        trace::provenance_with(&open.run.trace, || provenance_entry(&report)).await;
        let persisted_report = report;
        if let Err(error) = open
            .run
            .state
            .write(move |connection| upsert_recovery_report(connection, &persisted_report))
            .await
        {
            tracing::warn!(
                run_id = %open.run.identity.id(),
                session_id = %sid.0,
                %error,
                "unconfirmed Session recovery report could not be persisted to run state"
            );
        }
        let _ = update_recorded_source_open(open).await;
        persistence_failed_error(
            &sid,
            persist.operation,
            stage,
            effective_input_dispatched,
            effective_retained,
        )
    }

    /// Re-seals and updates `page_sessions.source` for `session_id` after
    /// dynamic metadata (such as `was_lent`, one-time `accepted_consent`
    /// scope, or unconfirmed recovery) changed (#4784, #4785).
    pub(crate) fn update_recorded_source<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Some(open) = self.index.session(session_id) else {
                return;
            };
            let _ = update_recorded_source_open(&open).await;
        })
    }

    /// Re-seals and updates `page_sessions.source` for `session_id`, failing
    /// closed with non-retryable `session_persistence_failed` if sealing or
    /// SQLite persistence fails (#4784, #4785).
    pub(crate) fn persist_recorded_source<'a>(
        &'a self,
        session_id: &'a SessionId,
        persist: PersistContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(open) = self.index.session(session_id) else {
                return Ok(());
            };
            let Err(stage) = update_recorded_source_open(&open).await else {
                return Ok(());
            };
            let (last_durable, latest_observation) = state_summaries(&open).await;
            Err(self
                .record_persistence_failure(
                    &open,
                    persist,
                    stage,
                    last_durable,
                    latest_observation,
                    None,
                )
                .await)
        })
    }
}

/// Re-seals `page_sessions.source` from a background task (such as the Consent
/// prompt runner or interception pipeline) and records an unconfirmed recovery
/// failure if sealing or SQLite storage fails (#4784, #4785).
async fn persist_recorded_source_background(
    open: &Session,
    recovery_ledger: &SessionRecoveryLedger,
    operation: &'static str,
) {
    let Err(stage) = update_recorded_source_open(open).await else {
        return;
    };
    let (last_durable, latest_observation) = state_summaries(open).await;
    let sid = session_id(open.run.identity.id(), open.position);
    let (effective_input_dispatched, effective_retained) = {
        let previous = open.unconfirmed_recovery.lock();
        let dispatched = previous.as_ref().is_some_and(|prev| prev.input_dispatched);
        let retained = previous
            .as_ref()
            .and_then(|p| p.saved_identity_retained.clone());
        (dispatched, retained)
    };
    let report = SessionRecoveryReport {
        session_id: sid,
        recovery_confirmed: false,
        stage,
        operation: operation.to_owned(),
        input_dispatched: effective_input_dispatched,
        last_durable,
        latest_observation,
        saved_identity_retained: effective_retained,
    };
    *open.unconfirmed_recovery.lock() = Some(report.clone());
    recovery_ledger.record(open.run.identity.id(), report.clone());
    trace::provenance_with(&open.run.trace, || provenance_entry(&report)).await;
    let persisted_report = report;
    let session_id = persisted_report.session_id.clone();
    if let Err(error) = open
        .run
        .state
        .write(move |connection| upsert_recovery_report(connection, &persisted_report))
        .await
    {
        tracing::warn!(
            run_id = %open.run.identity.id(),
            session_id = %session_id.0,
            %error,
            "background Session recovery report could not be persisted to run state"
        );
    }
}

/// Whether `open` is an owned, serving Session whose cookies and storage are
/// persisted to run state (`page_sessions.state` for Run/client Sessions,
/// `pool_session_state.state` for crawl pool Sessions).
fn should_persist_session(open: &Session) -> bool {
    !(open.held_frames.is_some()
        || !open.life.serves()
        || open.is_profile_directory
        || open.borrowed_source.is_some())
}

/// Whether `run` operates under effective `run_state.batch.sync: off`
/// (`run_state.durability: off`), computed once per Session (#4785).
fn is_sync_off(run: &BrowserRun) -> bool {
    run.identity
        .settings()
        .map(RunSettings::resolved)
        .and_then(|r| r.effective(&goodfetch_protocol::run::RUN_STATE_BATCH_SYNC))
        .is_some_and(|e| e.value.as_str() == Some(goodfetch_protocol::run::durability::SYNC_OFF))
}

/// Non-sensitive `(last_durable, latest_observation)` summaries for `open`.
async fn state_summaries(open: &Session) -> (SessionStateSummary, SessionStateSummary) {
    let saved = open.saved_state.lock().await;
    (
        saved.last_durable_summary(),
        saved.latest_observation.summary(),
    )
}

/// Checks read-only whether a usable Saved identity named `name` already
/// exists in the store so failed explicit saves report `saved_identity_retained`
/// truthfully without touching `last_used_at` or mutating the store (#4785).
async fn retained_saved_identity(
    context: &CallContext,
    name: &str,
    now: std::time::SystemTime,
    max_unused_age: Option<Duration>,
) -> Option<String> {
    match context
        .engine()
        .saved_identities()
        .load_sealed(name.to_owned(), now, max_unused_age, false)
        .await
    {
        Ok((Some(_), _)) => Some(name.to_owned()),
        _ => None,
    }
}

async fn update_recorded_source_open(open: &Session) -> Result<(), SessionPersistenceStage> {
    if open.life.pooled() || !open.life.serves() {
        return Ok(());
    }
    let accepted = open.accepted_consent.lock().await.clone();
    let unconfirmed_recovery = open.unconfirmed_recovery.lock().clone();
    let source_domains = open.interception.source_domains().cloned();
    let encoded = encode_session_source_blob(
        &open.recorded_source_base,
        open.own_source.as_ref(),
        open.machine_binding.as_deref(),
        open.reimport_source.as_ref(),
        source_domains.as_deref(),
        open.is_profile_directory,
        open.was_lent.get().is_some(),
        open.pages.holds_login(),
        &accepted,
        unconfirmed_recovery.as_ref(),
    );
    let sealed = open
        .run
        .keys
        .seal(&SOURCE, &open.position.to_string(), encoded.as_bytes())
        .await
        .map_err(|error| {
            tracing::debug!(%error, "could not re-seal Session source metadata");
            SessionPersistenceStage::Encryption
        })?;
    let position = open.position;
    let update = move |connection: &rusqlite::Connection| {
        connection
            .prepare_cached(
                "UPDATE page_sessions SET source = ?1 WHERE position = ?2 AND closed = 0",
            )?
            .execute(rusqlite::params![sealed, position])
            .map(drop)
    };
    let result = if open.defer_state_writes {
        open.run.state.write_deferred(update).await
    } else {
        open.run.state.write(update).await
    };
    result.map_err(|error| {
        tracing::debug!(%error, "could not update Session source metadata in run state");
        SessionPersistenceStage::Storage
    })
}

/// Seals and writes `to_persist` into run state (`page_sessions.state` for
/// Run/client Sessions or `pool_session_state.state` for crawl pool Sessions)
/// when it differs from `saved.last_durable`, updating `saved.last_durable`
/// only once SQLite confirms the write. Uses `write_deferred` for crawl pool
/// Sessions and when `open.defer_state_writes` is set (`run_state.batch.sync:
/// off`) so no per-page barrier sync runs at `batch` or `off` (#1615, #2168,
/// #4784, #4785).
/// Persists a crawl pool Session's carried cookies/storage and optional source
/// identity into `pool_session_state` via `write_deferred` (#1615).
async fn write_pool_session_state(
    open: &Session,
    to_persist: Carried,
    saved: &mut SavedState,
) -> Result<(), SessionPersistenceStage> {
    let Some(pool_id) = &open.pool_id else {
        return Ok(());
    };
    if to_persist.is_empty() && open.pool_identity.is_none() {
        if !saved.has_persisted_row {
            return Ok(());
        }
        // Invalidate `last_durable` before awaiting `write_deferred` so a
        // cancelled or failed DELETE never lets a subsequent write falsely
        // short-circuit against stale in-memory state (#1615).
        saved.begin_write();
        let pool_key = pool_id.0.clone();
        let written = open
            .run
            .state
            .write_deferred(move |connection| {
                connection
                    .prepare_cached("DELETE FROM pool_session_state WHERE pool_id = ?1")?
                    .execute(rusqlite::params![pool_key])
                    .map(drop)
            })
            .await;
        return match written {
            Ok(()) => {
                saved.has_persisted_row = false;
                saved.confirm_write(to_persist);
                saved.last_visible_cookies.clear();
                open.pool_has_saved_state
                    .store(false, crate::sync::Ordering::Relaxed);
                Ok(())
            }
            Err(error) => {
                tracing::debug!(%error, "could not delete pool Session state");
                Err(SessionPersistenceStage::Storage)
            }
        };
    }
    if saved.has_persisted_row && saved.last_durable.as_ref() == Some(&to_persist) {
        return Ok(());
    }
    let payload = PersistedPoolSessionState {
        carried: to_persist.clone(),
        identity: open.pool_identity.clone(),
    };
    let bytes = serde_json::to_vec(&payload).map_err(|error| {
        tracing::debug!(%error, "could not encode pool Session state");
        SessionPersistenceStage::Encryption
    })?;
    let sealed = open
        .run
        .keys
        .seal(&POOL_SESSION_STATE, &pool_id.0, &bytes)
        .await
        .map_err(|error| {
            tracing::debug!(%error, "could not seal pool Session state");
            SessionPersistenceStage::Encryption
        })?;
    // Mark conservatively and invalidate `last_durable` before awaiting so
    // cancelling the future after `write_deferred` enqueues the INSERT never
    // skips a later DELETE or short-circuits reverting to prior state (#1615).
    saved.has_persisted_row = true;
    saved.begin_write();
    open.pool_has_saved_state
        .store(true, crate::sync::Ordering::Relaxed);
    let pool_key = pool_id.0.clone();
    let written = open
        .run
        .state
        .write_deferred(move |connection| {
            connection
                .prepare_cached(
                    "INSERT INTO pool_session_state (pool_id, state) VALUES (?1, ?2) \
                     ON CONFLICT(pool_id) DO UPDATE SET state = excluded.state",
                )?
                .execute(rusqlite::params![pool_key, sealed])
                .map(drop)
        })
        .await;
    match written {
        Ok(()) => {
            saved.confirm_write(to_persist);
            Ok(())
        }
        Err(error) => {
            tracing::debug!(%error, "could not write pool Session state");
            Err(SessionPersistenceStage::Storage)
        }
    }
}

async fn write_session_state(
    open: &Session,
    to_persist: Carried,
    saved: &mut SavedState,
) -> Result<(), SessionPersistenceStage> {
    if open.life.pooled() {
        return write_pool_session_state(open, to_persist, saved).await;
    }
    if saved.last_durable.as_ref() == Some(&to_persist) {
        return Ok(());
    }
    let sealed = if to_persist.is_empty() {
        None
    } else {
        let bytes = to_persist.to_bytes().map_err(|error| {
            tracing::debug!(%error, "could not encode Session state");
            SessionPersistenceStage::Encryption
        })?;
        let sealed = open
            .run
            .keys
            .seal(&SESSION_STATE, &open.position.to_string(), &bytes)
            .await
            .map_err(|error| {
                tracing::debug!(%error, "could not seal Session state");
                SessionPersistenceStage::Encryption
            })?;
        Some(sealed)
    };
    let position = open.position;
    let update = move |connection: &rusqlite::Connection| {
        connection
            .prepare_cached(
                "UPDATE page_sessions SET state = ?1 WHERE position = ?2 AND closed = 0",
            )?
            .execute(rusqlite::params![sealed, position])
            .map(drop)
    };
    // Invalidate `last_durable` before awaiting SQLite so a cancelled or
    // failed write never lets a subsequent revert falsely short-circuit
    // against stale in-memory state, while preserving
    // `last_confirmed_durable_summary` for `SessionRecoveryReport` (#1615).
    saved.begin_write();
    let written = if open.defer_state_writes {
        open.run.state.write_deferred(update).await
    } else {
        open.run.state.write(update).await
    };
    match written {
        Ok(()) => {
            saved.confirm_write(to_persist);
            Ok(())
        }
        Err(error) => {
            tracing::debug!(%error, "could not write Session state");
            Err(SessionPersistenceStage::Storage)
        }
    }
}

/// Drops only cookies and `localStorage` entries set by consent-wall
/// acceptances on domains outside the saving Run's `consent.domains`, keeping
/// login cookies and other session state intact (ADR 0048; #2380).
async fn drop_unapproved_consent_domains(open: &Session, carried: &mut Carried) {
    let accepted = open.accepted_consent.lock().await.clone();
    if accepted.is_empty() {
        return;
    }
    let approval = open
        .run
        .identity
        .settings()
        .map(goodfetch_engine::settings::RunSettings::resolved)
        .and_then(|r| r.effective(&goodfetch_protocol::settings::CONSENT_DOMAINS))
        .and_then(|e| crate::consent_walls::Approval::of(&e.value, e.layer));
    for (domain, items) in accepted.iter() {
        let probe = format!("https://{domain}/");
        if approval.as_ref().and_then(|a| a.covers(&probe)).is_none() {
            carried.drop_consent_items(items);
        }
    }
}

/// Drops cached entries under a Saved identity's partition fetched under a
/// consent acceptance or Wall allowance outside the saving Run's approvals
/// (ADRs 0048 and 0052; #736 / #803).
async fn drop_unapproved_saved_identity_cache(open: &Session, name: &str) {
    let Some(resolved) = open
        .run
        .identity
        .settings()
        .map(goodfetch_engine::settings::RunSettings::resolved)
    else {
        return;
    };
    let consent = goodfetch_engine::response_cache::DomainList::of(
        resolved.value(&goodfetch_protocol::settings::CONSENT_DOMAINS),
    );
    let wall = goodfetch_engine::response_cache::WallAllowance::of(resolved);
    if let Err(error) = open
        .run
        .engine
        .response_cache()
        .drop_unapproved_for_saved_identity(CALLER, name, &consent, &wall)
        .await
    {
        tracing::warn!(%error, name = %name, "could not drop unapproved Saved identity cache entries");
    }
}

/// Inline pool-state observation carried out of navigation detection into
/// [`Sessions::persist_pool_navigation_state`] (#1615).
pub(crate) struct PoolNavigationObservation {
    pub(crate) observed: Option<crate::recovery::ObservedPoolState>,
    pub(crate) saw_set_cookie: bool,
    pub(crate) read_ran: bool,
    pub(crate) program_navigation: bool,
}

fn storage_items_equal(left: &[(String, String)], right: &[(String, String)]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    if left.is_empty() {
        return true;
    }
    let left_map: BTreeMap<&str, &str> =
        left.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let right_map: BTreeMap<&str, &str> = right
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    left_map == right_map
}

/// Completes a crawl pool Session state write after checking consent scope and
/// dropping unapproved domains (#1615). Returns `true` only when
/// `write_session_state` confirmed `Ok(())`.
async fn finish_pool_state_write(
    open: &Session,
    session: &SessionId,
    mut to_persist: Carried,
    saved: &mut SavedState,
    clear_visible_cookies: bool,
    kind: &str,
) -> bool {
    if open.accepted_consent.lock().await.has_unconfirmed_scope() {
        return false;
    }
    drop_unapproved_consent_domains(open, &mut to_persist).await;
    match write_session_state(open, to_persist, saved).await {
        Ok(()) => {
            if clear_visible_cookies {
                saved.last_visible_cookies.clear();
            }
            true
        }
        Err(stage) => {
            tracing::warn!(
                run_id = %open.run.identity.id(),
                session_id = %session.0,
                ?stage,
                kind,
                "could not persist pool Session state"
            );
            false
        }
    }
}

/// Applies an inline `page_check.js` pool-state observation for an origin so
/// unchanged anonymous pages emit zero extra CDP commands and zero SQLite
/// writes, `localStorage`-only mutations emit zero extra CDP commands, and
/// cookie mutations or `Set-Cookie` responses use a single `Storage.getCookies`
/// (#1615). Leaves `saved.storage`, `saved.last_visible_cookies`,
/// `saved.pending_departed`, and `saved.latest_observation` untouched until
/// `write_session_state` confirms `Ok(())`. Returns `true` when `observed`
/// carried an origin and was handled.
async fn persist_observed_pool_navigation(
    page: &OpenPage,
    open: &Session,
    saved: &mut SavedState,
    observed: crate::recovery::ObservedPoolState,
    saw_set_cookie: bool,
) -> bool {
    let crate::recovery::ObservedPoolState {
        origin: Some(origin),
        cookie,
        items,
    } = observed
    else {
        return false;
    };
    let prior_items = saved.storage.get(&origin).map_or(&[][..], Vec::as_slice);
    let storage_changed = !storage_items_equal(prior_items, &items);
    let cookie_changed = match saved.last_visible_cookies.get(&origin) {
        Some(prev) => prev != &cookie,
        None => {
            !cookie.is_empty()
                || saved
                    .latest_observation
                    .has_js_visible_cookie_for_origin(&origin)
        }
    };
    let other_pending_departed = saved
        .pending_departed
        .iter()
        .any(|departed| departed != &origin);
    let durable_known = saved.last_durable.is_some();
    if !saw_set_cookie
        && !cookie_changed
        && !storage_changed
        && !other_pending_departed
        && durable_known
    {
        saved.pending_departed.remove(&origin);
        saved.last_visible_cookies.insert(origin, cookie);
        return true;
    }
    let mut candidate_storage = saved.storage.clone();
    if items.is_empty() {
        candidate_storage.remove(&origin);
    } else {
        candidate_storage.insert(origin.clone(), items);
    }
    let mut drained_departed = Vec::new();
    let captured_cookies =
        saw_set_cookie || cookie_changed || other_pending_departed || !durable_known;
    let observed_carried = if captured_cookies {
        let Ok(carried) = page.driver.capture_cookies_only(&candidate_storage).await else {
            return true;
        };
        let pending: Vec<String> = saved
            .pending_departed
            .iter()
            .filter(|departed| departed.as_str() != origin.as_str())
            .cloned()
            .collect();
        let Ok(mut drained) = capture_departed_origins(
            open,
            &mut candidate_storage,
            &pending,
            &mut drained_departed,
            carried,
        )
        .await
        else {
            return true;
        };
        drained.inherit_extra_storage_from(&saved.latest_observation);
        drained
    } else {
        crate::cdp::carried::Carried::from_captured_storage(
            saved.latest_observation.clone(),
            candidate_storage
                .iter()
                .map(|(o, vals)| (o.clone(), vals.clone()))
                .collect(),
        )
    };
    if finish_pool_state_write(
        open,
        &page.session,
        observed_carried.clone(),
        saved,
        captured_cookies,
        "navigation",
    )
    .await
    {
        saved.storage = candidate_storage;
        saved.pending_departed.remove(&origin);
        for departed in drained_departed {
            saved.pending_departed.remove(&departed);
        }
        saved.last_visible_cookies.insert(origin, cookie);
        saved.latest_observation = observed_carried;
    }
    true
}

/// Staged capture for crawl pool Session persistence; committed to [`SavedState`]
/// only once [`finish_pool_state_write`] confirms SQLite wrote the row (#1615).
struct StagedPoolCapture {
    to_persist: Carried,
    storage: BTreeMap<String, Vec<(String, String)>>,
    drained_departed: Vec<String>,
}

/// Captures `page`'s cookies, current-origin `localStorage`, and any pending
/// departed origins into a staged snapshot without mutating `saved.storage`,
/// draining `saved.pending_departed`, or updating `saved.latest_observation`
/// until SQLite confirms the write (#1615).
async fn capture_pool_page_staged(
    open: &Session,
    page: &OpenPage,
    saved: &mut SavedState,
) -> Result<StagedPoolCapture, SessionPersistenceStage> {
    let mut candidate_storage = saved.storage.clone();
    let (carried, current_origin) =
        capture_page_and_track_departed(page, &mut candidate_storage, &mut saved.pending_departed)
            .await?;
    let mut drained_departed = Vec::new();
    if let Some(origin) = &current_origin {
        drained_departed.push(origin.clone());
    }
    let pending: Vec<String> = saved
        .pending_departed
        .iter()
        .filter(|departed| current_origin.as_deref() != Some(departed.as_str()))
        .cloned()
        .collect();
    let mut to_persist = capture_departed_origins(
        open,
        &mut candidate_storage,
        &pending,
        &mut drained_departed,
        carried,
    )
    .await?;
    to_persist.inherit_extra_storage_from(&saved.latest_observation);
    Ok(StagedPoolCapture {
        to_persist,
        storage: candidate_storage,
        drained_departed,
    })
}

/// Captures and persists a crawl pool page's state using [`StagedPoolCapture`],
/// committing `saved.storage`, `saved.pending_departed` removals, and
/// `saved.latest_observation` only when [`finish_pool_state_write`] returns
/// `true` (#1615).
async fn persist_staged_pool_page(
    open: &Session,
    page: &OpenPage,
    saved: &mut SavedState,
    kind: &str,
) {
    let Ok(staged) = capture_pool_page_staged(open, page, saved).await else {
        return;
    };
    if finish_pool_state_write(
        open,
        &page.session,
        staged.to_persist.clone(),
        saved,
        true,
        kind,
    )
    .await
    {
        saved.storage = staged.storage;
        for departed in staged.drained_departed {
            saved.pending_departed.remove(&departed);
        }
        saved.latest_observation = staged.to_persist;
    }
}

/// Captures `page`'s cookies and current-origin `localStorage` into `storage`,
/// then records any departed origin into `pending_departed` and updates
/// `page.last_origin` only after the capture succeeds (#4784, #4785).
async fn capture_page_and_track_departed(
    page: &OpenPage,
    storage: &mut BTreeMap<String, Vec<(String, String)>>,
    pending_departed: &mut BTreeSet<String>,
) -> Result<(Carried, Option<String>), SessionPersistenceStage> {
    let (carried, current_origin) = page
        .driver
        .capture_page_state_with_origin(storage)
        .await
        .map_err(|error| {
            tracing::debug!(%error, "could not capture Session cookies and storage");
            SessionPersistenceStage::Capture
        })?;
    let previous_origin = {
        let mut slot = page.last_origin.lock();
        let prev = slot.clone();
        (*slot).clone_from(&current_origin);
        prev
    };
    if let Some(departed) = previous_origin
        && current_origin.as_deref() != Some(departed.as_str())
    {
        pending_departed.insert(departed);
    }
    Ok((carried, current_origin))
}

/// Captures live `localStorage` for every origin in `pending`, updating
/// `storage` and appending each captured origin to `drained`, failing closed
/// on `Ok(None)` or `Err` (#4784, #4785, #1615).
async fn capture_departed_origins(
    open: &Session,
    storage: &mut BTreeMap<String, Vec<(String, String)>>,
    pending: &[String],
    drained: &mut Vec<String>,
    mut carried: Carried,
) -> Result<Carried, SessionPersistenceStage> {
    if pending.is_empty() {
        return Ok(carried);
    }
    let before = drained.len();
    for departed in pending {
        match open.seat.capture_origin_local_storage(departed).await {
            Ok(Some(items)) => {
                if items.is_empty() {
                    storage.remove(departed);
                } else {
                    storage.insert(departed.clone(), items);
                }
                drained.push(departed.clone());
            }
            Ok(None) => {
                tracing::debug!(
                    origin = %departed,
                    "departed origin localStorage unavailable because browser context is not seated"
                );
                return Err(SessionPersistenceStage::Capture);
            }
            Err(error) => {
                tracing::debug!(
                    %error,
                    origin = %departed,
                    "could not capture departed origin localStorage"
                );
                return Err(SessionPersistenceStage::Capture);
            }
        }
    }
    if drained.len() > before {
        carried = crate::cdp::carried::Carried::from_captured_storage(
            carried,
            storage
                .iter()
                .map(|(origin, items)| (origin.clone(), items.clone()))
                .collect(),
        );
    }
    Ok(carried)
}

/// Drains every origin in `saved.pending_departed` by reading its live
/// `localStorage` in the Session's browser context, removing an origin only on
/// `Ok(Some(_))` and failing closed on `Ok(None)` or `Err` (#4784, #4785).
async fn drain_pending_departed(
    open: &Session,
    saved: &mut SavedState,
    carried: Carried,
) -> Result<Carried, SessionPersistenceStage> {
    if saved.pending_departed.is_empty() {
        return Ok(carried);
    }
    let pending: Vec<String> = saved.pending_departed.iter().cloned().collect();
    let mut drained = Vec::with_capacity(pending.len());
    let outcome =
        capture_departed_origins(open, &mut saved.storage, &pending, &mut drained, carried).await;
    for departed in drained {
        saved.pending_departed.remove(&departed);
    }
    outcome
}

/// Captures `page`'s cookies and current-origin `localStorage`, refreshes any
/// departed origins' `localStorage` across cross-origin navigations, and
/// updates `saved.latest_observation` without modifying `saved.last_durable`.
async fn capture_page_with_departed(
    open: &Session,
    page: &OpenPage,
    saved: &mut SavedState,
) -> Result<Carried, SessionPersistenceStage> {
    let (carried, current_origin) =
        capture_page_and_track_departed(page, &mut saved.storage, &mut saved.pending_departed)
            .await?;
    if let Some(origin) = &current_origin {
        saved.pending_departed.remove(origin);
    }
    let mut carried = drain_pending_departed(open, saved, carried).await?;
    carried.inherit_extra_storage_from(&saved.latest_observation);
    saved.latest_observation = carried.clone();
    Ok(carried)
}

async fn capture_session_carried(open: &Session) -> Result<Carried, SessionPersistenceStage> {
    let mut saved = open.saved_state.lock().await;
    let pages = open.pages.all();
    let mut captured = if pages.is_empty() {
        match open.seat.capture_carried_if_seated().await {
            Ok(Some(live)) => {
                saved.storage = live.storage_map();
                live
            }
            Ok(None) => saved.latest_observation.clone(),
            Err(error) => {
                tracing::debug!(%error, "could not capture Session cookies and storage");
                return Err(SessionPersistenceStage::Capture);
            }
        }
    } else {
        let saved = &mut *saved;
        let mut latest = saved.latest_observation.clone();
        let mut live_origins = BTreeSet::new();
        for (_, page) in &pages {
            let (state, current_origin) = capture_page_and_track_departed(
                page,
                &mut saved.storage,
                &mut saved.pending_departed,
            )
            .await?;
            if let Some(origin) = current_origin {
                live_origins.insert(origin);
            }
            latest = state;
        }
        for origin in &live_origins {
            saved.pending_departed.remove(origin);
        }
        latest
    };
    captured = drain_pending_departed(open, &mut saved, captured).await?;
    captured.inherit_extra_storage_from(&saved.latest_observation);
    saved.latest_observation = captured.clone();
    Ok(captured)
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
                let exempt_from_state = named
                    .as_ref()
                    .is_some_and(|named| named.source.is_exempt_from_pool_rotation());
                let restored_sealed = (!exempt_from_state)
                    .then(|| self.index.peek_pool_session_state(run_id, &pooled.id))
                    .flatten();
                let (source, restored_from_state) = if let Some(sealed) = restored_sealed {
                    let persisted = opened_pool_state(&sealed, &pooled.id, &run, context).await?;
                    let resolved =
                        reopening_pool_source(&run, &own, named, persisted, context).await?;
                    (resolved, true)
                } else {
                    let resolved =
                        opening_source(&run, &own, named, &self.pins, &self.approvals, context)
                            .await?;
                    (resolved, false)
                };
                let position = self
                    .open_held_with_settings(
                        &run,
                        &source,
                        SessionPlans {
                            identity: &identity,
                            emulation: &emulation,
                        },
                        HeldSettings {
                            own: &own,
                            own_source: pooled.source.clone(),
                            restored_from_state,
                        },
                        Opener::Pool {
                            id: pooled.id.clone(),
                            address_ordinal: pooled.address_ordinal,
                            proxy_kind: pooled.proxy_kind,
                            local_cdp: pooled.local_cdp.clone(),
                        },
                        context,
                    )
                    .await?;
                if restored_from_state {
                    self.index.take_pool_session_state(run_id, &pooled.id);
                }
                Ok::<u32, CallError>(position)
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
        if let Some(reached) = self.index.retire_if_reached(run_id, pooled) {
            return self
                .finish_reached_retire(run_id, pooled, reached, context)
                .await;
        }
        let Ok(run) = live(run_id, context).await else {
            return Ok(());
        };
        if run.identity.is_strict_http() {
            return Ok(());
        }
        let deleted = delete_pool_state_row_if_exists(&run, pooled, context).await?;
        let instance = run.identity.run_instance().cloned();
        match self
            .index
            .finish_unreached_retire(run_id, instance.clone(), pooled, deleted)
        {
            index::UnreachedRetireOutcome::BecameReached(reached) => {
                self.finish_reached_retire(run_id, pooled, reached, context)
                    .await
            }
            index::UnreachedRetireOutcome::Recorded { first_for_run } => {
                if first_for_run {
                    let index = self.index.clone();
                    let id = run.identity.id().clone();
                    let stopping = run.identity.owner().child_token();
                    run.identity.spawn(async move {
                        stopping.cancelled().await;
                        index.remove_pre_reach_retired_if_unreached(&id, instance.as_ref());
                    });
                }
                Ok(())
            }
            index::UnreachedRetireOutcome::NoOp => Ok(()),
        }
    }

    async fn finish_reached_retire(
        &self,
        run_id: &RunId,
        pooled: &SessionId,
        reached: index::ReachedRetire,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let index::ReachedRetire {
            cell,
            had_pending_state,
        } = reached;
        // Serialize with any in-flight `pool_session` `get_or_try_init`
        // without starting a new open.
        let position = match cell {
            Some(cell) => cell
                .get_or_try_init(|| async { Err::<u32, ()>(()) })
                .await
                .ok()
                .copied()
                .or_else(|| self.index.pool_session_registered_position(run_id, pooled)),
            None => self.index.pool_session_registered_position(run_id, pooled),
        };
        if let Some(position) = position {
            let session = session_id(run_id, position);
            if let Some(open) = self.index.session(&session) {
                drain_active_lend(&open).await?;
                let effect = match open.life.apply(SessionEvent::Retire, None) {
                    Ok(effect) => effect,
                    Err(error) => {
                        self.index.unretire_pool_session(run_id, pooled);
                        return Err(error);
                    }
                };
                self.end_session(&open, &session, effect, context).await?;
                // Also clear persisted state when `effect` was `Nothing`
                // (e.g. Session was already `Crashed` when retired).
                delete_pool_session_state_if_persisted(&open)
                    .await
                    .map_err(|error| unavailable_state(&open.run, &error, context))?;
                return Ok(());
            }
        }
        // Pre-reopen retire or in-flight open aborted on `pooled_retired`:
        // remove any persisted SQLite row when `pooled_states` held one.
        if had_pending_state && let Ok(run) = live(run_id, context).await {
            delete_pool_state_row(&run, pooled)
                .await
                .map_err(|error| unavailable_state(&run, &error, context))?;
        }
        Ok(())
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
            if open.life.pooled()
                && let Err(error) = delete_pool_session_state_if_persisted(open).await
            {
                tracing::warn!(
                    run_id = %open.run.identity.id(),
                    session_id = %session.0,
                    %error,
                    "could not delete pool_session_state for crashed pooled Session"
                );
            }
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
    /// crawl's open batch (#2168).
    async fn session_ended(
        &self,
        open: &Session,
        session: &SessionId,
    ) -> Result<(), RunStateError> {
        let borrowed_key = open.take_borrowed_browser_key();
        self.index.session_ended(session, open, borrowed_key, true);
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
        open.seat.release_provider_permit().await;
        if open.life.pooled() {
            return delete_pool_session_state_if_persisted(open).await;
        }
        let position = open.position;
        open.run
            .state
            .write(move |connection| mark_session_closed(connection, position))
            .await
    }

    /// Captures the cookies and current page's `localStorage` of `page`'s
    /// Session and keeps them sealed in `page_sessions.state` when they
    /// changed (ADRs 0048, 0092, 0102, 0142; #4784, #4785). If the page
    /// navigated across origins since its last capture (e.g. via a click or
    /// script), refreshes the departed origin's `localStorage` from the live
    /// browser context so updates and removals on the departed origin survive
    /// recovery. Withholds unsafe saves when consent scope is unconfirmed,
    /// propagates capture, consent-scope, encryption, and storage failures as
    /// non-retryable `session_persistence_failed` without repeating the site
    /// action, and keeps `last_durable` distinct from `latest_observation`.
    pub(crate) fn persist_page_state<'a>(
        &'a self,
        page: &'a OpenPage,
        persist: PersistContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(open) = self.index.session(&page.session) else {
                return Ok(());
            };
            if open.life.pooled() || !should_persist_session(&open) || page.life.navigating() {
                return Ok(());
            }
            let mut saved = open.saved_state.lock().await;
            if !open.life.serves() {
                return Ok(());
            }
            let carried = match capture_page_with_departed(&open, page, &mut saved).await {
                Ok(captured) => captured,
                Err(stage) => {
                    let last_durable = saved.last_durable_summary();
                    let latest_observation = saved.latest_observation.summary();
                    drop(saved);
                    return Err(self
                        .record_persistence_failure(
                            &open,
                            persist,
                            stage,
                            last_durable,
                            latest_observation,
                            None,
                        )
                        .await);
                }
            };
            if open.accepted_consent.lock().await.has_unconfirmed_scope() {
                let last_durable = saved.last_durable_summary();
                let latest_observation = saved.latest_observation.summary();
                drop(saved);
                return Err(self
                    .record_persistence_failure(
                        &open,
                        persist,
                        SessionPersistenceStage::ConsentScope,
                        last_durable,
                        latest_observation,
                        open.recorded_source_base.saved_identity_name.clone(),
                    )
                    .await);
            }
            let mut to_persist = carried;
            drop_unapproved_consent_domains(&open, &mut to_persist).await;
            match write_session_state(&open, to_persist, &mut saved).await {
                Ok(()) => Ok(()),
                Err(stage) => {
                    let last_durable = saved.last_durable_summary();
                    let latest_observation = saved.latest_observation.summary();
                    drop(saved);
                    Err(self
                        .record_persistence_failure(
                            &open,
                            persist,
                            stage,
                            last_durable,
                            latest_observation,
                            None,
                        )
                        .await)
                }
            }
        })
    }

    /// Whether `session` is a serving pooled Session whose cookies and storage
    /// are persisted to `pool_session_state` (#1615).
    pub(crate) fn should_persist_pool_session(&self, session: &SessionId) -> bool {
        self.index
            .session(session)
            .is_some_and(|open| open.life.pooled() && should_persist_session(&open))
    }

    /// Lock-free query for `page_check.js`: returns `Some(has_saved_state)`
    /// when `session` is a serving pooled Session that should observe
    /// `document.cookie` and `localStorage` inline, or `None` otherwise (#1615).
    pub(crate) fn pool_state_observation(&self, session: &SessionId) -> Option<bool> {
        let open = self.index.session(session)?;
        if open.life.pooled() && should_persist_session(&open) {
            Some(
                open.pool_has_saved_state
                    .load(crate::sync::Ordering::Relaxed),
            )
        } else {
            None
        }
    }

    fn persistable_pool_page(
        &self,
        page_id: &PageId,
        allow_navigating: bool,
    ) -> Option<(OpenPage, Arc<Session>)> {
        let page = self.index.page(page_id)?;
        let open = self.index.session(&page.session)?;
        if !open.life.pooled()
            || !should_persist_session(&open)
            || !page.life.open()
            || page.driver.is_lost()
            || (!allow_navigating && page.life.navigating())
        {
            return None;
        }
        Some((page, open))
    }

    /// Persists a crawl pool Session's state after a settled navigation using
    /// the inline `page_check.js` observation so unchanged anonymous pages do
    /// zero extra CDP commands and zero SQLite writes, `localStorage`-only
    /// mutations persist with zero extra CDP commands, and cookie mutations or
    /// `Set-Cookie` responses use a single `Storage.getCookies` (#1615).
    pub(crate) fn persist_pool_navigation_state<'a>(
        &'a self,
        page_id: &'a PageId,
        page_url: Option<&'a str>,
        observation: PoolNavigationObservation,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Some((page, open)) = self.persistable_pool_page(page_id, false) else {
                return;
            };
            let PoolNavigationObservation {
                observed,
                saw_set_cookie,
                read_ran,
                program_navigation,
            } = observation;
            let current_origin = observed
                .as_ref()
                .and_then(|obs| obs.origin.clone())
                .or_else(|| {
                    page_url
                        .and_then(|url| url::Url::parse(url).ok())
                        .map(|parsed| parsed.origin().ascii_serialization())
                        .filter(|origin| origin != "null")
                });
            let mut saved = open.saved_state.lock().await;
            if !open.life.serves() {
                return;
            }
            let previous_origin = {
                let mut slot = page.last_origin.lock();
                let prev = slot.clone();
                if current_origin.is_some() {
                    (*slot).clone_from(&current_origin);
                }
                prev
            };
            if let Some(departed) = previous_origin
                && current_origin.as_deref() != Some(departed.as_str())
                && (program_navigation
                    || open
                        .pool_has_saved_state
                        .load(crate::sync::Ordering::Relaxed))
            {
                saved.pending_departed.insert(departed);
            }
            if let Some(observed) = observed
                && persist_observed_pool_navigation(
                    &page,
                    &open,
                    &mut saved,
                    observed,
                    saw_set_cookie,
                )
                .await
            {
                return;
            }
            if !saw_set_cookie
                && saved.pending_departed.is_empty()
                && saved.last_durable.is_some()
                && (read_ran || !program_navigation)
            {
                return;
            }
            persist_staged_pool_page(&open, &page, &mut saved, "navigation").await;
        })
    }

    /// Captures and persists a pooled Session's cookies for `page_id` via
    /// `Storage.getCookies` alone (1 CDP command, skipping `READ_PAGE_STORAGE`
    /// and opening no background target), used by `Opener::release` /
    /// `Opener::close` when a post-navigation `Set-Cookie` arrived (#1615).
    pub(crate) fn persist_pool_session_cookies_for_page<'a>(
        &'a self,
        page_id: &'a PageId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Some((page, open)) = self.persistable_pool_page(page_id, true) else {
                return;
            };
            let mut saved = open.saved_state.lock().await;
            if !open.life.serves() {
                return;
            }
            let Ok(mut to_persist) = page.driver.capture_cookies_only(&saved.storage).await else {
                return;
            };
            to_persist.inherit_extra_storage_from(&saved.latest_observation);
            if finish_pool_state_write(
                &open,
                &page.session,
                to_persist.clone(),
                &mut saved,
                true,
                "page cookies",
            )
            .await
            {
                saved.latest_observation = to_persist;
            }
        })
    }

    /// Captures and persists a crawl pool Session's cookies and current-origin
    /// `localStorage` from `page_id` to `pool_session_state` (ADRs 0056, 0092;
    /// #1615). Triggered only on cookie/storage mutations (`Set-Cookie`
    /// responses, `page.evaluate`, `page.local_storage` writes, gestures,
    /// program `page.goto`, and login-recovery success), issuing zero CDP
    /// commands on clean/anonymous pool page releases (ADR 0140, ADR 0143).
    pub(crate) fn persist_pool_page_state<'a>(
        &'a self,
        page_id: &'a PageId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Some((page, open)) = self.persistable_pool_page(page_id, false) else {
                return;
            };
            let mut saved = open.saved_state.lock().await;
            if !open.life.serves() {
                return;
            }
            persist_staged_pool_page(&open, &page, &mut saved, "page").await;
        })
    }

    /// Captures and persists a crawl pool Session's cookies from its browser
    /// context after a `browser_fetch` hop carried `Set-Cookie`, preserving
    /// any previously captured `localStorage` and extra storage (ADRs 0056,
    /// 0092; #1615).
    pub(crate) fn persist_pool_session_cookies<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Some(open) = self.index.session(session) else {
                return;
            };
            if !open.life.pooled() || !should_persist_session(&open) {
                return;
            }
            let mut saved = open.saved_state.lock().await;
            if !open.life.serves() {
                return;
            }
            let Ok(Some(live)) = open.seat.capture_carried_if_seated().await else {
                return;
            };
            let mut candidate_storage = saved.storage.clone();
            for (origin, items) in live.storage_map() {
                if !items.is_empty() {
                    candidate_storage.insert(origin, items);
                }
            }
            let mut to_persist = crate::cdp::carried::Carried::from_captured_storage(
                live,
                candidate_storage
                    .iter()
                    .map(|(origin, items)| (origin.clone(), items.clone()))
                    .collect(),
            );
            to_persist.inherit_extra_storage_from(&saved.latest_observation);
            if finish_pool_state_write(
                &open,
                session,
                to_persist.clone(),
                &mut saved,
                true,
                "browser_fetch cookies",
            )
            .await
            {
                saved.storage = candidate_storage;
                saved.latest_observation = to_persist;
            }
        })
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
        if (open.was_lent.get().is_some()
            || open.lend_teardown.active()
            || open.close_lend.lock().is_some())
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
            && open.was_lent.get().is_none()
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

    /// The driver of a Spare page can acquire a different lease. Check the
    /// original value and the Page ID it belonged to across every wait.
    pub(crate) fn check_lend(
        &self,
        id: &PageId,
        page: &OpenPage,
        value: &PageValue,
    ) -> Result<(), CallError> {
        if let Some(lease) = value.lease()
            && let Err(ended) = lease.check()
        {
            let error = lease.attach_ended(ended).unwrap_or_else(|| {
                lease.withheld(ended, goodfetch_protocol::page::lend::PAGE_LEND.name)
            });
            return Err(page.life.withheld(error));
        }
        if !std::ptr::eq(value, page.driver.value().as_ref())
            || !self
                .index
                .page(id)
                .is_some_and(|current| Arc::ptr_eq(&page.0, &current.0))
        {
            return Err(page_closed(id));
        }
        page.check_usable(id)
    }

    /// Transitions `session` from `Open` to `Lent` for `page.lend()` (ADR 0089).
    /// Refuses a quarantined Session with `session_reserved`, a `stealth`
    /// Session without `stealth.allow_runtime` with `capability_unavailable`,
    /// and a second concurrent lend on the same Session with
    /// `session_reserved`.
    pub(crate) async fn begin_lend(
        &self,
        id: &PageId,
        page: &OpenPage,
        value: &PageValue,
        pre_reserved: Option<crate::page_value::LendCommit>,
    ) -> Result<StartingLend, CallError> {
        let session = &page.session;
        let open = self
            .index
            .session(session)
            .ok_or_else(|| session_closed(session))?;
        open.check_usable(session)?;
        if let Some(refusal) = open
            .fingerprint
            .as_ref()
            .and_then(FingerprintPlan::runtime_refusal)
        {
            return Err(refusal);
        }
        let pooled = open.life.pooled();
        // A later attach by this holder is already permanently withdrawn.
        let reservation = if let Some(commit) = pre_reserved {
            Some(commit)
        } else if pooled && open.was_lent.get().is_none() {
            let reserved = match (value.gate(), &open.pool_id) {
                (Some(gate), Some(pool_id)) => gate.reserve_for_lend(pool_id.clone()).await,
                _ => None,
            };
            self.check_lend(id, page, value)?;
            if reserved.is_none() {
                return Err(CallError::new(
                    &goodfetch_protocol::page::lend::SESSION_RESERVED,
                    "The Session is unavailable for an exclusive attach.",
                    &goodfetch_protocol::page::lend::SessionReservedDetails {
                        session_id: session.clone(),
                    },
                ));
            }
            reserved
        } else {
            None
        };
        let publishing = open.lend_teardown.begin();
        open.life.apply(SessionEvent::Lend, None).map(drop)?;
        Ok(StartingLend {
            session: open,
            _publishing: publishing,
            reservation,
            bound: false,
        })
    }

    /// Re-applies `session`'s shared browser-context state (permissions) and
    /// then `page`'s Page-local state (emulation, identity locale, and stealth
    /// Fingerprint method overrides) after a CDP session detaches from a Lent
    /// page (ADR 0089; #921, #4786).
    ///
    /// On shared failure or cancellation, quarantines the shared Session across
    /// all tabs and `session.save_identity`. When shared restoration succeeds
    /// and only Page-local restoration fails or is cancelled, clears Session
    /// quarantine so sibling tabs stay usable and quarantines only `page`.
    pub(crate) async fn reapply_lent_page(
        &self,
        session: &SessionId,
        page_id: &PageId,
        page: &OpenPage,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> LendRestorationOutcome {
        let Some(open) = self.index.session(session) else {
            return LendRestorationOutcome::Restored;
        };
        self.reapply_session_and_page(&open, session, page_id, Some(page), cancel)
            .await
    }

    /// Re-applies shared and Page-local state after a Lent page's attach ends
    /// and transitions `session` from `Lent` to `Open` (keeping `lend_quarantine`
    /// set whenever shared restoration is uncertain; ADR 0089; #921, #4786).
    pub(crate) async fn end_lend(
        &self,
        session: &SessionId,
        page_id: &PageId,
        page: &OpenPage,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> LendRestorationOutcome {
        let outcome = self.reapply_lent_page(session, page_id, page, cancel).await;
        if let Some(open) = self.index.session(session) {
            let _ = open.life.apply(SessionEvent::AttachEnded, None);
        }
        outcome
    }

    /// Retries post-lend restoration for a previously quarantined Session or
    /// Page while holding the Session-wide `lend_teardown` gate (#4786).
    /// Returns `None` when the Session has already closed.
    pub(crate) async fn retry_lend_restore(
        &self,
        session: &SessionId,
        page_id: &PageId,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Option<(Arc<BrowserRun>, LendRestorationOutcome)> {
        let open = self.index.session(session)?;
        let _teardown = open.lend_teardown.begin();
        let page = self.index.page(page_id);
        let outcome = self
            .reapply_session_and_page(&open, session, page_id, page.as_ref(), cancel)
            .await;
        let _ = open.life.apply(SessionEvent::AttachEnded, None);
        Some((Arc::clone(&open.run), outcome))
    }

    async fn reapply_session_and_page(
        &self,
        open: &Session,
        session: &SessionId,
        page_id: &PageId,
        page: Option<&OpenPage>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> LendRestorationOutcome {
        let mut cancel_guard = RestoreCancelGuard::new(
            Arc::clone(&open.lend_quarantine),
            page.map(|p| Arc::clone(&p.page_quarantine)),
        );

        // The Engine owns restoration even after the attempt ends. Give only
        // this cleanup a private request value. Replacing the shared value
        // would also remove the lease check from the borrower's handles.
        let restoration = page.map(|page| {
            let driver = page
                .driver
                .clone()
                .with_value(PageValue::empty(), open.run.identity.clock());
            (page, driver)
        });
        let driver = restoration.as_ref().map(|(_, driver)| driver);
        if let Some(failed) = self
            .reapply_shared_scope(open, session, driver, cancel)
            .await
        {
            cancel_guard.disarm();
            return failed;
        }
        cancel_guard.shared_confirmed();

        // Phase 2: Page-local restoration (emulation, identity locale, and
        // stealth Fingerprint overrides). If the lent page has already closed,
        // no live target remains to restore or reuse.
        let Some((page, driver)) = restoration.filter(|_| self.index.page(page_id).is_some())
        else {
            cancel_guard.disarm();
            return LendRestorationOutcome::Restored;
        };

        let outcome = self
            .reapply_page_local_scope(open, session, page_id, page, &driver, cancel)
            .await;
        cancel_guard.disarm();
        outcome
    }

    async fn reapply_shared_scope(
        &self,
        open: &Session,
        session: &SessionId,
        driver: Option<&PageDriver>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Option<LendRestorationOutcome> {
        let shared_result = {
            let shared_fut = open.seat.reapply_shared_after_attach(driver);
            tokio::select! {
                biased;
                () = open.owner.cancelled() => None,
                () = async {
                    match cancel {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => None,
                result = shared_fut => Some(result),
            }
        };
        match shared_result {
            None => {
                *open.lend_quarantine.lock() = Some(LendQuarantine {
                    reason: "restoration cancelled before shared settings were confirmed"
                        .to_owned(),
                });
                Some(LendRestorationOutcome::Cancelled {
                    scope: LendRestorationScope::Shared,
                })
            }
            Some(Err(error))
                if error.code() == goodfetch_protocol::connection::CALL_CANCELLED.name =>
            {
                *open.lend_quarantine.lock() = Some(LendQuarantine {
                    reason: error.to_string(),
                });
                Some(LendRestorationOutcome::Cancelled {
                    scope: LendRestorationScope::Shared,
                })
            }
            Some(Err(error)) => {
                tracing::debug!(
                    %error,
                    session_id = %session.0,
                    "could not re-apply shared Session state after lend ended; quarantining Session"
                );
                let message = error.to_string();
                *open.lend_quarantine.lock() = Some(LendQuarantine {
                    reason: message.clone(),
                });
                Some(LendRestorationOutcome::Failed {
                    scope: LendRestorationScope::Shared,
                    error: message,
                })
            }
            Some(Ok(())) => {
                *open.lend_quarantine.lock() = None;
                None
            }
        }
    }

    async fn reapply_page_local_scope(
        &self,
        open: &Session,
        session: &SessionId,
        page_id: &PageId,
        page: &OpenPage,
        driver: &PageDriver,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> LendRestorationOutcome {
        let page_local_result = {
            let page_fut = async {
                open.seat.reapply_page_local_after_attach(driver).await?;
                if let Some(fingerprint) = &open.fingerprint {
                    let cdp_page = crate::cdp::CdpPage::of(driver);
                    let previous_script = page.fingerprint_script.lock().clone();
                    let new_script = fingerprint
                        .reapply(
                            &cdp_page,
                            (&open.run, session, page_id),
                            &open.injections,
                            previous_script.as_deref(),
                        )
                        .await?;
                    if let Some(id) = new_script {
                        *page.fingerprint_script.lock() = Some(id);
                    }
                }
                Ok::<(), CallError>(())
            };
            tokio::select! {
                biased;
                () = open.owner.cancelled() => None,
                () = page.owner.cancelled() => None,
                () = async {
                    match cancel {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => None,
                result = page_fut => Some(result),
            }
        };

        match page_local_result {
            None => {
                *page.page_quarantine.lock() = Some(LendQuarantine {
                    reason: "restoration cancelled before page-local overrides were confirmed"
                        .to_owned(),
                });
                LendRestorationOutcome::Cancelled {
                    scope: LendRestorationScope::PageLocal,
                }
            }
            Some(Err(error))
                if error.code() == goodfetch_protocol::connection::CALL_CANCELLED.name =>
            {
                *page.page_quarantine.lock() = Some(LendQuarantine {
                    reason: error.to_string(),
                });
                LendRestorationOutcome::Cancelled {
                    scope: LendRestorationScope::PageLocal,
                }
            }
            Some(Err(error)) => {
                tracing::debug!(
                    %error,
                    session_id = %session.0,
                    page_id = %page_id.0,
                    "could not re-apply Page-local overrides after lend ended; quarantining Page only"
                );
                let message = error.to_string();
                *page.page_quarantine.lock() = Some(LendQuarantine {
                    reason: message.clone(),
                });
                LendRestorationOutcome::Failed {
                    scope: LendRestorationScope::PageLocal,
                    error: message,
                }
            }
            Some(Ok(())) => {
                *page.page_quarantine.lock() = None;
                LendRestorationOutcome::Restored
            }
        }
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

    /// Reaches the live Run `run`: its Sessions, reopened from its run state
    /// the first time this engine reaches it, leave when it stops. The run
    /// state is read, and each reopened Session's proxy opened, outside the
    /// table's lock, so no other Run's call waits on them; a call that
    /// reached the Run first in the meantime keeps its own.
    async fn reach(&self, run: &Arc<BrowserRun>, context: &CallContext) -> Result<(), CallError> {
        if self.index.has_run(run.identity.id()) {
            return Ok(());
        }
        let _reaching = self.index.begin_reach(run.identity.id());
        let recorded = recorded_sessions(run, context).await?;
        let (pool, losses) = self.new_pool(run, context);
        let evicting_spares = EvictingSpares::default();
        let mut runs = RunSessions {
            pool: pool.clone(),
            last: 0,
            default: Arc::new(OnceCell::new()),
            closed: BTreeSet::new(),
            pooled: BTreeMap::new(),
            pooled_retired: BTreeSet::new(),
            pooled_positions: BTreeMap::new(),
            pooled_states: recorded.pooled_states,
            borrowed_contexts: BTreeMap::new(),
            human_input: Arc::new(OnceCell::new()),
            evicting_spares: evicting_spares.clone(),
        };
        let audit_consent_domains = accepted_consent_domains_from_audit(run, context).await;
        let mut reopened = Vec::new();
        for entry in recorded.sessions {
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
            let carried_non_empty = Arc::get_mut(&mut open.saved_state)
                .is_some_and(|saved| saved.get_mut().has_durable_state());
            if open.is_profile_directory || open.borrowed_source.is_some() || carried_non_empty {
                open.pages.mark_login_held();
            }
            reopened.push(open);
        }
        let Some(registered) = self.index.reach_run(
            run.identity.id(),
            run.identity.run_instance(),
            runs,
            reopened,
        ) else {
            return Ok(());
        };
        let mut needs_external_driver = Vec::new();
        for (session, open, claimed_for_external_driver) in registered {
            if let Some(report) = open.unconfirmed_recovery.lock().clone() {
                self.recovery_ledger.record(run.identity.id(), report);
            }
            self.watch_session(session, &open);
            if claimed_for_external_driver {
                needs_external_driver.push(open);
            }
        }
        for open in needs_external_driver {
            let _guard = open.borrowed_claim_lock.lock().await;
            if open.reopen_failed.get().is_none() && open.borrowed_browser_verified.get().is_none()
            {
                match open.ensure_external_driver().await {
                    Ok(()) => {
                        let _ = open.borrowed_browser_verified.set(());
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
            }
            // Their owners, cancelled with the Run's, are waited for here,
            // once their pages' parts have gone: a stop of the Run waits for
            // this task, never for a child owner's.
            for (_, open) in &ended {
                open.owner.stop().await;
            }
            drop(ended);
            // The browsers' owners, beside the Sessions' (ADR 0146), stop
            // last: each launched browser is gone, each Borrowed one's
            // connection ended, before the Run report is written.
            if let Some(runs) = runs {
                runs.pool.stop().await;
            }
            if had_uploads {
                crate::uploads::remove_run_uploads_dir(&identity).await;
            }
        });
    }

    /// Records the Session `row` of `run`, with its own `settings` and its
    /// source metadata (borrowed browser target, presented browser, Saved
    /// identity name, and machine binding, ADRs 0048, 0056, 0092) in run state.
    async fn record(
        &self,
        run: &Arc<BrowserRun>,
        SessionRow {
            position,
            is_default,
            seed,
        }: SessionRow,
        recorded: RecordedSettings<'_>,
        resolved: &ResolvedSource,
        machine_binding: Option<&str>,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let RecordedSettings {
            settings,
            own_source,
        } = recorded;
        let opened = &resolved.opened;
        // A fresh Session with no source argument has no metadata to seal
        // (ADR 0015). An explicit `source: null` still records the clear.
        let source = if matches!(opened, OpenedSource::Fresh)
            && own_source.is_none()
            && machine_binding.is_none()
        {
            None
        } else {
            let encoded_source = encode_recorded_source(resolved, own_source, machine_binding);
            Some(
                run.keys
                    .seal(&SOURCE, &position.to_string(), encoded_source.as_bytes())
                    .await
                    .map_err(|error| no_source(run, error, context))?,
            )
        };
        let sealed_state = match opened.carried().filter(|carried| !carried.is_empty()) {
            Some(carried) => {
                let bytes = carried.to_bytes().map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("could not encode imported Session state: {error}"),
                    )
                })?;
                let sealed = run
                    .keys
                    .seal(&SESSION_STATE, &position.to_string(), &bytes)
                    .await
                    .map_err(|error| no_source(run, error, context))?;
                Some(sealed)
            }
            None => None,
        };
        let settings = Value::Object(
            settings
                .keys()
                .filter_map(|key| Some((key.to_owned(), settings.get(key)?.clone())))
                .collect(),
        )
        .to_string();
        let seed = i64::from_le_bytes(seed.0.to_le_bytes());
        run.state
            .write(move |connection| {
                connection
                    .prepare_cached(
                        "INSERT INTO page_sessions \
                         (position, is_default, closed, settings, identity_seed, source, state) \
                         VALUES (?1, ?2, 0, ?3, ?4, ?5, ?6)",
                    )?
                    .execute(rusqlite::params![
                        position,
                        is_default,
                        settings,
                        seed,
                        source,
                        sealed_state
                    ])
                    .map(drop)
            })
            .await
            .map_err(|error| unavailable_state(run, &error, context))
    }
}

/// Serializes the Session's sealed source metadata blob.
fn encode_recorded_source(
    resolved: &ResolvedSource,
    own_source: Option<&Option<SessionSource>>,
    machine_binding: Option<&str>,
) -> String {
    let opened = &resolved.opened;
    let base = RecordedSourceBase::from_resolved(resolved);
    let holds_login = opened.carried().is_some_and(|c| !c.is_empty())
        || opened.profile().is_some()
        || opened.borrowed().is_some();
    encode_session_source_blob(
        &base,
        own_source,
        machine_binding,
        resolved.reimport_source.as_ref(),
        resolved.source_domains.as_deref(),
        opened.profile().is_some(),
        false,
        holds_login,
        &crate::consent_walls::ConsentAcceptedState::default(),
        None,
    )
}

/// Canonical encoder for `page_sessions.source` sealed metadata across open,
/// dynamic updates (`was_lent`, `accepted_consent`, `source_domains`,
/// `unconfirmed_recovery`), and `run.resume` (#4784, #4785).
/// Writes the borrowed-browser connection fields of `target` into the
/// serialized `page_sessions.source` JSON object.
fn insert_borrowed_source_fields(
    obj: &mut serde_json::Map<String, Value>,
    target: &BorrowedTarget,
) {
    obj.insert("url".to_owned(), json!(target.cdp_url.url));
    if !target.cdp_url.headers.is_empty() {
        obj.insert("headers".to_owned(), json!(target.cdp_url.headers));
    }
    obj.insert("layer".to_owned(), json!(target.cdp_url.origin.layer));
    obj.insert(
        "acting_for_model".to_owned(),
        json!(target.cdp_url.origin.acting_for_model),
    );
    if target.cdp_url.exclusive {
        obj.insert("exclusive".to_owned(), json!(true));
    }
    obj.insert("source_kind".to_owned(), json!(target.source_kind));
    if let Some(dir) = &target.running_browser_key {
        obj.insert(
            "running_browser_key".to_owned(),
            json!(dir.to_string_lossy()),
        );
    }
}

fn insert_recorded_source_base_fields(
    obj: &mut serde_json::Map<String, Value>,
    base: &RecordedSourceBase,
) {
    if let Some(target) = &base.borrowed {
        insert_borrowed_source_fields(obj, target);
    }
    if let Some(profile) = &base.profile_directory {
        obj.insert("profile_directory".to_owned(), json!(profile));
    }
    if let Some(name) = &base.saved_identity_name {
        obj.insert("saved_identity_name".to_owned(), json!(name));
    }
    if let Some(access_mode) = &base.saved_access_mode {
        obj.insert("saved_access_mode".to_owned(), json!(access_mode));
    }
    if let Some(browser_family) = &base.saved_browser_family {
        obj.insert("saved_browser_family".to_owned(), json!(browser_family));
    }
    if base.saved_was_lent {
        obj.insert("saved_was_lent".to_owned(), json!(true));
    }
    if let Some(binding) = &base.saved_proxy_binding {
        obj.insert("saved_proxy_binding".to_owned(), json!(binding));
    }
    if let Some(narrowing) = &base.identity_narrowing {
        obj.insert("identity_narrowing".to_owned(), json!(narrowing));
    }
    if let Some(locale) = &base.source_locale {
        obj.insert("source_locale".to_owned(), json!(locale));
    }
    if let Some(tz) = &base.source_timezone_id {
        obj.insert("source_timezone_id".to_owned(), json!(tz));
    }
    if let Some(ua) = &base.source_user_agent {
        obj.insert("source_user_agent".to_owned(), json!(ua));
    }
    if base.presented_browser != crate::consent::gpc::PresentedBrowser::Chrome {
        obj.insert(
            "presented_browser".to_owned(),
            json!(base.presented_browser.as_str()),
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "serializes every sealed Session source attribute in one canonical blob"
)]
fn encode_session_source_blob(
    base: &RecordedSourceBase,
    own_source: Option<&Option<SessionSource>>,
    machine_binding: Option<&str>,
    reimport_source: Option<&(SessionSource, SettingsLayer)>,
    source_domains: Option<&SourceDomains>,
    is_profile_directory: bool,
    was_lent: bool,
    holds_login: bool,
    accepted_consent: &crate::consent_walls::ConsentAcceptedState,
    unconfirmed_recovery: Option<&SessionRecoveryReport>,
) -> String {
    let mut obj = serde_json::Map::new();
    // Always record `reimport_source_known: true` so `reopened_session` never
    // substitutes a changed Run default `session.source` on restart or login
    // recovery (#4784).
    obj.insert("reimport_source_known".to_owned(), json!(true));
    insert_recorded_source_base_fields(&mut obj, base);
    if let Some(binding) = machine_binding {
        obj.insert("machine_binding".to_owned(), json!(binding));
    }
    if let Some(own) = own_source {
        obj.insert("own_source".to_owned(), json!(own));
    }
    if let Some((source, layer)) = reimport_source {
        obj.insert(
            "reimport_source".to_owned(),
            json!({ "source": source, "layer": layer }),
        );
    }
    if let Some(bounds) = source_domains {
        let (source_kind, requires_human_approval, allowed) = bounds.snapshot();
        obj.insert(
            "source_domains".to_owned(),
            json!({
                "source_kind": source_kind,
                "requires_human_approval": requires_human_approval,
                "allowed": allowed,
            }),
        );
    }
    if is_profile_directory {
        obj.insert("is_profile_directory".to_owned(), json!(true));
    }
    if was_lent {
        obj.insert("was_lent".to_owned(), json!(true));
    }
    if holds_login {
        obj.insert("holds_login".to_owned(), json!(true));
    }
    if !accepted_consent.is_empty() {
        let mut consent_map = serde_json::Map::new();
        for (domain, items) in accepted_consent.iter() {
            consent_map.insert(
                domain.to_owned(),
                json!({
                    "cookies": items.cookies,
                    "storage": items.storage,
                }),
            );
        }
        obj.insert("accepted_consent".to_owned(), Value::Object(consent_map));
    }
    if !accepted_consent.verified_domains().is_empty() {
        obj.insert(
            "consent_scope_verified_domains".to_owned(),
            json!(accepted_consent.verified_domains()),
        );
    }
    if !accepted_consent.unconfirmed_domains().is_empty() {
        obj.insert(
            "consent_scope_unconfirmed".to_owned(),
            json!(accepted_consent.unconfirmed_domains()),
        );
    }
    if let Some(recovery) = unconfirmed_recovery {
        obj.insert("unconfirmed_recovery".to_owned(), json!(recovery));
    }
    Value::Object(obj).to_string()
}

/// Highest recorded `position` in `page_sessions`, or `0` when the table is
/// empty (used to seed monotonic remote Session positions after `run.resume`).
pub(crate) fn max_session_position(connection: &rusqlite::Connection) -> rusqlite::Result<u32> {
    connection
        .prepare_cached("SELECT COALESCE(MAX(position), 0) FROM page_sessions")?
        .query_row([], |row| row.get::<_, u32>(0))
}

/// Inserts a placeholder `page_sessions` row for a Browser-host remote Session.
pub(crate) fn insert_remote_session(
    connection: &rusqlite::Connection,
    position: u32,
    is_default: bool,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO page_sessions \
             (position, is_default, closed, settings, identity_seed, source, state) \
             VALUES (?1, ?2, 0, '{}', 0, NULL, NULL)",
        )?
        .execute(rusqlite::params![position, i64::from(is_default)])
        .map(drop)
}

/// Marks `position` closed and clears its sealed `state` in `page_sessions`.
pub(crate) fn mark_session_closed(
    connection: &rusqlite::Connection,
    position: u32,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached("UPDATE page_sessions SET closed = 1, state = NULL WHERE position = ?1")?
        .execute([position])
        .map(drop)
}

/// Reads a Session's own `settings` (ADRs 0083 and 0092): the Clean-up
/// rules' keys, which its pages take over the Run's (ADR 0047), its Page
/// check, `session.page_check` (ADR 0092), and the
/// `proxy.*` keys, its one proxy (ADR 0021; SA-22), which a Client acting
/// for a model may not set; and `setting_locked` for one the Run's layers
/// lock. Any other key is refused with `setting_not_applicable`:
/// `session.source`, which the call's own `source` sets, first; any other,
/// since no other setting takes effect on one Session apart from the Run's
/// yet, so none is ignored.
/// Reads a Session's or page's own `settings` map at the run layer with
/// `origin: settings`, keeping `for_model` even when the map is empty so a
/// Session's own `source` argument carries its caller's model flag.
fn read_scope_settings(
    settings: &Map<String, Value>,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let mut values = if settings.is_empty() {
        Values::default()
    } else {
        let recipe = run.identity.recipe();
        let values = Values::read(SettingsLayer::Run, settings, context.identity().product)
            .map_err(|error| settings_error_for_recipe(&error, recipe, context))?
            .from_origin(RunOrigin::Settings);
        if let Some(recipe) = recipe {
            for (name, value) in values.applied() {
                check_recipe_entry_in_product(name, value, recipe.product)
                    .map_err(|error| settings_error_for_recipe(&error, Some(recipe), context))?;
            }
        }
        values
    };
    if context.acts_for_model() {
        values = values.from_model();
    }
    Ok(values)
}

fn own_settings(
    settings: &Map<String, Value>,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let values = read_scope_settings(settings, run, context)?;
    if settings.is_empty() {
        return Ok(values);
    }
    let refused = if values.get(SESSION_SOURCE.name).is_some() {
        Some((
            SESSION_SOURCE.name,
            "pass it as `run.new_session`'s own `source`",
        ))
    } else {
        values
            .keys()
            .find(|key| !applies_to(key, SettingScope::Session))
            .map(|key| {
                (
                    key,
                    set_outside_code(key)
                        .unwrap_or("set it on the Run, whose Sessions all take it"),
                )
            })
    };
    if let Some((key, fix)) = refused {
        return Err(settings_error(
            &SettingsError::NotApplicable {
                key: key.to_owned(),
                layer: SettingsLayer::Run,
                fix: fix.to_owned(),
            },
            context,
        ));
    }
    let values = not_locked(values, run, "Session", context)?;
    if let Some(run_settings) = run.identity.settings() {
        run_settings
            .resolved()
            .check_beneath(&values)
            .map_err(|error| settings_error(&error, context))?;
    }
    Ok(values)
}

/// `values`, a scope's own settings, unless the Run's layers lock one of
/// them: then `setting_locked`, its fix naming `scope`.
fn not_locked(
    values: Values,
    run: &Arc<BrowserRun>,
    scope: &str,
    context: &CallContext,
) -> Result<Values, CallError> {
    let locked = values.keys().find_map(|key| {
        let effective = run
            .identity
            .settings()?
            .resolved()
            .effective(setting(key)?)?;
        effective.locked_by.map(|layer| SettingLimit {
            key: key.to_owned(),
            value: effective.value.clone(),
            layer,
            origin: None,
        })
    });
    match locked {
        Some(limit) => Err(settings_error(
            &SettingsError::Locked {
                key: limit.key.clone(),
                layer: SettingsLayer::Run,
                fix: format!(
                    "leave `{}` out of the {scope}'s settings: the `{}` layer locks it for the Run",
                    limit.key,
                    limit.layer.as_str()
                ),
                limit,
            },
            context,
        )),
        None => Ok(values),
    }
}

/// Reads a page's own `settings` (ADR 0083): the page-scoped keys
/// (`content.extractor`, `locator.test_id_attribute`, and `action.force`, per
/// `setting_scopes`), which a page takes over its Session's and its Run's;
/// `setting_locked` when the Run's layers lock one. Any other key is refused
/// with `setting_not_applicable`, so none is silently ignored.
fn page_settings(
    settings: &Map<String, Value>,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let values = read_scope_settings(settings, run, context)?;
    if settings.is_empty() {
        return Ok(values);
    }
    if let Some(key) = values
        .keys()
        .find(|key| !applies_to(key, SettingScope::Page))
    {
        let fix = set_outside_code(key).unwrap_or(if setting_scopes::fixed_for_the_session(key) {
            "a Session keeps its Access mode, Identity profile and proxy for its life: open a new Session with it"
        } else {
            "set it on the page's Session or its Run, whose pages all take it"
        });
        return Err(settings_error(
            &SettingsError::NotApplicable {
                key: key.to_owned(),
                layer: SettingsLayer::Run,
                fix: fix.to_owned(),
            },
            context,
        ));
    }
    let values = not_locked(values, run, "page", context)?;
    Ok(values)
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

/// Validates Session/Page overrides against `strict_replay` zero-egress
/// invariants before launching or connecting any browser, proxy, or extractor
/// (#4868).
async fn validate_strict_replay_override(
    run: &Arc<BrowserRun>,
    layers: &[&Values],
    source_override: Option<&SessionSource>,
    context: &CallContext,
) -> Result<(), CallError> {
    if !run.identity.is_strict_replay() {
        return Ok(());
    }
    let Some(run_settings) = run.identity.settings() else {
        return Ok(());
    };
    let mut layered = run_settings.resolved().clone();
    for own in layers {
        if !own.is_empty() {
            layered = layered
                .beneath(own)
                .map_err(|error| settings_error(&error, context))?;
        }
    }
    if let Some(source) = source_override {
        let mut table = Map::new();
        table.insert(
            SESSION_SOURCE.name.to_owned(),
            serde_json::to_value(source).expect("invariant: SessionSource serializes to JSON"),
        );
        let source_values = Values::read(SettingsLayer::Run, &table, context.identity().product)
            .map_err(|error| settings_error(&error, context))?;
        layered = layered
            .beneath(&source_values)
            .map_err(|error| settings_error(&error, context))?;
    }
    goodfetch_engine::run::validate_strict_replay_for_context(&layered, true, None, context)
        .await?;
    Ok(())
}

/// `values`, a Session's or a page's own settings, unless their
/// `content.extractor` names no built-in and no installed Plugin of the
/// Extractor kind: then `setting_invalid` (spec #596). Nothing starts
/// here: the Plugin starts as a page first reads with it.
async fn extractor_installed(
    values: Values,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let Some(name) = values
        .get(CONTENT_EXTRACTOR.name)
        .and_then(Value::as_str)
        .filter(|name| BuiltIn::named(name).is_none())
        .map(str::to_owned)
    else {
        return Ok(values);
    };
    match run.plugins.check_extractor(&name).await {
        Ok(()) => Ok(values),
        Err(error) => Err(settings_error(
            &SettingsError::Invalid {
                key: CONTENT_EXTRACTOR.name.to_owned(),
                layer: Some(SettingsLayer::Run),
                reason: format!(
                    "{error}: name a built-in ({}), install an Extractor Plugin, or register an SDK handler",
                    CONTENT_EXTRACTORS.join(", ")
                ),
            },
            context,
        )),
    }
}

/// Whether the setting `key` names is one `scope`'s own `settings` set
/// (ADR 0083).
fn applies_to(key: &str, scope: SettingScope) -> bool {
    setting(key).is_some_and(|setting| setting_scopes::of(setting).contains(&scope))
}

/// Where the setting `key` names is set when a program's own code sets it
/// at no scope (ADR 0083), as `proxy.providers`, which only configuration
/// sets; `None` when some scope's own `settings` set it.
fn set_outside_code(key: &str) -> Option<&'static str> {
    let setting = setting(key).filter(|setting| setting_scopes::of(setting).is_empty())?;
    Some(match setting.authority {
        Authority::OperatorPolicy | Authority::OperatorPolicyAlone => {
            "set it in an Operator policy"
        }
        Authority::ProjectFileAlone => {
            "set it in the project file, which `connect()` and the CLI read before they connect"
        }
        Authority::Fixed => "it keeps its built-in value, which no layer changes",
        _ => "set it in configuration or an Operator policy, which alone set it",
    })
}

fn requested_proxy_provider(run: &BrowserRun, own: &Values) -> Option<String> {
    if let Some(value) = own.get(PROXY_PROVIDER.name) {
        return value.as_str().map(str::to_owned);
    }
    run.identity
        .settings()
        .and_then(|settings| settings.resolved().get::<Option<&str>>(&PROXY_PROVIDER))
        .map(str::to_owned)
}

/// The proxy a Session of `run` opens with: the one its own settings `own`
/// name, beneath the Run's, within the Run's locks and each key's
/// authority, or the Run's. Its tasks are `tasks`', the Session's owner's.
async fn open_proxy(
    (run, tasks): (&Arc<BrowserRun>, &TaskStarter),
    own: &Values,
    context: &CallContext,
    position: u32,
    proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
    sticky_session: Option<&str>,
) -> Result<Option<Arc<SessionProxy>>, CallError> {
    let Some(settings) = run.identity.settings() else {
        return match own.keys().next() {
            Some(key) => Err(settings_error(
                &SettingsError::NotApplicable {
                    key: key.to_owned(),
                    layer: SettingsLayer::Run,
                    fix: "start the Run with its settings".to_owned(),
                },
                context,
            )),
            None => Ok(None),
        };
    };
    let resolved = if own.is_empty() {
        settings.resolved().clone()
    } else {
        settings
            .resolved()
            .beneath(own)
            .map_err(|error| settings_error(&error, context))?
    };
    // A Proxy provider's price must be in the currency of each currency
    // Limit on `proxy_bytes` that holds the Run (ADR 0101).
    let currencies = if resolved.get::<Option<&str>>(&PROXY_PROVIDER).is_none() {
        Vec::new()
    } else {
        runs::usage(&run.charging, &run.state)
            .await
            .map_err(|error| match error {
                ChargeError::State(error) => unavailable_state(run, &error, context),
                ChargeError::Refused(error) => unavailable(run, &error, context),
            })?
            .limits
            .into_iter()
            .filter(|limit| limit.usage_kind == PROXY_BYTES)
            .filter_map(|limit| limit.currency)
            .collect()
    };
    let session = session_id(run.identity.id(), position);
    let opening = Opening {
        session: &session,
        ordinal: u64::from(position),
        currencies: &currencies,
        proxy_kind,
    };
    Ok(
        SessionProxy::open_with_sticky(&resolved, &proxy_run(run, tasks), &opening, sticky_session)
            .await?
            .map(Arc::new),
    )
}

/// The failure a call answers when the data key of `run` neither seals nor
/// opens a Session's source: the key-encryption key's own refusal, or the
/// Run's state as unavailable.
fn no_source(run: &Arc<BrowserRun>, error: RunKeyError, context: &CallContext) -> CallError {
    match error {
        RunKeyError::Secret(error) => secret_error(&error),
        RunKeyError::State(error) => unavailable_state(run, &error, context),
        error @ RunKeyError::Key(_) => unavailable(run, &error, context),
    }
}

/// Whether a persisted Session row recorded its exact re-importable source at
/// open time (`Recorded`) or predates that metadata (`Legacy`).
#[derive(Default)]
enum RecordedReimport {
    #[default]
    Legacy,
    Recorded(Option<(SessionSource, SettingsLayer)>),
}

/// Persisted lend provenance for a reopened Session: direct lending in this
/// Run (`direct`) kept distinct from inherited `was_lent` carried by a reused
/// Saved identity (`inherited`, ADR 0089; story 8-57).
#[derive(Clone, Copy, Default)]
struct ReopenedLent {
    direct: bool,
    inherited: bool,
}

/// Persisted metadata opened from `page_sessions.source` on `run.resume`
/// (ADRs 0048, 0056, 0092; #4784).
struct ReopenedSource {
    borrowed: Option<BorrowedTarget>,
    profile_directory: Option<RecordedProfileDirectory>,
    machine_binding: Option<String>,
    presented_browser: crate::consent::gpc::PresentedBrowser,
    saved_identity_name: Option<String>,
    saved_access_mode: Option<String>,
    saved_browser_family: Option<String>,
    saved_proxy_binding: Option<goodfetch_protocol::session_export::SavedProxyBinding>,
    identity_narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    source_locale: Option<String>,
    source_timezone_id: Option<String>,
    source_user_agent: Option<String>,
    #[expect(
        clippy::option_option,
        reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
    )]
    own_source: Option<Option<SessionSource>>,
    reimport: RecordedReimport,
    source_domains: Option<Arc<SourceDomains>>,
    is_profile_directory: bool,
    lent: ReopenedLent,
    holds_login: bool,
    accepted_consent: crate::consent_walls::ConsentAcceptedState,
    unconfirmed_recovery: Option<SessionRecoveryReport>,
}

impl Default for ReopenedSource {
    fn default() -> Self {
        Self {
            borrowed: None,
            profile_directory: None,
            machine_binding: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            saved_identity_name: None,
            saved_access_mode: None,
            saved_browser_family: None,
            saved_proxy_binding: None,
            identity_narrowing: None,
            source_locale: None,
            source_timezone_id: None,
            source_user_agent: None,
            own_source: None,
            reimport: RecordedReimport::Legacy,
            source_domains: None,
            is_profile_directory: false,
            lent: ReopenedLent::default(),
            holds_login: false,
            accepted_consent: crate::consent_walls::ConsentAcceptedState::default(),
            unconfirmed_recovery: None,
        }
    }
}

#[derive(serde::Deserialize)]
struct RecordedReimportSource {
    source: SessionSource,
    layer: SettingsLayer,
}

#[derive(serde::Deserialize)]
struct RecordedSourceDomains {
    source_kind: String,
    #[serde(default)]
    requires_human_approval: bool,
    #[serde(default)]
    allowed: Vec<String>,
}

#[derive(serde::Deserialize, Default)]
struct RecordedConsentItems {
    #[serde(default)]
    cookies: BTreeSet<(String, String, String)>,
    #[serde(default)]
    storage: BTreeSet<(String, String)>,
}

#[derive(serde::Deserialize, Default)]
struct RecordedBorrowedFields {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    layer: Option<SettingsLayer>,
    #[serde(default)]
    acting_for_model: bool,
    #[serde(default)]
    exclusive: bool,
    #[serde(default)]
    source_kind: Option<String>,
    #[serde(default)]
    running_browser_key: Option<String>,
}

impl RecordedBorrowedFields {
    fn into_target(self) -> Option<BorrowedTarget> {
        let url = self.url?;
        let source_kind = match self.source_kind.as_deref() {
            Some("running_browser") => "running_browser",
            Some("client_browser") => "client_browser",
            _ => "cdp_url",
        };
        Some(BorrowedTarget {
            cdp_url: CdpUrl {
                url,
                headers: self.headers,
                origin: CdpUrlOrigin {
                    layer: self.layer.unwrap_or(SettingsLayer::Run),
                    acting_for_model: self.acting_for_model,
                },
                exclusive: self.exclusive,
            },
            running_browser_key: self.running_browser_key.map(std::path::PathBuf::from),
            source_kind,
        })
    }
}

#[derive(serde::Deserialize, Default)]
struct RecordedSessionFlags {
    #[serde(default)]
    is_profile_directory: bool,
    #[serde(default)]
    was_lent: bool,
    #[serde(default)]
    holds_login: bool,
}

/// The persisted source metadata of the Session at `position` of `run`, opened
/// from the source its run state holds `sealed`.
async fn opened_source(
    sealed: &Sealed,
    position: u32,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<ReopenedSource, CallError> {
    let source = run
        .keys
        .open(&SOURCE, &position.to_string(), sealed)
        .await
        .map_err(|error| no_source(run, error, context))?;
    recorded_source(&source, run, context)
}

#[expect(
    clippy::option_option,
    reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
)]
fn deserialize_optional_session_source<'de, D>(
    deserializer: D,
) -> Result<Option<Option<SessionSource>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

#[derive(serde::Deserialize)]
struct RecordedSourcePayload {
    #[serde(flatten)]
    borrowed: RecordedBorrowedFields,
    #[serde(flatten)]
    flags: RecordedSessionFlags,
    #[serde(default)]
    profile_directory: Option<RecordedProfileDirectory>,
    #[serde(default)]
    machine_binding: Option<String>,
    #[serde(default)]
    presented_browser: Option<String>,
    #[serde(default)]
    saved_identity_name: Option<String>,
    #[serde(default)]
    saved_access_mode: Option<String>,
    #[serde(default)]
    saved_browser_family: Option<String>,
    #[serde(default)]
    saved_was_lent: bool,
    #[serde(default)]
    saved_proxy_binding: Option<goodfetch_protocol::session_export::SavedProxyBinding>,
    #[serde(default)]
    identity_narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    #[serde(default)]
    source_locale: Option<String>,
    #[serde(default)]
    source_timezone_id: Option<String>,
    #[serde(default)]
    source_user_agent: Option<String>,
    #[expect(
        clippy::option_option,
        reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
    )]
    #[serde(default, deserialize_with = "deserialize_optional_session_source")]
    own_source: Option<Option<SessionSource>>,
    #[serde(default)]
    reimport_source_known: bool,
    #[serde(default)]
    reimport_source: Option<RecordedReimportSource>,
    #[serde(default)]
    source_domains: Option<RecordedSourceDomains>,
    #[serde(default)]
    accepted_consent: BTreeMap<String, RecordedConsentItems>,
    #[serde(default)]
    consent_scope_verified_domains: BTreeSet<String>,
    #[serde(default)]
    consent_scope_unconfirmed: BTreeSet<String>,
    #[serde(default)]
    unconfirmed_recovery: Option<SessionRecoveryReport>,
}

/// Decodes `page_sessions.source` metadata opened from run state.
fn recorded_source(
    recorded: &[u8],
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<ReopenedSource, CallError> {
    let recorded: RecordedSourcePayload =
        serde_json::from_slice(recorded).map_err(|error| unavailable(run, &error, context))?;
    let presented_browser = recorded.presented_browser.as_deref().map_or(
        crate::consent::gpc::PresentedBrowser::Chrome,
        crate::consent::gpc::PresentedBrowser::of_browser_family,
    );
    let source_domains = recorded.source_domains.map(|bounds| {
        let kind: &'static str = match bounds.source_kind.as_str() {
            "running_browser" => "running_browser",
            "profile_directory" => "profile_directory",
            "cdp_url" => "cdp_url",
            _ => "session.source",
        };
        Arc::new(SourceDomains::from_snapshot(
            kind,
            bounds.requires_human_approval,
            bounds.allowed,
        ))
    });
    let mut accepted_consent = crate::consent_walls::ConsentAcceptedState::default();
    for (domain, items) in recorded.accepted_consent {
        accepted_consent.record(
            &domain,
            crate::cdp::ConsentAcceptedItems {
                cookies: items.cookies,
                storage: items.storage,
            },
        );
    }
    for domain in recorded.consent_scope_verified_domains {
        accepted_consent.mark_verified(&domain);
    }
    for domain in recorded.consent_scope_unconfirmed {
        accepted_consent.mark_scope_unconfirmed(&domain);
    }
    let reimport = if recorded.reimport_source_known {
        RecordedReimport::Recorded(recorded.reimport_source.map(|r| (r.source, r.layer)))
    } else {
        RecordedReimport::Legacy
    };
    let is_profile_directory =
        recorded.flags.is_profile_directory || recorded.profile_directory.is_some();
    Ok(ReopenedSource {
        borrowed: recorded.borrowed.into_target(),
        profile_directory: recorded.profile_directory,
        machine_binding: recorded.machine_binding,
        presented_browser,
        saved_identity_name: recorded.saved_identity_name,
        saved_access_mode: recorded.saved_access_mode,
        saved_browser_family: recorded.saved_browser_family,
        saved_proxy_binding: recorded.saved_proxy_binding,
        identity_narrowing: recorded.identity_narrowing,
        source_locale: recorded.source_locale,
        source_timezone_id: recorded.source_timezone_id,
        source_user_agent: recorded.source_user_agent,
        own_source: recorded
            .own_source
            .map(|inner| inner.map(|source| source.redacted())),
        reimport,
        source_domains,
        is_profile_directory,
        lent: ReopenedLent {
            direct: recorded.flags.was_lent,
            inherited: recorded.saved_was_lent,
        },
        holds_login: recorded.flags.holds_login,
        accepted_consent,
        unconfirmed_recovery: recorded.unconfirmed_recovery,
    })
}

/// The kept cookies and `localStorage` of the Session at `position` of `run`,
/// opened from its sealed `state` in run state.
async fn opened_state(
    sealed: Option<Sealed>,
    position: u32,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Carried, CallError> {
    let Some(sealed) = sealed else {
        return Ok(Carried::default());
    };
    let bytes = run
        .keys
        .open(&SESSION_STATE, &position.to_string(), &sealed)
        .await
        .map_err(|error| no_source(run, error, context))?;
    Carried::from_bytes(&bytes).map_err(|error| unavailable(run, &error, context))
}

async fn opened_pool_state(
    sealed: &Sealed,
    pool_id: &SessionId,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<PersistedPoolSessionState, CallError> {
    let bytes = run
        .keys
        .open(&POOL_SESSION_STATE, &pool_id.0, sealed)
        .await
        .map_err(|error| no_source(run, error, context))?;
    serde_json::from_slice(&bytes).map_err(|error| unavailable(run, &error, context))
}

/// Deletes `pool_id`'s row from `pool_session_state` via deferred write.
async fn delete_pool_state_row(run: &BrowserRun, pool_id: &SessionId) -> Result<(), RunStateError> {
    let pool_key = pool_id.0.clone();
    run.state
        .write_deferred(move |connection| {
            connection
                .prepare_cached("DELETE FROM pool_session_state WHERE pool_id = ?1")?
                .execute(rusqlite::params![pool_key])
                .map(drop)
        })
        .await
}

/// Deletes `pool_id`'s row from `pool_session_state` only when it currently
/// exists, returning whether a row was deleted and keeping cookieless pool
/// retirement at zero commits before `reach`.
async fn delete_pool_state_row_if_exists(
    run: &Arc<BrowserRun>,
    pool_id: &SessionId,
    context: &CallContext,
) -> Result<bool, CallError> {
    let pool_key = pool_id.0.clone();
    let exists: bool = run
        .state
        .read(move |connection| {
            use rusqlite::OptionalExtension as _;
            connection
                .prepare_cached("SELECT 1 FROM pool_session_state WHERE pool_id = ?1")?
                .query_row(rusqlite::params![pool_key], |_| Ok(()))
                .optional()
                .map(|row| row.is_some())
        })
        .await
        .map_err(|error| unavailable_state(run, &error, context))?;
    if exists {
        delete_pool_state_row(run, pool_id)
            .await
            .map_err(|error| unavailable_state(run, &error, context))?;
    }
    Ok(exists)
}

/// Deletes a pooled Session's `pool_session_state` row if one was persisted,
/// resetting its in-memory `has_persisted_row` flag. Performs zero SQLite
/// commits for cookieless pool Sessions (#1615, #2168).
async fn delete_pool_session_state_if_persisted(open: &Session) -> Result<(), RunStateError> {
    if !open.life.pooled() {
        return Ok(());
    }
    let Some(pool_id) = &open.pool_id else {
        return Ok(());
    };
    let mut saved = open.saved_state.lock().await;
    if !saved.has_persisted_row {
        return Ok(());
    }
    saved.begin_write();
    delete_pool_state_row(&open.run, pool_id).await?;
    saved.has_persisted_row = false;
    saved.confirm_write(Carried::default());
    saved.last_visible_cookies.clear();
    open.pool_has_saved_state
        .store(false, crate::sync::Ordering::Relaxed);
    Ok(())
}

/// What the run state records of a Session as it opens: its position,
/// whether it is the default Session, and the seed its Identity profile is
/// drawn from.
#[derive(Clone, Copy, Debug)]
struct SessionRow {
    position: u32,
    is_default: bool,
    seed: IdentitySeed,
}

impl SessionRow {
    /// A Session a client opens, at `position`.
    const fn opened(position: u32, seed: IdentitySeed) -> Self {
        Self {
            position,
            is_default: false,
            seed,
        }
    }

    /// The Run's default Session, at `position`.
    const fn the_default(position: u32, seed: IdentitySeed) -> Self {
        Self {
            position,
            is_default: true,
            seed,
        }
    }
}

/// A Session as the run state records it: its position, whether it is the
/// default Session, whether it closed, its own settings, its identity seed,
/// for one on a Borrowed browser its sealed source, and for a fresh Session
/// its sealed cookies and `localStorage`.
struct RecordedSession {
    position: u32,
    is_default: bool,
    closed: bool,
    settings: String,
    seed: IdentitySeed,
    source: Option<Sealed>,
    state: Option<Sealed>,
}

/// Everything the page crate restores from `run`'s SQLite run file on reach,
/// read in one transaction: Run/client Sessions and sealed crawl pool Session
/// cookie/storage states.
struct RecordedRun {
    sessions: Vec<RecordedSession>,
    pooled_states: BTreeMap<SessionId, Sealed>,
}

/// The Sessions and crawl pool states the run state of `run` records, read in
/// one transaction.
///
/// # Errors
///
/// `unavailable` when the run state cannot be read.
async fn recorded_sessions(
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<RecordedRun, CallError> {
    run.state
        .read(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT position, is_default, closed, settings, identity_seed, source, state FROM page_sessions ORDER BY position",
            )?;
            let sessions = statement
                .query_map([], |row| {
                    Ok(RecordedSession {
                        position: row.get(0)?,
                        is_default: row.get(1)?,
                        closed: row.get(2)?,
                        settings: row.get(3)?,
                        seed: IdentitySeed(u64::from_le_bytes(row.get::<_, i64>(4)?.to_le_bytes())),
                        source: row.get(5)?,
                        state: row.get(6)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut pool_stmt =
                connection.prepare_cached("SELECT pool_id, state FROM pool_session_state")?;
            let mut pooled_states = BTreeMap::new();
            for row in pool_stmt.query_map([], |row| {
                Ok((SessionId(row.get::<_, String>(0)?), row.get::<_, Sealed>(1)?))
            })? {
                let (pool_id, state) = row?;
                pooled_states.insert(pool_id, state);
            }
            Ok(RecordedRun {
                sessions,
                pooled_states,
            })
        })
        .await
        .map_err(|error| unavailable_state(run, &error, context))
}

/// The own settings `recorded`, as the run state of `run` holds them, of a
/// Session reopened from it.
fn recorded_settings(
    recorded: &str,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let nested: Map<String, Value> =
        serde_json::from_str(recorded).map_err(|error| unavailable(run, &error, context))?;
    Values::read(SettingsLayer::Run, &nested, context.identity().product)
        .map(|values| values.from_origin(RunOrigin::Settings))
        .map_err(|error| unavailable(run, &error, context))
}

/// Registrable domains where Audit recorded `consent_wall_accepted` for a
/// Run, scoped per `SessionId` when entries carry `"session_id"` and falling
/// back to Run-wide only for legacy entries without `"session_id"` (#4785).
#[derive(Default)]
struct AuditConsentDomains {
    by_session: BTreeMap<SessionId, BTreeSet<String>>,
    run_wide_legacy: BTreeSet<String>,
}

impl AuditConsentDomains {
    fn for_session(&self, session_id: &SessionId) -> BTreeSet<String> {
        let mut domains = self.run_wide_legacy.clone();
        if let Some(scoped) = self.by_session.get(session_id) {
            domains.extend(scoped.iter().cloned());
        }
        domains
    }
}

/// Reads registrable domains where the Audit log recorded
/// `consent_wall_accepted` for `run`, once per `run.resume`, so reopening a
/// Session whose `page_sessions.source` lost consent-scope evidence marks
/// those domains unconfirmed without poisoning unrelated Sessions (#4785).
async fn accepted_consent_domains_from_audit(
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> AuditConsentDomains {
    let audit = context.engine().audit().clone();
    let run_id = run.identity.id().clone();
    let Ok(entries) = run.identity.owner().blocking(move || audit.export()).await else {
        return AuditConsentDomains::default();
    };
    let mut domains = AuditConsentDomains::default();
    for exported in entries {
        let entry = &exported.entry;
        if entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
            && entry.run_id.as_ref() == Some(&run_id)
            && let Some(domain) = entry.details.get("domain").and_then(Value::as_str)
        {
            let domain = domain.to_ascii_lowercase();
            if let Some(sid) = entry.details.get("session_id").and_then(Value::as_str) {
                domains
                    .by_session
                    .entry(SessionId(sid.to_owned()))
                    .or_default()
                    .insert(domain);
            } else {
                domains.run_wide_legacy.insert(domain);
            }
        }
    }
    domains
}

/// The open Session at `position` that the run state of `run` records,
/// reopened on `pool` with its own `settings` and the Identity profile its
/// `seed` draws, on the Borrowed browser its sealed `source` names if it
/// has one, or with its sealed `state` (cookies and `localStorage`) carried
/// into its next browser context, under an owner of its own, a child of the
/// Run's. A proxy or signing key it cannot reopen is kept as its
/// `reopen_failed`, which each page it is asked for raises.
struct ReopenDeps<'a> {
    run: &'a Arc<BrowserRun>,
    pool: &'a Pool,
    human_cell: &'a OnceCell<human_input::Plan>,
    evicting_spares: &'a EvictingSpares,
    approvals: &'a Approvals,
    pins: &'a [PinnedArtifact],
}

#[expect(
    clippy::too_many_lines,
    reason = "reopens a recorded Session across source, state import, egress, identity, and pool seating"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "reopening carries each persisted row field plus the Run's audit consent domains"
)]
async fn reopened_session(
    deps: ReopenDeps<'_>,
    position: u32,
    seed: IdentitySeed,
    settings: Values,
    source: Option<Sealed>,
    state: Option<Sealed>,
    audit_consent_domains: &AuditConsentDomains,
    context: &CallContext,
) -> Result<Session, CallError> {
    let ReopenDeps {
        run,
        pool,
        human_cell,
        evicting_spares,
        approvals,
        pins,
    } = deps;
    let session = session_id(run.identity.id(), position);
    let mut reopened_source = match source {
        Some(sealed) => opened_source(&sealed, position, run, context).await?,
        // SQL NULL records no source. Only an older sealed payload without
        // `reimport_source_known` may consult the Run default (ADR 0092).
        None => ReopenedSource {
            reimport: RecordedReimport::Recorded(None),
            ..ReopenedSource::default()
        },
    };
    for domain in audit_consent_domains.for_session(&session) {
        if !reopened_source.accepted_consent.is_verified(&domain) {
            reopened_source
                .accepted_consent
                .mark_scope_unconfirmed(&domain);
        }
    }
    let borrowed = reopened_source.borrowed;
    let carried = if borrowed.is_some() || reopened_source.is_profile_directory {
        Carried::default()
    } else {
        opened_state(state, position, run, context).await?
    };
    let owner = run.identity.owner().child();
    let strict_http = run.identity.is_strict_http();
    let reopened_named = if let Some(rec) = &reopened_source.profile_directory {
        Some(NamedSource {
            source: SessionSource::ProfileDirectory {
                path: rec.path.clone(),
                browser: rec.browser,
                chromium_profile: rec.chromium_profile.clone(),
                domains: reopened_source
                    .source_domains
                    .as_deref()
                    .map(|bounds| bounds.snapshot().2)
                    .unwrap_or_default(),
            },
            layer: rec.layer.unwrap_or(SettingsLayer::Run),
            acting_for_model: false,
        })
    } else if let RecordedReimport::Recorded(Some((source, layer))) = &reopened_source.reimport {
        Some(NamedSource {
            source: source.clone(),
            layer: *layer,
            acting_for_model: false,
        })
    } else {
        None
    };
    let browser_family = reopened_source.saved_browser_family.as_deref().map_or_else(
        || {
            browser_family_for_presented(
                reopened_source.presented_browser,
                BrowserFamily::of(reopened_named.as_ref().map(|named| &named.source)),
            )
        },
        browser_family_from_name,
    );
    let (reopened, reopen_failed) = if strict_http {
        (
            ReopenedIdentity::default(),
            Some(strict_http_browser_required("session.reopen")),
        )
    } else {
        match reopened_identity(
            ReopenedIdentityParams {
                run,
                human_cell,
                settings: &settings,
                borrowed: borrowed.is_some(),
                named: reopened_named.as_ref(),
                seed,
                saved_narrowing: reopened_source.identity_narrowing.as_ref(),
                saved_identity_name: reopened_source.saved_identity_name.as_deref(),
                saved_access_mode: reopened_source.saved_access_mode.as_deref(),
            },
            context,
        )
        .await
        {
            Ok(identity) => (identity, None),
            Err(error) => (ReopenedIdentity::default(), Some(error)),
        }
    };
    let (proxy, relay, reopen_failed) = if strict_http || reopen_failed.is_some() {
        (None, None, reopen_failed)
    } else {
        reopened_egress(
            ReopenedEgressParams {
                run,
                tasks: &owner,
                settings: &settings,
                pool,
                borrowed_source: borrowed.as_ref().map(|target| target.source_kind),
                position,
                saved_identity_name: reopened_source.saved_identity_name.as_deref(),
                saved_proxy_binding: reopened_source.saved_proxy_binding.as_ref(),
            },
            context,
        )
        .await
    };
    let (reopened_profile, reopen_failed) = if !strict_http && reopened_source.is_profile_directory
    {
        if let Some(rec) = &reopened_source.profile_directory {
            let path = rec.path.clone();
            let browser = rec.browser;
            let chromium_profile = rec.chromium_profile.clone();
            let layer = rec.layer.unwrap_or(SettingsLayer::Run);
            let roots = run.engine.browser_roots();
            let browser_major = crate::cdp::import::profile_browser_major(
                pins,
                browser,
                Arc::clone(&roots),
                run.identity.owner(),
                &run.identity.clock(),
            )
            .await;
            match run
                .identity
                .owner()
                .blocking(move || {
                    crate::profile_directory::inspect(
                        &roots,
                        std::path::Path::new(&path),
                        browser,
                        chromium_profile.as_deref(),
                        browser_major,
                        layer,
                    )
                })
                .await
            {
                Ok(profile) => (Some(profile), reopen_failed),
                Err(error) => (None, reopen_failed.or(Some(error))),
            }
        } else {
            let missing = CallError::new(
                &CAPABILITY_UNAVAILABLE,
                "This `profile_directory` Session cannot reopen because its persisted run state does not record the Profile directory descriptor; open a new Session instead.",
                &CapabilityUnavailableDetails {
                    key: SESSION_SOURCE.name.to_owned(),
                    layer: SettingsLayer::Run,
                    kind: "profile_directory".to_owned(),
                    fix: "open a new Session with `session.source` set to the `profile_directory`"
                        .to_owned(),
                },
            );
            (None, reopen_failed.or(Some(missing)))
        }
    } else {
        (None, reopen_failed)
    };
    let (page_check, reopen_failed) = match Declared::of(&run.identity, &settings) {
        Ok(check) => (check.map(Arc::new), reopen_failed),
        Err(error) => (None, reopen_failed.or(Some(error))),
    };
    let (proxy, relay) = if reopen_failed.is_some() {
        owner.stop().await;
        (None, None)
    } else {
        (proxy, relay)
    };
    let ReopenedIdentity {
        signing,
        fingerprint,
        human_input,
        mut emulation,
        access_mode,
        identity_narrowing,
    } = reopened;
    let identified = access_mode == crate::access_mode::AccessMode::Identified;
    if emulation.locale.is_none() {
        emulation.locale = reopened_source.source_locale.clone();
    }
    if emulation.timezone_id.is_none() {
        emulation.timezone_id = reopened_source.source_timezone_id.clone();
    }
    if let Some(profile) = &reopened_profile
        && emulation.locale.is_none()
    {
        emulation.locale = profile.locale.clone();
    }
    let gpc = GpcPlan::of_presented(
        &settings,
        run.identity.settings().map(RunSettings::resolved),
        reopened_source.presented_browser,
        borrowed.is_some(),
    );
    let summary = carried.summary();
    let saved_state = Arc::new(Mutex::new(SavedState::seeded(carried.clone())));
    let unconfirmed_recovery = if let Some(report) = reopened_source.unconfirmed_recovery {
        Some(report)
    } else if reopened_source.accepted_consent.has_unconfirmed_scope() {
        let report = SessionRecoveryReport {
            session_id: session.clone(),
            recovery_confirmed: false,
            stage: SessionPersistenceStage::ConsentScope,
            operation: "run.resume".to_owned(),
            input_dispatched: false,
            last_durable: summary.clone(),
            latest_observation: summary,
            saved_identity_retained: reopened_source.saved_identity_name.clone(),
        };
        trace::provenance_with(&run.trace, || provenance_entry(&report)).await;
        let persisted_report = report.clone();
        if let Err(error) = run
            .state
            .write(move |connection| upsert_recovery_report(connection, &persisted_report))
            .await
        {
            tracing::warn!(
                run_id = %run.identity.id(),
                session_id = %session.0,
                %error,
                "reopened Session recovery report could not be persisted to run state"
            );
        }
        Some(report)
    } else {
        None
    };
    let http_credentials = http_credentials_of(run, &settings);
    let effective_locale = emulation.locale.clone();
    let effective_timezone = emulation
        .timezone_id
        .clone()
        .or_else(|| Some(context.engine().host_zone().to_owned()));
    let effective_user_agent = fingerprint
        .as_ref()
        .and_then(FingerprintPlan::user_agent)
        .map(str::to_owned)
        .or_else(|| reopened_source.source_user_agent.clone());
    let interception = Arc::new(session_interception(SessionInterceptionParams {
        session: &session,
        run,
        borrowed: borrowed.as_ref(),
        relayed: relay.is_some(),
        signing,
        send_gpc_header: gpc.header_only(),
        identified,
        own_settings: settings.clone(),
        source_domains: reopened_source.source_domains.clone(),
        saved_identity_name: reopened_source.saved_identity_name.as_deref(),
        approvals: Some((approvals, context)),
        proxy: proxy.as_deref(),
        fingerprint: fingerprint.as_ref(),
        emulation: &emulation,
    }));
    let seat_placement = placement(
        run,
        &settings,
        fingerprint.as_ref(),
        gpc,
        reopened_profile.as_ref(),
    );
    let window = seat_placement.window;
    let (seat, attributes) = match &borrowed {
        Some(target) => (
            match &target.running_browser_key {
                Some(data_dir) => Seat::running_browser(
                    pool,
                    data_dir.clone(),
                    target.cdp_url.clone(),
                    egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                    TaskStarter::clone(&owner),
                ),
                None => Seat::borrowed(
                    pool,
                    target.cdp_url.clone(),
                    egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                    TaskStarter::clone(&owner),
                ),
            },
            BORROWED,
        ),
        None => (
            if reopened_source.is_profile_directory {
                Seat::new(
                    pool,
                    seat_placement,
                    egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                    emulation,
                    TaskStarter::clone(&owner),
                )
            } else {
                Seat::with_carried(
                    pool,
                    seat_placement,
                    egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                    emulation,
                    carried,
                    TaskStarter::clone(&owner),
                )
            },
            if reopened_source.is_profile_directory {
                IN_PLACE_PROFILE
            } else {
                FRESH
            },
        ),
    };
    let reimport_source = match reopened_source.reimport {
        RecordedReimport::Recorded(source) => source,
        RecordedReimport::Legacy if matches!(reopened_source.own_source, Some(None)) => None,
        RecordedReimport::Legacy => reopened_source
            .saved_identity_name
            .clone()
            .map(|name| (SessionSource::SavedIdentity { name }, SettingsLayer::Run))
            .or_else(|| {
                named_source(run, None, None, context)
                    .and_then(|named| reimportable_source(&named.source, named.layer))
            }),
    };
    let recorded_source_base = RecordedSourceBase {
        borrowed: borrowed.clone(),
        profile_directory: reopened_source.profile_directory,
        saved_identity_name: reopened_source.saved_identity_name,
        saved_access_mode: reopened_source.saved_access_mode,
        saved_browser_family: reopened_source.saved_browser_family,
        saved_was_lent: reopened_source.lent.inherited,
        saved_proxy_binding: reopened_source.saved_proxy_binding,
        identity_narrowing: reopened_source.identity_narrowing,
        presented_browser: reopened_source.presented_browser,
        source_locale: reopened_source.source_locale,
        source_timezone_id: reopened_source.source_timezone_id,
        source_user_agent: reopened_source.source_user_agent,
    };
    let was_lent = std::sync::OnceLock::new();
    if reopened_source.lent.direct {
        let _ = was_lent.set(());
    }
    let pages = HeldPages::owned(owner.state_owner());
    if reopened_source.holds_login {
        pages.mark_login_held();
    }
    warn_gpc(run, &session, gpc).await;
    Ok(Session {
        pages,
        spares: spare_store::SessionSpares::owned(owner.state_owner()),
        hop_pages: hop::SessionHopPages::owned(owner.state_owner()),
        evicting_spares: evicting_spares.clone(),
        owner,
        run: Arc::clone(run),
        position,
        seat,
        settings,
        page_check,
        own_source: reopened_source.own_source,
        life: SessionLife::new(session, attributes, SessionState::Open),
        proxy,
        egress_marked: OnceCell::new(),
        relay,
        http_credentials,
        reopen_failed: once_lock_opt(reopen_failed),
        held_frames: borrowed.as_ref().map(|_| HeldFrames::default()),
        injections: Injections::default(),
        fingerprint,
        human_input,
        hiding: Arc::default(),
        trace_capture: crate::cdp::TraceCaptureStage::for_run(&run.trace),
        interception,
        page_listeners: session_pages::PageListeners::default(),
        run_index: context.engine().run_index().clone(),
        is_profile_directory: reopened_source.is_profile_directory,
        borrowed_source: borrowed.as_ref().map(|target| target.source_kind),
        borrowed_browser_key: crate::sync::Mutex::new(None),
        borrowed_browser_verified: std::sync::OnceLock::new(),
        borrowed_claim_lock: crate::sync::AsyncMutex::new(()),
        browser_family,
        access_mode,
        identity_seed: seed,
        effective_user_agent,
        effective_locale,
        effective_timezone,
        machine_binding: reopened_source.machine_binding,
        was_lent,
        saved_was_lent: reopened_source.lent.inherited,
        identity_narrowing,
        pool_id: None,
        pool_identity: None,
        pool_has_saved_state: crate::sync::AtomicBool::new(false),
        close_lend: crate::sync::Mutex::new(None),
        external_driver: tokio::sync::OnceCell::new(),
        accepted_consent: Arc::new(Mutex::new(reopened_source.accepted_consent)),
        window,
        reimport_source,
        recorded_source_base,
        saved_state,
        lend_teardown: LendTeardownGate::new(),
        lend_quarantine: Arc::new(crate::sync::Mutex::new(None)),
        defer_state_writes: is_sync_off(run),
        unconfirmed_recovery: Arc::new(crate::sync::Mutex::new(unconfirmed_recovery)),
        live_view_control: Arc::default(),
    })
}

/// Checks a Session's own source against ADR 0056's `session.source` rules
/// (including Daemon-with-accounts, Operator policy `session.allowed_sources`,
/// and Browser host rules) while also rechecking any inherited Run source.
fn checked_new_source(
    run: &Arc<BrowserRun>,
    params: &mut NewSessionParams,
    context: &CallContext,
) -> Result<Option<NamedSource>, CallError> {
    let own = params.source.take();
    let named = named_source(run, own, None, context);
    if let Some(named) = &named {
        let acting_for_model_or_recipe = named.acting_for_model || run.identity.is_recipe_run();
        if let Some(settings) = run.identity.settings() {
            let policy = session_source_policy(
                settings.resolved(),
                context,
                acting_for_model_or_recipe,
                false,
            );
            check_session_source_policy(&named.source, named.layer, &policy)
                .map_err(|error| settings_error(&error, context))?;
        } else {
            let policy = SessionSourcePolicy {
                daemon_with_accounts: context.serves_accounts()
                    || context.engine().in_group()
                    || (!context.is_daemon() && context.exposed()),
                allowed_sources: None,
                browser_host_served: false,
                require_cdp_url_domains: acting_for_model_or_recipe,
            };
            check_session_source_policy(&named.source, named.layer, &policy)
                .map_err(|error| settings_error(&error, context))?;
        }
    }
    Ok(named)
}

/// The Session source a Session of `run` opens from: `own`, the call's own
/// `source` when it gave one (`null` for a fresh Session), else the Run's
/// `session.source`; with who gave it: the layer, and whether a Client
/// acting for a model gave it or makes the call that opens it (O8 of the
/// deep review). None for a fresh Session.
#[expect(
    clippy::option_option,
    reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
)]
fn named_source(
    run: &Arc<BrowserRun>,
    own: Option<Option<SessionSource>>,
    source_origin: Option<crate::page_value::PooledSourceOrigin>,
    context: &CallContext,
) -> Option<NamedSource> {
    let opener_for_model = context.acts_for_model();
    match own {
        Some(own) => {
            let (layer, for_model) = source_origin.map_or((SettingsLayer::Run, false), |origin| {
                (origin.layer, origin.for_model)
            });
            own.map(|source| NamedSource {
                source,
                layer,
                acting_for_model: for_model || opener_for_model,
            })
        }
        None => run
            .identity
            .settings()
            .and_then(|settings| settings.resolved().effective(&SESSION_SOURCE))
            .and_then(|effective| {
                serde_json::from_value::<SessionSource>(effective.value.clone())
                    .ok()
                    .map(|source| NamedSource {
                        source,
                        layer: effective.layer,
                        acting_for_model: effective.for_model || opener_for_model,
                    })
            }),
    }
}

/// A Session source, with the layer that named it and whether a Client
/// acting for a model gave it or opens the Session.
struct NamedSource {
    source: SessionSource,
    layer: SettingsLayer,
    acting_for_model: bool,
}

/// The Access mode a Session of the Run `identity` names opens in, as its
/// `own` settings, over the Run's, ask for from the source `named` (ADR
/// 0021): the [`access_mode`](crate::access_mode) module's refusal when it
/// does not open or asks for an effect this engine does not build yet
/// (ADR 0083). Its `stealth` identity is drawn, and checked against its
/// browser family's population, by [`fingerprint_of`].
fn access_mode_opens(
    own: &Values,
    identity: &RunIdentity,
    named: Option<&NamedSource>,
    context: &CallContext,
) -> Result<SessionIdentityPlan, CallError> {
    let source = named.map(|named| &named.source);
    let settings = SessionSettings::new(own, identity.settings().map(RunSettings::resolved));
    access_mode::resolve(&settings, source, BrowserFamily::of(source))
        .and_then(|plan| plan.built(&settings))
        .map_err(|refusal| refusal.call_error(context))
}

/// The Access mode and device emulation plans a Session of the Run
/// `identity` opens with, from `own` over the Run's settings and `named`
/// (ADR 0083; spec #578, ticket #3289).
fn session_plans(
    own: &Values,
    identity: &RunIdentity,
    named: Option<&NamedSource>,
    context: &CallContext,
) -> Result<(SessionIdentityPlan, SessionEmulation), CallError> {
    let access = access_mode_opens(own, identity, named, context)?;
    let emulation = emulation_opens(own, identity, named, context)?;
    Ok((access, emulation))
}

/// The device emulation and network throttling a Session of the Run
/// `identity` opens with, from `own` over the Run's settings and `named`
/// (ADR 0083; spec #578, ticket #3289).
fn emulation_opens(
    own: &Values,
    identity: &RunIdentity,
    named: Option<&NamedSource>,
    context: &CallContext,
) -> Result<SessionEmulation, CallError> {
    let source = named.map(|named| &named.source);
    let source_layer = named.map(|named| named.layer);
    let family = BrowserFamily::of(source);
    let settings = SessionSettings::new(own, identity.settings().map(RunSettings::resolved));
    emulation::resolve(&settings, source, source_layer, family)
        .map_err(|refusal| refusal.call_error(context))
}

fn browser_family_from_name(name: &str) -> BrowserFamily {
    match name {
        "firefox" => BrowserFamily::Firefox,
        "webkit" => BrowserFamily::WebKit,
        _ => BrowserFamily::Chromium,
    }
}

fn browser_family_for_presented(
    presented: crate::consent::gpc::PresentedBrowser,
    fallback: BrowserFamily,
) -> BrowserFamily {
    match presented {
        crate::consent::gpc::PresentedBrowser::Firefox => BrowserFamily::Firefox,
        crate::consent::gpc::PresentedBrowser::Safari => BrowserFamily::WebKit,
        crate::consent::gpc::PresentedBrowser::Chrome
        | crate::consent::gpc::PresentedBrowser::Edge
        | crate::consent::gpc::PresentedBrowser::Brave => fallback,
    }
}

fn browser_family_for_resolved(
    resolved: &ResolvedSource,
    fallback: BrowserFamily,
) -> BrowserFamily {
    if let Some(saved) = resolved.opened.saved_identity() {
        return browser_family_from_name(&saved.browser_family);
    }
    browser_family_for_presented(resolved.presented_browser, fallback)
}

/// The Fingerprint method a Session of `run`, opening as `plan` says with
/// its `own` settings, masks its pages with, if it does: with the Identity
/// profile `seed` draws from its narrowing of its browser family's
/// population on the machine's operating system (#913), none when it
/// generates none. The population is read on one of the Run's blocking
/// threads.
///
/// # Errors
///
/// `identity_outside_population` naming the `stealth.identity.*` key, in
/// the layer that set it, whose values the population draws no browser
/// from.
async fn fingerprint_of(
    run: &Arc<BrowserRun>,
    own: &Values,
    plan: &SessionIdentityPlan,
    seed: IdentitySeed,
    saved_narrowing: Option<&goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    context: &CallContext,
) -> Result<Option<FingerprintPlan>, CallError> {
    let identity = match plan.narrowing() {
        Some(narrowing) => {
            let saved = saved_narrowing.cloned();
            let regenerate_saved = saved.is_some()
                && plan
                    .profile
                    .as_ref()
                    .is_some_and(|profile| profile.generated_identity);
            let family = plan
                .profile
                .as_ref()
                .map_or(goodfetch_identity_profile::EngineFamily::Chromium, |p| {
                    p.family
                });
            run.identity
                .owner()
                .blocking(move || match (regenerate_saved, saved) {
                    (true, Some(saved)) => {
                        crate::identity_binding::regenerate_from_saved(seed, family, &saved)
                            .map(Some)
                    }
                    _ => narrowing.identity(seed),
                })
                .await
                .map_err(|error| {
                    let settings = SessionSettings::new(
                        own,
                        run.identity.settings().map(RunSettings::resolved),
                    );
                    Refusal::outside_population(&settings, &error).call_error(context)
                })?
        }
        None => None,
    };
    Ok(FingerprintPlan::of(plan, identity))
}

/// Builds a [`RequestSigner`] for `run` from `plan`, resolving its Secret
/// reference once for the Session (so a rotated key is the next Session's),
/// validating its Ed25519 JWK and `identified.signature_agent`, and drawing
/// nonces from the Run's `Entropy` (ADR 0045; issues 1551 and 2497).
///
/// # Errors
///
/// The Secret provider's own error when the reference cannot be resolved, and
/// `setting_invalid` naming the setting (never its value) when the key or
/// agent cannot sign.
///
/// # Cancel safety
///
/// Dropping the future stops resolving the secret and leaves no Session state
/// mutated.
pub async fn open_signing_plan(
    run: &Arc<BrowserRun>,
    plan: &SigningPlan,
    context: &CallContext,
) -> Result<Arc<RequestSigner>, CallError> {
    let purpose = Purpose {
        placeholder: IDENTIFIED_SIGNING_KEY.name,
        domain: None,
        domains: &[],
        layer: Some(plan.layer),
        run_id: Some(run.identity.id()),
    };
    let key = run
        .keys
        .secrets()
        .resolve(&plan.key, &purpose)
        .await
        .map_err(|error| secret_error(&error))?;
    let signer = RequestSigner::new(&key, &plan.agent, plan.profile, run.entropy.fork().await)
        .map_err(|error| {
            let setting = match error {
                KeyError::BadAgent => &IDENTIFIED_SIGNATURE_AGENT,
                KeyError::NotJwk
                | KeyError::NotEd25519
                | KeyError::BadPrivateKey
                | KeyError::MismatchedPublicKey => &IDENTIFIED_SIGNING_KEY,
            };
            settings_error(
                &SettingsError::Invalid {
                    key: setting.name.to_owned(),
                    layer: Some(plan.layer),
                    reason: error.to_string(),
                },
                context,
            )
        })?;
    Ok(Arc::new(signer))
}

async fn open_signing(
    run: &Arc<BrowserRun>,
    plan: Option<&SigningPlan>,
    context: &CallContext,
) -> Result<Option<Arc<RequestSigner>>, CallError> {
    let Some(plan) = plan else {
        return Ok(None);
    };
    open_signing_plan(run, plan, context).await.map(Some)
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

fn reimportable_source(
    source: &SessionSource,
    layer: SettingsLayer,
) -> Option<(SessionSource, SettingsLayer)> {
    match source {
        SessionSource::StateFile { .. }
        | SessionSource::CookieHeader { .. }
        | SessionSource::SavedIdentity { .. }
        | SessionSource::InstalledBrowser { .. } => Some((source.clone(), layer)),
        SessionSource::CdpUrl { .. }
        | SessionSource::RunningBrowser { .. }
        | SessionSource::ProfileDirectory { .. } => None,
    }
}

async fn opening_source(
    run: &Arc<BrowserRun>,
    own: &Values,
    named: Option<NamedSource>,
    pins: &[PinnedArtifact],
    approvals: &Approvals,
    context: &CallContext,
) -> Result<ResolvedSource, CallError> {
    let Some(NamedSource {
        source,
        layer,
        acting_for_model,
    }) = named
    else {
        return Ok(ResolvedSource {
            opened: OpenedSource::Fresh,
            source_domains: None,
            login_audit: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            reimport_source: None,
            source_layer: None,
        });
    };
    let is_recipe_run = run.identity.is_recipe_run();
    precheck_source(run, own, &source, layer, acting_for_model).await?;
    let source_domains =
        SourceDomains::for_navigation(&source, acting_for_model || is_recipe_run).map(Arc::new);
    let login_audit = login_audit_for_source(&source, layer);
    let reimport_source = reimportable_source(&source, layer);
    if source_requires_approval(&source, layer, acting_for_model, is_recipe_run) {
        approvals
            .wait_for_approval(ApprovalWait {
                action: approval_action_for_source(&source, run.identity.id()),
                actor: caller_actor_label(context, is_recipe_run),
                run: Some(run),
                engine: context.engine(),
                cancellation: context.child_cancellation(),
            })
            .await?;
    }
    let source_for_gpc = source.clone();
    let opened = open_validated_source(run, source, layer, acting_for_model, pins, context).await?;
    let presented_browser = crate::consent::gpc::PresentedBrowser::of_source_and_saved(
        Some(&source_for_gpc),
        opened
            .saved_identity()
            .map(|saved| saved.browser_family.as_str()),
    );
    Ok(ResolvedSource {
        opened,
        source_domains,
        login_audit,
        presented_browser,
        reimport_source,
        source_layer: Some(layer),
    })
}

/// Reopens a crawl pool Session from its persisted `persisted` cookies,
/// storage, and source identity metadata without re-reading disk-backed
/// run-only imports (`state_file`, `cookie_header`, `installed_browser`) or a
/// deleted `saved_identity`, while keeping `reimport_source`, `source_domains`,
/// `locale`, `timezone_id`, and `machine_binding` intact (ADRs 0006, 0035,
/// 0056, 0092; #1615).
async fn reopening_pool_source(
    run: &Arc<BrowserRun>,
    own: &Values,
    named: Option<NamedSource>,
    persisted: PersistedPoolSessionState,
    context: &CallContext,
) -> Result<ResolvedSource, CallError> {
    let PersistedPoolSessionState { carried, identity } = persisted;
    let Some(NamedSource {
        source,
        layer,
        acting_for_model,
    }) = named
    else {
        return Ok(ResolvedSource {
            opened: OpenedSource::Carried(carried),
            source_domains: None,
            login_audit: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            reimport_source: None,
            source_layer: None,
        });
    };
    let is_recipe_run = run.identity.is_recipe_run();
    precheck_source(run, own, &source, layer, acting_for_model).await?;
    let source_domains =
        SourceDomains::for_navigation(&source, acting_for_model || is_recipe_run).map(Arc::new);
    let reimport_source = reimportable_source(&source, layer);
    let opened = match &source {
        SessionSource::SavedIdentity { name } => match identity {
            Some(PersistedPoolIdentity::SavedIdentity(saved)) if saved.name == *name => {
                OpenedSource::SavedIdentity(Box::new(crate::saved_identity::LoadedForSession {
                    name: saved.name,
                    access_mode: saved.access_mode,
                    browser_family: saved.browser_family,
                    user_agent: saved.user_agent,
                    identity_seed: IdentitySeed(saved.identity_seed),
                    locale: saved.locale,
                    timezone_id: saved.timezone_id,
                    proxy_binding: saved.proxy_binding,
                    narrowing: saved.narrowing,
                    machine_binding: saved.machine_binding,
                    was_lent: saved.was_lent,
                    carried,
                }))
            }
            _ => {
                let mut loaded =
                    crate::saved_identity::load_for_session(name, run.identity.id(), context)
                        .await?;
                loaded.carried = carried;
                OpenedSource::SavedIdentity(Box::new(loaded))
            }
        },
        SessionSource::InstalledBrowser { .. } => match identity {
            Some(PersistedPoolIdentity::Imported {
                locale,
                timezone_id,
                machine_binding,
            }) => OpenedSource::Imported(Box::new(ImportedSession {
                carried,
                locale,
                timezone_id,
                machine_binding,
                warnings: Vec::new(),
            })),
            _ => OpenedSource::Carried(carried),
        },
        SessionSource::StateFile { .. }
        | SessionSource::CookieHeader { .. }
        | SessionSource::CdpUrl { .. }
        | SessionSource::RunningBrowser { .. }
        | SessionSource::ProfileDirectory { .. } => OpenedSource::Carried(carried),
    };
    let presented_browser = crate::consent::gpc::PresentedBrowser::of_source_and_saved(
        Some(&source),
        opened
            .saved_identity()
            .map(|saved| saved.browser_family.as_str()),
    );
    Ok(ResolvedSource {
        opened,
        source_domains,
        login_audit: None,
        presented_browser,
        reimport_source,
        source_layer: Some(layer),
    })
}

async fn precheck_source(
    run: &Arc<BrowserRun>,
    own: &Values,
    source: &SessionSource,
    layer: SettingsLayer,
    acting_for_model: bool,
) -> Result<(), CallError> {
    match source {
        SessionSource::CdpUrl { url, headers, .. } => {
            let cdp_url = CdpUrl {
                url: url.clone(),
                headers: headers.clone().unwrap_or_default(),
                origin: CdpUrlOrigin {
                    layer,
                    acting_for_model,
                },
                exclusive: false,
            };
            let _ = crate::cdp::borrowed::validate_cdp_url(run, &cdp_url).await?;
            no_certificate_exception_on(run, own, Source::Borrowed, source.kind())?;
            Ok(())
        }
        SessionSource::RunningBrowser { browser, .. } => {
            crate::cdp::running_browser::check_browser_supported(*browser)?;
            no_certificate_exception_on(run, own, Source::Borrowed, source.kind())?;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn login_audit_for_source(source: &SessionSource, layer: SettingsLayer) -> Option<LoginAudit> {
    let domains: Vec<String> = match source {
        SessionSource::CookieHeader { domain, .. } => vec![domain.clone()],
        other => other.domains().to_vec(),
    };
    let kind = match source {
        SessionSource::RunningBrowser { .. } | SessionSource::CdpUrl { .. } => {
            &goodfetch_protocol::page::session::LOGIN_BORROWED
        }
        SessionSource::StateFile { .. }
        | SessionSource::CookieHeader { .. }
        | SessionSource::InstalledBrowser { .. }
        | SessionSource::ProfileDirectory { .. } => {
            &goodfetch_protocol::page::session::LOGIN_IMPORTED
        }
        SessionSource::SavedIdentity { .. } => return None,
    };
    Some(LoginAudit {
        kind,
        source_kind: source.kind(),
        layer,
        domains,
    })
}

async fn open_validated_source(
    run: &Arc<BrowserRun>,
    source: SessionSource,
    layer: SettingsLayer,
    acting_for_model: bool,
    pins: &[PinnedArtifact],
    context: &CallContext,
) -> Result<OpenedSource, CallError> {
    match source {
        SessionSource::SavedIdentity { name } => {
            let loaded =
                crate::saved_identity::load_for_session(&name, run.identity.id(), context).await?;
            Ok(OpenedSource::SavedIdentity(Box::new(loaded)))
        }
        SessionSource::CdpUrl {
            url,
            headers,
            exclusive,
            ..
        } => Ok(open_cdp_url_source(
            run,
            url,
            headers,
            exclusive,
            layer,
            acting_for_model,
        )),
        SessionSource::RunningBrowser { browser, path, .. } => {
            open_running_browser(run, browser, path, layer, acting_for_model).await
        }
        source @ SessionSource::StateFile { .. } => Ok(OpenedSource::Carried(
            import_state_file(run, source, layer, context).await?,
        )),
        SessionSource::CookieHeader { header, domain } => {
            let imported =
                crate::state_import::parse_cookie_header(&header, &domain).map_err(|error| {
                    CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
                })?;
            Ok(OpenedSource::Carried(Carried::from_imported(imported)))
        }
        SessionSource::InstalledBrowser {
            browser,
            chromium_profile,
            domains,
            path,
            executable,
        } => {
            open_installed_browser(
                run,
                crate::cdp::import::ChromiumImportRequest {
                    browser,
                    path: path.map(std::path::PathBuf::from),
                    chromium_profile,
                    executable: executable.map(std::path::PathBuf::from),
                    domains,
                    layer,
                },
                pins,
                context,
            )
            .await
        }
        SessionSource::ProfileDirectory {
            path,
            browser,
            chromium_profile,
            ..
        } => open_profile_directory(run, path, browser, chromium_profile, layer, pins).await,
    }
}

async fn open_profile_directory(
    run: &Arc<BrowserRun>,
    path: String,
    browser: goodfetch_protocol::settings::session_source::BrowserName,
    chromium_profile: Option<String>,
    layer: SettingsLayer,
    pins: &[PinnedArtifact],
) -> Result<OpenedSource, CallError> {
    let roots = run.engine.browser_roots();
    let browser_major = crate::cdp::import::profile_browser_major(
        pins,
        browser,
        Arc::clone(&roots),
        run.identity.owner(),
        &run.identity.clock(),
    )
    .await;
    let profile = run
        .identity
        .owner()
        .blocking(move || {
            crate::profile_directory::inspect(
                &roots,
                std::path::Path::new(&path),
                browser,
                chromium_profile.as_deref(),
                browser_major,
                layer,
            )
        })
        .await?;
    Ok(OpenedSource::ProfileDirectory(profile))
}

fn open_cdp_url_source(
    run: &BrowserRun,
    url: String,
    headers: Option<BTreeMap<String, String>>,
    exclusive: Option<bool>,
    layer: SettingsLayer,
    acting_for_model: bool,
) -> OpenedSource {
    let is_exclusive = cdp_url_is_exclusive(
        layer,
        exclusive,
        acting_for_model,
        run.identity.is_recipe_run(),
    );
    OpenedSource::Borrowed(BorrowedTarget {
        cdp_url: CdpUrl {
            url,
            headers: headers.unwrap_or_default(),
            origin: CdpUrlOrigin {
                layer,
                acting_for_model,
            },
            exclusive: is_exclusive,
        },
        running_browser_key: None,
        source_kind: "cdp_url",
    })
}

/// Whether a `cdp_url` Session source is driven by the engine alone
/// (ADR 0056): operator-configured layers default exclusive, Recipes are
/// always shared, and run/project layers honour `exclusive: true` only for
/// the program's own code (`!acting_for_model && !is_recipe_run`).
fn cdp_url_is_exclusive(
    layer: SettingsLayer,
    exclusive: Option<bool>,
    acting_for_model: bool,
    is_recipe_run: bool,
) -> bool {
    match layer {
        SettingsLayer::OperatorPolicy
        | SettingsLayer::UserConfiguration
        | SettingsLayer::GroupMember => exclusive.unwrap_or(true),
        SettingsLayer::Recipe => false,
        SettingsLayer::ProjectConfiguration | SettingsLayer::Run | SettingsLayer::Default => {
            exclusive.unwrap_or(false) && !acting_for_model && !is_recipe_run
        }
    }
}

async fn open_running_browser(
    run: &Arc<BrowserRun>,
    browser: goodfetch_protocol::settings::session_source::BrowserName,
    path: Option<String>,
    layer: SettingsLayer,
    acting_for_model: bool,
) -> Result<OpenedSource, CallError> {
    let launch_deadline = Deadline::of_resolved(
        run.identity.settings().map(RunSettings::resolved),
        &goodfetch_protocol::settings::TIMEOUT_LAUNCH,
    )
    .duration();
    let discovered = crate::cdp::running_browser::discover(
        crate::cdp::running_browser::RunningBrowserRequest {
            browser,
            path: path.map(std::path::PathBuf::from),
            origin: CdpUrlOrigin {
                layer,
                acting_for_model,
            },
        },
        launch_deadline,
        run.identity.owner().child_token(),
        run.identity.owner(),
        run.engine.browser_roots(),
    )
    .await?;
    Ok(OpenedSource::Borrowed(BorrowedTarget {
        cdp_url: discovered.cdp_url,
        running_browser_key: Some(discovered.data_dir),
        source_kind: "running_browser",
    }))
}

async fn open_installed_browser(
    run: &Arc<BrowserRun>,
    request: crate::cdp::import::ChromiumImportRequest,
    pins: &[PinnedArtifact],
    context: &CallContext,
) -> Result<OpenedSource, CallError> {
    let mut outcome = crate::cdp::import::read_chromium_browser(
        request,
        run.identity.owner(),
        run.identity.metrics().counted_work().clone(),
        context.engine(),
    )
    .await?;
    if let Some(mismatch) = crate::cdp::import::family_mismatch_warning(
        outcome.source_family,
        crate::cdp::import::running_browser_family(pins),
    ) {
        outcome.warnings.push(mismatch);
    }
    let machine_binding =
        context.runs().machine().await.map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        })?;
    Ok(OpenedSource::Imported(Box::new(ImportedSession {
        carried: Carried::from_imported(outcome.state),
        locale: outcome.locale,
        timezone_id: outcome.timezone_id,
        machine_binding,
        warnings: outcome.warnings,
    })))
}

/// Reads a `state_file` on the Run's blocking pool, enforcing the 32 MiB cap
/// without a TOCTOU `metadata().len()` race.
fn read_state_file_blocking(path: &str) -> Result<Vec<u8>, String> {
    goodfetch_engine::hostile_input::read_file_capped_blocking(
        std::path::Path::new(path),
        crate::state_import::MAX_STATE_FILE_BYTES as u64,
    )
}

struct OpenedSeat<'a> {
    run: &'a Arc<BrowserRun>,
    open: &'a Arc<Session>,
    session: &'a SessionId,
    life: &'a SessionLife,
    row: SessionRow,
    settings: &'a Values,
    resolved: &'a ResolvedSource,
    gpc: GpcPlan,
    runtime_already_allowed: bool,
}

struct SessionPlans<'a> {
    identity: &'a SessionIdentityPlan,
    emulation: &'a SessionEmulation,
}

struct HeldSettings<'a> {
    own: &'a Values,
    #[expect(
        clippy::option_option,
        reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
    )]
    own_source: Option<Option<SessionSource>>,
    /// Whether this pool Session's initial `Carried` state was just restored
    /// from `pool_session_state` on resume.
    restored_from_state: bool,
}

struct SavedIdentityInventory {
    domains: BTreeSet<String>,
    domain_expiries: Vec<goodfetch_protocol::page::identity::DomainCookieExpiry>,
    cookie_count: u64,
    origin_count: u64,
}

struct RecordedSettings<'a> {
    settings: &'a Values,
    own_source: Option<&'a Option<SessionSource>>,
}

struct SessionInterceptionParams<'a> {
    session: &'a SessionId,
    run: &'a Arc<BrowserRun>,
    borrowed: Option<&'a BorrowedTarget>,
    relayed: bool,
    signing: Option<Arc<RequestSigner>>,
    send_gpc_header: bool,
    identified: bool,
    own_settings: Values,
    source_domains: Option<Arc<SourceDomains>>,
    saved_identity_name: Option<&'a str>,
    approvals: Option<(&'a Approvals, &'a CallContext)>,
    proxy: Option<&'a SessionProxy>,
    fingerprint: Option<&'a FingerprintPlan>,
    emulation: &'a SessionEmulation,
}

struct RelayOwner<'a> {
    run: &'a Arc<BrowserRun>,
    tasks: &'a TaskStarter,
}

async fn load_state_file_bytes(
    run: &Arc<BrowserRun>,
    path: Option<String>,
    upload: Option<String>,
) -> Result<Vec<u8>, CallError> {
    match (path, upload) {
        (Some(path), None) => run
            .identity
            .owner()
            .blocking(move || read_state_file_blocking(&path))
            .await
            .map_err(|message| CallError::protocol(ProtocolFailure::InvalidParams, message)),
        (None, Some(body)) => {
            if body.len() > crate::state_import::MAX_STATE_FILE_BYTES {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "uploaded `state_file` exceeds maximum size of {} bytes",
                        crate::state_import::MAX_STATE_FILE_BYTES
                    ),
                ));
            }
            Ok(body.into_bytes())
        }
        _ => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`state_file` requires either `path` or `upload`, not both",
        )),
    }
}

/// Reads and imports a `state_file` Session source into [`Carried`] without
/// keeping any copy of the source file on disk (ADR 0056; ticket #735).
async fn import_state_file(
    run: &Arc<BrowserRun>,
    source: SessionSource,
    layer: SettingsLayer,
    context: &CallContext,
) -> Result<Carried, CallError> {
    use goodfetch_engine::audit::Origin;
    use goodfetch_engine::session_bundle::IMPORT_LIMITS;
    use goodfetch_engine::session_transfer::{TransferError, import as import_bundle};
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::secret_reference::SecretReference;
    use goodfetch_protocol::settings::session_source::StateFileFormat;

    let SessionSource::StateFile {
        path,
        upload,
        format,
        key,
        domains,
    } = source
    else {
        unreachable!("invariant: import_state_file called only on SessionSource::StateFile");
    };
    let bytes = load_state_file_bytes(run, path, upload).await?;

    let detected = format.unwrap_or_else(|| crate::state_import::detect_format(&bytes));
    let imported = match detected {
        StateFileFormat::StorageState => {
            crate::state_import::parse_storage_state(&bytes).map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
            })?
        }
        StateFileFormat::CookiesTxt => {
            crate::state_import::parse_cookies_txt(&bytes).map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
            })?
        }
        StateFileFormat::CdpCookies => {
            crate::state_import::parse_cdp_cookies(&bytes).map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
            })?
        }
        StateFileFormat::SessionExport => {
            let Some(key_str) = key else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "a `session_export` state_file requires `key` naming the age identity or passphrase Secret reference",
                ));
            };
            let reference = SecretReference::parse(&key_str).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("state_file `key` is not a valid Secret reference: {error}"),
                )
            })?;
            let origin = Origin {
                actor: Actor::ClientSurface {
                    surface: context.surface(),
                },
                surface: Some(context.surface()),
                layer: Some(layer),
                run_id: Some(run.identity.id().clone()),
            };
            let export = import_bundle(
                bytes,
                &reference,
                IMPORT_LIMITS,
                &origin,
                run.keys.secrets(),
            )
            .await
            .map_err(|error| match error {
                TransferError::Secret(secret) => secret_error(&secret),
                TransferError::Open(open) => open.to_call_error(),
                TransferError::Unrecorded { source, .. } => CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("could not record session_imported in the Audit log: {source}"),
                ),
            })?;
            if let Some(identity) = &export.identity
                && let Some(bound) = identity.machine_binding.as_deref()
            {
                let has_proxy = run.identity.settings().is_some_and(|s| {
                    s.resolved()
                        .get::<Option<&str>>(&goodfetch_protocol::page::proxy::PROXY_SERVER)
                        .is_some()
                        || s.resolved()
                            .get::<Option<&str>>(&goodfetch_protocol::page::proxy::PROXY_PROVIDER)
                            .is_some()
                });
                crate::saved_identity::check_machine_binding(
                    Some(bound),
                    has_proxy,
                    run.identity.id(),
                    context,
                )
                .await?;
            }
            crate::state_import::from_session_export(export)
        }
    };
    let filtered = crate::state_import::filter_domains(imported, domains.as_deref().unwrap_or(&[]));
    Ok(Carried::from_imported(filtered))
}

/// Refuses a proxy under a Borrowed browser: no proxy can be put under a
/// browser that is already running (ADR 0056).
fn no_proxy_under(
    borrowed: Option<&BorrowedTarget>,
    proxy: Option<&SessionProxy>,
) -> Result<(), CallError> {
    let (Some(target), Some(_)) = (borrowed, proxy) else {
        return Ok(());
    };
    Err(CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "A Session on the Borrowed browser at {} takes no `proxy.*`: no proxy can be put under a browser that is already running. Leave the `proxy.*` keys unset for it.",
            target.cdp_url.address()
        ),
        &CapabilityUnavailableDetails {
            key: SESSION_SOURCE.name.to_owned(),
            layer: target.cdp_url.origin.layer,
            kind: target.source_kind.to_owned(),
            fix: "leave the `proxy.*` keys unset".to_owned(),
        },
    ))
}

/// Records in its Run's Provenance, once, how the network of the Session
/// `session` is held: through its egress relay, at the relay's loopback
/// address, which checks the address each connection uses; or, on a
/// Borrowed browser or with no relay, by interception alone, the browser
/// resolving each request's host itself, so an answer that changes after
/// the engine's check (DNS rebinding) reaches the browser (ADR 0056).
///
/// # Cancel safety
///
/// Dropping the future may lose the entry.
async fn mark_egress(open: &Session, session: &SessionId) {
    open.egress_marked
        .get_or_init(|| async {
            let entry = match &open.relay {
                Some(relay) => {
                    let mut entry = json!({
                        "action": EGRESS_RELAY,
                        "session_id": session,
                        "egress": EGRESS_RELAY,
                        "address": relay.endpoint().address.to_string(),
                    });
                    if let Some(local) = relay.local_addresses() {
                        entry["local_addresses"] = json!({
                            "ipv4": local.ipv4.map(|address| address.to_string()),
                            "ipv6": local.ipv6.map(|address| address.to_string()),
                        });
                    }
                    entry
                }
                None => json!({
                    "action": INTERCEPTION_ONLY,
                    "session_id": session,
                    "egress": INTERCEPTION_ONLY,
                    "gap": "dns_rebinding",
                }),
            };
            trace::provenance(&open.run.trace, entry).await;
        })
        .await;
}

/// The proxy and egress relay of the Session at `position` of `run`
/// reopened from run state with its own `settings`, and why it cannot open
/// a page when either does not open, its relay terminating as `pool`'s
/// authority lets it. It keeps the proxy it opened with,
/// so its address never changes under its cookies (SA-22); one on a
/// Borrowed browser, `borrowed`, has neither (ADR 0056). One whose proxy
/// or relay does not open raises why from each page it is asked for. Its
/// relay's tasks are `tasks`', the Session's owner's.
struct ReopenedEgressParams<'a> {
    run: &'a Arc<BrowserRun>,
    tasks: &'a TaskStarter,
    settings: &'a Values,
    pool: &'a Pool,
    borrowed_source: Option<&'a str>,
    position: u32,
    saved_identity_name: Option<&'a str>,
    saved_proxy_binding: Option<&'a goodfetch_protocol::session_export::SavedProxyBinding>,
}

async fn reopened_egress(
    params: ReopenedEgressParams<'_>,
    context: &CallContext,
) -> (
    Option<Arc<SessionProxy>>,
    Option<Arc<EgressRelay>>,
    Option<CallError>,
) {
    let ReopenedEgressParams {
        run,
        tasks,
        settings,
        pool,
        borrowed_source,
        position,
        saved_identity_name,
        saved_proxy_binding,
    } = params;
    if let Some(source_kind) = borrowed_source {
        let failed = no_local_address_on(run, settings, Source::Borrowed)
            .and_then(|()| {
                no_certificate_exception_on(run, settings, Source::Borrowed, source_kind)
            })
            .err();
        return (None, None, failed);
    }
    let requested_provider = requested_proxy_provider(run, settings);
    let reuse_sticky = crate::identity_binding::sticky_session_for_reuse(
        saved_proxy_binding,
        requested_provider.as_deref(),
    );
    let proxy = match open_proxy(
        (run, tasks),
        settings,
        context,
        position,
        None,
        reuse_sticky,
    )
    .await
    {
        Ok(proxy) => proxy,
        Err(error) => return (None, None, Some(error)),
    };
    if let Some(saved_name) = saved_identity_name {
        let actual_proxy = proxy.as_deref().map(SessionProxy::binding);
        if let Err(error) = crate::identity_binding::check_proxy_binding(
            saved_name,
            saved_proxy_binding,
            actual_proxy.as_ref(),
        ) {
            return (proxy, None, Some(error));
        }
    }
    match open_relay(
        RelayOwner { run, tasks },
        settings,
        proxy.as_ref(),
        false,
        pool,
        rotation_ordinal(position),
        context,
    )
    .await
    {
        Ok(relay) => (proxy, relay, None),
        Err(error) => (proxy, None, Some(error)),
    }
}

/// Records egress, Fingerprint method and human-like input choices for an
/// opened Session.
async fn mark_opened_session(run: &BrowserRun, open: &Session, session: &SessionId) {
    mark_egress(open, session).await;
    if let Some(fingerprint) = &open.fingerprint {
        fingerprint.chosen(run, session).await;
    }
    if let Some(human_input) = &open.human_input {
        human_input.chosen(run, session).await;
    }
}

/// The human-like input plan of a `stealth` Session whose
/// `stealth.human_input` is on, loaded once per Run from the Browser cache
/// or falling back to the ghost-cursor port (ADRs 0035, 0140).
async fn human_input_of(
    cell: &OnceCell<human_input::Plan>,
    run: &Arc<BrowserRun>,
    plan: &SessionIdentityPlan,
    context: &CallContext,
) -> Option<human_input::Plan> {
    if !plan
        .profile
        .as_ref()
        .is_some_and(|profile| profile.human_input)
    {
        return None;
    }
    let loaded = cell
        .get_or_init(|| async {
            let pinned_by = PinnedBy {
                product: context.identity().product,
                product_version: context.identity().product_version.clone(),
            };
            human_input::Plan::open(context.engine().home(), &run.identity, &pinned_by).await
        })
        .await;
    Some(loaded.clone())
}

/// The signer, Fingerprint method and human-like input plan of a Session of
/// `run` reopened from run state with its own `settings`, as a Session opens
/// with them: its key resolved again, once for the reopened Session, as
/// [`open_signing`] makes it, and its Identity profile drawn again from
/// its recorded `seed`, the one it opened with. One on a Borrowed browser,
/// when `borrowed`, neither signs nor masks (ADR 0021).
///
/// # Errors
///
/// As [`session_plans`], [`open_signing`] and [`fingerprint_of`] say:
/// the Session then raises it from each page it is asked for.
struct ReopenedIdentity {
    signing: Option<Arc<RequestSigner>>,
    fingerprint: Option<FingerprintPlan>,
    human_input: Option<human_input::Plan>,
    emulation: SessionEmulation,
    access_mode: crate::access_mode::AccessMode,
    identity_narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
}

impl Default for ReopenedIdentity {
    fn default() -> Self {
        Self {
            signing: None,
            fingerprint: None,
            human_input: None,
            emulation: SessionEmulation::default(),
            access_mode: crate::access_mode::AccessMode::Standard,
            identity_narrowing: None,
        }
    }
}

struct ReopenedIdentityParams<'a> {
    run: &'a Arc<BrowserRun>,
    human_cell: &'a OnceCell<human_input::Plan>,
    settings: &'a Values,
    borrowed: bool,
    named: Option<&'a NamedSource>,
    seed: IdentitySeed,
    saved_narrowing: Option<&'a goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    saved_identity_name: Option<&'a str>,
    saved_access_mode: Option<&'a str>,
}

async fn reopened_identity(
    params: ReopenedIdentityParams<'_>,
    context: &CallContext,
) -> Result<ReopenedIdentity, CallError> {
    let ReopenedIdentityParams {
        run,
        human_cell,
        settings,
        borrowed,
        named,
        seed,
        saved_narrowing,
        saved_identity_name,
        saved_access_mode,
    } = params;
    if borrowed {
        return Ok(ReopenedIdentity {
            emulation: SessionEmulation::borrowed(),
            ..ReopenedIdentity::default()
        });
    }
    let (identity, emulation) = session_plans(settings, &run.identity, named, context)?;
    if let (Some(saved_name), Some(saved_mode)) = (saved_identity_name, saved_access_mode) {
        crate::identity_binding::check_access_mode(saved_name, saved_mode, identity.mode)?;
    }
    let signing = open_signing(run, identity.signing.as_ref(), context).await?;
    let fingerprint =
        fingerprint_of(run, settings, &identity, seed, saved_narrowing, context).await?;
    let identity_narrowing =
        crate::identity_binding::effective_narrowing(&identity, saved_narrowing);
    let human_input = human_input_of(human_cell, run, &identity, context).await;
    Ok(ReopenedIdentity {
        signing,
        fingerprint,
        human_input,
        emulation,
        access_mode: identity.mode,
        identity_narrowing,
    })
}

/// Takes a seat in `pool`: a Borrowed seat when `borrowed` names a browser,
/// else a pooled seat under `placement`, `egress`, and `emulation`.
fn open_seat(
    pool: &Pool,
    borrowed: Option<&BorrowedTarget>,
    carried: Option<&Carried>,
    placement: SeatPlacement,
    egress: SessionEgress,
    emulation: SessionEmulation,
    tasks: TaskStarter,
) -> Seat {
    match borrowed {
        Some(target) => match &target.running_browser_key {
            Some(data_dir) => Seat::running_browser(
                pool,
                data_dir.clone(),
                target.cdp_url.clone(),
                egress,
                tasks,
            ),
            None => Seat::borrowed(pool, target.cdp_url.clone(), egress, tasks),
        },
        None => match carried.filter(|carried| !carried.is_empty()) {
            Some(carried) => {
                Seat::with_carried(pool, placement, egress, emulation, carried.clone(), tasks)
            }
            None => Seat::new(pool, placement, egress, emulation, tasks),
        },
    }
}

/// Where a Session of `run` whose pages mask their fingerprint as `fingerprint`
/// says, and whose Global Privacy Control plan is `gpc`, is placed in its
/// Run's browser pool (ADRs 0048 and 0129), and the window its browser shows
/// them in: a `stealth` Session's own, and otherwise the one its
/// `browser.headless` (own over the Run's) asks for. A dedicated GPC,
/// profile, or custom `user_agent` (`#4001`) browser is never shared with
/// another Session.
fn placement(
    run: &BrowserRun,
    own: &Values,
    fingerprint: Option<&FingerprintPlan>,
    gpc: GpcPlan,
    profile: Option<&crate::profile_directory::ProfileDirectory>,
) -> SeatPlacement {
    let mode = if fingerprint.is_some() {
        LaunchMode::Stealth
    } else {
        LaunchMode::Standard
    };
    let window = if let Some(fingerprint) = fingerprint {
        fingerprint.window()
    } else {
        let settings =
            SessionSettings::new(own, run.identity.settings().map(RunSettings::resolved));
        Window::of(value_as(
            &BROWSER_HEADLESS,
            settings.scoped(&BROWSER_HEADLESS).0,
        ))
    };
    let user_agent = fingerprint.and_then(|plan| plan.launch_user_agent().map(str::to_owned));
    let browser_placement = if let Some(profile) = profile {
        BrowserPlacement::OwnProcess {
            gpc: gpc.own_browser_gpc(),
            profile: Some(profile.clone()),
            user_agent,
        }
    } else if gpc.own_browser_gpc() {
        BrowserPlacement::OwnProcess {
            gpc: true,
            profile: None,
            user_agent,
        }
    } else if fingerprint.is_some_and(|plan| plan.placement() == Placement::OwnProcess) {
        BrowserPlacement::OwnProcess {
            gpc: false,
            profile: None,
            user_agent,
        }
    } else {
        BrowserPlacement::Shared
    };
    SeatPlacement {
        placement: browser_placement,
        window,
        mode,
    }
}

/// Resolves `named` into a Borrowed browser URL (if any) and the Session's
/// Global Privacy Control plan (ADR 0048).
async fn opening_source_and_gpc(
    settings: &Values,
    run: &Arc<BrowserRun>,
    named: Option<NamedSource>,
    pins: &[PinnedArtifact],
    approvals: &Approvals,
    context: &CallContext,
) -> Result<(ResolvedSource, GpcPlan), CallError> {
    let resolved = opening_source(run, settings, named, pins, approvals, context).await?;
    let gpc = GpcPlan::of_presented(
        settings,
        run.identity.settings().map(RunSettings::resolved),
        resolved.presented_browser,
        resolved.opened.borrowed().is_some(),
    );
    Ok((resolved, gpc))
}

async fn audit_opened_source(
    login_audit: Option<&LoginAudit>,
    run: &BrowserRun,
    session: &SessionId,
    context: &CallContext,
) {
    let Some(audit) = login_audit else {
        return;
    };
    let details = json!({
        "session_id": session,
        "source_kind": audit.source_kind,
        "domains": audit.domains,
    });
    record_login_audit(
        context,
        Some(run.identity.id().clone()),
        Some(audit.layer),
        audit.kind,
        details,
    )
    .await;
}

/// Records any ADR 0056 import warnings (device-bound sessions excluded,
/// probe unavailable, or running browser family differing from the source) in
/// `run`'s report.
async fn warn_import(
    run: &BrowserRun,
    session: &SessionId,
    opened: &OpenedSource,
    pins: &[PinnedArtifact],
) {
    for warning in opened.import_warnings(pins) {
        if let Err(error) = run
            .warnings
            .warn_once(warning.to_run_warning(session))
            .await
        {
            tracing::warn!(%error, code = warning.code, "the import warning was not kept");
        }
    }
}

/// Records the `gpc_forced` warning in `run`'s report when `gpc` degrades
/// consistency or runs header-only on a Borrowed browser (ADR 0048).
async fn warn_gpc(run: &BrowserRun, session: &SessionId, gpc: GpcPlan) {
    let Some(warning) = gpc.warning() else {
        return;
    };
    if let Err(error) = run
        .warnings
        .warn_once(warning.to_run_warning(session))
        .await
    {
        tracing::warn!(%error, "the warning for `consent.gpc: on` was not kept");
    }
}

/// The side of the interception of the Session `session` of `run`, which
/// the Session holds: one no egress relay is under, `relayed` false, on a
/// Borrowed browser at `borrowed` or launched with none, behind a proxy
/// when `proxied`, is held by interception alone, its requests' hosts
/// resolved through the Run's `network.resolve`, and a name the engine
/// cannot resolve judged by where it would be resolved (ADR 0056; #2435);
/// its requests are signed by `signing` when it is `identified`, and carry
/// `Sec-GPC: 1` when `send_gpc_header` is set (ADR 0048).
fn session_interception(params: SessionInterceptionParams<'_>) -> SessionInterception {
    let SessionInterceptionParams {
        session,
        run,
        borrowed,
        relayed,
        signing,
        send_gpc_header,
        identified,
        own_settings,
        source_domains,
        saved_identity_name,
        approvals,
        proxy,
        fingerprint,
        emulation,
    } = params;
    let proxied = proxy.is_some();
    let resolve = resolve_of(run.identity.settings().map(RunSettings::resolved));
    let replay_script = run
        .engine
        .recordings()
        .replay_init_script(run.identity.id(), &resolve);
    let lookups = held_browser(borrowed.map(|target| &target.cdp_url), relayed, proxied)
        .map(|browser| Lookups::new(resolve, browser, run.identity.clock()));
    // Its requests are answered from its Run's sources, as the HTTP tier's
    // are, so an entry either stored serves the other where the key
    // matches (ADR 0046). The partition is built once per Session from its
    // keeper, proxy exit country, Identity profile language (or locale
    // override) and device class.
    let country = proxy.and_then(SessionProxy::country);
    let language = fingerprint
        .and_then(FingerprintPlan::language)
        .or(emulation.locale.as_deref());
    let device = fingerprint
        .and_then(FingerprintPlan::device)
        .or_else(|| emulation.is_mobile.then_some("mobile"));
    let keeper = match saved_identity_name {
        Some(name) => goodfetch_engine::response_cache::Keeper::SavedIdentity(name.to_owned()),
        None => goodfetch_engine::response_cache::Keeper::Session {
            run_id: run.identity.id().clone(),
            session_id: session.clone(),
        },
    };
    let caching = run.identity.settings().and_then(|settings| {
        Caching::of(
            run.engine
                .response_source_for(run.identity.id(), settings.resolved())
                .active_effects(run.send_window.active_bodies()),
            CALLER,
            run.identity.id().clone(),
            run.identity.clock(),
        )
        .map(|caching| {
            caching
                .with_masks(run.keys.secrets().mask().masks().clone())
                .of_session_partition(keeper, country, language, device)
        })
    });
    let approval_ctx = approvals.map(|(approvals, context)| {
        (
            approvals.clone(),
            Arc::clone(run),
            caller_actor_label(context, run.identity.is_recipe_run()),
        )
    });
    SessionInterception::new(
        session.clone(),
        lookups,
        signing,
        send_gpc_header,
        identified,
        own_settings,
    )
    .with_caching(caching)
    .with_source_domains(source_domains, approval_ctx)
    .with_replay_script(replay_script)
}

/// Forgets what `open`, the Session `session` that ended, kept in its own
/// partition of its Run's cache, once no task of its own stores more
/// (ADR 0046).
async fn forget_cached(open: &Session, session: &SessionId) {
    if let Some(caching) = open.interception.caching() {
        caching.forget(session).await;
    }
}

/// The browser interception alone holds for a Session: a Borrowed one at
/// `borrowed`, or one launched with no egress relay, `relayed` false,
/// behind a proxy when `proxied`; none when a relay holds the Session,
/// which checks each connection's address itself (ADRs 0017 and 0056;
/// #2435).
fn held_browser(borrowed: Option<&CdpUrl>, relayed: bool, proxied: bool) -> Option<HeldBrowser> {
    match borrowed {
        Some(cdp_url) => Some(HeldBrowser::Borrowed(cdp_url.clone())),
        None if relayed => None,
        None => Some(HeldBrowser::Launched { proxied }),
    }
}

/// Loads `session.http_credentials` once when a Session opens, from the
/// Session's own settings beneath its Run's (ADR 0092, ticket #733).
fn http_credentials_of(
    run: &Arc<BrowserRun>,
    own: &Values,
) -> Option<Arc<crate::cdp::driver::HttpCredentials>> {
    use goodfetch_protocol::secret_reference::SecretReference;
    use goodfetch_protocol::settings::SESSION_HTTP_CREDENTIALS;
    use goodfetch_protocol::settings::http_credentials::HttpCredential;
    let resolved = run.identity.settings().map(|settings| {
        settings
            .resolved()
            .beneath(own)
            .expect("invariant: the Session's own settings opened beneath its Run's")
    })?;
    let effective = resolved.effective(&SESSION_HTTP_CREDENTIALS)?;
    let raw: Vec<HttpCredential> = serde_json::from_value(effective.value.clone()).ok()?;
    let entries: Vec<crate::cdp::driver::BoundHttpCredential> = raw
        .into_iter()
        .filter_map(|entry| {
            let password = SecretReference::parse(&entry.password).ok()?;
            Some(crate::cdp::driver::BoundHttpCredential {
                username: entry.username,
                password,
                domains: entry.domains,
            })
        })
        .collect();
    if entries.is_empty() {
        return None;
    }
    Some(Arc::new(crate::cdp::driver::HttpCredentials {
        run_id: run.identity.id().clone(),
        secrets: run.keys.secrets().clone(),
        entries,
        layer: Some(effective.layer),
    }))
}

/// What a Session's connections leave through: `proxy`, `relay` and
/// `http_credentials`.
fn egress(
    proxy: Option<&Arc<SessionProxy>>,
    relay: Option<&Arc<EgressRelay>>,
    http_credentials: Option<&Arc<crate::cdp::driver::HttpCredentials>>,
) -> SessionEgress {
    SessionEgress {
        proxy: proxy.cloned(),
        relay: relay.cloned(),
        http_credentials: http_credentials.cloned(),
    }
}

/// The egress relay of a Session of `run`, bound to the addresses of the
/// `address_ordinal`-th position of the Run's local-address rotation, whose
/// upstream proxy is `proxy`, while `security.raw_cdp_egress_proxy` is on, the
/// Run's `pool` has the relay's certificate authority, for its certificate
/// exceptions, or the Run sets `egress.local_addresses`, its connections
/// then bound to the Session's addresses, none of which the switch ever
/// removes (ADRs 0042 and 0044): none on a Borrowed browser, whose network
/// the engine does not hold (ADR 0056), or with the switch off and neither;
/// such a Session is held by interception alone. Its tasks are `tasks`',
/// the Session's owner's.
///
/// # Errors
///
/// `local_address_unavailable` when the Session's local addresses give
/// none now; the relay's bind failing.
async fn open_relay(
    owner: RelayOwner<'_>,
    settings: &Values,
    proxy: Option<&Arc<SessionProxy>>,
    borrowed: bool,
    pool: &Pool,
    address_ordinal: u64,
    context: &CallContext,
) -> Result<Option<Arc<EgressRelay>>, CallError> {
    let RelayOwner { run, tasks } = owner;
    if borrowed {
        return Ok(None);
    }
    let local = match pool.local(settings, address_ordinal).await {
        Ok(local) => local,
        Err(LocalFailure::Unavailable(unavailable)) => return Err(unavailable.into()),
        Err(LocalFailure::Unreadable(error)) => return Err(unavailable(run, &error, context)),
    };
    let on = run
        .identity
        .settings()
        .map(RunSettings::resolved)
        .is_none_or(egress_relay::relayed);
    let tls = pool.relay_tls().await;
    if local.is_none() && !on && tls.authority.is_none() {
        return Ok(None);
    }
    let chain = proxy.map(SessionProxy::chain);
    EgressRelay::open(relay_run(run, tasks), chain, tls, local)
        .await
        .map(|relay| Some(Arc::new(relay)))
        .map_err(|error| unavailable(run, &error, context))
}

/// The Session source kind of a Session on the Borrowed browser at
/// `borrowed`, else on a browser the engine launches.
fn source_of(borrowed: Option<&BorrowedTarget>) -> Source {
    match borrowed {
        Some(_) => Source::Borrowed,
        None => Source::Launched,
    }
}

/// Refuses `egress.local_addresses` for a Session of `run` from `source`
/// whose browser the engine does not launch on this machine, a Borrowed
/// browser, a third-party CDP browser or a Browser host's, with
/// `local_address_unavailable`: an address of this machine is never claimed
/// for another (ADRs 0044 and 0056).
fn no_local_address_on(
    run: &Arc<BrowserRun>,
    own: &Values,
    source: Source,
) -> Result<(), CallError> {
    if source.launched_here() || local_addresses_of(run, own).is_none() {
        return Ok(());
    }
    Err(local_address_refused(
        run,
        own,
        LocalAddressFailure::NotLaunchedHere,
    ))
}

/// Refuses a certificate exception (`tls.accept_invalid_certs` or
/// `tls.trusted_cas`) on a Session whose browser the engine cannot route
/// through its TLS relay — a Borrowed browser (`cdp_url`, `running_browser`,
/// `client_browser`) or third-party CDP browser — with
/// `certificate_exception_unsupported` naming the setting (ADRs 0042 and
/// 0056).
pub(crate) fn no_certificate_exception_on(
    run: &BrowserRun,
    own: &Values,
    source: Source,
    source_kind: &str,
) -> Result<(), CallError> {
    if source.supports_certificate_exception() {
        return Ok(());
    }
    let Some(setting) = certificate_exception_setting(run, own) else {
        return Ok(());
    };
    Err(CallError::new(
        &CERTIFICATE_EXCEPTION_UNSUPPORTED,
        format!(
            "A `{source_kind}` Session cannot honour `{setting}`, because the engine cannot make that browser trust its TLS relay: remove `{setting}`, or open the Session on a browser the engine or a Browser host launches.",
        ),
        &CertificateExceptionUnsupportedDetails {
            setting: setting.to_owned(),
            source: source_kind.to_owned(),
            fix: format!(
                "Remove `{setting}` or open the Session on a launched browser or a Browser host."
            ),
        },
    ))
}

/// The certificate exception setting (`tls.accept_invalid_certs` or
/// `tls.trusted_cas`) set in `own` or `run`, when non-empty.
fn certificate_exception_setting(run: &BrowserRun, own: &Values) -> Option<&'static str> {
    let resolved = run.identity.settings().map(RunSettings::resolved);
    for key in [&TLS_ACCEPT_INVALID_CERTS, &TLS_TRUSTED_CAS] {
        let value = match own.get(key.name) {
            Some(value) => value,
            None => match resolved {
                Some(settings) => settings.value(key),
                None => continue,
            },
        };
        if value.as_object().is_some_and(|entries| !entries.is_empty()) {
            return Some(key.name);
        }
    }
    None
}

/// `local_address_unavailable` for `run`'s or `own`'s `egress.local_addresses`,
/// for `failure`.
fn local_address_refused(
    run: &Arc<BrowserRun>,
    own: &Values,
    failure: LocalAddressFailure,
) -> CallError {
    Unavailable {
        entry: local_addresses_of(run, own).unwrap_or_default(),
        failure,
    }
    .into()
}

/// `own`'s `egress.local_addresses`, else `run`'s, as its value writes it,
/// when set: an interface or a prefix as it is, a list as JSON.
fn local_addresses_of(run: &Arc<BrowserRun>, own: &Values) -> Option<String> {
    let value = match own.get(EGRESS_LOCAL_ADDRESSES.name) {
        Some(value) => value,
        None => run
            .identity
            .settings()?
            .resolved()
            .value(&EGRESS_LOCAL_ADDRESSES),
    };
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        value => Some(value.to_string()),
    }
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

/// The position of the Run's local-address rotation that the program's
/// Session, or the Run's default one, at `position` binds: they take the
/// rotation's positions in their order, the first the first (ADR 0044's
/// #638 note).
fn rotation_ordinal(position: u32) -> u64 {
    u64::from(position.saturating_sub(1))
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
    use super::{
        BorrowedTarget, CdpUrl, CdpUrlOrigin, Opener, SettingsLayer, pool_suppresses_favicon,
    };
    use crate::access_mode::AccessMode;
    use crate::live_run::LiveRun;
    use goodfetch_engine::settings::Values;
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::{Map, json};

    fn pool_opener() -> Opener {
        Opener::Pool {
            id: goodfetch_protocol::page::SessionId("session-1".to_owned()),
            address_ordinal: None,
            proxy_kind: None,
            local_cdp: None,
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
            let gate = super::LendTeardownGate::new();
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
                    super::drain_lend_state(&gate, &close_lend).await;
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
