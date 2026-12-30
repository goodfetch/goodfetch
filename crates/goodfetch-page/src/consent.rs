//! The Consent prompt runner's engine side on Chromium (ADR 0048; spec
//! #577's `consent`): autoconsent's vendor rules, then its `reject`
//! heuristics, in every frame, out-of-process iframes included, then hiding
//! a prompt with no refusal that leaves the content readable. The runner's
//! bundle (the Clean-up crate's [`Runner`]) runs in the guard's isolated
//! world of every frame from each new document; the engine starts it there
//! once it added the world's binding, `Runtime.addBinding` named by the
//! world's name, again for every new document since with `Runtime` off V8
//! carries no binding to a new context, and reads its reports from
//! `Runtime.bindingCalled`, so nothing polls and `Runtime` is never
//! enabled. For each report the engine:
//!
//! - clicks the element the runner handed the guard, with the guard's
//!   check and arm, trusted input at the point in the page's viewport, and
//!   its disarm, holding the page's pointer so no locator action's gesture
//!   comes between; for a frame's element, every other frame's hiding is
//!   lifted for the click, so a hidden owner never swallows it, and the
//!   press waits until the pointer, moved there, reaches the element in its
//!   frame, since the browser sends another process's frame its input by
//!   where the page last drew it, which the lifting changes only once the
//!   page drew again;
//! - runs a snippet the snippet table classes in the main world there,
//!   through `DOM.resolveNode`, which resolves into the frame's main world,
//!   and `Runtime.callFunctionOn`;
//! - sets its part of the document's hiding sheet, the one live hiding
//!   writes too ([`Sheets`]), which no `document.styleSheets` lists;
//! - answers whether a consent wall is accepted: only on a domain a person
//!   approved in `consent.domains`, and never while it only detects;
//! - records what it did with each prompt in the Run trace's Provenance,
//!   an acceptance with its domain and the approval it came from, and
//!   keeps a wall left in the page's main frame for the page's next call,
//!   which raises it as `blocked` with `consent_required` ([`Walls`], which
//!   the page's owner holds, ADR 0146), and records its domain in the Run
//!   index, which "Needs you" offers for `consent.domains`.
//!
//! The browser's protocol is behind the page's [`CdpPage`]: the runner
//! names none of its types.
//!
//! With `consent.handling: detect` the runner still starts, to run the wall
//! test, but only looks: it clicks nothing, hides nothing and runs nothing
//! in the main world. With `consent.handling: off` nothing of the runner is
//! registered or started, and no wall is reported (#2434). A prompt with no refusal that leaves the content
//! readable and asks for no payment is hidden while the runner answers;
//! any other in the top frame is a consent wall. The Decision
//! provider (area 9's) is not here yet, nor `consent.on_wall: ask`, which
//! needs the Human pause to take a person's answer (A05-38) and opens no
//! page meanwhile. Firefox and `WebKit`'s route is A05-45's.
//!
//! Size: one concern — the Consent prompt runner's engine-side lifecycle on
//! Chromium (start, frame/OOPIF binding dispatch, guard-backed trusted clicks,
//! main-world snippets, sheet updates, wall verdicts, and C4 Provenance/Audit
//! recording), kept whole because every binding action shares `Shared`.

mod control;
mod frames;
pub(crate) mod gpc;
mod messages;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_clean_up_rules::consent::{self as bundle, Runner, World};
use goodfetch_counted_work::Row;
use goodfetch_engine::audit::{AuditLog, Origin};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallError, RunIndex};
use goodfetch_protocol::audit::{Actor, CONSENT_WALL_ACCEPTED};
use goodfetch_protocol::needs_you::WALL_ALLOWANCE_USED;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::settings::{CONSENT_DOMAINS, CONSENT_ON_WALL, SettingsLayer, WALL_DOMAINS};
use goodfetch_protocol::wall::{WallKind, WallMarker};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{OnceCell, watch};

use crate::sync::AsyncMutex as Mutex;

use self::control::{BaselineStep, ControlState, PendingBaseline};
use self::frames::{Frame, Frames, TopDocObstruction, evaluate_top_doc_rect};
use self::messages::{
    ANSWER, Action, BINDING, Message, Outcome, PersonConsentAnswer, RESTART, SET_CONTROL, START,
};
use crate::cdp::driver::{GUARD_MARKER, GUARD_WORLD, PageDriver};
use crate::cdp::{
    CdpPage, ConsentEvent, ConsentEvents, ExecutionContextId, FrameId, FrameNavigated, FrameRect,
    NotTaken, TargetSession,
};
use crate::consent_walls::{Approval, Wall, Walls};
use crate::gesture_order::PointerAsks;
use crate::guard::{self, Element, Readiness};
use crate::hiding::{ConsentSheetOutcome, Sheets};
use crate::interception::{ConsentHandling, domain_key};
use crate::navigation_provenance::{
    ConsentEmissionDecision, ConsentOutcomeKind, ConsentVerification, FlushedFailedConsent,
    NavigationKey, NavigationProvenance, ProvenanceActor, RunnerInterventionWitness,
    build_flushed_failed_consent_entry, is_final_hide_sheet, is_vendor_state_changing_snippet,
};
use crate::page_children::{Child, ChildKind, OnChild};
use crate::trace::provenance_with;
use crate::wall_state::RunWalls;
use crate::walls::{UNLOCK_WALL, WallPolicy};

/// How long the runner's click may wait for its target to be ready.
const CLICK_WINDOW: Duration = Duration::from_secs(3);

/// The longest one check of a click's target waits in the page.
const SLICE: Duration = Duration::from_millis(500);

/// How long past its own wait a frame's guard world may take to answer
/// before the frame counts as gone.
const GRACE: Duration = Duration::from_secs(2);

/// The longest a frame's guard world waits for one move of the pointer to
/// reach a click's target before the engine moves it again.
const MOVE_WAIT: Duration = Duration::from_millis(100);

/// How long recording an accepted consent wall waits to snapshot the page's
/// cookies and `localStorage` before skipping the diff so the runner's
/// listener never stalls `Message::Settled` or falls behind on CDP events.
pub(crate) const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);

/// The watch, in a frame's guard world, of whether the pointer reaches a
/// click's target there.
const POINTER: &str = include_str!("consent/pointer.js");

/// Isolated-world check of the top document's served main-content word count
/// (excluding the matched consent-wall overlay) and JSON-LD paid sections for
/// ADR 0052's `withholds_content` test (#4925).
const SERVED_CONTENT_READ: &str = include_str!("consent/served_content.js");

/// Callback that tags the page's pending Response cache entry as fetched under
/// `wall.domains` for a registrable domain (ADR 0052; #4925).
pub(crate) type OnWallCacheTag = Arc<dyn Fn(&str) + Send + Sync>;

/// Verified top-document wall context recorded when a child frame passes
/// ADR 0048's top-document obstruction or visible-payment test (#4925).
#[derive(Clone, Debug)]
struct TopFrameWall {
    loader: String,
    url: Option<String>,
    domain: Option<String>,
}

/// Output of [`SERVED_CONTENT_READ`] in the top document's isolated world.
#[derive(Clone, Copy, Debug, Deserialize)]
struct ServedContentRead {
    #[serde(default)]
    paid_section_empty: bool,
    #[serde(default)]
    main_words: usize,
}

/// The engine's runner bundle, decompressed on the first page that needs
/// it, through a blocking task of that page's Run (ADR 0060), then shared.
#[derive(Clone, Default)]
pub(crate) struct Consent {
    runner: Arc<OnceCell<Arc<Runner>>>,
    guard_world_script: Arc<OnceCell<Arc<str>>>,
}

/// Callback that re-seals `page_sessions.source` after consent-scope metadata
/// changes so verified or unconfirmed consent state survives restart (#4784, #4785).
pub(crate) type OnSourceChanged =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// The identity and the powers of a Run its pages' Consent prompt runner
/// takes (ADR 0145): its Run trace, whose Provenance records what the
/// runner did with each prompt, and the Run index, where a wall's domain
/// is recorded for "Needs you".
pub(crate) struct RunPowers {
    pub(crate) identity: RunIdentity,
    pub(crate) trace: RunTrace,
    pub(crate) run_index: RunIndex,
    pub(crate) audit: AuditLog,
    pub(crate) session_id: SessionId,
    pub(crate) accepted_consent: Arc<Mutex<crate::consent_walls::ConsentAcceptedState>>,
    pub(crate) on_source_changed: Option<OnSourceChanged>,
    pub(crate) navigation_provenance: NavigationProvenance,
    pub(crate) run_walls: RunWalls,
    pub(crate) on_wall_cache_tag: Option<OnWallCacheTag>,
    /// Live view control holder for this Session (`Some(person)` while a
    /// person holds control, `None` otherwise; ADR 0048).
    pub(crate) control_holder: watch::Receiver<Option<String>>,
}

/// Captures the page's current cookies and main-frame `localStorage` so a
/// consent-wall acceptance can diff and record only the items it set
/// (ADR 0048; ticket #2380).
pub(crate) async fn snapshot_consent_state(
    driver: &PageDriver,
) -> Option<crate::cdp::carried::Carried> {
    let mut storage = std::collections::BTreeMap::new();
    driver.capture_page_state(&mut storage).await.ok()
}

/// Captures the page's current cookies and main-frame `localStorage` bounded
/// by [`SNAPSHOT_TIMEOUT`] so a stalled storage read never stalls
/// `SET_CONTROL(true)` or holds [`StartedGuard`] for the full navigation
/// timeout (ADR 0048).
async fn bounded_snapshot_consent_state(
    driver: &PageDriver,
) -> Option<crate::cdp::carried::Carried> {
    tokio::time::timeout(SNAPSHOT_TIMEOUT, snapshot_consent_state(driver))
        .await
        .ok()
        .flatten()
}

impl Consent {
    /// Returns the embedded Consent prompt runner bundle, decompressing it once
    /// on a blocking task of `identity` and caching it for later pages.
    pub(crate) async fn runner(&self, identity: &RunIdentity) -> &Arc<Runner> {
        self.runner
            .get_or_init(|| async {
                let loaded = identity.owner().blocking(Runner::embedded).await.expect(
                    "invariant: the build wrote the Consent prompt runner's bundle with this binary",
                );
                Arc::new(loaded)
            })
            .await
    }

    /// Returns the combined guard-world script (`GUARD_MARKER` followed by the
    /// Consent prompt runner bundle), concatenated once per engine so page
    /// opening registers both in one `Page.addScriptToEvaluateOnNewDocument`
    /// command (#4054).
    async fn guard_world_script(&self, identity: &RunIdentity) -> &Arc<str> {
        self.guard_world_script
            .get_or_init(|| async {
                let runner = self.runner(identity).await;
                Arc::<str>::from(format!("{GUARD_MARKER}\n{}", runner.source()))
            })
            .await
    }

    /// Starts the Consent prompt runner on the page `page_id`, which
    /// `driver` drives for the Run of `run`: the bundle in the guard's
    /// world of every frame from the next document on, out-of-process
    /// iframes attached as they appear, hiding through the page's `sheets`
    /// and leaving its walls in the page's `walls`; with the Run's
    /// `consent.handling: detect`, only looking; with `off`, not at all
    /// (#2434). It answers what the runner does with each of the page's
    /// children before it runs: an out-of-process iframe is prepared as the
    /// page is, and with `off` none is.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses a command.
    pub(crate) async fn start(
        &self,
        page_id: watch::Receiver<PageId>,
        (driver, pointer): (&PageDriver, PointerAsks),
        run: RunPowers,
        sheets: &Arc<Sheets>,
        walls: &Walls,
    ) -> Result<OnChild, CallError> {
        let answering = match ConsentHandling::of(&run.identity) {
            ConsentHandling::Answer => true,
            ConsentHandling::Detect => false,
            // Nothing judges a wall, so `consent.on_wall` asks nothing either.
            ConsentHandling::Off => return Ok(Arc::new(|_: &Child| Box::pin(async { true }))),
        };
        let resolved = run.identity.settings().map(RunSettings::resolved);
        let ask_on_wall = resolved
            .and_then(|resolved| resolved.effective(&CONSENT_ON_WALL))
            .is_some_and(|effective| effective.value == json!("ask"));
        let approval = resolved
            .and_then(|resolved| resolved.effective(&CONSENT_DOMAINS))
            .and_then(|effective| Approval::of(&effective.value, effective.layer));
        let wall_policy = resolved.map(WallPolicy::of);
        let wall_domains_layer = resolved
            .and_then(|resolved| resolved.effective(&WALL_DOMAINS))
            .map(|effective| effective.layer);
        let guard_world_script = self.guard_world_script(&run.identity).await;
        let cdp = CdpPage::of(driver);
        let (session, events) = cdp.main_consent_events();
        let state_owner = run.identity.owner().state_owner();
        let shared = Arc::new(Shared {
            driver: driver.clone(),
            cdp,
            pointer,
            clock: run.identity.clock(),
            identity: run.identity,
            trace: run.trace,
            run_index: run.run_index,
            audit: run.audit,
            session_id: run.session_id,
            accepted_consent: run.accepted_consent,
            on_source_changed: run.on_source_changed,
            navigation_provenance: run.navigation_provenance,
            run_walls: run.run_walls,
            on_wall_cache_tag: run.on_wall_cache_tag,
            wall_policy,
            wall_domains_layer,
            in_flight: Arc::new(crate::sync::Mutex::new(InFlightAnswers::default())),
            lift_active: Arc::new(watch::Sender::new(false)),
            pending_accept_snapshot: Mutex::new(None),
            top_frame_walls: Mutex::new(BTreeMap::new()),
            control_state: Mutex::owned(
                ControlState::new(run.control_holder.clone()),
                state_owner.clone(),
            ),
            control_holder: run.control_holder,
            guard_world_script: Arc::clone(guard_world_script),
            frames: Mutex::owned(
                Frames::new(session.clone(), driver.main_frame().clone()),
                state_owner,
            ),
            sheets: Arc::clone(sheets),
            page_id,
            answering,
            ask_on_wall,
            approval,
            walls: walls.clone(),
        });
        shared
            .identity
            .metrics()
            .counted_work()
            .count(Row::RunnerRegistrations);
        prepare(&shared, &shared.cdp).await?;
        let guard = if shared.driver.is_main_session(&session) {
            SessionGuard::Main {
                _guard: RunnerGuard::new(shared.walls.clone()),
            }
        } else {
            SessionGuard::None
        };
        shared
            .identity
            .spawn(listen(Arc::clone(&shared), session, events, guard));
        Ok(Arc::new(move |child: &Child| {
            let frame = (child.kind == ChildKind::Frame).then(|| {
                (
                    Arc::clone(&shared),
                    child.parent.clone(),
                    child.session.clone(),
                    child.target.clone(),
                )
            });
            Box::pin(async move {
                if let Some((shared, parent, session, target)) = frame {
                    attach(shared, parent, session, target).await;
                }
                // Prepared or not, the frame runs, as the runner only looks.
                true
            })
        }))
    }
}

/// One page's runner: its driver, its frames, its hiding sheets, whether
/// it answers, who approved accepting a wall, and the walls it leaves.
struct Shared {
    driver: PageDriver,
    /// The browser's primitives it drives the page with.
    cdp: CdpPage,
    /// Where it asks for the page's pointer, which each click holds.
    pointer: PointerAsks,
    /// Its Run, whose tasks its own are and whose work it counts.
    identity: RunIdentity,
    /// Its Run's Run trace.
    trace: RunTrace,
    /// Where a wall's domain is recorded for "Needs you".
    run_index: RunIndex,
    /// Audit log recording each accepted consent wall (ADR 0048; #2380).
    audit: AuditLog,
    /// Owning Session ID, recorded on `CONSENT_WALL_ACCEPTED` Audit entries and
    /// person consent answers so restart verification stays scoped per Session
    /// (ADR 0048; #4785).
    session_id: SessionId,
    /// Consent-set cookies and `localStorage` entries recorded per registrable
    /// domain in this Session (#2380).
    accepted_consent: Arc<Mutex<crate::consent_walls::ConsentAcceptedState>>,
    /// Re-seals `page_sessions.source` whenever consent-scope state changes.
    on_source_changed: Option<OnSourceChanged>,
    /// Canonical per-navigation C4 Provenance ledger (ADR 0140 Q4; spec #4751).
    navigation_provenance: NavigationProvenance,
    /// Per-Run Wall allowance state for once-per-`(run, domain)` audit dedup
    /// (ADR 0052; #4925).
    run_walls: RunWalls,
    /// Tags the pending Response cache entry under `wall.domains` (#4925).
    on_wall_cache_tag: Option<OnWallCacheTag>,
    /// Resolved `wall.*` policy for reading past consent walls before accepting.
    wall_policy: Option<WallPolicy>,
    /// Layer that set `wall.domains`, recorded on `WALL_ALLOWANCE_USED` Audit.
    wall_domains_layer: Option<SettingsLayer>,
    /// In-flight spawned `answer` tasks per `(session, frame_id)` so
    /// `Message::Outcome` drains pending fire-and-forget `Sheet`/`Click`/`Eval`
    /// witnesses before recording Provenance.
    in_flight: Arc<crate::sync::Mutex<InFlightAnswers>>,
    /// Whether another frame's `click()` currently holds [`Sheets::lift`];
    /// `Message::Sheet` returning `DeferredWhileLifted` for a final-hide sheet
    /// waits until this returns to `false` (after `restore()` writes the sheet
    /// over CDP and records `EffectiveFinalHide`) before releasing `in_flight`
    /// and sending `ANSWER(true)`.
    lift_active: Arc<watch::Sender<bool>>,
    /// Pre-acceptance cookies and `localStorage` snapshot captured right before
    /// answering `"accept"` to a consent wall, diffed once `Action::Accepted`
    /// arrives (#2380).
    pending_accept_snapshot: Mutex<Option<crate::cdp::carried::Carried>>,
    /// Verified top-document consent-wall context for child frames that passed
    /// top-document obstruction or visible-payment checks (#4925).
    top_frame_walls: Mutex<BTreeMap<(TargetSession, FrameId, ExecutionContextId), TopFrameWall>>,
    /// Unified per-page Live view control state machine (monotonic command
    /// sequence, watch-synchronized ABA epoch, and bounded per-navigation
    /// immutable baseline history), always locked strictly before `frames`
    /// (`control_state -> frames`; ADR 0048).
    control_state: Mutex<ControlState>,
    /// Current Live view control holder for this Session (`Some(person)` while
    /// held, `None` otherwise; ADR 0048).
    control_holder: watch::Receiver<Option<String>>,
    clock: Clock,
    guard_world_script: Arc<str>,
    frames: Mutex<Frames>,
    sheets: Arc<Sheets>,
    page_id: watch::Receiver<PageId>,
    answering: bool,
    ask_on_wall: bool,
    approval: Option<Approval>,
    /// The page's walls, which its owner holds.
    walls: Walls,
}

/// Puts the bundle on every new document of the target `cdp` sends its
/// commands to, the page's or an out-of-process iframe's, a failure
/// translated as opening a page's (`errors`); the page's owner attaches the
/// iframes, each paused until it is prepared too (`page_children::follow`).
async fn prepare(shared: &Shared, cdp: &CdpPage) -> Result<(), CallError> {
    cdp.add_world_script_opening(shared.guard_world_script.as_ref().to_owned(), GUARD_WORLD)
        .await
}

/// Keeps [`Walls`] marked with an active main-session Consent prompt runner
/// listener for the lifetime of [`listen`], detaching and waking waiters on
/// every exit path (target gone, cancellation, or drop before first poll).
struct RunnerGuard(Walls);

impl RunnerGuard {
    fn new(walls: Walls) -> Self {
        walls.attach_runner();
        Self(walls)
    }
}

impl Drop for RunnerGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Tracks an attached out-of-process iframe target in [`Walls`] until its
/// [`listen`] loop exits (or `attach` fails before spawning `listen`),
/// clearing every pending child entry owned by `session` on drop (#1071).
struct ChildSessionGuard {
    walls: Walls,
    session: TargetSession,
}

impl ChildSessionGuard {
    fn new(walls: Walls, session: TargetSession, frame: FrameId) -> Self {
        walls.child_attached(session.clone(), frame);
        Self { walls, session }
    }
}

impl Drop for ChildSessionGuard {
    fn drop(&mut self) {
        self.walls.child_session_ended(&self.session);
    }
}

/// Lifecycle guard held by [`listen`] for either the page's main session or an
/// attached out-of-process iframe session.
enum SessionGuard {
    Main { _guard: RunnerGuard },
    Child { _guard: ChildSessionGuard },
    None,
}

/// Tracks a child frame's `consent::begin` task from `Starting(loader)` until
/// `START` returns `"started"`, settling `Starting(loader)` on drop if `begin`
/// fails, sees `"absent"`, or is cancelled before starting (#1071).
struct ChildBeginGuard {
    walls: Walls,
    session: TargetSession,
    frame: FrameId,
    loader: String,
    disarmed: bool,
}

impl ChildBeginGuard {
    fn new(walls: Walls, session: TargetSession, frame: FrameId, loader: String) -> Self {
        Self {
            walls,
            session,
            frame,
            loader,
            disarmed: false,
        }
    }

    fn mark_running(&mut self) {
        self.walls
            .child_running(&self.session, &self.frame, &self.loader);
        self.disarmed = true;
    }
}

impl Drop for ChildBeginGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.walls
                .child_settled_on_drop(&self.session, &self.frame, &self.loader);
        }
    }
}

/// RAII guard marking an active cross-frame [`Sheets::lift`] until `restore()`
/// writes deferred sheets over CDP and records their `EffectiveFinalHide`
/// witnesses (always clearing to `false` on drop/cancellation so waiters never
/// stall).
struct LiftGuard {
    lift_active: Arc<watch::Sender<bool>>,
}

impl Drop for LiftGuard {
    fn drop(&mut self) {
        self.lift_active.send_replace(false);
    }
}

fn begin_lift(shared: &Shared) -> LiftGuard {
    shared.lift_active.send_replace(true);
    LiftGuard {
        lift_active: Arc::clone(&shared.lift_active),
    }
}

/// Signals [`Walls::runner_started`] when a main-frame [`begin`] task exits
/// for any reason (success, absent bundle, CDP error, cancellation, or drop
/// before first poll), so `recovery::detect` never stalls waiting on `START`.
struct StartedGuard {
    walls: Walls,
    loader: String,
}

impl StartedGuard {
    fn new(walls: Walls, loader: String) -> Self {
        Self { walls, loader }
    }
}

impl Drop for StartedGuard {
    fn drop(&mut self) {
        self.walls.runner_started(&self.loader);
    }
}

/// Reads `session`'s events until its connection ends or the owner its
/// tasks start on, the page's, is cancelled, which takes every wall with it
/// (ADR 0146), handing each one that asks something to a task of its own, so
/// the connection never waits on this page.
async fn listen(
    shared: Arc<Shared>,
    session: TargetSession,
    mut events: ConsentEvents,
    guard: SessionGuard,
) {
    let _guard = guard;
    let owner = shared.identity.owner().clone();
    let is_main = shared.driver.is_main_session(&session);
    if is_main {
        let control_shared = Arc::clone(&shared);
        let control_owner = owner.clone();
        shared.identity.clone().spawn(async move {
            drive_control_watch(
                control_shared.control_holder.clone(),
                control_owner.cancelled(),
                |held| {
                    let shared = Arc::clone(&control_shared);
                    async move { apply_control_change(&shared, held).await }
                },
            )
            .await;
        });
    }
    loop {
        let event = tokio::select! {
            () = owner.cancelled() => return,
            event = events.next() => event,
        };
        let Some(event) = event else {
            break;
        };
        tokio::select! {
            biased;
            () = owner.cancelled() => return,
            () = react(&shared, &session, event) => {}
        }
    }
}

/// Applies Live view control transitions sequentially on one task per page,
/// coalescing intermediate flaps through `watch::Receiver` so a quick
/// take-then-release can never race and leave the Consent prompt runner paused
/// (ADR 0048; F-07).
async fn drive_control_watch<F, Fut>(
    mut rx: watch::Receiver<Option<String>>,
    cancelled: impl std::future::Future<Output = ()>,
    mut apply: F,
) where
    F: FnMut(bool) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    tokio::pin!(cancelled);
    if rx.borrow_and_update().is_some() {
        tokio::select! {
            biased;
            () = &mut cancelled => return,
            () = apply(true) => {}
        }
    }
    loop {
        tokio::select! {
            () = &mut cancelled => return,
            changed = rx.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
        let held = rx.borrow_and_update().is_some();
        tokio::select! {
            biased;
            () = &mut cancelled => return,
            () = apply(held) => {}
        }
    }
}

/// Mode of one `SET_CONTROL` broadcast across frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlDispatch {
    /// Committed takeover (`mark_armed` before send so a concurrent
    /// force-takeover treats an in-flight frame as armed).
    Takeover,
    /// Pending handoff advancing previously-armed frames off an older holder's
    /// `controlSeq` (`mark_armed` only after `call_in` succeeds on
    /// `planned_epoch`, so concurrent callers never skip unsent frames).
    PendingHandoff,
    /// Release (`mark_disarmed` on completion or `WorldGone`).
    Release,
}

/// One planned `SET_CONTROL` broadcast pinned to the `release_epoch` that
/// planned it so any subsequent holder/epoch change aborts remaining frames.
struct PlannedControl {
    mode: ControlDispatch,
    seq: u64,
    epoch: u64,
    contexts: Vec<(TargetSession, ExecutionContextId)>,
}

/// Dispatches `SET_CONTROL(held, seq)` across `contexts`, pinning each frame to
/// `planned_epoch` and `mode` so a force-takeover or release-retake immediately
/// aborts sending a stale sequence to remaining frames (ADR 0048). Returns
/// `true` if all frames completed without an epoch/holder change.
async fn dispatch_control_command(
    shared: &Shared,
    mode: ControlDispatch,
    seq: u64,
    planned_epoch: u64,
    contexts: Vec<(TargetSession, ExecutionContextId)>,
) -> bool {
    let target_held = !matches!(mode, ControlDispatch::Release);
    for (target_session, context) in contexts {
        let proceed = {
            let mut control = shared.control_state.lock().await;
            let current = control.observe_holder();
            let ok = current.is_some() == target_held && control.epoch_matches(planned_epoch);
            if ok && mode == ControlDispatch::Takeover {
                control.mark_armed(target_session.clone(), context, planned_epoch);
            }
            ok
        };
        if !proceed {
            return false;
        }
        let result = shared
            .driver
            .call_in(
                &target_session,
                context,
                SET_CONTROL,
                json!({ "held": target_held, "seq": seq }),
            )
            .await;
        match mode {
            ControlDispatch::Takeover => {
                if matches!(result, Err(ref err) if err.is_world_gone()) {
                    let mut control = shared.control_state.lock().await;
                    control.mark_disarmed(&target_session, context, planned_epoch);
                }
            }
            ControlDispatch::PendingHandoff => {
                if result.is_ok() {
                    let mut control = shared.control_state.lock().await;
                    if control.epoch_matches(planned_epoch) {
                        control.mark_armed(target_session.clone(), context, planned_epoch);
                    }
                } else if matches!(result, Err(ref err) if err.is_world_gone()) {
                    let mut control = shared.control_state.lock().await;
                    control.mark_disarmed(&target_session, context, planned_epoch);
                }
            }
            ControlDispatch::Release => {
                if result.is_ok() || matches!(result, Err(ref err) if err.is_world_gone()) {
                    let mut control = shared.control_state.lock().await;
                    control.mark_disarmed(&target_session, context, planned_epoch);
                }
            }
        }
    }
    true
}

/// Plans a `SET_CONTROL(held: true, seq)` command across all frames of the
/// current main-frame navigation, advancing any previously-armed frames off a
/// prior holder's `controlSeq` before capturing and committing a fresh
/// immutable baseline (ADR 0048).
async fn plan_takeover_command(shared: &Shared) -> Option<PlannedControl> {
    let mut pending: Option<PendingBaseline> = None;
    let mut attempts = 0usize;
    loop {
        let (capture_nav, capture_epoch, pending_handoff) = {
            let mut control = shared.control_state.lock().await;
            let frames = shared.frames.lock().await;
            let holder = control.observe_holder()?;
            let main_nav = frames.main_navigation().cloned()?;
            let contexts = frames.contexts_for_navigation(&main_nav);
            drop(frames);
            if contexts.is_empty() {
                return None;
            }
            if let Some(seq) = control.active_seq_for(&main_nav) {
                return Some(PlannedControl {
                    mode: ControlDispatch::Takeover,
                    seq,
                    epoch: control.release_epoch(),
                    contexts,
                });
            }
            let taken = pending.take();
            if taken
                .as_ref()
                .is_some_and(|candidate| candidate.navigation != main_nav)
            {
                return None;
            }
            match control.advance_baseline(main_nav.clone(), holder.clone(), taken, attempts) {
                BaselineStep::Ready(seq) => {
                    return Some(PlannedControl {
                        mode: ControlDispatch::Takeover,
                        seq,
                        epoch: control.release_epoch(),
                        contexts,
                    });
                }
                BaselineStep::Capture { capture_epoch } => {
                    attempts += 1;
                    let stale_armed = control.stale_armed_contexts(&contexts, capture_epoch);
                    let handoff = (!stale_armed.is_empty()).then(|| {
                        let pending_seq = control.commit_pending_handoff(main_nav.clone(), holder);
                        (pending_seq, stale_armed)
                    });
                    (main_nav, capture_epoch, handoff)
                }
            }
        };
        if let Some((pending_seq, stale_armed)) = pending_handoff
            && !dispatch_control_command(
                shared,
                ControlDispatch::PendingHandoff,
                pending_seq,
                capture_epoch,
                stale_armed,
            )
            .await
        {
            continue;
        }
        let before = bounded_snapshot_consent_state(&shared.driver).await;
        pending = Some(PendingBaseline {
            navigation: capture_nav,
            capture_epoch,
            state: before,
        });
    }
}

/// Plans a `SET_CONTROL(held: false, seq)` command across all tracked frames,
/// skipping emission without disturbing an already-committed new holder when
/// control has already been retaken (ADR 0048).
async fn plan_release_command(shared: &Shared) -> Option<PlannedControl> {
    let mut control = shared.control_state.lock().await;
    let current_holder = control.observe_holder();
    if current_holder.is_some() {
        return None;
    }
    control.mark_released();
    let epoch = control.release_epoch();
    let frames = shared.frames.lock().await;
    let contexts = frames.all_contexts();
    drop(frames);
    let seq = control.next_seq();
    Some(PlannedControl {
        mode: ControlDispatch::Release,
        seq,
        epoch,
        contexts,
    })
}

/// Applies a Live view control takeover (`held == true`) or release
/// (`held == false`) to every frame of this page without polling (ADR 0048).
///
/// Never sends `SET_CONTROL(held: true, seq)` for a new baseline before it is
/// committed, and aborts dispatch immediately on any holder or epoch change.
async fn apply_control_change(shared: &Shared, held: bool) {
    let planned = if held {
        plan_takeover_command(shared).await
    } else {
        plan_release_command(shared).await
    };
    let Some(planned) = planned else {
        return;
    };
    let _ = dispatch_control_command(
        shared,
        planned.mode,
        planned.seq,
        planned.epoch,
        planned.contexts,
    )
    .await;
}

/// What `event` of `session` asks of the runner.
async fn react(shared: &Arc<Shared>, session: &TargetSession, event: ConsentEvent) {
    match event {
        ConsentEvent::Detached(detached) => react_detached(shared, &detached).await,
        ConsentEvent::Navigated(navigated) => react_navigated(shared, session, navigated).await,
        ConsentEvent::WithinDocument { frame } => {
            let context = shared.frames.lock().await.context(session, &frame);
            if let Some(context) = context {
                let shared = Arc::clone(shared);
                let session = session.clone();
                let stopping = shared.identity.owner().child_token();
                shared.identity.clone().spawn(async move {
                    tokio::select! {
                        biased;
                        () = stopping.cancelled() => {}
                        _ = shared
                            .driver
                            .call_in(&session, context, RESTART, Value::Null) => {}
                    }
                });
            }
        }
        ConsentEvent::FrameDetached { frame, removed } => {
            react_frame_detached(shared, session, &frame, removed).await;
        }
        ConsentEvent::BindingCalled {
            name,
            context,
            payload,
        } if name == BINDING => called(shared, session, context, &payload).await,
        ConsentEvent::BindingCalled { .. } => {}
    }
}

fn flush_replaced_failed(
    shared: &Arc<Shared>,
    is_main: bool,
    prev_nav: Option<NavigationKey>,
    navigated: &FrameNavigated,
    current_page_id: &PageId,
) -> Option<(NavigationKey, FlushedFailedConsent)> {
    if is_main {
        prev_nav
            .filter(|prev| prev.loader_id != navigated.loader || prev.page_id != *current_page_id)
            .and_then(|prev| {
                shared
                    .navigation_provenance
                    .flush_pending_failed(&prev)
                    .map(|flushed| (prev, flushed))
            })
    } else {
        prev_nav.and_then(|prev| {
            shared
                .navigation_provenance
                .flush_pending_failed_for_frame(&prev, &navigated.frame)
                .map(|flushed| (prev, flushed))
        })
    }
}

/// Handles a committed frame navigation, flushing any pending witnessed
/// `Failed` outcome for the replaced document before starting the new runner.
async fn react_navigated(shared: &Arc<Shared>, session: &TargetSession, navigated: FrameNavigated) {
    shared
        .sheets
        .navigated(session, &navigated.frame, &navigated.loader);
    let current_page_id = shared.page_id.borrow().clone();
    let is_main = shared.driver.is_main_frame(session, &navigated.frame) && navigated.main;
    let (is_new_load, flushed_failed, child_main_loader) = {
        let mut control = if is_main {
            Some(shared.control_state.lock().await)
        } else {
            None
        };
        let mut frames = shared.frames.lock().await;
        frames.set_parent(session, &navigated.frame, navigated.parent.as_deref());
        let prev_nav = frames.navigation_of(session, &navigated.frame);
        let is_new = frames.navigated(
            session,
            &navigated.frame,
            &navigated.loader,
            &current_page_id,
        );
        if is_new && let Some(control) = control.as_mut() {
            control.reset_for_navigation(NavigationKey::new(
                current_page_id.clone(),
                &navigated.loader,
            ));
        }
        let child_main_loader = (!is_main && is_new)
            .then(|| {
                frames
                    .navigation_of(session, &navigated.frame)
                    .map(|nav| nav.loader_id)
            })
            .flatten();
        let flushed = is_new
            .then(|| flush_replaced_failed(shared, is_main, prev_nav, &navigated, &current_page_id))
            .flatten();
        (is_new, flushed, child_main_loader)
    };
    if !is_new_load {
        return;
    }
    // A new document in the page's main frame leaves the last one's
    // wall behind, guarded by loader ID so a late `Navigated` for the
    // same document cannot wipe a detected first pass (#4553). Any
    // pending witnessed `Failed` outcome from the replaced document
    // (main or child frame) was flushed above before moving on.
    if let Some((prev_nav, flushed)) = flushed_failed {
        emit_flushed_failed(shared, &prev_nav, &flushed).await;
    }
    if is_main {
        shared.top_frame_walls.lock().await.clear();
        *shared.pending_accept_snapshot.lock().await = None;
        shared.walls.navigated(&navigated.loader);
    } else {
        shared
            .top_frame_walls
            .lock()
            .await
            .retain(|(owner, id, _), _| !(owner == session && id == &navigated.frame));
    }
    let started =
        is_main.then(|| StartedGuard::new(shared.walls.clone(), navigated.loader.clone()));
    let child_guard = child_main_loader.map(|main_loader| {
        shared.walls.child_starting(
            &main_loader,
            session.clone(),
            navigated.frame.clone(),
            navigated.loader.clone(),
        );
        ChildBeginGuard::new(
            shared.walls.clone(),
            session.clone(),
            navigated.frame.clone(),
            navigated.loader.clone(),
        )
    });
    let shared = Arc::clone(shared);
    let session = session.clone();
    let stopping = shared.identity.owner().child_token();
    shared.identity.clone().spawn(async move {
        let _started = started;
        tokio::select! {
            biased;
            () = stopping.cancelled() => {}
            () = begin(&shared, &session, &navigated.frame, &navigated.loader, child_guard) => {}
        }
    });
}

/// Flushes pending witnessed `Failed` consent outcomes for every frame of
/// `detached` before forgetting its frame and stylesheet state.
async fn react_detached(shared: &Arc<Shared>, detached: &TargetSession) {
    let mut to_emit = Vec::new();
    {
        let mut frames = shared.frames.lock().await;
        for (frame, nav) in frames.navigations_of_session(detached) {
            if let Some(flushed) = shared
                .navigation_provenance
                .flush_pending_failed_for_frame(&nav, &frame)
            {
                to_emit.push((nav, flushed));
            }
        }
        frames.forget_session(detached);
    }
    shared
        .top_frame_walls
        .lock()
        .await
        .retain(|(owner, _, _), _| owner != detached);
    shared.walls.child_session_ended(detached);
    shared.sheets.forget_session(detached);
    for (nav, flushed) in to_emit {
        emit_flushed_failed(shared, &nav, &flushed).await;
    }
}

/// Flushes any pending witnessed `Failed` consent outcome for `frame` before
/// forgetting its frame and stylesheet state.
async fn react_frame_detached(
    shared: &Arc<Shared>,
    session: &TargetSession,
    frame: &FrameId,
    removed: bool,
) {
    let mut to_emit = Vec::new();
    {
        let mut frames = shared.frames.lock().await;
        let navs = if removed {
            frames.navigations_of_frame(session, frame)
        } else {
            frames.navigation_of(session, frame).into_iter().collect()
        };
        for nav in navs {
            if let Some(flushed) = shared
                .navigation_provenance
                .flush_pending_failed_for_frame(&nav, frame)
            {
                to_emit.push((nav, flushed));
            }
        }
        frames.forget_frame(session, frame, removed);
    }
    shared
        .top_frame_walls
        .lock()
        .await
        .retain(|(owner, id, _), _| {
            if removed {
                id != frame
            } else {
                !(owner == session && id == frame)
            }
        });
    shared.walls.child_frame_detached(session, frame, removed);
    shared.sheets.forget_frame(session, frame);
    for (nav, flushed) in to_emit {
        emit_flushed_failed(shared, &nav, &flushed).await;
    }
}

/// Records a flushed pending witnessed `Failed` consent Provenance entry.
async fn emit_flushed_failed(shared: &Shared, nav: &NavigationKey, flushed: &FlushedFailedConsent) {
    shared
        .identity
        .metrics()
        .counted_work()
        .count(Row::NavigationProvenanceEntries);
    provenance_with(&shared.trace, || {
        build_flushed_failed_consent_entry(nav, flushed)
    })
    .await;
}

/// Tracks in-flight spawned `answer` tasks per `(TargetSession, FrameId)` so
/// an inline `Message::Outcome` drains fire-and-forget `Sheet`, `Click`, or
/// `Eval` witnesses before recording Provenance.
#[derive(Default)]
struct InFlightAnswers {
    by_frame: BTreeMap<(TargetSession, String), (usize, watch::Sender<usize>)>,
    next_sheet_order: u64,
}

struct InFlightGuard {
    in_flight: Arc<crate::sync::Mutex<InFlightAnswers>>,
    key: (TargetSession, String),
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(mut guard) = self.in_flight.lock_on_drop()
            && let Some((count, tx)) = guard.by_frame.get_mut(&self.key)
        {
            *count = count.saturating_sub(1);
            let next = *count;
            let _ = tx.send(next);
            if next == 0 {
                guard.by_frame.remove(&self.key);
            }
        }
    }
}

fn begin_in_flight(shared: &Shared, frame: &Frame, is_sheet: bool) -> (InFlightGuard, Option<u64>) {
    let key = (frame.session.clone(), frame.id.clone());
    let mut guard = shared.in_flight.lock();
    let sheet_order = is_sheet.then(|| {
        guard.next_sheet_order = guard.next_sheet_order.saturating_add(1);
        guard.next_sheet_order
    });
    if let Some((count, tx)) = guard.by_frame.get_mut(&key) {
        *count += 1;
        let _ = tx.send(*count);
    } else {
        let (tx, _) = watch::channel(1);
        guard.by_frame.insert(key.clone(), (1, tx));
    }
    drop(guard);
    (
        InFlightGuard {
            in_flight: Arc::clone(&shared.in_flight),
            key,
        },
        sheet_order,
    )
}

async fn drain_in_flight(shared: &Shared, frame: &Frame) {
    let key = (frame.session.clone(), frame.id.clone());
    let rx = {
        let guard = shared.in_flight.lock();
        guard
            .by_frame
            .get(&key)
            .filter(|(count, _)| *count > 0)
            .map(|(_, tx)| tx.subscribe())
    };
    if let Some(mut rx) = rx {
        let _ = rx.wait_for(|&count| count == 0).await;
    }
}

/// Whether `frame`'s owning navigation is still active on this page (runner
/// attached, page not parked in the Spare pool, loader not retired/superseded,
/// and `PageId` unchanged). Prevents an idle `SparePageMode::Live` document or
/// closing page from emitting late Provenance or acting after release/teardown.
fn frame_navigation_live(shared: &Shared, frame: &Frame) -> bool {
    shared
        .walls
        .accepts_navigation_loader(&frame.navigation.loader_id)
        && frame.navigation.page_id == *shared.page_id.borrow()
}

/// Takes the message `payload` the runner sent from the world whose
/// context is `context` on `session`.
async fn called(shared: &Arc<Shared>, session: &TargetSession, context: i64, payload: &str) {
    let frame = shared.frames.lock().await.frame_of(session, context);
    let Some(frame) = frame else { return };
    if !frame_navigation_live(shared, &frame) {
        return;
    }
    let Some(message) = Message::read(payload) else {
        tracing::debug!("the Consent prompt runner sent a message the engine does not read");
        return;
    };
    // What the first pass found, and every reported outcome (including a wall
    // left, consent-item diff, Audit entry, Run index update, and Provenance),
    // are taken in the order the runner reported them, before the page's next
    // event, so a call waiting on the pass's `Settled` end observes them all.
    match message {
        Message::Detected | Message::Settled => {
            first_pass(shared, &frame, &message).await;
        }
        Message::Outcome(outcome) => {
            // Wait for any fire-and-forget `Sheet`/`Click`/`Eval` answer task
            // already spawned for this frame so its witness is recorded before
            // `recorded()` decides the C4 slot.
            drain_in_flight(shared, &frame).await;
            if !frame_navigation_live(shared, &frame) {
                return;
            }
            let top_wall = if !main(shared, &frame)
                && matches!(outcome.action, Action::Wall | Action::Accepted)
            {
                take_top_frame_wall(shared, &frame).await
            } else {
                None
            };
            if outcome.action == Action::Wall {
                left_wall(shared, &frame, &outcome, top_wall.as_ref()).await;
            }
            tracing::debug!(action = ?outcome.action, rule = %outcome.rule, "Consent prompt");
            recorded(shared, &frame, &outcome, top_wall.as_ref()).await;
        }
        Message::PersonAnswer {
            url,
            answer,
            rule,
            control_seq,
        } => {
            // The person answered the prompt directly: clear any pending
            // consent wall on this document inline before a subsequent
            // `Navigated` event can commit a wall for the next document, and
            // resolve `(person, before)` inline before navigation or control
            // release can drop them (ADR 0048).
            let _ = shared.walls.take();
            let _ = shared.walls.take_ask();
            let resolved = {
                let control = shared.control_state.lock().await;
                control.resolve_person_answer(
                    &frame.navigation,
                    control_seq,
                    shared.control_holder.borrow().clone(),
                    answer == PersonConsentAnswer::Accepted,
                )
            };
            let shared = Arc::clone(shared);
            let stopping = shared.identity.owner().child_token();
            shared.identity.clone().spawn(async move {
                tokio::select! {
                    biased;
                    () = stopping.cancelled() => {}
                    () = record_person_consent_answer(
                        &shared,
                        &url,
                        answer,
                        &rule,
                        resolved.person,
                        resolved.before,
                    ) => {}
                }
            });
        }
        message => {
            let is_sheet = matches!(message, Message::Sheet { .. });
            let (guard, sheet_order) = begin_in_flight(shared, &frame, is_sheet);
            let shared = Arc::clone(shared);
            let stopping = shared.identity.owner().child_token();
            shared.identity.clone().spawn(async move {
                tokio::select! {
                    biased;
                    () = stopping.cancelled() => {}
                    () = answer(&shared, &frame, message, sheet_order, guard) => {}
                }
            });
        }
    }
}

/// Prepares the out-of-process iframe on `session`, whose target is
/// `target`, a child of `parent`, before it runs.
async fn attach(
    shared: Arc<Shared>,
    parent: TargetSession,
    session: TargetSession,
    target: String,
) {
    shared
        .frames
        .lock()
        .await
        .attach(&parent, &session, target.clone());
    // Register `Attached` before returning to `page_children::follow` so the
    // child frame is tracked before OOPIF resume and main `WaitUntil::Load`.
    let child_guard = ChildSessionGuard::new(shared.walls.clone(), session.clone(), target);
    let events = shared.cdp.consent_events(&session);
    let iframe = CdpPage::of(&shared.driver.on_child(session.clone()));
    let prepared = async {
        iframe.follow_frames_opening().await?;
        prepare(&shared, &iframe).await
    }
    .await;
    match prepared {
        Ok(()) => shared.identity.clone().spawn(listen(
            shared,
            session,
            events,
            SessionGuard::Child {
                _guard: child_guard,
            },
        )),
        Err(failure) => {
            drop(child_guard);
            tracing::debug!(%failure, "an out-of-process iframe was not prepared for the Consent prompt runner");
        }
    }
}

/// Ensures an active baseline is committed for `frame`'s owning main-frame
/// load before [`begin`] sends `START(control_held: true, control_seq)` on any
/// frame (main or child). Returns `None` when the frame's document was
/// superseded while awaiting capture, or `Some((control_held, control_seq))`
/// to pass to `START` (ADR 0048).
async fn prepare_begin_control(
    shared: &Shared,
    session: &TargetSession,
    frame: &str,
    context: ExecutionContextId,
    loader: &str,
) -> Option<(bool, u64)> {
    let mut pending: Option<PendingBaseline> = None;
    let mut attempts = 0usize;
    loop {
        let (capture_nav, capture_epoch, pending_handoff) = {
            let mut control = shared.control_state.lock().await;
            let frames = shared.frames.lock().await;
            if !frames.is_current(session, frame, context, loader) {
                return None;
            }
            let nav = frames.navigation_of(session, frame)?;
            let main_nav = frames.main_navigation().cloned();
            let same_main = main_nav.as_ref() == Some(&nav);
            let live_contexts = if same_main {
                frames.contexts_for_navigation(&nav)
            } else {
                Vec::new()
            };
            drop(frames);
            if !same_main && main_nav.is_some() {
                return None;
            }
            let current_holder = control.observe_holder();
            let Some(holder) = current_holder else {
                return Some((false, control.next_seq()));
            };
            if !same_main {
                return None;
            }
            match control.advance_baseline(nav.clone(), holder.clone(), pending.take(), attempts) {
                BaselineStep::Ready(seq) => {
                    let epoch = control.release_epoch();
                    control.mark_armed(session.clone(), context, epoch);
                    return Some((true, seq));
                }
                BaselineStep::Capture { capture_epoch } => {
                    attempts += 1;
                    let stale_armed = control.stale_armed_contexts(&live_contexts, capture_epoch);
                    let handoff = (!stale_armed.is_empty()).then(|| {
                        let pending_seq = control.commit_pending_handoff(nav.clone(), holder);
                        (pending_seq, stale_armed)
                    });
                    (nav, capture_epoch, handoff)
                }
            }
        };
        if let Some((pending_seq, stale_armed)) = pending_handoff
            && !dispatch_control_command(
                shared,
                ControlDispatch::PendingHandoff,
                pending_seq,
                capture_epoch,
                stale_armed,
            )
            .await
        {
            continue;
        }
        let before = bounded_snapshot_consent_state(&shared.driver).await;
        pending = Some(PendingBaseline {
            navigation: capture_nav,
            capture_epoch,
            state: before,
        });
    }
}

/// Starts the runner in the guard's world of `frame`'s new document on
/// `session`, the document of `loader`, once its binding is there.
async fn begin(
    shared: &Shared,
    session: &TargetSession,
    frame: &str,
    loader: &str,
    mut child_guard: Option<ChildBeginGuard>,
) {
    let made = shared.cdp.guard_world_on((session, frame)).await;
    let Ok(context) = made else { return };
    if !shared
        .frames
        .lock()
        .await
        .document(session, frame, context, loader)
    {
        return;
    }
    if shared
        .cdp
        .bind(session, BINDING, GUARD_WORLD)
        .await
        .is_err()
    {
        return;
    }
    let Some((control_held, control_seq)) =
        prepare_begin_control(shared, session, frame, context, loader).await
    else {
        return;
    };
    let options = json!({
        "binding": BINDING,
        "answering": shared.answering,
        "control_held": control_held,
        "control_seq": control_seq,
    });
    // The runner's start detects in the document from its first script on,
    // apart from the read that judges it once its navigation ended (ADR
    // 0140, open question 3).
    shared
        .identity
        .metrics()
        .counted_work()
        .count(Row::NavigationDetectionReads);
    let driver = &shared.driver;
    match driver.call_in(session, context, START, options).await {
        Ok(Value::String(started)) if started == "started" => {
            if let Some(guard) = child_guard.as_mut() {
                guard.mark_running();
            }
        }
        Ok(Value::String(started)) if started == "absent" => {
            tracing::debug!(
                "a document's guard world never ran the Consent prompt runner's bundle"
            );
        }
        Err(unanswered) if unanswered.is_world_gone() => {
            shared.cdp.forget_guard_world_on((session, frame), context);
        }
        _ => {}
    }
}

/// Carries out `message` of the runner in `frame`, and answers it.
async fn answer(
    shared: &Shared,
    frame: &Frame,
    message: Message,
    sheet_order: Option<u64>,
    in_flight: InFlightGuard,
) {
    let (id, value) = match message {
        Message::Click { id, handle } => (id, answer_click(shared, frame, handle).await),
        Message::Eval { id, snippet, code } => {
            (id, answer_eval(shared, frame, snippet, code).await)
        }
        Message::Sheet { id, text } => {
            // A sheet for a document that went is never written into the
            // frame's next one; while a person holds Live view control, only
            // empty unprehide clears are permitted (ADR 0048).
            let is_clear = text.trim().is_empty();
            let mut allowed = is_clear || shared.control_holder.borrow().is_none();
            if allowed && current(shared, frame).await {
                allowed = is_clear || shared.control_holder.borrow().is_none();
                if allowed {
                    match shared
                        .sheets
                        .set_consent((&frame.session, &frame.id), text, sheet_order)
                        .await
                    {
                        Ok(ConsentSheetOutcome::Stale) => {}
                        Ok(
                            ConsentSheetOutcome::Written(effective_consent)
                            | ConsentSheetOutcome::Unchanged(effective_consent),
                        ) => {
                            let is_final =
                                shared.answering && is_final_hide_sheet(&effective_consent);
                            shared.navigation_provenance.apply_final_hide_witness(
                                &frame.navigation,
                                &frame.id,
                                sheet_order,
                                is_final,
                            );
                        }
                        Ok(ConsentSheetOutcome::DeferredWhileLifted(effective_consent)) => {
                            // Defer recording `EffectiveFinalHide` until `restore()` actually
                            // writes the stylesheet over CDP; if the deferred update cleared
                            // the sheet to non-hiding, revoke any prior witness now since
                            // the lifted sheet is already empty and will stay empty. When
                            // the deferred update IS a final-hide sheet, hold `in_flight`
                            // and defer `ANSWER(true)` until the active lift's `restore()`
                            // completes and applies `EffectiveFinalHide`, so JS cannot emit
                            // `Outcome(Hidden)` before the witness exists.
                            if !shared.answering || !is_final_hide_sheet(&effective_consent) {
                                shared.navigation_provenance.apply_final_hide_witness(
                                    &frame.navigation,
                                    &frame.id,
                                    sheet_order,
                                    false,
                                );
                            } else {
                                let mut lift_rx = shared.lift_active.subscribe();
                                let _ = lift_rx.wait_for(|&active| !active).await;
                            }
                        }
                        Err(failure) => {
                            tracing::debug!(%failure, "the Consent prompt runner's hiding sheet was not set");
                        }
                    }
                }
            }
            (id, json!(allowed))
        }
        Message::Wall { id, selector, .. } => {
            let reply = wall_answer(shared, frame, selector.as_deref()).await;
            (id, json!(reply))
        }
        Message::FramePrompt { id, pays, .. } => {
            let reply = frame_prompt_answer(shared, frame, pays).await;
            (id, json!(reply))
        }
        Message::Outcome(_)
        | Message::PersonAnswer { .. }
        | Message::Detected
        | Message::Settled => return,
    };
    // Witness recording for this message is complete; release the barrier
    // before sending the JS reply so a queued `Message::Outcome` proceeds
    // immediately without waiting on the JS round-trip.
    drop(in_flight);
    let _ = shared
        .driver
        .call_in(
            &frame.session,
            frame.context,
            ANSWER,
            json!({ "id": id, "value": value }),
        )
        .await;
}

/// The engine's answer to a runner click request in `frame`.
async fn answer_click(shared: &Shared, frame: &Frame, handle: u64) -> Value {
    if !shared.answering {
        return json!(false);
    }
    match click(shared, frame, handle).await {
        ClickOutcome::Landed => {
            shared.navigation_provenance.record_witness(
                &frame.navigation,
                RunnerInterventionWitness::DeliveredInput {
                    frame_id: frame.id.clone(),
                },
            );
            json!(true)
        }
        ClickOutcome::Failed => json!(false),
        ClickOutcome::Paused => json!("paused"),
    }
}

/// The engine's answer to a runner main-world eval request in `frame`.
async fn answer_eval(shared: &Shared, frame: &Frame, snippet: String, code: String) -> Value {
    if !shared.answering || bundle::world(&snippet) != Some(World::Main) {
        return json!(false);
    }
    if shared.control_holder.borrow().is_some() {
        return json!("paused");
    }
    let ran = main_world(shared, frame, &code).await.unwrap_or(false);
    if ran {
        if is_vendor_state_changing_snippet(&snippet) {
            shared.navigation_provenance.record_witness(
                &frame.navigation,
                RunnerInterventionWitness::VendorStateChange {
                    frame_id: frame.id.clone(),
                    detail: snippet,
                },
            );
        }
        json!(true)
    } else if shared.control_holder.borrow().is_some() {
        json!("paused")
    } else {
        json!(false)
    }
}

/// The engine's answer to a top-frame consent wall in `frame`'s document:
/// tries authorized reading (`wall.domains`) first when content is served,
/// accepts only while answering is enabled and `consent.domains` approves,
/// and returns `block` otherwise (ADRs 0048 & 0052; #4925).
async fn wall_answer(shared: &Shared, frame: &Frame, selector: Option<&str>) -> &'static str {
    if shared.control_holder.borrow().is_some() {
        return "paused";
    }
    let needs_url = shared
        .wall_policy
        .as_ref()
        .is_some_and(WallPolicy::has_any_allowance)
        || (shared.answering && shared.approval.is_some());
    if !needs_url {
        return "block";
    }
    let url = document_url_in(shared, &frame.session, frame.context).await;
    if shared.control_holder.borrow().is_some() {
        return "paused";
    }
    let Some(url) = url else {
        return "block";
    };
    eval_wall_decision(
        shared,
        TopDocument {
            session: &frame.session,
            frame: &frame.id,
            context: frame.context,
        },
        &url,
        selector,
    )
    .await
}

/// Top-document session, frame, and isolated guard-world context in which a
/// Consent wall decision runs (#4925).
struct TopDocument<'a> {
    session: &'a TargetSession,
    frame: &'a FrameId,
    context: ExecutionContextId,
}

/// Result of checking whether `wall.domains` allows reading past a top-frame
/// Consent wall (ADR 0052; #4925).
enum WallAllowanceOutcome {
    /// Content was served and the overlay was handled under `wall.domains`.
    Read,
    /// Live view control was taken while checking the served document.
    Paused,
    /// `wall.domains` did not resolve the wall; fall through to approval/block.
    FallThrough,
}

/// Records Provenance and per-run Audit entries for an authorized `wall.domains`
/// Consent wall read (ADR 0052; #4925).
async fn record_wall_allowance(shared: &Shared, top_url: &str, domain: &str, actions: &[&str]) {
    let marker = WallMarker {
        kind: WallKind::ConsentWall,
        vendor: None,
    };
    let page_id = shared.page_id.borrow().clone();
    provenance_with(&shared.trace, || {
        json!({
            "action": "wall_allowance",
            "page_id": page_id,
            "session_id": shared.session_id,
            "url": top_url,
            "domain": domain,
            "wall": marker,
            "actions": actions,
        })
    })
    .await;
    if shared.run_walls.mark_audited(domain) {
        let origin = Origin {
            actor: Actor::Engine,
            surface: None,
            layer: shared.wall_domains_layer,
            run_id: Some(shared.identity.id().clone()),
        };
        let now =
            Timestamp::try_from(shared.identity.point_in_time()).unwrap_or(Timestamp::UNIX_EPOCH);
        if let Err(error) = shared
            .audit
            .record(
                &origin,
                &WALL_ALLOWANCE_USED,
                json!({
                    "domain": domain,
                    "kind": WallKind::ConsentWall,
                    "actions": actions,
                }),
                now,
            )
            .await
        {
            tracing::warn!(%error, "could not record consent wall allowance in Audit log");
        }
    }
}

/// Applies `wall.domains` authorized reading for `top_url` when allowed and
/// the served document does not withhold content (ADRs 0048 & 0052; #4925).
async fn try_wall_allowance(
    shared: &Shared,
    top: TopDocument<'_>,
    top_url: &str,
    overlay_selector: Option<&str>,
) -> WallAllowanceOutcome {
    let (Some(policy), Some(domain)) = (&shared.wall_policy, domain_key(top_url)) else {
        return WallAllowanceOutcome::FallThrough;
    };
    if !policy.is_allowed(&domain) {
        return WallAllowanceOutcome::FallThrough;
    }
    let served = read_served_content(shared, top.session, top.context, overlay_selector).await;
    if shared.control_holder.borrow().is_some() {
        return WallAllowanceOutcome::Paused;
    }
    let Some(served) = served else {
        return WallAllowanceOutcome::FallThrough;
    };
    if goodfetch_clean_up_rules::walls::withholds_content(
        true,
        served.paid_section_empty,
        served.main_words,
    ) {
        return WallAllowanceOutcome::FallThrough;
    }
    let mut actions = vec!["read_served"];
    if let Some(sel) = overlay_selector.filter(|s| !s.trim().is_empty()) {
        let css = format!(
            "{sel} {{ display: none !important; z-index: -1 !important; pointer-events: none !important; }}"
        );
        if shared
            .sheets
            .append_consent((top.session, top.frame), css)
            .await
            .is_ok()
        {
            actions.push("hidden");
        }
    }
    let _ = shared
        .driver
        .call_in(top.session, top.context, UNLOCK_WALL, Value::Null)
        .await;
    if let Some(tag) = &shared.on_wall_cache_tag {
        tag(&domain);
    }
    record_wall_allowance(shared, top_url, &domain, &actions).await;
    WallAllowanceOutcome::Read
}

/// Evaluates ADR 0048 & ADR 0052's precedence for a top-document Consent wall:
/// 1. If `wall.domains` allows the domain (and `wall.denied_domains` does not)
///    and the served top document does NOT withhold content, hides the overlay
///    via `Sheets`, lifts scroll locks via `walls::UNLOCK_WALL`, tags the
///    pending Response cache entry, records `wall_allowance` Provenance +
///    `WALL_ALLOWANCE_USED` Audit (once per `(run, domain)`), and returns
///    `"read"`.
/// 2. Otherwise accepts ONLY when `shared.answering` and `consent.domains`
///    covers `top_url` (capturing `pending_accept_snapshot`).
/// 3. Otherwise returns `"block"`.
async fn eval_wall_decision(
    shared: &Shared,
    top: TopDocument<'_>,
    top_url: &str,
    overlay_selector: Option<&str>,
) -> &'static str {
    if shared.control_holder.borrow().is_some() {
        return "paused";
    }
    match try_wall_allowance(shared, top, top_url, overlay_selector).await {
        WallAllowanceOutcome::Read => return "read",
        WallAllowanceOutcome::Paused => return "paused",
        WallAllowanceOutcome::FallThrough => {}
    }
    if shared.control_holder.borrow().is_some() {
        return "paused";
    }
    let approved = shared.answering
        && shared
            .approval
            .as_ref()
            .is_some_and(|approval| approval.covers(top_url).is_some());
    if approved {
        let before = snapshot_consent_state(&shared.driver).await;
        if shared.control_holder.borrow().is_some() {
            return "paused";
        }
        *shared.pending_accept_snapshot.lock().await = before;
        "accept"
    } else {
        "block"
    }
}

/// Reads served main-content word count (excluding `overlay_selector`) and
/// JSON-LD paid section emptiness in the top document's isolated guard world.
async fn read_served_content(
    shared: &Shared,
    top_session: &TargetSession,
    top_context: ExecutionContextId,
    overlay_selector: Option<&str>,
) -> Option<ServedContentRead> {
    let arg = overlay_selector.map_or(Value::Null, |sel| Value::String(sel.to_owned()));
    let value = shared
        .driver
        .call_in(top_session, top_context, SERVED_CONTENT_READ, arg)
        .await
        .ok()?;
    serde_json::from_value(value).ok()
}

/// Evaluates a child-frame Consent prompt with no refusal against the top
/// document's clipped viewport geometry and payment rule (#4925):
/// - non-obstructing, non-paying child frame -> `"hide"` if answering & visible,
///   else `"left"`;
/// - obstructing or visible paying child frame -> top-document `wall_policy` ->
///   `approval` -> `"block"` flow pinned to the top document's loader & domain.
async fn frame_prompt_answer(shared: &Shared, frame: &Frame, pays: bool) -> &'static str {
    if shared.control_holder.borrow().is_some() {
        return "paused";
    }
    let obstruction = measure_frame_obstruction(shared, frame).await;
    if shared.control_holder.borrow().is_some() {
        return "paused";
    }
    let Some(obstruction) = obstruction else {
        return "left";
    };
    let is_wall = obstruction.obstructs || (pays && obstruction.visible);
    if !is_wall {
        return if shared.answering && obstruction.visible {
            "hide"
        } else {
            "left"
        };
    }
    let main_doc = shared.frames.lock().await.main_frame_document();
    if shared.control_holder.borrow().is_some() {
        return "paused";
    }
    let (top_url, top_domain, main_loader, reply) = match main_doc {
        Some((main_session, main_frame, main_ctx, main_loader)) => {
            let main_context = match main_ctx {
                Some(ctx) => Some(ctx),
                None => shared
                    .cdp
                    .guard_world_on((&main_session, &main_frame))
                    .await
                    .ok(),
            };
            if shared.control_holder.borrow().is_some() {
                return "paused";
            }
            let top_url = match main_context {
                Some(ctx) => document_url_in(shared, &main_session, ctx).await,
                None => None,
            };
            if shared.control_holder.borrow().is_some() {
                return "paused";
            }
            let top_domain = top_url.as_deref().and_then(domain_key);
            let reply = match (main_context, top_url.as_deref()) {
                (Some(ctx), Some(url)) => {
                    eval_wall_decision(
                        shared,
                        TopDocument {
                            session: &main_session,
                            frame: &main_frame,
                            context: ctx,
                        },
                        url,
                        obstruction.selector.as_deref(),
                    )
                    .await
                }
                _ => "block",
            };
            (top_url, top_domain, Some(main_loader), reply)
        }
        None => (None, None, shared.walls.current_loader(), "block"),
    };
    if reply != "read" && shared.control_holder.borrow().is_some() {
        if reply == "accept" {
            *shared.pending_accept_snapshot.lock().await = None;
        }
        return "paused";
    }
    if !matches!(reply, "read" | "paused")
        && let Some(loader) = main_loader
    {
        shared.top_frame_walls.lock().await.insert(
            (frame.session.clone(), frame.id.clone(), frame.context),
            TopFrameWall {
                loader,
                url: top_url,
                domain: top_domain,
            },
        );
    }
    reply
}

/// Projects `frame` through each owner `<iframe>` in [`Frames::owner_chain_with_host`]
/// up to the top document, intersecting with clipping ancestors and viewport at
/// each level (#4925).
async fn measure_frame_obstruction(shared: &Shared, frame: &Frame) -> Option<TopDocObstruction> {
    let chain = shared.frames.lock().await.owner_chain_with_host(frame)?;
    if chain.is_empty() {
        return None;
    }
    let total_hops = chain.len();
    let mut inner_rect: Option<FrameRect> = None;
    let mut last = None;
    for (hop, (owner_session, owner_frame, child_frame)) in chain.into_iter().enumerate() {
        let is_top = hop + 1 == total_hops;
        let owner_context = match shared
            .frames
            .lock()
            .await
            .context(&owner_session, &owner_frame)
        {
            Some(ctx) => ctx,
            None => shared
                .cdp
                .guard_world_on((&owner_session, &owner_frame))
                .await
                .ok()?,
        };
        let measured = shared
            .cdp
            .frame_owner_rect(
                (&owner_session, &child_frame),
                owner_context,
                inner_rect.as_ref(),
                is_top,
            )
            .await
            .ok()?;
        if !measured.visible {
            return Some(evaluate_top_doc_rect(&measured));
        }
        inner_rect = Some(FrameRect {
            left: measured.left,
            top: measured.top,
            right: measured.right,
            bottom: measured.bottom,
        });
        last = Some(measured);
    }
    last.as_ref().map(evaluate_top_doc_rect)
}

/// Takes any verified top-document wall context recorded for `frame` when the
/// page's main document loader still matches, ensuring unverified subframe
/// `Outcome(Wall)` events stay ignored while verified obstructing child frames
/// pin their wall to the live top document (#4925).
async fn take_top_frame_wall(shared: &Shared, frame: &Frame) -> Option<TopFrameWall> {
    let entry = shared.top_frame_walls.lock().await.remove(&(
        frame.session.clone(),
        frame.id.clone(),
        frame.context,
    ))?;
    let current_main_loader = shared
        .frames
        .lock()
        .await
        .main_frame_document()
        .map(|(_, _, _, loader)| loader)
        .or_else(|| shared.walls.current_loader());
    (current_main_loader.as_deref() == Some(entry.loader.as_str())).then_some(entry)
}

/// The URL of the document in `session` whose guard world is `context`.
async fn document_url_in(
    shared: &Shared,
    session: &TargetSession,
    context: ExecutionContextId,
) -> Option<String> {
    match shared
        .driver
        .call_in(
            session,
            context,
            "function url() { return location.href; }",
            Value::Null,
        )
        .await
    {
        Ok(Value::String(url)) => Some(url),
        _ => None,
    }
}

fn map_outcome_kind(action: Action) -> ConsentOutcomeKind {
    match action {
        Action::Refused => ConsentOutcomeKind::Refused,
        Action::Hidden => ConsentOutcomeKind::Hidden,
        Action::Left => ConsentOutcomeKind::Left,
        Action::Failed => ConsentOutcomeKind::Failed,
        Action::Accepted => ConsentOutcomeKind::Accepted,
        Action::Wall => ConsentOutcomeKind::Wall,
    }
}

/// Records the consent-wall acceptance diff (witnessing `VendorStateChange`
/// when cookies/storage changed) and writes the mandatory Audit log entry
/// (ADR 0048; #2380).
async fn record_accepted_wall(
    shared: &Shared,
    frame: &Frame,
    url: &str,
) -> Option<(Option<String>, goodfetch_protocol::settings::SettingsLayer)> {
    let approval = shared.approval.as_ref()?;
    let domain = approval.covers(url).or_else(|| domain_key(url));
    if let Some(domain_name) = &domain {
        if record_accepted_consent_diff(shared, domain_name).await {
            shared.navigation_provenance.record_witness(
                &frame.navigation,
                RunnerInterventionWitness::VendorStateChange {
                    frame_id: frame.id.clone(),
                    detail: format!("storage_diff:{domain_name}"),
                },
            );
        }
        if let Some(persist) = &shared.on_source_changed {
            persist().await;
        }
        let origin = Origin {
            actor: Actor::Engine,
            surface: None,
            layer: Some(approval.layer),
            run_id: Some(shared.identity.id().clone()),
        };
        let now =
            Timestamp::try_from(shared.identity.point_in_time()).unwrap_or(Timestamp::UNIX_EPOCH);
        if let Err(error) = shared
            .audit
            .record(
                &origin,
                &CONSENT_WALL_ACCEPTED,
                json!({
                    "domain": domain_name,
                    "session_id": shared.session_id,
                    "key": CONSENT_DOMAINS.name,
                    "layer": approval.layer,
                    "url": url,
                }),
                now,
            )
            .await
        {
            tracing::warn!(%error, "could not record consent wall acceptance in Audit log");
        }
    }
    Some((domain, approval.layer))
}

/// Records `outcome` in `navigation_provenance`, serializing `Action::Failed`
/// against `shared.frames` so a concurrent OOPIF detach or navigation cannot
/// interleave a zombie `pending_failed_extra` entry. Drops `shared.frames`
/// before returning so no lock is held across `.await`.
async fn record_outcome_decision(
    shared: &Shared,
    frame: &Frame,
    outcome: &Outcome,
    verification: ConsentVerification,
) -> (ConsentEmissionDecision, Option<FlushedFailedConsent>) {
    if outcome.action != Action::Failed {
        let decision = shared.navigation_provenance.record_consent_outcome(
            &frame.navigation,
            frame.id.clone(),
            outcome.url.clone(),
            map_outcome_kind(outcome.action),
            outcome.rule.clone(),
            verification,
        );
        return (decision, None);
    }
    let frames = shared.frames.lock().await;
    let decision = shared.navigation_provenance.record_consent_outcome(
        &frame.navigation,
        frame.id.clone(),
        outcome.url.clone(),
        ConsentOutcomeKind::Failed,
        outcome.rule.clone(),
        verification,
    );
    let frame_stale = frames.context(&frame.session, &frame.id) != Some(frame.context)
        || frames
            .main_navigation()
            .is_some_and(|current| current != &frame.navigation);
    let flushed = if decision.slot.is_none() && frame_stale {
        shared
            .navigation_provenance
            .flush_pending_failed_for_frame(&frame.navigation, &frame.id)
    } else {
        None
    };
    drop(frames);
    (decision, flushed)
}

/// Records `outcome`, what the runner did with a prompt of `frame`'s
/// document, in the Run trace's Provenance through the canonical C4 owner
/// (`navigation_provenance`), preserving Audit log and Run index obligations
/// even when `provenance.log` is disabled or the navigation already used its
/// conditional consent slot (ADR 0048, ADR 0140 Q4 & E5).
async fn recorded(
    shared: &Shared,
    frame: &Frame,
    outcome: &Outcome,
    top_wall: Option<&TopFrameWall>,
) {
    let mut accepted_meta: Option<(Option<String>, goodfetch_protocol::settings::SettingsLayer)> =
        None;
    let mut wall_rule: Option<&'static str> = None;
    match outcome.action {
        Action::Accepted => {
            let effective_url = top_wall
                .and_then(|wall| wall.url.as_deref())
                .unwrap_or(&outcome.url);
            accepted_meta = record_accepted_wall(shared, frame, effective_url).await;
        }
        Action::Wall => {
            if main(shared, frame) || top_wall.is_some() {
                *shared.pending_accept_snapshot.lock().await = None;
            }
            let rule = outcome
                .reason
                .unwrap_or(messages::WallReason::Covers)
                .rule();
            wall_rule = Some(rule);
            // "Needs you" offers the domain for `consent.domains`. Only main
            // frames or child frames verified as obstructing/paying top-doc
            // walls record in the Run index (#4925, #4927).
            let wall_domain = if main(shared, frame) {
                domain_key(&outcome.url)
            } else {
                top_wall.and_then(|wall| wall.domain.clone())
            };
            if let Some(domain) = wall_domain
                && let Err(error) = shared
                    .run_index
                    .record_consent_wall(&shared.identity, domain)
                    .await
            {
                tracing::warn!(%error, "the Run index did not record the consent wall: \"Needs you\" does not offer its domain");
            }
        }
        Action::Refused | Action::Hidden | Action::Left | Action::Failed => {}
    }

    let verification = ConsentVerification::from(outcome.verified);
    let (decision, flushed_failed) =
        record_outcome_decision(shared, frame, outcome, verification).await;
    if let Some(flushed) = flushed_failed {
        emit_flushed_failed(shared, &frame.navigation, &flushed).await;
        return;
    }
    let Some(slot) = decision.slot else {
        return;
    };
    shared
        .identity
        .metrics()
        .counted_work()
        .count(Row::NavigationProvenanceEntries);
    provenance_with(&shared.trace, || {
        let mut entry = json!({
            "action": "consent",
            "page_id": &frame.navigation.page_id,
            "loader_id": &frame.navigation.loader_id,
            "frame_id": &frame.id,
            "url": outcome.url,
            "answer": outcome.action,
            "rule": outcome.rule,
            "actor": ProvenanceActor::Runner,
            "verification": verification,
            "witnessed_intervention": decision.witnessed_intervention,
            "proves_visitor_choice": decision.proves_visitor_choice,
            "slot": slot,
        });
        if let Some(verified) = outcome.verified {
            entry["verified"] = json!(verified);
        }
        if let Some(reason) = outcome.reason {
            entry["reason"] = json!(reason);
        }
        if decision.ordered_outcomes.len() > 1 {
            entry["outcomes"] = json!(&decision.ordered_outcomes);
        }
        if let Some((domain, layer)) = accepted_meta {
            entry["domain"] = json!(domain);
            entry["approval"] = json!({ "key": CONSENT_DOMAINS.name, "layer": layer });
        }
        if let Some(rule) = wall_rule {
            entry["cause"] = json!(goodfetch_protocol::block::BlockCause::ConsentRequired);
            entry["block_rule"] = json!(rule);
        }
        if let Some(prefs) = &decision.site_preferences {
            entry["site_preferences"] = json!(prefs);
        }
        entry
    })
    .await;
}

/// Captures a bounded post-acceptance snapshot against `before` and records any
/// consent-set cookies or `localStorage` entries for `domain`, returning `true`
/// when at least one consent item changed (a `VendorStateChange` witness).
/// Marks `domain`'s consent scope unconfirmed when `before` is missing or the
/// post-acceptance snapshot fails or times out so unsafe saves are withheld
/// without stalling `Message::Settled` (ADR 0048; #4785).
async fn record_consent_diff_from(
    shared: &Shared,
    domain: &str,
    before: Option<crate::cdp::carried::Carried>,
) -> bool {
    let Some(before) = before else {
        shared
            .accepted_consent
            .lock()
            .await
            .mark_scope_unconfirmed(domain);
        tracing::debug!(
            %domain,
            "missing pre-acceptance consent snapshot; marking consent scope unconfirmed"
        );
        return false;
    };
    match tokio::time::timeout(SNAPSHOT_TIMEOUT, snapshot_consent_state(&shared.driver)).await {
        Ok(Some(after)) => {
            let diff = crate::cdp::carried::Carried::diff_consent_items(&before, &after);
            let changed = !diff.is_empty();
            shared.accepted_consent.lock().await.record(domain, diff);
            changed
        }
        Ok(None) => {
            shared
                .accepted_consent
                .lock()
                .await
                .mark_scope_unconfirmed(domain);
            tracing::debug!(
                %domain,
                "post-acceptance consent snapshot returned no state; marking consent scope unconfirmed"
            );
            false
        }
        Err(_) => {
            shared
                .accepted_consent
                .lock()
                .await
                .mark_scope_unconfirmed(domain);
            tracing::debug!(
                %domain,
                "timed out capturing post-acceptance consent state snapshot; marking consent scope unconfirmed"
            );
            false
        }
    }
}

/// Captures a bounded post-acceptance snapshot for an automated consent-wall
/// acceptance (`pending_accept_snapshot`) and records any consent-set cookies
/// or `localStorage` entries for `domain` (ADR 0048; #4785).
async fn record_accepted_consent_diff(shared: &Shared, domain: &str) -> bool {
    let before = shared.pending_accept_snapshot.lock().await.take();
    record_consent_diff_from(shared, domain, before).await
}

/// Whether `frame` is the page's main frame.
fn main(shared: &Shared, frame: &Frame) -> bool {
    shared.driver.is_main_frame(&frame.session, &frame.id)
}

/// Whether `frame`'s document is its frame's current one.
async fn current(shared: &Shared, frame: &Frame) -> bool {
    shared
        .frames
        .lock()
        .await
        .context(&frame.session, &frame.id)
        == Some(frame.context)
}

/// Keeps the wall `outcome` left in `frame`'s document for the page's next
/// call, when that document is the page's main frame's current one or when
/// `frame` was verified as a top-document obstructing/paying child frame
/// (#4925).
async fn left_wall(
    shared: &Shared,
    frame: &Frame,
    outcome: &Outcome,
    top_wall: Option<&TopFrameWall>,
) {
    let rule = outcome
        .reason
        .unwrap_or(messages::WallReason::Covers)
        .rule();
    let frames = shared.frames.lock().await;
    let current = frames.context(&frame.session, &frame.id) == Some(frame.context);
    let loader = frames.loader(&frame.session, &frame.id);
    drop(frames);
    if !current {
        return;
    }
    if main(shared, frame) {
        if let Some(loader) = loader {
            if shared.ask_on_wall
                && let Some(domain) = domain_key(&outcome.url)
            {
                shared.walls.put_ask(Wall { loader, rule }, domain);
            } else {
                shared.walls.put(Wall { loader, rule });
            }
        }
    } else if let Some(top_wall) = top_wall {
        let loader = top_wall.loader.clone();
        if shared.ask_on_wall
            && let Some(domain) = &top_wall.domain
        {
            shared.walls.put_ask(Wall { loader, rule }, domain.clone());
        } else {
            shared.walls.put(Wall { loader, rule });
        }
    }
}

/// Takes what the runner's first pass on `frame`'s document reported,
/// `message`: in the page's main frame, a prompt found makes the page's
/// calls wait for the pass's end; the pass's end lets them go, and starts
/// live hiding on the document, which waited for it (ADR 0048).
async fn first_pass(shared: &Shared, frame: &Frame, message: &Message) {
    let (current, loader) = {
        let frames = shared.frames.lock().await;
        (
            frames.context(&frame.session, &frame.id) == Some(frame.context),
            frames.loader(&frame.session, &frame.id),
        )
    };
    if !current {
        return;
    }
    let main = main(shared, frame);
    match message {
        Message::Detected => {
            if let Some(loader) = loader {
                shared
                    .sheets
                    .consent_detected(&frame.session, &frame.id, Some(&loader));
                if main {
                    shared.walls.detected_for(&loader);
                }
            }
        }
        Message::Settled => {
            if let Some(flushed) = shared
                .navigation_provenance
                .flush_pending_failed_for_frame(&frame.navigation, &frame.id)
            {
                emit_flushed_failed(shared, &frame.navigation, &flushed).await;
            }
            if let Some(loader) = loader.as_deref() {
                if main {
                    shared.walls.settled_for(loader);
                } else {
                    shared
                        .walls
                        .child_settled(&frame.session, &frame.id, loader);
                }
            }
            if let Err(failure) = shared
                .sheets
                .release(&frame.session, &frame.id, loader.as_deref())
                .await
            {
                tracing::debug!(%failure, "live hiding did not start on a document after the Consent prompt runner's first pass");
            }
        }
        _ => {}
    }
}

/// Records a person's own consent answer made while holding Live view control
/// in Provenance and the Audit log, scoped strictly to this Session without
/// widening `consent.domains` (ADR 0048).
async fn record_person_consent_answer(
    shared: &Shared,
    url: &str,
    answer: PersonConsentAnswer,
    rule: &str,
    person: Option<String>,
    before: Option<crate::cdp::carried::Carried>,
) {
    let grant_id = person
        .as_deref()
        .and_then(|who| who.strip_prefix("grant:"))
        .map(ToOwned::to_owned);
    let domain = domain_key(url);
    let answer_str = match answer {
        PersonConsentAnswer::Accepted => "accepted_by_person",
        PersonConsentAnswer::Refused => "refused_by_person",
    };
    if answer == PersonConsentAnswer::Accepted
        && let Some(domain_name) = domain.as_deref()
    {
        record_consent_diff_from(shared, domain_name, before).await;
        if let Some(persist) = &shared.on_source_changed {
            persist().await;
        }
    }
    let mut entry = json!({
        "action": "consent",
        "page_id": shared.page_id.borrow().clone(),
        "session_id": shared.session_id,
        "url": url,
        "answer": answer_str,
        "rule": rule,
        "scope": "session",
    });
    if let Some(domain_name) = &domain {
        entry["domain"] = json!(domain_name);
    }
    if let Some(who) = &person {
        entry["person"] = json!(who);
    }
    if let Some(grant) = &grant_id {
        entry["grant_id"] = json!(grant);
    }
    shared
        .identity
        .metrics()
        .counted_work()
        .count(Row::NavigationProvenanceEntries);
    provenance_with(&shared.trace, || entry).await;

    let origin = Origin {
        actor: person.map_or(Actor::Engine, |name| Actor::Person { name }),
        surface: None,
        layer: None,
        run_id: Some(shared.identity.id().clone()),
    };
    let mut audit_details = json!({
        "domain": domain,
        "session_id": shared.session_id,
        "url": url,
        "answer": answer_str,
        "scope": "session",
    });
    if let Some(grant) = &grant_id {
        audit_details["grant_id"] = json!(grant);
    }
    let now = Timestamp::try_from(shared.identity.point_in_time()).unwrap_or(Timestamp::UNIX_EPOCH);
    if let Err(error) = shared
        .audit
        .record(&origin, &CONSENT_WALL_ACCEPTED, audit_details, now)
        .await
    {
        tracing::warn!(%error, "could not record person's consent answer in Audit log");
    }
}

/// Disarms the guard listener armed by `guard::check_element` on an aborted
/// click path while `frame`'s document is still tracked (avoiding a `GRACE`
/// timeout stall on an already-detached or navigated-away frame/OOPIF).
async fn disarm_if_current(shared: &Shared, frame: &Frame, element: &Element<'_>) {
    if current(shared, frame).await {
        let _ = tokio::time::timeout(GRACE, guard::landed_on(&shared.driver, element)).await;
    }
}

/// Restores hiding sheets lifted for a child-frame click and records
/// `EffectiveFinalHide` witnesses for any restored final-hide consent sheet
/// whose document loader is still current.
async fn restore_lifted_sheets(shared: &Shared) {
    let restored = shared.sheets.restore().await;
    if !shared.answering || restored.is_empty() {
        return;
    }
    let frames = shared.frames.lock().await;
    for entry in restored {
        if is_final_hide_sheet(&entry.effective_consent)
            && entry.loader.as_deref().is_none_or(|loader| {
                frames.loader(&entry.session, &entry.frame_id).as_deref() == Some(loader)
            })
            && let Some(navigation) = frames.navigation_of(&entry.session, &entry.frame_id)
        {
            shared.navigation_provenance.apply_final_hide_witness(
                &navigation,
                &entry.frame_id,
                entry.order,
                true,
            );
        }
    }
}

/// Outcome of attempting one guard-backed trusted click for the Consent prompt
/// runner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClickOutcome {
    Landed,
    Failed,
    Paused,
}

/// Outcome of delivering one pointer click to a `Readiness::Ready` element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadyClickOutcome {
    Landed,
    Suppressed,
    Uncertain,
    Paused,
}

/// Outcome of moving the pointer until it reaches a child-frame click target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReachOutcome {
    Reached,
    NotReached,
    Paused,
}

/// Outcome of computing a child frame's viewport offset relative to the page.
#[derive(Clone, Copy, Debug, PartialEq)]
enum OffsetOutcome {
    Origin(f64, f64),
    Unavailable,
    Paused,
}

/// Delivers one pointer click to a `Readiness::Ready` element at `(x, y)` in
/// `frame`, lifting hiding sheets while reaching and pressing, disarming the
/// guard listener on every abort path while `frame` remains current (ADR 0048),
/// and restoring lifted sheets before returning.
async fn deliver_ready_click(
    shared: &Shared,
    frame: &Frame,
    element: &Element<'_>,
    (x, y): (f64, f64),
    end: tokio::time::Instant,
) -> ReadyClickOutcome {
    if shared.control_holder.borrow().is_some() {
        disarm_if_current(shared, frame, element).await;
        return ReadyClickOutcome::Paused;
    }
    let Some(chain) = shared.frames.lock().await.owner_chain(frame) else {
        let paused = shared.control_holder.borrow().is_some();
        disarm_if_current(shared, frame, element).await;
        return if paused {
            ReadyClickOutcome::Paused
        } else {
            ReadyClickOutcome::Uncertain
        };
    };
    let (dx, dy) = match offset(shared, &chain).await {
        OffsetOutcome::Origin(dx, dy) => (dx, dy),
        OffsetOutcome::Paused => {
            disarm_if_current(shared, frame, element).await;
            return ReadyClickOutcome::Paused;
        }
        OffsetOutcome::Unavailable => {
            let paused = shared.control_holder.borrow().is_some();
            disarm_if_current(shared, frame, element).await;
            return if paused {
                ReadyClickOutcome::Paused
            } else {
                ReadyClickOutcome::Uncertain
            };
        }
    };
    if shared.control_holder.borrow().is_some() {
        disarm_if_current(shared, frame, element).await;
        return ReadyClickOutcome::Paused;
    }
    let lift_guard = (!main(shared, frame)).then(|| begin_lift(shared));
    shared.sheets.lift(&frame.session, &frame.id).await;
    let reach_outcome = if shared.control_holder.borrow().is_some() {
        ReachOutcome::Paused
    } else if chain.is_empty() {
        ReachOutcome::Reached
    } else {
        reach(shared, element, (x + dx, y + dy), end).await
    };
    let paused_before_press =
        reach_outcome == ReachOutcome::Paused || shared.control_holder.borrow().is_some();
    let pressed = if reach_outcome == ReachOutcome::Reached && !paused_before_press {
        shared.cdp.pointer_press(x + dx, y + dy).await
    } else {
        Ok(())
    };
    // Disarm the armed guard listener on every exit path after
    // `Readiness::Ready` (`paused_before_press`, `!reached`,
    // `pressed.is_err()`) while the document is still tracked so
    // `world[ARM]` never lingers for 10 s and swallows a person's
    // Live view clicks (ADR 0048), without stalling for `GRACE` on
    // an already-detached frame. A frame gone with a delivered
    // click never answers the disarm: the click landed, as when its
    // document went away.
    let outcome = if paused_before_press {
        disarm_if_current(shared, frame, element).await;
        ReadyClickOutcome::Paused
    } else if reach_outcome != ReachOutcome::Reached {
        disarm_if_current(shared, frame, element).await;
        ReadyClickOutcome::Suppressed
    } else if pressed.is_err() {
        let paused = shared.control_holder.borrow().is_some();
        disarm_if_current(shared, frame, element).await;
        if paused {
            ReadyClickOutcome::Paused
        } else {
            ReadyClickOutcome::Uncertain
        }
    } else {
        match tokio::time::timeout(GRACE, guard::landed_on(&shared.driver, element))
            .await
            .unwrap_or(guard::ElementLanded::Landed)
        {
            guard::ElementLanded::Landed => ReadyClickOutcome::Landed,
            guard::ElementLanded::Suppressed => ReadyClickOutcome::Suppressed,
            guard::ElementLanded::Uncertain => ReadyClickOutcome::Uncertain,
        }
    };
    restore_lifted_sheets(shared).await;
    drop(lift_guard);
    outcome
}

/// Clicks the element `handle` of `frame`'s guard world through the guard,
/// within [`CLICK_WINDOW`]; whether it landed, failed, or paused for Live
/// view control. Never clicks while a person holds Live view control of the
/// Session (ADR 0048).
async fn click(shared: &Shared, frame: &Frame, handle: u64) -> ClickOutcome {
    if shared.control_holder.borrow().is_some() {
        return ClickOutcome::Paused;
    }
    let driver = &shared.driver;
    let element = Element {
        session: &frame.session,
        frame: &frame.id,
        context: frame.context,
        handle,
    };
    let end = shared.clock.now() + CLICK_WINDOW;
    loop {
        if shared.control_holder.borrow().is_some() {
            return ClickOutcome::Paused;
        }
        let remaining = end.saturating_duration_since(shared.clock.now());
        if remaining.is_zero() {
            return ClickOutcome::Failed;
        }
        let Some(pointer) = shared.pointer.lent().await else {
            return if shared.control_holder.borrow().is_some() {
                ClickOutcome::Paused
            } else {
                ClickOutcome::Failed
            };
        };
        if shared.control_holder.borrow().is_some() {
            return ClickOutcome::Paused;
        }
        let slice = remaining.min(SLICE);
        // A frame that goes away with its document may never answer: the
        // pointer is not held past the check's own slice and some grace.
        let checked =
            tokio::time::timeout(slice + GRACE, guard::check_element(driver, &element, slice))
                .await
                .unwrap_or(Readiness::Gone);
        match checked {
            Readiness::Ready { x, y } => {
                let outcome = deliver_ready_click(shared, frame, &element, (x, y), end).await;
                drop(pointer);
                match outcome {
                    ReadyClickOutcome::Landed => return ClickOutcome::Landed,
                    ReadyClickOutcome::Paused => return ClickOutcome::Paused,
                    ReadyClickOutcome::Suppressed => {}
                    ReadyClickOutcome::Uncertain => {
                        return if shared.control_holder.borrow().is_some() {
                            ClickOutcome::Paused
                        } else {
                            ClickOutcome::Failed
                        };
                    }
                }
            }
            Readiness::Waiting => {}
            Readiness::Gone => {
                return if shared.control_holder.borrow().is_some() {
                    ClickOutcome::Paused
                } else {
                    ClickOutcome::Failed
                };
            }
        }
    }
}

/// Moves the pointer to (`x`, `y`) of the page's viewport until a move reaches
/// `element` in its frame, within `end`; whether it reached, missed, or paused
/// for Live view control. The browser routes each move as it would route a
/// press, so a press that follows one goes where it went.
async fn reach(
    shared: &Shared,
    element: &Element<'_>,
    (x, y): (f64, f64),
    end: tokio::time::Instant,
) -> ReachOutcome {
    if shared.control_holder.borrow().is_some() {
        return ReachOutcome::Paused;
    }
    let driver = &shared.driver;
    let watch = |wait: Duration| {
        let argument = json!({
            "handle": element.handle,
            "wait": u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        });
        tokio::time::timeout(
            wait + GRACE,
            driver.call_in(element.session, element.context, POINTER, argument),
        )
    };
    if !matches!(watch(Duration::ZERO).await, Ok(Ok(Value::String(seen))) if seen != "gone") {
        return if shared.control_holder.borrow().is_some() {
            ReachOutcome::Paused
        } else {
            ReachOutcome::NotReached
        };
    }
    loop {
        if shared.control_holder.borrow().is_some() {
            return ReachOutcome::Paused;
        }
        let remaining = end.saturating_duration_since(shared.clock.now());
        if remaining.is_zero() {
            return ReachOutcome::NotReached;
        }
        if shared.cdp.pointer_move(x, y).await.is_err() {
            return if shared.control_holder.borrow().is_some() {
                ReachOutcome::Paused
            } else {
                ReachOutcome::NotReached
            };
        }
        if shared.control_holder.borrow().is_some() {
            return ReachOutcome::Paused;
        }
        match watch(remaining.min(MOVE_WAIT)).await {
            Ok(Ok(Value::String(seen))) if seen == "over" => return ReachOutcome::Reached,
            Ok(Ok(Value::String(seen))) if seen != "gone" => {}
            _ => {
                return if shared.control_holder.borrow().is_some() {
                    ReachOutcome::Paused
                } else {
                    ReachOutcome::NotReached
                };
            }
        }
    }
}

/// The distance of `frame`'s viewport from the page's: the content box of
/// each owner element on the way up, `chain`, read on its parent's target,
/// each owner scrolled into its parent's view first. Returns `Paused` when
/// Live view control is taken before or during scrolling.
async fn offset(shared: &Shared, chain: &[(TargetSession, String)]) -> OffsetOutcome {
    let (mut x, mut y) = (0.0, 0.0);
    for (session, frame) in chain {
        if shared.control_holder.borrow().is_some() {
            return OffsetOutcome::Paused;
        }
        let Ok((dx, dy)) = shared.cdp.frame_owner_origin((session, frame)).await else {
            return if shared.control_holder.borrow().is_some() {
                OffsetOutcome::Paused
            } else {
                OffsetOutcome::Unavailable
            };
        };
        x += dx;
        y += dy;
    }
    OffsetOutcome::Origin(x, y)
}

/// Runs `code` in `frame`'s main world with `Runtime` off: the guard's
/// world's `document` resolved, by its node, into the main world, where
/// `Runtime.callFunctionOn` calls it; its result as a boolean.
async fn main_world(shared: &Shared, frame: &Frame, code: &str) -> Result<bool, NotTaken> {
    shared
        .cdp
        .true_in_main_world((&frame.session, frame.context), code)
        .await
}

#[cfg(test)]
mod tests;
