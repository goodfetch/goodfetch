//! A Page's owner (ADR 0146): one task, under its Session's owner, that
//! takes what is asked of its Page and runs the work that waits on the
//! browser as its own child tasks, each answering its caller, so that its
//! loop never awaits the browser or the program. Spec #2256 moves a Page's
//! operations and state into it ticket by ticket. It holds the Page's
//! Gesture order ([`GestureOrder`]) and grants each Gesture its turn, in
//! arrival order (ADR 0085); the Gesture's call then sends its input. It
//! grants a call of the Page API its reads at once ([`Reads`]), while a
//! Gesture holds the turn too, and holds the worlds the engine keeps in the
//! Page's documents ([`PageWorlds`]). Each of the Page's navigations runs
//! as one of its tasks ([`PageOwner::navigation`]), as does the following
//! of its out-of-process frames and dedicated workers
//! (`page_children`), so the Page's close ends them.
//!
//! A panic of one of its tasks closes its Page alone (ADR 0148): the owner
//! keeps `engine_panicked`, naming the Page, which each ask in flight and
//! each later one raises, and which the Session's watch of the Page awaits
//! to close it. A panic of its loop itself is told to its Session's owner.

mod operations;

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::CallError;
use goodfetch_engine::client::Client;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_protocol::page::PageId;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::Instrument as _;

use crate::cdp::CdpPage;
pub(crate) use crate::consent_walls::VerdictWait;
use crate::consent_walls::Walls;
use crate::dialogs::PageDialogs;
use crate::errors::{page_closed, page_panicked};
use crate::gesture_order::{GestureOrder, GestureTurn};
use crate::hiding::Hiding;
use crate::init_scripts::InitScripts;
use crate::interception::PageInterception;
use crate::page_events::PageEvents;
use crate::page_reads::{Reads, Turn};
use crate::page_worlds::PageWorlds;

/// How many asks wait for a Page's owner at most: a caller past them waits
/// for room.
const ASKS: usize = 32;

/// What a Page's calls hold of its owner, and ask it through; its clones
/// share one owner.
#[derive(Clone)]
pub(crate) struct PageOwner {
    /// The Page's state the owner holds, which its clones share.
    parts: Arc<PageParts>,
    asks: mpsc::Sender<Ask>,
    /// What an ask raises once the owner has gone: the page's `closed`,
    /// naming the Page ID this handle was given for.
    closed: Arc<CallError>,
    /// `engine_panicked`, once a panic of one of its tasks closed it.
    panicked: watch::Receiver<Option<CallError>>,
    /// Where each ask is counted, its Run's (ADR 0140's
    /// `C2.owner_round_trips` and `C3.owner_round_trips`).
    work: CountedWork,
}

/// Inputs needed to start a [`PageOwner`]; internal part structures
/// ([`PageParts`], [`BrowserPagePart`], and [`RequestPart`]) remain private
/// to this module (ADR 0146).
pub(crate) struct PageOwnerStart {
    /// The CDP read and action handle owned by the Page owner actor.
    pub(crate) cdp: CdpPage,
    /// Consent prompt walls tracked on the browser's page.
    pub(crate) walls: Walls,
    /// Live hiding sheets and rules on the browser's page.
    pub(crate) hiding: Hiding,
    /// Shared watch cell carrying the Page ID of the active request.
    pub(crate) page_id: Arc<watch::Sender<PageId>>,
    /// Per-request event stream, waiters, and body store.
    pub(crate) events: PageEvents,
    /// Per-request dialog handlers and failure slot.
    pub(crate) dialogs: PageDialogs,
    /// Per-request init scripts.
    pub(crate) init_scripts: InitScripts,
    /// Per-request interception handle.
    pub(crate) interception: PageInterception,
    /// Run identity spawning tasks under this Page's task owner.
    pub(crate) tasks: RunIdentity,
}

/// The Page's state its owner holds, in two parts (ADR 0146): what belongs
/// to the browser's page, which lives as long as it does, and what belongs
/// to the request it serves, which a release replaces.
struct PageParts {
    /// What belongs to the browser's page.
    browser: BrowserPagePart,
    /// What belongs to the request it serves now.
    request: RequestPart,
    /// Its Run's identity that starts tasks on its owner, as its other
    /// parts start theirs, such as a call's reading of robots.txt.
    tasks: RunIdentity,
}

/// What belongs to the browser's page (ADR 0146), which a replaced request
/// part leaves as it is: the engine's own work in it, its CDP handle, the
/// consent walls it found, its hiding and its worlds. Its subscription, what
/// the engine enabled on it and its out-of-process frames are the page's
/// driver's and its owner's tasks', which a replacement leaves too.
struct BrowserPagePart {
    /// The CDP handle backing owner-granted reads and Guard turns.
    cdp: CdpPage,
    /// The consent walls the Consent prompt runner leaves in it, and
    /// whether its first pass on its document goes on.
    walls: Walls,
    /// Its hiding sheets and live hiding's rules in them.
    hiding: Hiding,
    /// The worlds the engine keeps in its documents.
    worlds: PageWorlds,
}

/// What belongs to the request the Page serves (ADR 0146), each part of
/// which [`RequestPart::replace_request`] replaces in place, so that every
/// handle of the Page reaches the next request's. Its page value and lease
/// check are its driver's and its life's, which the Sessions table
/// replaces with it.
#[derive(Clone)]
struct RequestPart {
    /// The Page ID of the request the Page serves now, which its parts and
    /// a panic of one of its owner's tasks name: one cell, written once
    /// per replacement, so that no reader sees one part name the next
    /// request and another the earlier one.
    page_id: Arc<watch::Sender<PageId>>,
    /// Its events: the requests and responses it follows, its waiters, its
    /// `page.on` listeners, what a body read needs and the arming of
    /// `Runtime`. Its following of the browser's page stays across a
    /// replacement.
    events: PageEvents,
    /// Its dialog handlers, and the failure one left.
    dialogs: PageDialogs,
    /// Its init scripts, with how many are on their way in or out.
    init_scripts: InitScripts,
    /// Its side of the interception: its Routes, its Filter lists' state,
    /// its handlers' failures and its pending navigation.
    interception: PageInterception,
    /// Per-page lost-login recovery ladder attempt count and re-entrancy guard
    /// (ADRs 0006, 0146; ticket #747). Reset when a pooled page is handed to a
    /// new request and dropped when the page closes.
    recovery: PageRecovery,
    /// Per-page Challenge ladder gate: while the ladder runs on a page, other
    /// page calls wait for it to finish (ADR 0092; spec #599, ticket #1058).
    challenge: PageChallenge,
    /// Pending `wall.on_wall: ask` Human pause left by Wall detection for the
    /// page call to raise (ADR 0052; ticket #757).
    wall_ask: crate::wall_state::WallAskSlot,
    /// The last committed main-frame document loader and its original
    /// observation time, if known (for localized date/date-time field
    /// evidence; ADR 0123).
    observed_document: ObservedDocument,
}

/// Per-request recorded observation time paired with the document `loaderId`
/// it belongs to, so repeated reads/re-judges on the same loader are
/// idempotent while any newly committed loader syncs cleanly (ADR 0123).
#[derive(Clone, Default)]
struct ObservedDocument(Arc<crate::sync::Mutex<(Option<String>, Option<std::time::SystemTime>)>>);

impl ObservedDocument {
    fn reset(&self) {
        *self.0.lock() = (None, None);
    }
}

/// Snapshot state held inside [`PageChallenge`]'s `watch` channel so
/// `InChallengeGuard` and `ChallengeSolverGuard` drop lock-free (no `Mutex` in
/// `Drop`).
#[derive(Clone, Default)]
struct ChallengeGateState {
    active: bool,
    solver: Option<Client>,
}

/// Per-page Challenge ladder active gate (ADR 0092; spec #599, ticket #1058).
///
/// Holds `active` across the entire ladder so re-entrant `enter()` calls are
/// refused and unrelated `page.*` callers wait behind `wait_until_idle()`.
/// During Step 4 (`challenge.solver`), `solver` holds the active SDK solver's
/// [`Client`] Connection so its `page.*` calls on the challenged page run
/// without deadlocking (ADR 0033; #4400).
#[derive(Clone)]
struct PageChallenge {
    state: Arc<watch::Sender<ChallengeGateState>>,
}

impl Default for PageChallenge {
    fn default() -> Self {
        Self {
            state: Arc::new(watch::Sender::new(ChallengeGateState::default())),
        }
    }
}

/// RAII guard clearing [`PageChallenge`] when the Challenge ladder exits.
pub(crate) struct InChallengeGuard {
    state: Arc<watch::Sender<ChallengeGateState>>,
}

impl Drop for InChallengeGuard {
    fn drop(&mut self) {
        self.state.send_replace(ChallengeGateState::default());
    }
}

/// RAII guard authorizing the active Step 4 Challenge solver's [`Client`]
/// Connection to invoke `page.*` operations on this page without blocking on
/// `wait_until_idle()`, and revoking any page/Session routes owned by that
/// Connection when the scope drops (ADR 0033; #4400).
pub(crate) struct ChallengeSolverGuard {
    state: Arc<watch::Sender<ChallengeGateState>>,
    interception: PageInterception,
    client: Client,
    revoked_routes: Arc<crate::sync::AtomicUsize>,
}

impl ChallengeSolverGuard {
    /// Shared counter recording how many solver-owned page/Session routes
    /// were revoked when this scope dropped (ADR 0033; #4400).
    pub(crate) fn revoked_routes_counter(&self) -> Arc<crate::sync::AtomicUsize> {
        Arc::clone(&self.revoked_routes)
    }
}

impl Drop for ChallengeSolverGuard {
    fn drop(&mut self) {
        self.state.send_modify(|gate| gate.solver = None);
        let revoked = self.interception.revoke_routes_for_client(&self.client);
        if revoked > 0 {
            self.revoked_routes.fetch_add(revoked, Ordering::AcqRel);
        }
    }
}

impl PageChallenge {
    /// Whether a Challenge ladder is currently running on this page.
    fn is_active(&self) -> bool {
        self.state.borrow().active
    }

    /// Enters the Challenge ladder if not already active on this page.
    fn enter(&self) -> Option<InChallengeGuard> {
        let mut entered = false;
        self.state.send_if_modified(|gate| {
            if gate.active {
                false
            } else {
                gate.active = true;
                gate.solver = None;
                entered = true;
                true
            }
        });
        entered.then(|| InChallengeGuard {
            state: Arc::clone(&self.state),
        })
    }

    /// Authorizes `client` as the active Step 4 Challenge solver until the
    /// returned guard drops, revoking any page/Session routes owned by
    /// `client`'s Connection on drop (ADR 0033; #4400).
    fn authorize_solver(
        &self,
        client: Client,
        interception: PageInterception,
    ) -> ChallengeSolverGuard {
        self.state
            .send_modify(|gate| gate.solver = Some(client.clone()));
        ChallengeSolverGuard {
            state: Arc::clone(&self.state),
            interception,
            client,
            revoked_routes: Arc::new(crate::sync::AtomicUsize::new(0)),
        }
    }

    /// Whether `client` belongs to the Connection currently serving Step 4's
    /// Challenge solver on this page.
    fn is_authorized_solver(&self, client: &Client) -> bool {
        let gate = self.state.borrow();
        gate.active
            && gate
                .solver
                .as_ref()
                .is_some_and(|active| active.same_connection(client))
    }

    /// Waits until no Challenge ladder is running on this page.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting with no side effects.
    async fn wait_until_idle(&self) {
        let mut state = self.state.subscribe();
        let _ = state.wait_for(|gate| !gate.active).await;
    }

    /// Resets the gate when a pooled page is handed to a new request.
    fn reset(&self) {
        self.state.send_replace(ChallengeGateState::default());
    }
}

/// Per-page lost-login recovery attempt count and re-entrancy lock, owned by
/// [`RequestPart`] so closing the page frees it automatically (ADR 0006; #747).
#[derive(Clone, Default)]
#[expect(
    clippy::disallowed_types,
    reason = "per-page atomic attempt counter and re-entrancy flag, never locked or held across `.await` (ADR 0060)"
)]
struct PageRecovery {
    attempts: Arc<std::sync::atomic::AtomicU32>,
    in_recovery: Arc<std::sync::atomic::AtomicBool>,
}

/// RAII guard clearing [`PageRecovery::in_recovery`] when recovery exits.
#[expect(
    clippy::disallowed_types,
    reason = "per-page atomic re-entrancy guard, never locked or held across `.await` (ADR 0060)"
)]
pub(crate) struct InRecoveryGuard {
    in_recovery: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for InRecoveryGuard {
    fn drop(&mut self) {
        self.in_recovery.store(false, Ordering::Release);
    }
}

impl PageRecovery {
    /// Number of recovery attempts already recorded for this page.
    fn count(&self) -> u32 {
        self.attempts.load(Ordering::Acquire)
    }

    /// Increments the attempt count up to `max`, returning the new count or
    /// `None` if `max` has already been reached.
    fn record_attempt(&self, max: u32) -> Option<u32> {
        self.attempts
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < max).then_some(current + 1)
            })
            .ok()
            .map(|previous| previous + 1)
    }

    /// Enters recovery for this page if not already in recovery.
    fn enter(&self) -> Option<InRecoveryGuard> {
        self.in_recovery
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(InRecoveryGuard {
            in_recovery: Arc::clone(&self.in_recovery),
        })
    }

    fn reset(&self) {
        self.attempts.store(0, Ordering::Release);
        self.in_recovery.store(false, Ordering::Release);
    }
}

impl RequestPart {
    /// Replaces it with the next request's, `next`: its Page ID names
    /// `next`, written once by its events under their state, before its
    /// earlier request's listeners, dialog handlers and Routes end, its
    /// init scripts are removed, and the failure a route handler left and
    /// its pending navigation go.
    fn replace_request(&self, next: PageId) {
        self.events.replace_request(&self.page_id, next);
        self.dialogs.replace_request();
        self.init_scripts.replace_request();
        self.interception.replace_request();
        self.recovery.reset();
        self.challenge.reset();
        self.wall_ask.clear();
        self.observed_document.reset();
    }
}

/// One thing asked of a Page's owner, with where its answer goes.
enum Ask {
    /// A Gesture's turn.
    Turn(oneshot::Sender<GestureTurn>),
    /// A call's reads, granted from the owner actor's held CDP handle.
    Read(oneshot::Sender<Reads>),
    /// Work that waits on the browser, such as a navigation, started as one
    /// of the owner's tasks, which answers its caller itself.
    Start(Pin<Box<dyn Future<Output = ()> + Send>>),
}

/// Where the owner's loop keeps what a panic of one of its tasks raises:
/// `engine_panicked` for the Page `page_id`, the ID of its request then,
/// counted on `metrics`, its Run's.
struct Panicked {
    told: watch::Sender<Option<CallError>>,
    page_id: watch::Receiver<PageId>,
    metrics: Metrics,
}

impl PageOwner {
    /// Starts the owner of a Page, holding `start`'s parts and the
    /// Gesture order `order`, its loop a task of `session`, its Session's
    /// owner, and its own tasks those of `owner`, a child of `session` that
    /// the Page's opening may have started tasks on already; its loop runs
    /// in `span`, its Run's, counting on `metrics`, its Run's. Once it has
    /// gone, each ask raises `closed`, or `engine_panicked` after a panic of
    /// one of its tasks. It ends once its Session's owner is cancelled,
    /// once one of its tasks panicked, or once every clone of what this
    /// answers has gone, after its tasks.
    pub(crate) fn start(
        (session, owner): (&TaskStarter, TaskOwner),
        span: &tracing::Span,
        (start, order): (PageOwnerStart, GestureOrder),
        closed: CallError,
        metrics: &Metrics,
    ) -> Self {
        let worlds = start.cdp.worlds().clone();
        let actor_cdp = start.cdp.clone();
        let parts = PageParts {
            browser: BrowserPagePart {
                cdp: start.cdp,
                walls: start.walls,
                hiding: start.hiding,
                worlds,
            },
            request: RequestPart {
                page_id: start.page_id,
                events: start.events,
                dialogs: start.dialogs,
                init_scripts: start.init_scripts,
                interception: start.interception,
                recovery: PageRecovery::default(),
                challenge: PageChallenge::default(),
                wall_ask: crate::wall_state::WallAskSlot::default(),
                observed_document: ObservedDocument::default(),
            },
            tasks: start.tasks,
        };
        let (asks, mailbox) = mpsc::channel(ASKS);
        let (told, panicked) = watch::channel(None);
        let panic = Panicked {
            told,
            page_id: parts.request.page_id.subscribe(),
            metrics: metrics.clone(),
        };
        session.spawn(serve(owner, mailbox, order, actor_cdp, panic).instrument(span.clone()));
        Self {
            parts: Arc::new(parts),
            asks,
            closed: Arc::new(closed),
            panicked,
            work: metrics.counted_work().clone(),
        }
    }

    /// The handle a call on the Page's next request, `page_id`, holds: one
    /// owner, whose asks raise `closed` naming `page_id` once it has gone.
    fn for_request(&self, page_id: &PageId) -> Self {
        Self {
            closed: Arc::new(page_closed(page_id)),
            ..self.clone()
        }
    }

    /// Clears the in-memory per-request state on release into `Spare`
    /// (ADR 0143, ADR 0146): fences Consent prompt walls once before
    /// navigation Provenance pruning, clears listeners/waiters/bodies/observer,
    /// dialog handlers, routes/failures/sample facts, lost-login recovery
    /// state, the Challenge ladder gate, any pending wall-ask slot, and the
    /// observed document timestamp. Init scripts and `Runtime.disable` are
    /// handled asynchronously on the release task so a browser failure closes
    /// the page.
    pub(crate) fn clear_for_release(&self) {
        self.parts.browser.walls.new_document();
        self.parts.request.events.clear_for_release();
        self.parts.request.dialogs.replace_request();
        self.parts.request.interception.replace_request();
        self.parts.request.recovery.reset();
        self.parts.request.challenge.reset();
        self.parts.request.wall_ask.clear();
        self.parts.request.observed_document.reset();
    }

    /// Activates a Spare page's owner for its next request `next` (ADR 0143,
    /// ADR 0146): replaces its per-request state for `next`, resumes Consent
    /// prompt walls from Spare state, installs `observer` if any, and returns
    /// the next-request handle whose `closed` error names `next`.
    pub(crate) fn activate_for_request(
        &self,
        next: PageId,
        observer: Option<crate::page_value::Observer>,
    ) -> Self {
        let owner = self.for_request(&next);
        owner.parts.request.replace_request(next);
        owner.parts.browser.walls.resume_from_spare();
        owner.parts.request.events.replace_observer(observer);
        owner
    }

    /// Closes this Page's parts in fixed teardown order: Consent prompt
    /// walls, events, dialog handlers, then Interception state. Shared by
    /// open-page close and Spare-page eviction (ADR 0143, ADR 0146).
    pub(crate) fn close_parts(&self) {
        self.parts.browser.walls.close();
        self.parts.request.events.close();
        self.parts.request.dialogs.close();
        self.parts.request.interception.close();
    }

    fn take_navigation_observation_at(
        &self,
        clock: &goodfetch_engine::clock::Clock,
        loader: Option<&str>,
    ) -> Option<std::time::SystemTime> {
        match self
            .parts
            .request
            .interception
            .take_navigation_observation(loader)
        {
            crate::interception::NavigationObservation::Live => Some(clock.wall()),
            crate::interception::NavigationObservation::At(at) => Some(at),
            crate::interception::NavigationObservation::Unknown => None,
        }
    }

    /// Records the observation time for the main-frame document `loader`,
    /// idempotently skipping when `loader` already matches the recorded
    /// document (ADR 0123).
    pub(crate) fn record_navigation_observation(
        &self,
        clock: &goodfetch_engine::clock::Clock,
        loader: Option<&str>,
    ) {
        let fallback_loader = if loader.is_none() {
            self.parts.request.events.document_loader()
        } else {
            None
        };
        let effective_loader = loader.or(fallback_loader.as_deref());
        let mut observed = self.parts.request.observed_document.0.lock();
        if effective_loader.is_some() && observed.0.as_deref() == effective_loader {
            return;
        }
        let observed_at = self.take_navigation_observation_at(clock, effective_loader);
        *observed = (effective_loader.map(str::to_owned), observed_at);
    }

    /// Records the observation time for the main-frame navigation whose
    /// response carries `request_id`, normalizing it to the document loader ID
    /// (ADR 0123).
    pub(crate) fn record_navigation_observation_for_request(
        &self,
        clock: &goodfetch_engine::clock::Clock,
        request_id: &str,
    ) {
        self.record_navigation_observation(clock, Some(PageEvents::loader_of(request_id)));
    }

    /// The original observation time of this page's current document, lazily
    /// syncing whenever `events.document_loader()` has advanced past the
    /// last recorded loader (zero CDP calls; ADR 0123).
    pub(crate) fn observed_at(
        &self,
        clock: &goodfetch_engine::clock::Clock,
    ) -> Option<std::time::SystemTime> {
        let current_loader = self.parts.request.events.document_loader();
        let mut observed = self.parts.request.observed_document.0.lock();
        if let Some(loader) = current_loader
            && observed.0.as_deref() != Some(loader.as_str())
        {
            let observed_at = self.take_navigation_observation_at(clock, Some(loader.as_str()));
            *observed = (Some(loader), observed_at);
        }
        observed.1
    }

    /// Records a pending `wall.on_wall: ask` Human pause on this Page.
    pub(crate) fn put_wall_ask(&self, ask: crate::wall_state::WallAsk) {
        self.parts.request.wall_ask.put(ask);
    }

    /// Takes any pending `wall.on_wall: ask` Human pause left by Wall
    /// detection.
    pub(crate) fn take_wall_ask(&self) -> Option<crate::wall_state::WallAsk> {
        self.parts.request.wall_ask.take()
    }

    /// The reads of a call of the Page API on this Page, granted directly from
    /// the owner actor's held CDP handle while a Gesture holds the turn too.
    /// One round trip to the owner, counted on `C2.owner_round_trips`.
    ///
    /// # Errors
    ///
    /// Once the owner has gone, `closed`, or `engine_panicked` when a panic
    /// of one of its tasks closed it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the ask.
    pub(crate) async fn reads(&self) -> Result<Reads, CallError> {
        self.work.count(Row::PageReadOwnerRoundTrips);
        let (answer, answered) = oneshot::channel();
        if self.asks.send(Ask::Read(answer)).await.is_err() {
            return Err(self.gone().await);
        }
        match answered.await {
            Ok(reads) => Ok(reads),
            Err(_) => Err(self.gone().await),
        }
    }

    /// Waits for a Guard Gesture's turn on the Page, in arrival order, bundled
    /// with the owner-held CDP handle and worlds (ADR 0085, ADR 0146). One
    /// round trip to the owner, counted on `C3.owner_round_trips`.
    ///
    /// # Errors
    ///
    /// Once the owner has gone, `closed`, or `engine_panicked` when a panic
    /// of one of its tasks closed it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the place in the order.
    pub(crate) async fn guard_turn(&self, operation: &'static str) -> Result<Turn, CallError> {
        let turn_guard = self.turn().await?;
        Ok(Turn::granted(
            self.parts.browser.cdp.clone(),
            self.parts.browser.worlds.clone(),
            operation,
            turn_guard,
        ))
    }

    /// Runs `work`, one of the Page's navigations, as a task of the owner,
    /// beside its other asks, and answers what it answers. It counts no
    /// round trip: a navigation waits on the browser far longer.
    ///
    /// # Errors
    ///
    /// What `work` raises; once the owner has gone, as when the Page
    /// closes during it, `closed`, or `engine_panicked` when a panic of one
    /// of its tasks closed it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future ends `work` at its next wait.
    pub(crate) async fn navigation<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, CallError>> + Send + 'static,
    ) -> Result<T, CallError> {
        let (mut answer, answered) = oneshot::channel();
        let started = Box::pin(async move {
            let outcome = tokio::select! {
                biased;
                () = answer.closed() => return,
                outcome = work => outcome,
            };
            // Its caller may have given up the wait.
            let _ = answer.send(outcome);
        });
        if self.asks.send(Ask::Start(started)).await.is_err() {
            return Err(self.gone().await);
        }
        match answered.await {
            Ok(outcome) => outcome,
            Err(_) => Err(self.gone().await),
        }
    }

    /// Waits for a Gesture's turn on the Page, in arrival order. One round
    /// trip to the owner, counted on `C3.owner_round_trips`.
    ///
    /// # Errors
    ///
    /// Once the owner has gone, `closed`, or `engine_panicked` when a panic
    /// of one of its tasks closed it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the place in the order.
    pub(crate) async fn turn(&self) -> Result<GestureTurn, CallError> {
        self.work.count(Row::ActionOwnerRoundTrips);
        let (answer, answered) = oneshot::channel();
        if self.asks.send(Ask::Turn(answer)).await.is_err() {
            return Err(self.gone().await);
        }
        match answered.await {
            Ok(turn) => Ok(turn),
            Err(_) => Err(self.gone().await),
        }
    }

    /// Waits until a panic of one of its tasks closed it, and answers the
    /// `engine_panicked` that panic raises; never answers when none does.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the wait.
    pub(crate) async fn panicked(&self) -> CallError {
        let mut panicked = self.panicked.clone();
        if let Ok(told) = panicked.wait_for(Option::is_some).await
            && let Some(error) = told.as_ref()
        {
            return error.clone();
        }
        std::future::pending().await
    }

    /// What an ask whose owner has gone raises, once its loop ended:
    /// `engine_panicked` when a panic of one of its tasks ended it, else
    /// `closed`.
    async fn gone(&self) -> CallError {
        // Its loop keeps the panic's error before it ends, and drops its
        // mailbox as it ends.
        self.asks.closed().await;
        self.panicked
            .borrow()
            .clone()
            .unwrap_or_else(|| CallError::clone(&self.closed))
    }
}

/// The owner's loop: it takes in each ask, and each change of the Gesture
/// order `order`, as it comes, never awaiting the browser, until `owner` is
/// cancelled, one of its tasks panicked, which `panic` keeps, or every
/// [`PageOwner`] has gone, then stops its child tasks.
async fn serve(
    owner: TaskOwner,
    mut mailbox: mpsc::Receiver<Ask>,
    mut order: GestureOrder,
    cdp: CdpPage,
    panic: Panicked,
) {
    let panicked = owner.panicked();
    tokio::pin!(panicked);
    loop {
        tokio::select! {
            biased;
            () = &mut panicked => {
                let page_id = panic.page_id.borrow().clone();
                let error = page_panicked(
                    &panic.metrics,
                    &page_id,
                    owner.panicked_crash_report(),
                );
                panic.told.send_replace(Some(error));
                break;
            }
            () = owner.cancelled() => break,
            () = order.changed() => {}
            ask = mailbox.recv() => match ask {
                Some(Ask::Turn(answer)) => order.ask(answer),
                Some(Ask::Read(answer)) => {
                    // Its caller may have given up the ask.
                    let _ = answer.send(Reads::of(cdp.clone()));
                }
                Some(Ask::Start(work)) => {
                    let token = owner.child_token();
                    owner.spawn(async move {
                        tokio::select! {
                            biased;
                            () = token.cancelled() => {}
                            () = work => {}
                        }
                    });
                }
                None => break,
            },
        }
    }
    // What waits for its turn has gone with the page.
    drop(order);
    owner.stop().await;
}

#[cfg(test)]
pub(crate) mod tests;
