//! A crawl's delivery (ADRs 0003, 0004, 0024 and 0093): the Run's driver,
//! which admits pending work items through the Run's admission, the
//! per-domain queues Foxhound's composition passes in as the gate in
//! admission under the Run's rate cap, and leases them to the handler of
//! each Connection serving the crawl (the one that started it, and each
//! `workers=N` handler process that joined it with `crawl.serve`), at most
//! `crawl.handler.concurrency` at once on each, each lease committed in run
//! state before its `crawl_request.handle` request is sent, served by a
//! Session the crawl's Session pool draws, which the attempt's ending then
//! scores (ADRs 0006 and 0021); commits an answered attempt's Records once,
//! through its lease, while the lease holds; and ends an attempt whose
//! handler failed, or that got no answer before its lease ended, with
//! nothing committed, its work item retried under the Run's policy, which
//! each admission point reads again from the Run's settings; a handler's
//! skip ends its work item `skipped`, and a failure with the Error code
//! `blocked` ends it `blocked`. Each ending's outcome is committed with it.
//! When a lease ends first, the attempt's request is cancelled with
//! `$/cancel`, and an answer that still comes is a late commit, refused
//! with `lease_lost`. An attempt whose Connection ended is `client_gone`,
//! never the handler's own `handler_failed`, and is retried on a Connection
//! still serving. A request the program gives back, answering
//! `call_cancelled` by the program with nothing closed under it, is its own
//! stop (ADR 0102): its work item returns to pending with no attempt
//! counted, no retry spent and no outcome, and is delivered again. Each
//! admission also takes a Permit of its domain key from
//! the Politeness the Run shares with the other runs of its user, given
//! back once its attempt ended, with what the attempt met: a site that did
//! not answer in time backs the domain off, and a handler failing with
//! `blocked` for a `rate_limit` (a 429) halves its concurrency, for every
//! sharing run (ADR 0053), as one failing with `response_unavailable` for a
//! 502, 503 or 504 backs it off; the time a failure's `retry_after` names
//! holds the domain until then (ADR 0118). The site's own answer to the
//! request's document, which the engine fetched on any tier, does the same
//! whatever the handler made of the page, as does a fetch the site refused,
//! timed out or reset with `ENHANCE_YOUR_CALM` (frontier's
//! `backoff_classes`); a proxy's own answer backs no domain off (ADR 0053).
//! A domain the Politeness holds for want of room waits for the wake of a
//! Permit given back. When that time is further away than the Run waits
//! (`politeness.retry_after.max`), the request whose response asked ends
//! `failed` with no retry spent, and each request of the domain admitted
//! meanwhile ends `failed` with `response_unavailable`, unsent: no handler
//! request goes for it. That time is measured from when the request's
//! handler request went out, and the Run refuses the domain until then, so
//! however late the failure arrives, nothing waits for it. Once every work
//! item is done, it finishes the Run; with `crawl.keep_alive` (RT-12) it
//! waits for new work instead until `run.finish` lets the Run finish, so
//! its idle time counts toward its `timeout.run`. A seed added to the
//! running crawl (`run.add_seed`, `run.add_seeds`) is admitted by it, idle
//! or not, as every other task's question of the crawl's Run state is
//! answered by it (ADR 0142; `run_state`), and queued under its domain as
//! it is written. When the Run is asked to stop at its next safe point,
//! such as once its `timeout.run` passed, it admits nothing new, lets each
//! attempt in flight commit or be abandoned under its lease, and then stops
//! the Run. When the Run stops at once, by an abort, the attempts in flight
//! are abandoned and their work items return to pending without counting;
//! when no Connection serves the crawl any more, the driver delivers
//! nothing more and waits for the Run to stop or a Connection to join. Each
//! attempt counts in `goodfetch.work_item.leased` until it ends, and each
//! retry in `goodfetch.work_item.retried`, on the meter the Run hands out
//! (ADR 0050). A pending work item a rule the Frontier learned later, at
//! the end of a batch the run state's writer commits (#2169), merged leaves
//! its domain's queue, and one the gate already took gives its turn back
//! unsent; one that rule's stop made pending again joins its domain's queue
//! as that queue is filled again. Each attempt runs on the tier the crawl's
//! tier choice plans for its Label on its domain (`tier_choice`); a
//! sample's outcome is classified, and the choice written in the run file,
//! as its attempt settles, before the next admission.

use futures_util::StreamExt as _;
use goodfetch_engine::CallContext;
use goodfetch_engine::admission::Wakes;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Level;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::Ending;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_protocol::foxhound::crawl::{
    ANALYSIS_HELD_SECONDS, WORK_ITEM_QUEUED, WORK_ITEM_RETRIED,
};
use goodfetch_protocol::foxhound::progress::HELD_DOMAINS;
use goodfetch_protocol::foxhound::report::LOCAL_ADDRESS_ROTATED_WITHIN_BLOCK;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::run::{
    EndingError, RUN_STATE_UNAVAILABLE, RunDetails, RunWarning, StopReason,
};
use goodfetch_session_pool::Rotated;
use serde_json::{Map, Value};
use tokio::sync::{oneshot, watch as tokio_watch};
use tokio::time::Instant;

use crate::crawl_run::CrawlRun;
use crate::lease::Leases;
use crate::progress;
use crate::run_state::teacher::Taught;
use crate::run_state::{AnalysisAdmission, AnalysisWake, RunState};
use crate::serving::{Opened, Server};
use crate::tier_choice::TierChoices;

mod attempt;
mod continuous;
mod document_answer;
mod failure;
mod fetching;
mod idle;
mod leasing;
mod merged;
mod open;
mod outcomes;
mod pages;
mod partition;
mod politeness;
mod revisit;
mod settlement;
mod watch;
mod websub;

pub use attempt::count_hook_wire_message;
pub(crate) use attempt::{
    SavedDocument, SingleAskDrain, SingleHandlerArgs, SingleHookArgs, SingleHookPageContext,
    execute_single_handler, execute_single_hook, run_hand_over, single_browser_error_end,
};
pub(crate) use fetching::{SingleAttemptHandOverArgs, single_attempt_hand_over};
pub(crate) use open::{Launch, OpenedCrawl, drive, resume};
pub(crate) use websub::check_websub_listener;

use attempt::Lessons;
use continuous::{ContinuousMaintenance, next_websub_event, start_continuous};
use fetching::{Fetching, Read};
use idle::Idled;
use open::{leases_of, opened};
use pages::Pages;
use partition::PartitionHandoffs;
use settlement::Settlements;

/// A Connection serving the crawl's handler requests, as the delivery
/// keeps it.
struct Serving {
    /// The context of the call that joined it, whose Connection's Client
    /// its handler requests go to.
    context: CallContext,
    /// Closed once it takes no new work item; `None` for the Connection
    /// that started the crawl, which serves until it ends.
    left: Option<oneshot::Receiver<()>>,
    /// Its attempts in flight.
    in_flight: usize,
    /// Whether its Connection ended.
    gone: bool,
}

impl Serving {
    /// A handler process that joined the crawl with `crawl.serve`.
    fn joined(server: Server) -> Self {
        Self {
            context: server.context,
            left: Some(server.left),
            in_flight: 0,
            gone: false,
        }
    }

    /// Whether it takes new work items.
    fn serves(&mut self) -> bool {
        !self.gone
            && self.left.as_mut().is_none_or(|left| {
                matches!(left.try_recv(), Err(oneshot::error::TryRecvError::Empty))
            })
    }
}

/// Hands the Run's report, once, the warning `code` with `message`, of a
/// per-page feature its settings switch off (ADR 0138), in the open batch:
/// the crawl hands it over again each time it opens (ADR 0142).
async fn warn_switched_off(run: &CrawlRun, code: &str, message: &str) {
    let warning = RunWarning {
        code: code.to_owned(),
        message: message.to_owned(),
        sessions: Vec::new(),
        folder: None,
        path: None,
        details: None,
    };
    if let Err(error) = run.warnings().warn_once_deferred(warning).await {
        tracing::warn!(%error, run_id = %run.identity().id(), code, "the warning of a feature switched off was not kept");
    }
}

/// Milliseconds since the Unix epoch at `run`'s wall clock.
fn wall_ms(run: &RunIdentity) -> u64 {
    goodfetch_frontier::revisit::timestamp_ms(run.clock().wall())
}

/// Why the delivery loop stops admitting work and ends once nothing is in
/// flight.
enum Halt {
    /// A stop requested of the Run (pause, abort, limit, timeout, drain).
    Stop(StopReason),
    /// A Sink failed under `crawl.on_sink_failure: stop` (ADR 0026).
    SinkFailed(String),
}

/// Governor memory-pressure watch receiver owned by the delivery driver
/// across active and idle waits so transitions are never missed or observed
/// redundantly.
type PressureWatch = tokio_watch::Receiver<(
    goodfetch_protocol::governor::GovernorLevel,
    Option<goodfetch_protocol::governor::PressureSource>,
)>;

/// Persisted Run times are rounded to the millisecond (ADR 0102).
fn now_ms_of(run: &CrawlRun) -> u64 {
    goodfetch_frontier::revisit::timestamp_ms(run.identity().point_in_time())
}

/// Returns the effective resolved settings from `settings` and any tightened
/// Operator policy snapshot without borrowing `RunState` across `.await`.
fn effective_resolved<'a>(
    settings: &'a RunSettings,
    tightened: Option<&'a Resolved>,
) -> &'a Resolved {
    tightened.unwrap_or_else(|| settings.resolved())
}

/// Per-turn select guards computed before blocking in [`Driver::run`].
struct TurnGates {
    free: bool,
    budget_held: bool,
    wake: Option<Instant>,
}

/// Stateful delivery driver owning a crawl Run's [`RunState`],
/// [`PartitionHandoffs`], serving Connections, opened arrivals, active
/// [`Pages`], [`Settlements`], pending rate-limit retries, Continuous-crawl
/// maintenance and `WebSub` handles, effective resolved settings, and
/// memory-pressure watch receiver (ADRs 0003, 0004, 0024, 0093 and 0142).
///
/// Other tasks ask it for state through the Run's inbox (ADR 0142). Because
/// [`RunState`] is `Send` and `!Sync`, async methods take `&mut self`.
struct Driver {
    run: std::sync::Arc<CrawlRun>,
    servers: Vec<Serving>,
    arrivals: Opened,
    settings: RunSettings,
    seen_snapshot: u64,
    tightened_resolved: Option<Resolved>,
    read: Read,
    fetching: Fetching,
    state: RunState,
    handoffs: PartitionHandoffs,
    run_leases: Leases,
    wakes: Option<Wakes>,
    queued: Level,
    pages: Pages,
    taught: goodfetch_sync::Arc<Taught>,
    settling: Settlements,
    pending_rate_limit: Vec<settlement::PendingRateLimitRetry>,
    synced_commits: tokio_watch::Receiver<u64>,
    synced_writer_closed: bool,
    maintenance: Option<ContinuousMaintenance>,
    websub: Option<Box<websub::WebSubManager>>,
    pressure: PressureWatch,
    analysis_wake: AnalysisWake,
    held_seconds: goodfetch_engine::metrics::F64Counter,
    held_since: Option<Instant>,
    halt: Option<Halt>,
}

impl Driver {
    /// Opens the Run's admission, [`RunState`], Continuous-crawl maintenance,
    /// and `WebSub` handles, returning `None` if opening failed and ended the
    /// Run.
    async fn open(
        run: std::sync::Arc<CrawlRun>,
        servers: Vec<Serving>,
        mut arrivals: Opened,
        settings: RunSettings,
        choices: TierChoices,
        fetching: Fetching,
        yield_policy: Option<crate::yield_check::YieldPolicy>,
    ) -> Option<Self> {
        let mut state = opened(&run, &settings, choices, &arrivals, &fetching.labels).await?;
        state.configure_analysis_budget(fetching.of_run.pending_bytes.clone());
        let analysis_wake = state.analysis_wake();
        let held_seconds = run.identity().metrics().f64_counter(&ANALYSIS_HELD_SECONDS);
        let handoffs = PartitionHandoffs::open(
            &mut state,
            std::mem::take(&mut arrivals.initial_held_domains),
        );
        // Its before-request Hooks run before each request's Permit is taken
        // (#2905, the owner's decision of 2026-11-07 on #1546).
        if fetching.hooks.before_request() {
            state.permit_after_hooks();
        }
        let halt = run
            .identity()
            .stop_reason()
            .map(Halt::Stop)
            .or_else(|| run.sink_failure_reason().map(Halt::SinkFailed));
        {
            let tally = state.tally();
            fetching
                .in_flight
                .lock()
                .await
                .settled(&run, std::iter::empty::<&str>(), tally);
        }
        let run_leases = leases_of(&run, &arrivals, &state, yield_policy);
        let wakes = state.take_wakes();
        let queued = run.identity().metrics().level(&WORK_ITEM_QUEUED);
        let lessons = Lessons::of(run.identity(), state.frontier());
        let pages = Pages::new(&run, &fetching.in_flight, lessons);
        let taught = state.taught();
        let synced_commits = state.synced_commits();
        // Opened with the Run's resolved settings; tightened Operator policy
        // caps reach the loop through the engine's settings snapshot with zero
        // file reads per admission (ADRs 0031 and 0140). Initialize
        // `seen_snapshot` from the snapshot read the Run opened under so caps
        // written between `Settings::open` and loop entry are never skipped.
        let seen_snapshot = settings.opened_snapshot_read();
        let read = Read::of(settings.resolved());
        let websub_registry = std::sync::Arc::clone(servers[0].context.engine().websub());
        let (maintenance, websub) =
            start_continuous(&run, read.continuous, settings.resolved(), websub_registry).await;
        let pressure = run.governor().share().sample_pressure();
        let mut driver = Self {
            run,
            servers,
            arrivals,
            settings,
            seen_snapshot,
            tightened_resolved: None,
            read,
            fetching,
            state,
            handoffs,
            run_leases,
            wakes,
            queued,
            pages,
            taught,
            settling: Settlements::new(),
            pending_rate_limit: Vec::new(),
            synced_commits,
            synced_writer_closed: false,
            maintenance,
            websub,
            pressure,
            analysis_wake,
            held_seconds,
            held_since: None,
            halt,
        };
        let (level, source) = *driver.pressure.borrow_and_update();
        if is_memory_pressure(level, source) {
            driver.apply_memory_pressure(true).await;
        }
        Some(driver)
    }

    /// Runs the crawl's delivery loop until every work item is settled or the
    /// Run stops.
    async fn run(&mut self) {
        loop {
            self.refresh_tightened_caps().await;
            self.run_continuous_housekeeping().await;
            if !self.pending_rate_limit.is_empty() {
                self.resolve_pending_rate_limit().await;
            }
            if !self.prepare_and_lease().await {
                return;
            }
            let starved = self.run.governor().share().waits(WorkKind::Http);
            self.pages.dismiss();
            self.count_queued();
            // A work item leased whose Session waits to be drawn keeps the
            // crawl from idling, unless it stops: then it goes back to pending
            // uncounted, as the program's own stop counts nothing (#2178).
            let undrawn = self.state.undrawn() > 0;
            match self.maybe_idle(starved, undrawn).await {
                Idled::Ended => return,
                Idled::Again => continue,
                Idled::Waits => {}
            }
            let Some(TurnGates {
                free,
                budget_held,
                wake,
            }) = self.prepare_select_turn(starved).await
            else {
                continue;
            };
            let settles = !self.settling.is_empty();
            let has_websub = self.websub.is_some();
            let has_pending_rate_limit = !self.pending_rate_limit.is_empty();
            let can_end_pages = !self.run.has_warc() || self.settling.is_empty();
            let pages_idle = self.pages.idle();
            let per_attempt = self.state.per_attempt();
            tokio::select! {
                biased;
                () = self.run.identity().owner().cancelled() => {
                    self.cancel_shutdown().await;
                    return;
                }
                reason = self.run.identity().stopping(), if self.halt.is_none() => {
                    self.halt = Some(Halt::Stop(reason));
                }
                reason = self.run.sink_failed(), if self.halt.is_none() => {
                    self.halt = Some(Halt::SinkFailed(reason));
                }
                Some(event) = next_websub_event(self.websub.as_deref_mut()), if has_websub => {
                    self.handle_websub_event(event).await;
                }
                Some(server) = self.arrivals.joined.recv() => {
                    self.servers.push(Serving::joined(server));
                }
                Some(ask) = self.arrivals.asked.next() => {
                    self.answered(ask).await;
                    self.enforce_memory_budget().await;
                }
                () = self.state.serve_politeness() => {}
                Some(written) = self.settling.next(), if settles => {
                    self.completed(written).await;
                    self.enforce_memory_budget().await;
                    self.resolve_ready_drains().await;
                }
                changed = self.synced_commits.changed(), if has_pending_rate_limit && !self.synced_writer_closed => {
                    if changed.is_err() {
                        self.synced_writer_closed = true;
                    }
                }
                Ok(()) = self.pressure.changed(), if !per_attempt => {
                    let (level, source) = *self.pressure.borrow_and_update();
                    self.apply_memory_pressure(is_memory_pressure(level, source)).await;
                }
                moved = self.taught.taken() => {
                    if let Err(error) = self.merged(moved).await {
                        self.end(failed(self.run.identity(), &error)).await;
                        return;
                    }
                }
                ended = self.pages.ended(), if can_end_pages => {
                    self.refresh_tightened_caps().await;
                    let settlement = Box::pin(self.settled(ended)).await;
                    self.settling.push(settlement);
                }
                () = self.analysis_wake.notified(), if budget_held => {}
                () = sleep_until(self.run.identity().clock(), wake), if wake.is_some() => {}
                () = self.run.governor().share().turn(WorkKind::Http), if free && starved => {}
                // With no attempt running, nothing else settles a Session of
                // the browser client: a browser-page place given to the Run is
                // what draws the work items that wait. While one runs, a page's
                // own admission may wait for that turn, so the loop leaves it
                // to the page and draws again as an attempt ends (#2178).
                () = self.run.governor().share().turn(WorkKind::BrowserPage), if undrawn && pages_idle => {}
                key = next_wake(self.wakes.as_mut()) => self.state.wake(key.as_deref()),
            }
        }
    }

    async fn maybe_idle(&mut self, starved: bool, undrawn: bool) -> Idled {
        if !self.pages.idle()
            || !self.settling.is_empty()
            || !self.pending_rate_limit.is_empty()
            || (self.halt.is_none() && undrawn)
        {
            return Idled::Waits;
        }
        if undrawn {
            self.release().await;
        }
        let outcome = self.idled(starved).await;
        if matches!(outcome, Idled::Ended) {
            self.flush_analysis_held(self.run.identity().clock().now());
        }
        outcome
    }

    async fn cancel_shutdown(&mut self) {
        self.flush_analysis_held(self.run.identity().clock().now());
        self.pages.shutdown().await;
        self.abandon_settlements().await;
        self.state.close_admission().await;
        self.release().await;
    }

    /// Computes room gates, analysis-budget hold timing, and wake deadline for
    /// the next `select!` iteration, updating live progress. Returns `None`
    /// when the analysis budget requests an immediate admission re-check.
    async fn prepare_select_turn(&mut self, starved: bool) -> Option<TurnGates> {
        let free = self.halt.is_none() && self.has_room();
        let in_flight_total = self.active_in_flight();
        let needed_bodies = self.state.needed_analysis_bodies(self.fetching.races);
        let budget_held = match self.state.check_analysis_admission(
            in_flight_total,
            needed_bodies,
            self.halt.is_none() && free && !starved,
        ) {
            AnalysisAdmission::Allowed => false,
            AnalysisAdmission::Held => true,
            AnalysisAdmission::RetryCheck => return None,
        };
        let now = self.run.identity().clock().now();
        self.flush_analysis_held(now);
        if budget_held
            && (self.state.undrawn() > 0
                || self.state.ready_at(now).is_some_and(|ready| ready <= now))
        {
            self.held_since = Some(now);
        }
        let mut wake = self.wake_with_websub(self.next_wake_at(free && !starved && !budget_held));
        if let Some(proof_wake) = self.pending_rate_limit.iter().map(|p| p.deadline).min() {
            wake = Some(wake.map_or(proof_wake, |existing| existing.min(proof_wake)));
        }
        let handlers = if self.halt.is_some() {
            progress::HandlerRoom::Held
        } else if free {
            progress::HandlerRoom::Free
        } else {
            progress::HandlerRoom::Full
        };
        self.show_progress(progress::RoomGates {
            handlers,
            starved,
            budget_held,
        })
        .await;
        Some(TurnGates {
            free,
            budget_held,
            wake,
        })
    }

    /// Refreshes `read`, `state`'s `Admission`, and `wakes` from the engine's
    /// settings snapshot when its read counter advanced, applying only
    /// tightened Operator policy caps downward-only and reading no file
    /// (ADRs 0031 and 0140).
    async fn refresh_tightened_caps(&mut self) {
        let current = self.settings.snapshot_read();
        if current == self.seen_snapshot {
            return;
        }
        self.seen_snapshot = current;
        let resolved = effective_resolved(&self.settings, self.tightened_resolved.as_ref());
        if let Some(tightened) = self.settings.apply_snapshot_caps(resolved) {
            self.read.tighten_from(&tightened);
            self.state.apply_tightened_caps(&tightened).await;
            if self.wakes.is_none() {
                self.wakes = self.state.take_wakes();
            }
            self.tightened_resolved = Some(tightened);
        }
    }

    async fn apply_memory_pressure(&mut self, under_pressure: bool) {
        if let Err(error) = self.state.handle_memory_pressure(under_pressure).await {
            tracing::warn!(
                %error,
                run_id = %self.run.identity().id(),
                "memory-pressure handling on Run state failed"
            );
        }
    }

    async fn enforce_memory_budget(&mut self) {
        if let Err(error) = self.state.enforce_memory_budget().await {
            tracing::warn!(
                %error,
                run_id = %self.run.identity().id(),
                "memory-budget enforcement on Run state failed"
            );
        }
    }

    /// Total attempts actively running across all serving Connections
    /// (excluding leased items parked in `undrawn` awaiting Session draw, so
    /// `waiting` with `max_pending_bytes == 0` can still redraw an undrawn
    /// item when nothing runs).
    fn active_in_flight(&self) -> usize {
        self.servers.iter().map(|server| server.in_flight).sum()
    }

    /// Flushes elapsed time held back by the analysis byte budget into
    /// `goodfetch.crawl.analysis_held_seconds`.
    fn flush_analysis_held(&mut self, now: Instant) {
        if let Some(since) = self.held_since.take() {
            let elapsed = now.saturating_duration_since(since).as_secs_f64();
            if elapsed > 0.0 {
                self.held_seconds.add(elapsed);
            }
        }
    }

    /// Whether one of `servers` serves with fewer attempts in flight than
    /// `policy`'s handler concurrency.
    fn has_room(&mut self) -> bool {
        let concurrency = self.read.policy.handler_concurrency;
        self.servers
            .iter_mut()
            .any(|server| server.serves() && server.in_flight < concurrency)
    }

    /// Sets the crawl's live parts of its Run's progress (ADR 0102) as its
    /// `servers` stand, given whether it stops, whether a serving Connection
    /// has room, whether the governor starves it, and whether the analysis
    /// byte budget holds it, with its admission's rate cap.
    async fn show_progress(&mut self, mut gates: progress::RoomGates) {
        let serving = self.servers.iter_mut().any(Serving::serves);
        let handlers = self.active_in_flight();
        let now = self.run.identity().clock().now();
        let rate = self.state.rate_held(now);
        if !serving {
            gates.handlers = progress::HandlerRoom::Held;
        }
        let room = progress::room(gates, rate);
        let concurrency = self.read.policy.handler_concurrency;
        let queued = self.state.queued(now, HELD_DOMAINS);
        let waiting_for_session = self.state.undrawn_domains();
        let resolved = effective_resolved(&self.settings, self.tightened_resolved.as_ref());
        progress::show(
            &self.run,
            (&queued, now),
            resolved,
            room,
            (handlers, concurrency),
            &waiting_for_session,
            &self.fetching.in_flight,
        )
        .await;
    }

    /// Sets `queued`, the crawl's `goodfetch.work_item.queued`, to the
    /// Frontier's whole depth (ADR 0050's note of 2026-11-23): the work items
    /// its Run state has pending, as its progress counts them, those leased to
    /// the attempts its `servers` hold left out.
    fn count_queued(&mut self) {
        let leased = self.active_in_flight();
        self.queued
            .set(usize::try_from(self.state.tally().pending(leased)).unwrap_or(usize::MAX));
    }

    /// Shows the crawl's requests by state as its Run state counts them now
    /// and, in the same change of the Run's progress, that the attempts of the
    /// work items `ended` left the requests `in_flight`, their outcomes
    /// written (ADR 0102; #2167).
    async fn show_counted<'a>(&mut self, ended: impl IntoIterator<Item = &'a str>) {
        let tally = self.state.tally();
        self.fetching
            .in_flight
            .lock()
            .await
            .settled(&self.run, ended, tally);
    }

    /// Ends the Run as `ending` says, once its admission gave back what it
    /// held.
    async fn end(&mut self, ending: Ending) {
        self.state.close_admission().await;
        self.run.end(ending).await;
    }

    /// Hands the Run's report the warning that `rotated` took an address
    /// within a block blocked on its domain (ADR 0044).
    async fn warn_rotated(&mut self, rotated: Rotated) {
        let warning = RunWarning {
            code: LOCAL_ADDRESS_ROTATED_WITHIN_BLOCK.to_owned(),
            message: format!(
                "Every block of `egress.local_addresses` was blocked on {} during the run, so the Session that replaced a blocked one took an address within a blocked block.",
                rotated.domain_key
            ),
            sessions: vec![rotated.session.0],
            folder: None,
            path: None,
            details: None,
        };
        if let Err(error) = self.run.warnings().warn(warning).await {
            tracing::warn!(%error, run_id = %self.run.identity().id(), "the warning of a Session rotating within a block was not kept");
        }
    }

    /// Writes what the gate changed into the run file.
    async fn journal(&mut self) {
        let clock = self.run.identity().clock();
        if let Err(error) = self.state.journal(clock.wall(), clock.now()).await {
            tracing::warn!(%error, run_id = %self.run.identity().id(), "the crawl's per-domain queues were not journaled");
        }
    }

    /// Returns the leased work items to pending, without counting them.
    async fn release(&mut self) {
        if let Err(error) = self.state.release().await {
            tracing::warn!(%error, run_id = %self.run.identity().id(), "the crawl's leases were not released");
        }
    }
}

fn is_memory_pressure(
    level: goodfetch_protocol::governor::GovernorLevel,
    source: Option<goodfetch_protocol::governor::PressureSource>,
) -> bool {
    use goodfetch_protocol::governor::{GovernorLevel, PressureSource};
    matches!(level, GovernorLevel::Pressure | GovernorLevel::Critical)
        && matches!(
            source,
            Some(PressureSource::Memory | PressureSource::HostMemory) | None
        )
}

/// The ending of a crawl whose state or admission failed with `error`, or
/// whose start could not give it its Limits: `failed`, its ending calls
/// raising `run_state_unavailable` (ADR 0102).
pub(crate) fn failed(run: &RunIdentity, error: &dyn std::fmt::Display) -> Ending {
    let details = RunDetails {
        run_id: run.id().clone(),
        path: Some(run.folder().display().to_string()),
    };
    Ending::Failed(EndingError {
        code: RUN_STATE_UNAVAILABLE.name.to_owned(),
        message: format!("The crawl `{}` failed: {error}", run.id()),
        details: match serde_json::to_value(details) {
            Ok(Value::Object(details)) => details,
            _ => Map::new(),
        },
    })
}

/// The next key of the Run that a Permit given back woke, `None` for every
/// held key; never, when the Run shares no Politeness.
async fn next_wake(wakes: Option<&mut Wakes>) -> Option<String> {
    match wakes {
        Some(wakes) => wakes.next().await,
        None => std::future::pending().await,
    }
}

/// Sleeps until `moment`, if any.
async fn sleep_until(clock: Clock, moment: Option<Instant>) {
    if let Some(moment) = moment {
        clock.sleep_until(moment).await;
    }
}

/// One more retry in `goodfetch.work_item.retried`.
fn count_retry(run: &RunIdentity) {
    run.metrics()
        .meter()
        .u64_counter(WORK_ITEM_RETRIED.name)
        .with_description(WORK_ITEM_RETRIED.description)
        .with_unit(WORK_ITEM_RETRIED.unit)
        .build()
        .add(1, &[]);
}

#[cfg(test)]
mod maintenance_write_tests {
    use std::fmt::Write as _;
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;

    use goodfetch_engine::run_state::{RunState as EngineRunState, RunStateOptions};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::TestEnv;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Metadata, Subscriber, span};

    use super::continuous::{
        ensure_forget_indexes_logged, prune_acknowledged_logged, stamp_unseen_logged,
    };

    #[derive(Clone, Default)]
    struct WarningCapture {
        #[expect(
            clippy::disallowed_types,
            reason = "test-only tracing subscriber captures warning messages"
        )]
        messages: Arc<std::sync::Mutex<Vec<String>>>,
    }

    struct MessageVisitor(String);

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            let _ = write!(self.0, "{}={value:?}", field.name());
        }
    }

    impl Subscriber for WarningCapture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= Level::WARN
        }

        fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }

        fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}
        fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() <= Level::WARN {
                let mut visitor = MessageVisitor(String::new());
                event.record(&mut visitor);
                self.messages.lock().unwrap().push(visitor.0);
            }
        }

        fn enter(&self, _span: &span::Id) {}
        fn exit(&self, _span: &span::Id) {}
    }

    #[test]
    fn maintenance_write_failures_emit_structured_warnings_instead_of_silent_drop() {
        let env = TestEnv::new();
        let db_path = env.folder().join("run.sqlite");
        let capture = WarningCapture::default();
        let dispatch = tracing::Dispatch::new(capture.clone());
        let run_id = RunId::parse("crawl-maint-warn").unwrap();

        goodfetch_test_support::runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            // Open a bare RunState with NO frontier/dataset tables so SQLite
            // returns genuine persistence errors for all 3 maintenance writes.
            let state =
                EngineRunState::open(db_path, &RunStateOptions::default(), Vec::new(), 1, &owner)
                    .await
                    .unwrap();

            let _guard = tracing::dispatcher::set_default(&dispatch);
            ensure_forget_indexes_logged(&state, &run_id).await;
            prune_acknowledged_logged(&state, &run_id, UNIX_EPOCH).await;
            stamp_unseen_logged(&state, &run_id, 42, "seeding").await;
            stamp_unseen_logged(&state, &run_id, 43, "forwarded_seeds").await;

            drop(state);
            owner.stop().await;
        });

        let messages = capture.messages.lock().unwrap();
        assert!(
            messages.iter().any(
                |m| m.contains("failed to create visited-identity forget indexes")
                    && m.contains("crawl-maint-warn")
            ),
            "expected forget-index warning, got: {messages:?}"
        );
        assert!(
            messages.iter().any(
                |m| m.contains("failed to prune acknowledged dataset records")
                    && m.contains("crawl-maint-warn")
            ),
            "expected prune warning, got: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("failed to stamp unseen visited identities")
                    && m.contains("seeding")),
            "expected seeding stamp_unseen warning, got: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("failed to stamp unseen visited identities")
                    && m.contains("forwarded_seeds")),
            "expected forwarded_seeds stamp_unseen warning, got: {messages:?}"
        );
    }
}
