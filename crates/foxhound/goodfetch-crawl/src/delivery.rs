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
use goodfetch_engine::admission::{Admission, Wakes};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Level;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::Ending;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_fetch_tier::RunHandOver;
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
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::crawl_run::CrawlRun;
use crate::policy::CrawlPolicy;
use crate::progress::{self, SharedInFlight};
use crate::run_state::{AnalysisAdmission, RunState, StateError};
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
    hook_raised_failure, invalid_hook_change_failure, run_hand_over, status_failure,
    unexpected_ending_failure, validate_before_request_headers,
};
pub(crate) use failure::{AttemptFailure, reported_block};
pub(crate) use open::{DriveArgs, ResumeArgs, drive, resume};

use attempt::Lessons;
use continuous::{
    ContinuousMaintenance, handle_websub_event, next_wake_at, next_websub_event, start_continuous,
    wake_with_websub,
};
use fetching::{Fetching, Read, refresh_tightened_caps};
use idle::{Idled, IdledArgs, idled};
use leasing::{PrepareAndLeaseArgs, prepare_and_lease};
use merged::merged;
use open::{leases_of, opened};
use pages::Pages;
use partition::{PartitionHandoffs, answered};
use settlement::{CompletedArgs, SettledArgs, Settlements, abandoned, completed, settled};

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
    run.clock()
        .wall()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Why the delivery loop stops admitting work and ends once nothing is in
/// flight.
enum Halt {
    /// A stop requested of the Run (pause, abort, limit, timeout, drain).
    Stop(StopReason),
    /// A Sink failed under `crawl.on_sink_failure: stop` (ADR 0026).
    SinkFailed(String),
}

/// The delivery loop's turn once nothing is in flight: it ends a stopped
/// Governor memory-pressure watch receiver threaded through the delivery loop
/// and its idle waits so transitions between `deliver` and `waited` are never
/// missed or observed redundantly.
type PressureWatch = tokio::sync::watch::Receiver<(
    goodfetch_protocol::governor::GovernorLevel,
    Option<goodfetch_protocol::governor::PressureSource>,
)>;

struct DeliveryState<'a> {
    admission: &'a mut Admission,
    state: &'a mut RunState,
    handoffs: &'a mut PartitionHandoffs,
}

struct ContinuousHandles<'a> {
    maintenance: Option<&'a ContinuousMaintenance>,
    websub: Option<&'a mut websub::WebSubManager>,
    pressure: &'a mut PressureWatch,
}

/// The delivery's loop, which returns once the Run ended or stopped, each
/// attempt it starts handing over `handing` with its own part. It owns the
/// crawl's Run state, which starts from the Session pool the run file
/// holds and from `choices`, and answers what every other task asks of it
/// Current wall-clock time of `run` in milliseconds since the Unix epoch.
fn now_ms_of(run: &CrawlRun) -> u64 {
    run.identity()
        .point_in_time()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

struct DeliverArgs<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    servers: &'a mut Vec<Serving>,
    arrivals: &'a mut Opened,
    settings: &'a RunSettings,
    choices: TierChoices,
    fetching: &'a Fetching<'a>,
    handing: &'a std::sync::Arc<RunHandOver>,
    yield_policy: Option<crate::yield_check::YieldPolicy>,
}

/// (ADR 0142).
#[expect(
    clippy::too_many_lines,
    reason = "central select! loop coordinating delivery, politeness, settlements, revisits, and WebSub"
)]
async fn deliver(args: DeliverArgs<'_>) {
    let DeliverArgs {
        run,
        servers,
        arrivals,
        settings,
        choices,
        fetching,
        handing,
        yield_policy,
    } = args;
    let Some((mut admission, mut state)) =
        opened(run, settings, choices, arrivals, &fetching.labels).await
    else {
        return;
    };
    state.configure_analysis_budget(handing.pending_bytes.clone());
    let held_seconds = run.identity().metrics().f64_counter(&ANALYSIS_HELD_SECONDS);
    let mut held_since: Option<Instant> = None;
    let mut handoffs = PartitionHandoffs::open(
        &mut admission,
        std::mem::take(&mut arrivals.initial_held_domains),
    );
    // Its before-request Hooks run before each request's Permit is taken
    // (#2905, the owner's decision of 2026-11-07 on #1546).
    if fetching.hooks.before_request() {
        admission.permit_after_hooks();
    }
    let (in_flight, mut halt) = (
        &fetching.in_flight,
        run.identity()
            .stop_reason()
            .map(Halt::Stop)
            .or_else(|| run.sink_failure_reason().map(Halt::SinkFailed)),
    );
    show_counted(run, &state, in_flight, []).await;
    let run_leases = leases_of(run, arrivals, &admission, yield_policy);
    let mut wakes = admission.wakes();
    let mut queued = run.identity().metrics().level(&WORK_ITEM_QUEUED);
    let lessons = Lessons::of(run.identity(), state.frontier());
    let mut pages = Pages::new(run, in_flight, lessons);
    let (taught, mut settling) = (state.taught(), Settlements::new());
    let mut pending_rate_limit: Vec<settlement::PendingRateLimitRetry> = Vec::new();
    let mut synced_commits = state.synced_commits();
    let mut synced_writer_closed = false;
    // Opened with the Run's resolved settings; tightened Operator policy caps
    // reach the loop through the engine's settings snapshot with zero file
    // reads per admission (ADRs 0031 and 0140). Initialize `seen_snapshot` from
    // the snapshot read the Run opened under so caps written between
    // `Settings::open` and loop entry are never skipped.
    let mut seen_snapshot = settings.opened_snapshot_read();
    let mut effective_resolved = std::borrow::Cow::Borrowed(settings.resolved());
    let mut read = Read::of(&effective_resolved);
    let websub_registry = std::sync::Arc::clone(servers[0].context.engine().websub());
    let (mut maintenance, mut websub) = start_continuous(
        run,
        read.continuous,
        effective_resolved.as_ref(),
        websub_registry,
    )
    .await;
    let mut pressure = run.governor().share().sample_pressure();
    {
        let (level, source) = *pressure.borrow_and_update();
        if is_memory_pressure(level, source) {
            apply_memory_pressure(run, &mut state, true).await;
        }
    }
    loop {
        refresh_tightened_caps(
            settings,
            &mut seen_snapshot,
            &mut effective_resolved,
            &mut read,
            &mut admission,
            &mut wakes,
        )
        .await;
        if let Some(maint) = &mut maintenance {
            maint.maybe_run(run, &mut state).await;
        }
        if let Some(ws) = &mut websub {
            let http = fetching.http.cloned().map(std::sync::Arc::new);
            ws.renew_expiring(run, http.as_ref(), now_ms_of(run)).await;
        }
        if !pending_rate_limit.is_empty() {
            settlement::resolve_pending_rate_limit(settlement::ResolvePendingRateLimitArgs {
                run,
                admission: &mut admission,
                state: &mut state,
                in_flight,
                pending: &mut pending_rate_limit,
                synced_commits: &mut synced_commits,
                halting: halt.is_some(),
                writer_closed: synced_writer_closed,
            })
            .await;
        }
        if !prepare_and_lease(PrepareAndLeaseArgs {
            run,
            read: &read,
            run_leases: &run_leases,
            admission: &mut admission,
            state: &mut state,
            servers,
            pages: &mut pages,
            fetching,
            handing,
            stopping: halt.is_some(),
            settling_empty: settling.is_empty(),
        })
        .await
        {
            return;
        }
        let starved = run.governor().share().waits(WorkKind::Http);
        pages.dismiss();
        count_queued(&state, servers, &mut queued);
        // A work item leased whose Session waits to be drawn keeps the
        // crawl from idling, unless it stops: then it goes back to pending
        // uncounted, as the program's own stop counts nothing (#2178).
        let undrawn = state.undrawn() > 0;
        if pages.idle()
            && settling.is_empty()
            && pending_rate_limit.is_empty()
            && (halt.is_some() || !undrawn)
        {
            if undrawn {
                release(run, &state).await;
            }
            match idled(IdledArgs {
                run,
                resolved: effective_resolved.as_ref(),
                delivery: DeliveryState {
                    admission: &mut admission,
                    state: &mut state,
                    handoffs: &mut handoffs,
                },
                servers: &mut *servers,
                arrivals: &mut *arrivals,
                in_flight,
                continuous: ContinuousHandles {
                    maintenance: maintenance.as_ref(),
                    websub: websub.as_deref_mut(),
                    pressure: &mut pressure,
                },
                halt: halt.take(),
                starved,
            })
            .await
            {
                Idled::Ended => {
                    flush_analysis_held(
                        run.identity().clock().now(),
                        &mut held_since,
                        &held_seconds,
                    );
                    return;
                }
                Idled::Again(reason) => {
                    halt = reason;
                    continue;
                }
                Idled::Waits => {}
            }
        }
        let free = halt.is_none() && has_room(servers, read.policy);
        let in_flight_total = active_in_flight(servers);
        let needed_bodies = state.needed_analysis_bodies(fetching.races);
        let budget_held = match state.check_analysis_admission(
            in_flight_total,
            needed_bodies,
            halt.is_none() && free && !starved,
        ) {
            AnalysisAdmission::Allowed => false,
            AnalysisAdmission::Held => true,
            AnalysisAdmission::RetryCheck => continue,
        };
        let now = run.identity().clock().now();
        flush_analysis_held(now, &mut held_since, &held_seconds);
        if budget_held
            && (state.undrawn() > 0 || admission.ready_at(now).is_some_and(|ready| ready <= now))
        {
            held_since = Some(now);
        }
        let mut wake = wake_with_websub(
            run,
            next_wake_at(
                run,
                &read,
                &admission,
                &state,
                free && !starved && !budget_held,
            ),
            websub.as_deref(),
        );
        let has_pending_rate_limit = !pending_rate_limit.is_empty();
        if has_pending_rate_limit
            && let Some(proof_wake) = pending_rate_limit.iter().map(|p| p.deadline).min()
        {
            wake = Some(wake.map_or(proof_wake, |existing| existing.min(proof_wake)));
        }
        let handlers = if halt.is_some() {
            progress::HandlerRoom::Held
        } else if free {
            progress::HandlerRoom::Free
        } else {
            progress::HandlerRoom::Full
        };
        let gates = progress::RoomGates {
            handlers,
            starved,
            budget_held,
        };
        show(ShowProgressArgs {
            run,
            admission: &mut admission,
            resolved: effective_resolved.as_ref(),
            policy: read.policy,
            servers,
            gates,
            state: &state,
            in_flight,
        })
        .await;
        let settles = !settling.is_empty();
        let has_websub = websub.is_some();
        tokio::select! {
            biased;
            () = run.identity().owner().cancelled() => {
                flush_analysis_held(
                    run.identity().clock().now(),
                    &mut held_since,
                    &held_seconds,
                );
                pages.shutdown().await;
                abandoned(&mut settling).await;
                admission.close().await;
                release(run, &state).await;
                return;
            }
            reason = run.identity().stopping(), if halt.is_none() => halt = Some(Halt::Stop(reason)),
            reason = run.sink_failed(), if halt.is_none() => halt = Some(Halt::SinkFailed(reason)),
            Some(event) = next_websub_event(websub.as_deref_mut()), if has_websub => {
                handle_websub_event(run, &mut state, websub.as_deref_mut(), event).await;
            }
            Some(server) = arrivals.joined.recv() => {
                servers.push(Serving::joined(server));
            }
            Some(ask) = arrivals.asked.next() => {
                answered(
                    run,
                    DeliveryState {
                        admission: &mut admission,
                        state: &mut state,
                        handoffs: &mut handoffs,
                    },
                    in_flight,
                    ask,
                )
                .await;
                enforce_memory_budget(run, &mut state).await;
            }
            () = admission.serve_politeness() => {}
            Some(written) = settling.next(), if settles => {
                completed(CompletedArgs {
                    run,
                    admission: &mut admission,
                    servers: servers.as_mut_slice(),
                    state: &mut state,
                    fetching,
                    websub: websub.as_deref_mut(),
                    pending_rate_limit: &mut pending_rate_limit,
                    synced_commits: &synced_commits,
                    written,
                })
                .await;
                enforce_memory_budget(run, &mut state).await;
                handoffs.resolve_ready_drains(run, &mut admission, &mut state, in_flight).await;
            }
            changed = synced_commits.changed(), if has_pending_rate_limit && !synced_writer_closed => {
                if changed.is_err() {
                    synced_writer_closed = true;
                }
            }
            Ok(()) = pressure.changed(), if !state.per_attempt() => {
                let (level, source) = *pressure.borrow_and_update();
                apply_memory_pressure(run, &mut state, is_memory_pressure(level, source)).await;
            }
            moved = taught.taken() => merged(run, (&mut admission, &mut state), in_flight, moved).await,
            ended = pages.ended(), if !run.has_warc() || settling.is_empty() => {
                refresh_tightened_caps(
                    settings,
                    &mut seen_snapshot,
                    &mut effective_resolved,
                    &mut read,
                    &mut admission,
                    &mut wakes,
                )
                .await;
                let settlement = Box::pin(settled(SettledArgs {
                    run,
                    read,
                    state: &mut state,
                    fetching,
                    servers,
                    websub: websub.as_deref(),
                    ended,
                }))
                .await;
                settling.push(settlement);
            }
            () = state.wait_for_analysis_budget(), if budget_held => {}
            () = sleep_until(run.identity().clock(), wake), if wake.is_some() => {}
            () = run.governor().share().turn(WorkKind::Http), if free && starved => {}
            // With no attempt running, nothing else settles a Session of
            // the browser client: a browser-page place given to the Run is
            // what draws the work items that wait. While one runs, a page's
            // own admission may wait for that turn, so the loop leaves it
            // to the page and draws again as an attempt ends (#2178).
            () = run.governor().share().turn(WorkKind::BrowserPage), if undrawn && pages.idle() => {}
            key = next_wake(wakes.as_mut()) => admission.wake(key.as_deref()),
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

async fn apply_memory_pressure(run: &CrawlRun, state: &mut RunState, under_pressure: bool) {
    if let Err(error) = state.handle_memory_pressure(under_pressure).await {
        tracing::warn!(
            %error,
            run_id = %run.identity().id(),
            "memory-pressure handling on Run state failed"
        );
    }
}

async fn enforce_memory_budget(run: &CrawlRun, state: &mut RunState) {
    if let Err(error) = state.enforce_memory_budget().await {
        tracing::warn!(
            %error,
            run_id = %run.identity().id(),
            "memory-budget enforcement on Run state failed"
        );
    }
}

/// Total attempts actively running across all serving Connections (excluding
/// leased items parked in `undrawn` awaiting Session draw, so `waiting` with
/// `max_pending_bytes == 0` can still redraw an undrawn item when nothing runs).
fn active_in_flight(servers: &[Serving]) -> usize {
    servers.iter().map(|server| server.in_flight).sum()
}

/// Flushes elapsed time held back by the analysis byte budget into
/// `goodfetch.crawl.analysis_held_seconds`.
fn flush_analysis_held(
    now: Instant,
    held_since: &mut Option<Instant>,
    held_seconds: &goodfetch_engine::metrics::F64Counter,
) {
    if let Some(since) = held_since.take() {
        let elapsed = now.saturating_duration_since(since).as_secs_f64();
        if elapsed > 0.0 {
            held_seconds.add(elapsed);
        }
    }
}

/// Whether one of `servers` serves with fewer attempts in flight than
/// `policy`'s handler concurrency.
fn has_room(servers: &mut [Serving], policy: CrawlPolicy) -> bool {
    servers
        .iter_mut()
        .any(|server| server.serves() && server.in_flight < policy.handler_concurrency)
}

struct ShowProgressArgs<'a> {
    run: &'a CrawlRun,
    admission: &'a mut Admission,
    resolved: &'a Resolved,
    policy: CrawlPolicy,
    servers: &'a mut [Serving],
    gates: progress::RoomGates,
    state: &'a RunState,
    in_flight: &'a SharedInFlight,
}

/// Sets the crawl's live parts of its Run's progress (ADR 0102) as its
/// `servers` stand, given whether it stops, whether a serving Connection
/// has room, whether the governor starves it, and whether the analysis byte
/// budget holds it, with its admission's rate cap.
async fn show(args: ShowProgressArgs<'_>) {
    let ShowProgressArgs {
        run,
        admission,
        resolved,
        policy,
        servers,
        mut gates,
        state,
        in_flight,
    } = args;
    let serving = servers.iter_mut().any(Serving::serves);
    let handlers = servers.iter().map(|server| server.in_flight).sum();
    let now = run.identity().clock().now();
    let rate = admission.rate_held(now);
    if !serving {
        gates.handlers = progress::HandlerRoom::Held;
    }
    let room = progress::room(gates, rate);
    let concurrency = policy.handler_concurrency;
    let queued = admission.queued(now, HELD_DOMAINS);
    let waiting_for_session = state.undrawn_domains();
    progress::show(
        run,
        (&queued, now),
        resolved,
        room,
        (handlers, concurrency),
        &waiting_for_session,
        in_flight,
    )
    .await;
}

/// Sets `count`, the crawl's `goodfetch.work_item.queued`, to the
/// Frontier's whole depth (ADR 0050's note of 2026-11-23): the work items
/// its Run state `state` has pending, as its progress counts them, those
/// leased to the attempts its `servers` hold left out.
fn count_queued(state: &RunState, servers: &[Serving], count: &mut Level) {
    let leased = servers.iter().map(|server| server.in_flight).sum();
    count.set(usize::try_from(state.tally().pending(leased)).unwrap_or(usize::MAX));
}

/// Shows the crawl's requests by state as its Run state `state` counts
/// them now and, in the same change of the Run's progress, that the
/// attempts of the work items `ended` left the requests `in_flight`, their
/// outcomes written (ADR 0102; #2167).
async fn show_counted<'a>(
    run: &CrawlRun,
    state: &RunState,
    in_flight: &SharedInFlight,
    ended: impl IntoIterator<Item = &'a str>,
) {
    in_flight.lock().await.settled(run, ended, state.tally());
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

/// Ends the Run as `ending` says, once its admission gave back what it held.
async fn end(run: &CrawlRun, admission: &mut Admission, ending: Ending) {
    admission.close().await;
    run.end(ending).await;
}

/// The next key of the Run that a Permit given back woke, `None` for every
/// held key; never, when the Run shares no Politeness.
async fn next_wake(wakes: Option<&mut Wakes>) -> Option<String> {
    match wakes {
        Some(wakes) => wakes.next().await,
        None => std::future::pending().await,
    }
}

/// Hands the Run's report the warning that `rotated` took an address within
/// a block blocked on its domain (ADR 0044).
async fn warn_rotated(run: &CrawlRun, rotated: Rotated) {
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
    if let Err(error) = run.warnings().warn(warning).await {
        tracing::warn!(%error, run_id = %run.identity().id(), "the warning of a Session rotating within a block was not kept");
    }
}

/// Put back pending requests and any displaced visits for the same key.
async fn fill(
    run: &CrawlRun,
    state: &mut RunState,
    admission: &mut Admission,
    key: Option<String>,
) -> Result<(), StateError> {
    for waiting in state.waiting(key.clone(), admission.bound()).await? {
        state.enqueued(admission.enqueue(waiting));
    }
    if let Some(key) = key
        && !run.is_let_finish()
    {
        state
            .refill_revisits(&key, wall_ms(run.identity()), |item| {
                admission.enqueue(item)
            })
            .await?;
    }
    Ok(())
}

/// Writes what the gate changed into the run file.
async fn journal(run: &CrawlRun, state: &RunState, admission: &mut Admission) {
    let clock = run.identity().clock();
    if let Some(journal) = admission.journal(clock.wall(), clock.now())
        && let Err(error) = state.journal(journal).await
    {
        tracing::warn!(%error, run_id = %run.identity().id(), "the crawl's per-domain queues were not journaled");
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

/// Returns the leased work items to pending, without counting them.
async fn release(run: &CrawlRun, state: &RunState) {
    if let Err(error) = state.release().await {
        tracing::warn!(%error, run_id = %run.identity().id(), "the crawl's leases were not released");
    }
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
