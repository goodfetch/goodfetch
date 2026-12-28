//! Work-item admission, governor HTTP permits, Session drawing, and leasing
//! to serving handler Connections (ADRs 0040, 0041, 0105, 0122 and 0142).

use std::time::SystemTime;

use goodfetch_engine::governor::Permit;
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_fetch_tier::{FetchAdmission, HttpTier, ReservedSend, RunHandOver};
use goodfetch_protocol::foxhound::crawl::RESPONSE_UNAVAILABLE;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::progress::{InFlightPhase, InFlightRequest};
use goodfetch_protocol::governor::WorkKind;

use super::attempt::{Tiering, leased_count};
use super::continuous::{advance_revisits, warn_domain_behind};
use super::fetching::{Fetching, HandOverArgs, Read, ServedArgs};
use super::pages::{Pages, Start};
use super::revisit::plan_revisit_for_lease;
use super::watch::Watch;
use super::{Serving, active_in_flight, end, failed, show_counted, warn_rotated};
use crate::crawl_run::CrawlRun;
use crate::lease::Leases;
use crate::run_state::{AdmitBatch, Drawing, Drawn, DrawnSession, RunState, StateError};
use crate::work_items::Leased;

pub(super) struct PrepareAndLeaseArgs<'a> {
    pub(super) run: &'a std::sync::Arc<CrawlRun>,
    pub(super) read: &'a Read,
    pub(super) run_leases: &'a Leases,
    pub(super) state: &'a mut RunState,
    pub(super) servers: &'a mut [Serving],
    pub(super) pages: &'a mut Pages,
    pub(super) fetching: &'a Fetching<'a>,
    pub(super) handing: &'a std::sync::Arc<RunHandOver>,
    pub(super) stopping: bool,
    pub(super) settling_empty: bool,
}

/// Runs the start-of-turn Safe-point Clean-up rules refresh (under
/// `clean_up.follow_latest`), enqueues due revisits, and leases pending work
/// items to connected servers. Returns `false` if the Run failed and ended.
pub(super) async fn prepare_and_lease(args: PrepareAndLeaseArgs<'_>) -> bool {
    let PrepareAndLeaseArgs {
        run,
        read,
        run_leases,
        state,
        servers,
        pages,
        fetching,
        handing,
        stopping,
        settling_empty,
    } = args;
    let at_safe_point = !stopping && pages.idle() && settling_empty && state.undrawn() == 0;
    if read.follow_latest
        && at_safe_point
        && let Some(switched) = run.refresh_clean_up_rules().await
    {
        run_leases.set_clean_up_rules(Some(switched.to_version));
    }
    if !advance_revisits(run, read, stopping, state).await {
        return false;
    }
    if !stopping
        && let Err(error) = lease_to_servers(
            run,
            run_leases,
            Pooled {
                state,
                read,
                fetching,
                handing,
            },
            servers,
            pages,
        )
        .await
    {
        tracing::error!(%error, run_id = %run.identity().id(), "the crawl's work items could not be leased");
        end(run, state, failed(run.identity(), &error)).await;
        return false;
    }
    true
}

/// What each attempt is given: a Session drawn from the crawl's Session
/// pool under the Run's settings now, the tier that fetches its request's
/// document, and what every attempt of the Run hands over alike.
struct Pooled<'a> {
    state: &'a mut RunState,
    read: &'a Read,
    fetching: &'a Fetching<'a>,
    handing: &'a std::sync::Arc<RunHandOver>,
}

/// Admits work items up to each serving Connection's room and the HTTP
/// admissions the engine's Resource governor gives the Run now, leases
/// them and draws the Session of the pool that serves each in one write of
/// run state, committed before any handler request is sent, and starts an
/// attempt for each on that Connection, which holds its admission until it
/// ends (ADR 0040). A Run the governor gave none waits for its turn. While
/// a work item leased waits for its Session of the browser client to be
/// drawn, the Run draws those again first, in their turn, and admits no
/// other work item, so no more wait than its Connections have room for
async fn record_in_flight_start(
    run: &std::sync::Arc<CrawlRun>,
    pooled: &mut Pooled<'_>,
    leased: &crate::work_items::Leased,
    fetches: Option<FetchTier>,
) {
    pooled.fetching.in_flight.lock().await.began(
        run,
        in_flight_request(leased, fetches, run.identity().point_in_time()),
    );
    if let Some(router) = pooled.state.partition_router() {
        router.on_start_fetch(&leased.waiting.key);
    }
}

/// Leases ready work items to every handler server with room, up to
/// `handler_concurrency`, and starts each attempt on `pages`.
/// (#2178).
/// Attaches a per-attempt WARC capture tap to `tiering` and `reader` when
/// `warc.enabled` is true for `run` (ADRs 0105 and 0122).
fn attach_warc(
    run: &CrawlRun,
    tiering: Tiering,
    reader: Option<HttpTier>,
) -> (Tiering, Option<HttpTier>) {
    let Some(capture) = run.warc_capture() else {
        return (tiering, reader);
    };
    let tiering = tiering.with_warc(capture.clone());
    let reader = reader.map(|r| r.with_warc_capture(capture));
    (tiering, reader)
}

#[expect(
    clippy::too_many_lines,
    reason = "single leasing pass coordinating analysis budget, governor admission, session draw, and attempt start"
)]
async fn lease_to_servers(
    run: &std::sync::Arc<CrawlRun>,
    run_leases: &Leases,
    mut pooled: Pooled<'_>,
    servers: &mut [Serving],
    pages: &mut Pages,
) -> Result<(), StateError> {
    let policy = pooled.read.policy;
    let mut in_flight_total = active_in_flight(servers);
    for (place, server) in servers.iter_mut().enumerate() {
        if !server.serves() || server.in_flight >= policy.handler_concurrency {
            continue;
        }
        // A Run with no work item ready asks the governor for nothing, and
        // passes any turn it waits for to the Runs that wait.
        let now = run.identity().clock().now();
        let undrawn = pooled.state.undrawn();
        if undrawn == 0 && pooled.state.ready_at(now).is_none_or(|ready| ready > now) {
            run.governor().share().pass(WorkKind::Http);
            return Ok(());
        }
        let bodies_per_lease = pooled.state.needed_analysis_bodies(pooled.fetching.races);
        let room = pooled.state.max_analysis_leases(
            in_flight_total,
            policy.handler_concurrency - server.in_flight,
            bodies_per_lease,
        );
        if room == 0 {
            run.governor().share().pass(WorkKind::Http);
            return Ok(());
        }
        let mut permits = http_admissions(run, room, undrawn);
        if permits.is_empty() {
            return Ok(());
        }
        // Reserve analysis budget BEFORE claiming from Politeness/Frontier so
        // a concurrent hedge winning the last slot never parks a freshly
        // leased item in `undrawn` or misreports a budget wait as `session`.
        let reserved_bytes = pooled
            .state
            .reserve_analysis_leases(permits.len(), bodies_per_lease);
        if reserved_bytes.is_empty() {
            drop(permits);
            run.governor().share().pass(WorkKind::Http);
            return Ok(());
        }
        let served = served(run, reserved_bytes, &mut pooled).await?;
        in_flight_total += served.len();
        let notices = pooled.state.drain_pool_notices();
        for rotated in notices.rotated {
            warn_rotated(run, rotated).await;
        }
        pooled
            .fetching
            .close_sessions(run.identity(), notices.closable, &server.context)
            .await;
        for drawn in served {
            let Drawn {
                leased,
                session:
                    DrawnSession {
                        session,
                        in_browser,
                        local,
                        sends_from,
                        status,
                        holds_login,
                    },
                chosen,
                transport,
                site_files,
                attempt_bytes,
            } = drawn;
            let lease = run_leases.grant_with_url(
                crate::lease::request_ref(&leased.crawl_request),
                leased.url.clone(),
                leased.lease_epoch,
                policy.lease_length(),
            );
            server.in_flight += 1;
            let copies = pooled.state.second_copies();
            let reserved_send =
                ReservedSend::at(pooled.state.reserved_send(&leased.crawl_request.id));
            let fetching = &pooled.fetching;
            let (tiering, reader) = fetching.served(ServedArgs {
                state: pooled.state,
                leased: &leased,
                session: &session,
                local,
                sends_from,
                chosen,
                transport,
                site_files,
                second_copies: &copies,
                settings: pooled.read.pool,
                permits_after_hooks: pooled.state.permits_after_hooks(),
            });
            let tiering = tiering.session_flags(status, holds_login);
            let (tiering, reader) = attach_warc(run, tiering, reader);
            let (tiering, conditional_revisit) =
                plan_revisit_for_lease(run, fetching, pooled.state, &leased, tiering).await;
            let permit = permits
                .pop()
                .expect("invariant: one admission per work item admitted");
            let admission = FetchAdmission::holding(permit);
            let watch = Watch::new(run.identity().metrics());
            let hand_over = fetching.hand_over(HandOverArgs {
                run,
                of_run: pooled.handing,
                leased: &leased,
                lease: &lease,
                watch: &watch,
                second_copies: copies,
                fetch_admission: admission.clone(),
                reserved_send,
                attempt_bytes,
                site_files: reader.as_ref(),
                conditional_revisit,
                warc: tiering.warc().cloned(),
            });
            let fetches = tiering
                .tier()
                .or(leased.is_source().then_some(FetchTier::Http));
            let handling = fetching.handling(&leased.crawl_request.label, hand_over);
            record_in_flight_start(run, &mut pooled, &leased, fetches).await;
            pages.start(Box::new(Start {
                server: place,
                context: server.context.clone(),
                leased,
                session,
                in_browser,
                counted: leased_count(run.identity()),
                lease,
                watch,
                tiering,
                handling,
                admission,
            }));
        }
        // Fewer were ready than the governor admitted: each admission left
        // goes back, and the Run's turn to the Runs that wait.
        if !permits.is_empty() {
            drop(permits);
            run.governor().share().pass(WorkKind::Http);
            return Ok(());
        }
    }
    Ok(())
}

fn in_flight_request(
    leased: &Leased,
    fetches: Option<FetchTier>,
    started_at: SystemTime,
) -> InFlightRequest {
    InFlightRequest {
        request_id: leased.crawl_request.id.clone(),
        url: leased.crawl_request.url.clone(),
        phase: if fetches.is_some() {
            InFlightPhase::Fetching
        } else {
            InFlightPhase::Handling
        },
        tier: fetches.map(|tier| tier.as_str().to_owned()),
        attempt: leased.attempt,
        started_at,
        waiting: None,
    }
}

/// The HTTP admissions the Run's share gives now, at most `room`, and no
/// more than the `undrawn` work items that wait to be drawn while any does
/// (#2178).
fn http_admissions(run: &CrawlRun, room: usize, undrawn: usize) -> Vec<Permit> {
    let room = if undrawn == 0 {
        room
    } else {
        room.min(undrawn)
    };
    std::iter::from_fn(|| run.governor().share().try_admit(WorkKind::Http))
        .take(room)
        .collect()
}

/// At most `reserved_bytes.len()` work items to start now, each with its
/// Sessions drawn, delegating redraw vs. batch admission, charging, refusal
/// settlement, stale-turn return, and domain refill to [`RunState::serve_batch`].
async fn served(
    run: &CrawlRun,
    reserved_bytes: Vec<goodfetch_fetch_tier::AttemptBytes>,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    let drawing = drawing(run, pooled);
    let clock = run.identity().clock();
    let labels = std::sync::Arc::clone(&pooled.fetching.labels);
    let fallback = pooled.read.run_revisit_on_error;
    let finish = run.is_let_finish();
    let batch = pooled
        .state
        .serve_batch(AdmitBatch {
            now: clock.now(),
            wall: clock.wall(),
            ended_at: run.identity().point_in_time(),
            charging: run.charging(),
            reserved_bytes,
            drawing: &drawing,
            refill_revisits: !finish,
            on_error: move |label: &str| {
                (!finish).then(|| labels.revisit_on_error(label, fallback))
            },
        })
        .await?;
    for domain in batch.behind_domains {
        warn_domain_behind(run, &domain).await;
    }
    if batch.ended_unsent > 0 {
        for _ in 0..batch.ended_unsent {
            record_outcome(run.identity(), RESPONSE_UNAVAILABLE.name);
        }
        show_counted(run, pooled.state, &pooled.fetching.in_flight, []).await;
    }
    Ok(batch.drawn)
}

/// What the Run's settings say of a draw in `pooled`, at the Run's wall
/// clock now.
fn drawing<'a>(run: &'a CrawlRun, pooled: &Pooled<'a>) -> Drawing<'a> {
    let fetching = pooled.fetching;
    let wall = run.identity().clock().wall();
    Drawing {
        labels: &fetching.labels,
        settings: pooled.read.pool,
        run_tier: fetching.run_tier.clone(),
        http_from: fetching.http_from,
        wall_test: fetching.wall_test,
        races: fetching.races,
        hooks: &fetching.hooks,
        reads_site_files: fetching.http.is_some()
            && pooled
                .handing
                .site_preferences
                .reads_robots_txt(goodfetch_fetch_tier::Request::CrawlRequest),
        wall: (wall, goodfetch_frontier::revisit::timestamp_ms(wall)),
        places: run.governor().share(),
    }
}
