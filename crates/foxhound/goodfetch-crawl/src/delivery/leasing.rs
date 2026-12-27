//! Work-item admission, governor HTTP permits, Session drawing, and leasing
//! to serving handler Connections (ADRs 0040, 0041, 0105, 0122 and 0142).

use std::time::SystemTime;

use goodfetch_engine::admission::{Admission, Ended};
use goodfetch_engine::governor::Permit;
use goodfetch_engine::ledger::{ChargeError, Refusal, UnjournaledCharges};
use goodfetch_fetch_tier::{FetchAdmission, HttpTier, ReservedSend, RunHandOver};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::progress::{InFlightPhase, InFlightRequest};
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::usage::REQUESTS;
use goodfetch_session_pool::PoolSettings;

use super::attempt::{Tiering, leased_count};
use super::continuous::{advance_revisits, warn_domains_behind};
use super::fetching::{Fetching, HandOverArgs, Read, ServedArgs};
use super::pages::{Pages, Start};
use super::politeness::end_unsent;
use super::revisit::plan_revisit_for_lease;
use super::watch::Watch;
use super::{Serving, active_in_flight, end, failed, fill, show_counted, wall_ms, warn_rotated};
use crate::crawl_run::CrawlRun;
use crate::lease::Leases;
use crate::policy::CrawlPolicy;
use crate::run_state::{Drawing, Drawn, DrawnSession, RunState, StateError};
use crate::work_items::Leased;

pub(super) struct PrepareAndLeaseArgs<'a> {
    pub(super) run: &'a std::sync::Arc<CrawlRun>,
    pub(super) read: &'a Read,
    pub(super) run_leases: &'a Leases,
    pub(super) admission: &'a mut Admission,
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
        admission,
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
    if !advance_revisits(run, read, stopping, admission, state).await {
        return false;
    }
    if !stopping
        && let Err(error) = lease_to_servers(
            run,
            run_leases,
            read.policy,
            Pooled::of(state, read.pool, fetching, handing),
            admission,
            servers,
            pages,
        )
        .await
    {
        tracing::error!(%error, run_id = %run.identity().id(), "the crawl's work items could not be leased");
        end(run, admission, failed(run.identity(), &error)).await;
        return false;
    }
    true
}

/// What each attempt is given: a Session drawn from the crawl's Session
/// pool under the Run's settings now, the tier that fetches its request's
/// document, and what every attempt of the Run hands over alike.
struct Pooled<'a> {
    state: &'a mut RunState,
    settings: PoolSettings,
    fetching: &'a Fetching<'a>,
    handing: &'a std::sync::Arc<RunHandOver>,
}

impl<'a> Pooled<'a> {
    /// Draws from `state`'s pool under `settings`, fetching on `fetching`,
    /// each attempt handing over `handing` with its own part.
    fn of(
        state: &'a mut RunState,
        settings: PoolSettings,
        fetching: &'a Fetching<'a>,
        handing: &'a std::sync::Arc<RunHandOver>,
    ) -> Self {
        Self {
            state,
            settings,
            fetching,
            handing,
        }
    }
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
    pooled: &Pooled<'_>,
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
    policy: CrawlPolicy,
    mut pooled: Pooled<'_>,
    admission: &mut Admission,
    servers: &mut [Serving],
    pages: &mut Pages,
) -> Result<(), StateError> {
    let mut in_flight_total = active_in_flight(servers);
    for (place, server) in servers.iter_mut().enumerate() {
        if !server.serves() || server.in_flight >= policy.handler_concurrency {
            continue;
        }
        // A Run with no work item ready asks the governor for nothing, and
        // passes any turn it waits for to the Runs that wait.
        let now = run.identity().clock().now();
        let undrawn = pooled.state.undrawn();
        if undrawn == 0 && admission.ready_at(now).is_none_or(|ready| ready > now) {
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
        let served = served(run, admission, reserved_bytes, &mut pooled).await?;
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
            let copies = admission.second_copies();
            let reserved_send = ReservedSend::at(admission.reserved_send(&leased.crawl_request.id));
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
                settings: pooled.settings,
                permits_after_hooks: admission.permits_after_hooks(),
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
            record_in_flight_start(run, &pooled, &leased, fetches).await;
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

/// Admits up to `room` work items ready now, leases them and draws their
/// Sessions, then fills again each domain's queue that drained. Each one
/// first charges the request it is against the Limits that hold the Run
/// (ADR 0041): once one has nothing left, or one the engine cannot
/// evaluate covers it, the Run is asked to stop at its next safe point and
/// nothing more is admitted.
async fn admit(
    run: &CrawlRun,
    admission: &mut Admission,
    reserved_bytes: Vec<goodfetch_fetch_tier::AttemptBytes>,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    let room = reserved_bytes.len();
    let now = run.identity().clock().now();
    let mut ids = Vec::new();
    let mut keys = Vec::new();
    let mut drained = Vec::new();
    let mut refused = Vec::new();
    let mut charges = UnjournaledCharges::default();
    while ids.len() < room {
        let Some(admitted) = admission.admit(now).await else {
            break;
        };
        // Claim the group before a truncated lane refills. Otherwise a
        // second turn can miss its head or offer the same request twice.
        let refill_first = admitted.drained && admission.waiting_under(&admitted.key) > 0;
        if let Some(until) = admitted.refused_until {
            if admitted.drained {
                drained.push(admitted.key.clone());
            }
            refused.push((admitted, until));
            if refill_first {
                break;
            }
            continue;
        }
        match run
            .charging()
            .charge_unjournaled(&mut charges, REQUESTS, 1)
            .await
        {
            Ok(()) => {}
            Err(ChargeError::Refused(Refusal::Reached(_) | Refusal::NotUnderstood(_))) => break,
            Err(error) => return Err(error.into()),
        }
        if admitted.drained {
            drained.push(admitted.key.clone());
        }
        ids.push(admitted.id);
        keys.push(admitted.key);
        if refill_first {
            break;
        }
    }
    if pooled.fetching.continuous && ids.len() < room && pooled.state.has_queued_revisits() {
        warn_domains_behind(run, admission, pooled.state, now).await;
    }
    if !refused.is_empty() {
        // Each ended in a batch a read may not see yet.
        let unsent: Vec<String> = refused
            .iter()
            .map(|(admitted, _)| admitted.id.clone())
            .collect();
        let ran = end_unsent(run.identity(), pooled.state, admission, refused).await?;
        pooled.state.changed(ran.answer);
        pooled
            .state
            .gone(unsent.into_iter().map(|id| (id, ran.commits)));
        show_counted(run, pooled.state, &pooled.fetching.in_flight, []).await;
    }
    let asked: Vec<(String, String)> = ids.into_iter().zip(keys).collect();
    let drawn = if asked.is_empty() {
        drop(reserved_bytes);
        Vec::new()
    } else {
        leased_and_drawn(run, charges, asked.clone(), reserved_bytes, pooled).await?
    };
    // A work item a rule learned later merged after the gate took it is
    // no longer pending: it gives its domain's turn back unsent.
    for (id, key) in &asked {
        if !drawn
            .iter()
            .any(|drawn| drawn.leased.crawl_request.id == *id)
            && !pooled.state.waits_to_draw(id)
        {
            admission.ended(id, key, None, now, Ended::Done).await;
        }
    }
    for key in drained {
        fill(run, pooled.state, admission, Some(key)).await?;
    }
    Ok(drawn)
}

/// Leases each pending work item of `asked`, by ID with its domain key, in
/// `pooled`'s Run state, whose claim journals `charges`, and draws the
/// Session that serves each and how its tier is chosen (ADR 0142); one
/// whose request needs the browser and finds no Session of that client
/// with room nor a browser-page place waits in the Run state (#2178).
async fn leased_and_drawn(
    run: &CrawlRun,
    charges: UnjournaledCharges,
    asked: Vec<(String, String)>,
    reserved_bytes: Vec<goodfetch_fetch_tier::AttemptBytes>,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    let drawing = drawing(run, pooled);
    pooled
        .state
        .lease(run.charging(), charges, asked, reserved_bytes, &drawing)
        .await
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
/// Sessions drawn: while any leased waits for a Session of the browser client
/// to have room or for a browser-page place, those drawn again, in their turn;
/// else those [`admit`] admits now (#2178).
async fn served(
    run: &CrawlRun,
    admission: &mut Admission,
    reserved_bytes: Vec<goodfetch_fetch_tier::AttemptBytes>,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    if pooled.state.undrawn() == 0 {
        return admit(run, admission, reserved_bytes, pooled).await;
    }
    let drawing = drawing(run, pooled);
    Ok(pooled.state.redraw(&drawing, reserved_bytes))
}

/// What the Run's settings say of a draw in `pooled`, at the Run's wall
/// clock now.
fn drawing<'a>(run: &'a CrawlRun, pooled: &Pooled<'a>) -> Drawing<'a> {
    let fetching = pooled.fetching;
    Drawing {
        labels: &fetching.labels,
        settings: pooled.settings,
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
        wall: (run.identity().clock().wall(), wall_ms(run.identity())),
        places: run.governor().share(),
    }
}
