//! Idle, keep-alive, wait, and drain lifecycle handling when a crawl's
//! delivery loop has no attempts in flight (RT-12, ADRs 0102, 0139 and 0142).

use std::time::Duration;

use goodfetch_engine::admission::Admission;
use goodfetch_engine::runs::Ending;
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::foxhound::continuous::CRAWL_CONTINUOUS;
use goodfetch_protocol::foxhound::crawl::CRAWL_KEEP_ALIVE;
use goodfetch_protocol::run::StopReason;
use tokio::time::Instant;

use super::continuous::{
    due_instant, enqueue_due_revisits, handle_websub_event, next_websub_event, wake_with_websub,
};
use super::failure::AttemptFailure;
use super::partition::answered;
use super::websub;
use super::{
    ContinuousHandles, DeliveryState, Halt, PressureWatch, Serving, apply_memory_pressure, end,
    failed, fill, is_memory_pressure, release, show_counted, sleep_until, wall_ms,
};
use crate::crawl_run::CrawlRun;
use crate::policy::CrawlPolicy;
use crate::progress::{self, Room, SharedInFlight};
use crate::run_state::{RunState, StateError, Unkeyed};
use crate::serving::Opened;
use crate::work_items::Failure;

/// What the delivery's loop does once no page is open and no settlement
/// is being written.
pub(super) enum Idled {
    /// The Run ended: the loop returns.
    Ended,
    /// The loop looks for work again, stopping for the reason it holds.
    Again(Option<Halt>),
    /// The loop waits for its next event.
    Waits,
}

pub(super) struct IdledArgs<'a> {
    pub(super) run: &'a CrawlRun,
    pub(super) resolved: &'a Resolved,
    pub(super) delivery: DeliveryState<'a>,
    pub(super) servers: &'a mut Vec<Serving>,
    pub(super) arrivals: &'a mut Opened,
    pub(super) in_flight: &'a SharedInFlight,
    pub(super) continuous: ContinuousHandles<'a>,
    pub(super) halt: Option<Halt>,
    pub(super) starved: bool,
}

/// Run, waits for a Connection while none serves, and otherwise asks the
/// work items whether to admit more, wait, or drain the Run.
pub(super) async fn idled(args: IdledArgs<'_>) -> Idled {
    let IdledArgs {
        run,
        resolved,
        delivery:
            DeliveryState {
                admission,
                state,
                handoffs,
            },
        servers,
        arrivals,
        in_flight,
        continuous:
            ContinuousHandles {
                maintenance,
                mut websub,
                pressure,
            },
        halt,
        starved,
    } = args;
    handoffs
        .resolve_ready_drains(run, admission, state, in_flight)
        .await;
    match halt {
        Some(Halt::Stop(reason)) => {
            end(run, admission, Ending::Stopped(reason)).await;
            return Idled::Ended;
        }
        Some(Halt::SinkFailed(reason)) => {
            end(run, admission, failed(run.identity(), &reason)).await;
            return Idled::Ended;
        }
        None => {}
    }
    let again = |waited| match waited {
        Waited::Ended => Idled::Ended,
        Waited::Stop(reason) => Idled::Again(Some(Halt::Stop(reason))),
        Waited::SinkFailed(reason) => Idled::Again(Some(Halt::SinkFailed(reason))),
        Waited::Again => Idled::Again(None),
    };
    if !servers.iter_mut().any(Serving::serves) {
        return again(
            waited(WaitedArgs {
                run,
                delivery: DeliveryState {
                    admission,
                    state,
                    handoffs,
                },
                servers,
                arrivals,
                in_flight,
                websub: websub.as_deref_mut(),
                pressure,
                until_finish: false,
                wake_at: None,
            })
            .await,
        );
    }
    if handoffs.is_busy() {
        return Idled::Waits;
    }
    let continuous: bool = resolved.get(&CRAWL_CONTINUOUS);
    match when_idle(run, admission, state, continuous).await {
        Ok(Idle::Admit) if !starved => Idled::Again(None),
        Ok(Idle::Admit | Idle::Wait) => Idled::Waits,
        Ok(Idle::Done) => again(
            drained(DrainedArgs {
                run,
                resolved,
                delivery: DeliveryState {
                    admission,
                    state,
                    handoffs,
                },
                servers,
                arrivals,
                in_flight,
                continuous: ContinuousHandles {
                    maintenance,
                    websub,
                    pressure,
                },
            })
            .await,
        ),
        Err(error) => {
            tracing::error!(%error, run_id = %run.identity().id(), "the crawl's work items could not be read");
            end(run, admission, failed(run.identity(), &error)).await;
            Idled::Ended
        }
    }
}

/// What a crawl with nothing to deliver now does next.
enum Waited {
    /// It ended the Run, or the Run stopped at once.
    Ended,
    /// The Run is asked to stop at its next safe point.
    Stop(StopReason),
    /// A Sink failed under `crawl.on_sink_failure: stop` while idle.
    SinkFailed(String),
    /// `run.finish` let it finish, a Connection joined to serve it, a `WebSub`
    /// event arrived, or a seed was added: look for work once more.
    Again,
}

struct DrainedArgs<'a> {
    run: &'a CrawlRun,
    resolved: &'a Resolved,
    delivery: DeliveryState<'a>,
    servers: &'a mut Vec<Serving>,
    arrivals: &'a mut Opened,
    in_flight: &'a SharedInFlight,
    continuous: ContinuousHandles<'a>,
}

/// Finishes a crawl with no work item left, with what its bounds and caps
/// cut as its Completeness reasons, unless `crawl.keep_alive`, one of the
/// settings the Run resolved as it opened, holds it until `run.finish` lets
/// it finish: until then it waits for new work, as the Run's own timeout
/// and a stop still end it (RT-12). Before it finishes, it closes its
/// intake in a job of the Run state's writer that looks once more for a
/// pending work item: a re-admission or a seed added since its last look is
/// delivered, and one coming later is refused (#914, #1005). That job first
/// gives back each work item still leased, whose attempt ended with its
/// outcome unwritten: retried, it is delivered, and the crawl does not
/// finish over it. That job, or a batch of its own while the crawl is kept
/// alive, also writes the tier choices' counts `state` holds that the run
/// file has not heard of: no lease follows the last draws to carry them
/// (ADR 0142). A crawl kept alive seals the open batch before it waits, so
/// what it did is in the file while it waits (ADR 0142). What that job
/// changed of the crawl's requests by state is counted and shown with the
/// requests `in_flight`.
async fn drained(args: DrainedArgs<'_>) -> Waited {
    let continuous: bool = args.resolved.get(&CRAWL_CONTINUOUS);
    let keeps_alive = args.resolved.get::<bool>(&CRAWL_KEEP_ALIVE) || continuous;
    if keeps_alive && !args.run.is_let_finish() {
        return wait_kept_alive(args, continuous).await;
    }
    let counted = args.delivery.state.counted();
    let lost = AttemptFailure::outcome_not_written("its attempt ended and left it leased");
    let unwritten = Failure {
        code: lost.code,
        message: lost.message,
        details: lost.details,
    };
    let retry_max = CrawlPolicy::of(args.resolved).retry_max;
    let ended_at = args.run.identity().point_in_time();
    // Its answer promises nothing outside (#2117): the Run's end, which
    // follows it, syncs, and so does a later call's refusal, as its own
    // write commits after the close.
    let closed = args
        .delivery
        .state
        .close_if_drained(counted, (unwritten, retry_max), ended_at)
        .await;
    let ending = match closed {
        Ok((short, changed)) => {
            args.delivery.state.changed(changed);
            show_counted(args.run, args.delivery.state, args.in_flight, []).await;
            match short {
                Some(reasons) => Ending::Finished(reasons),
                // A work item it gave back is pending in a batch the
                // next reads must see (ADR 0142), and memory missed it.
                None => match args.delivery.state.spill().seal().await {
                    Ok(()) => return Waited::Again,
                    Err(error) => failed(args.run.identity(), &error),
                },
            }
        }
        Err(error) => {
            tracing::error!(%error, run_id = %args.run.identity().id(), "the crawl's work items could not be read");
            failed(args.run.identity(), &error)
        }
    };
    end(args.run, args.delivery.admission, ending).await;
    Waited::Ended
}

async fn wait_kept_alive(args: DrainedArgs<'_>, continuous: bool) -> Waited {
    let counted = args.delivery.state.counted();
    if !counted.is_empty()
        && let Err(error) = args.delivery.state.flush_counted(counted).await
    {
        tracing::warn!(%error, run_id = %args.run.identity().id(), "the tier choices' counts were not written");
    }
    // It waits for new work, for as long as none comes: what it did is
    // sealed into the file first, so a reader sees it now rather than
    // once the open batch's interval passed (ADR 0142).
    if let Err(error) = args.delivery.state.seal().await {
        tracing::warn!(%error, run_id = %args.run.identity().id(), "the open batch was not sealed");
    }
    let next_due = if continuous {
        match args.delivery.state.next_revisit_due_at().await {
            Ok(Some(due_ms)) => {
                let now_ms = wall_ms(args.run.identity());
                if due_ms <= now_ms {
                    return Waited::Again;
                }
                let wall = std::time::UNIX_EPOCH + Duration::from_millis(due_ms);
                let instant = due_instant(args.run, args.run.identity().clock().now(), due_ms);
                Some((wall, instant))
            }
            Ok(None) => None,
            Err(error) => {
                tracing::error!(%error, run_id = %args.run.identity().id(), "the crawl's revisit schedule could not be read");
                end(
                    args.run,
                    args.delivery.admission,
                    failed(args.run.identity(), &error),
                )
                .await;
                return Waited::Ended;
            }
        }
    } else {
        None
    };
    let mut wake_at = wake_with_websub(
        args.run,
        next_due.map(|(_, instant)| instant),
        args.continuous.websub.as_deref(),
    );
    if let Some(maint) = args.continuous.maintenance {
        let sweep_wake = due_instant(
            args.run,
            args.run.identity().clock().now(),
            maint.next_idle_sweep_at_ms(),
        );
        wake_at = Some(wake_at.map_or(sweep_wake, |w| w.min(sweep_wake)));
    }
    progress::show_waits(
        args.run,
        &[],
        args.resolved,
        args.run.identity().clock().now(),
        Room::None,
        &[],
        args.in_flight,
    )
    .await;
    progress::show_idle(args.run, true, next_due.map(|(wall, _)| wall));
    waited(WaitedArgs {
        run: args.run,
        delivery: args.delivery,
        servers: args.servers,
        arrivals: args.arrivals,
        in_flight: args.in_flight,
        websub: args.continuous.websub,
        pressure: args.continuous.pressure,
        until_finish: true,
        wake_at,
    })
    .await
}

struct WaitedArgs<'a> {
    run: &'a CrawlRun,
    delivery: DeliveryState<'a>,
    servers: &'a mut Vec<Serving>,
    arrivals: &'a mut Opened,
    in_flight: &'a SharedInFlight,
    websub: Option<&'a mut websub::WebSubManager>,
    pressure: &'a mut PressureWatch,
    until_finish: bool,
    wake_at: Option<Instant>,
}

/// Waits, with nothing to deliver now, until the Run stops at once, is
/// asked to stop at its next safe point, a Connection joins to serve it, a
/// seed is added or failures are re-admitted, a Continuous crawl's next
/// revisit becomes due (`wake_at`), or, `until_finish`,
/// `run.finish` lets it finish; meanwhile it answers what other tasks ask
/// of the crawl's Run state, `state`, serves what they send its
/// admission's Politeness, and shows what a write it waited
/// for changed of the crawl's requests by state, with the requests
/// `in_flight`.
async fn waited(args: WaitedArgs<'_>) -> Waited {
    let WaitedArgs {
        run,
        delivery:
            DeliveryState {
                admission,
                state,
                handoffs,
            },
        servers,
        arrivals,
        in_flight,
        mut websub,
        pressure,
        until_finish,
        wake_at,
    } = args;
    let has_websub = websub.is_some();
    loop {
        tokio::select! {
            biased;
            () = run.identity().owner().cancelled() => {
                admission.close().await;
                release(run, state).await;
                return Waited::Ended;
            }
            reason = run.identity().stopping() => return Waited::Stop(reason),
            reason = run.sink_failed() => return Waited::SinkFailed(reason),
            Ok(()) = pressure.changed(), if !state.per_attempt() => {
                let (level, source) = *pressure.borrow_and_update();
                apply_memory_pressure(run, state, is_memory_pressure(level, source)).await;
            }
            Some(event) = next_websub_event(websub.as_deref_mut()), if has_websub => {
                handle_websub_event(run, state, websub.as_deref_mut(), event).await;
                return Waited::Again;
            }
            () = run.let_finish(), if until_finish => return Waited::Again,
            () = sleep_until(run.identity().clock(), wake_at), if wake_at.is_some() => return Waited::Again,
            Some(server) = arrivals.joined.recv() => {
                servers.push(Serving::joined(server));
                return Waited::Again;
            }
            Some(ask) = arrivals.asked.next() => {
                if answered(
                    run,
                    DeliveryState {
                        admission: &mut *admission,
                        state: &mut *state,
                        handoffs: &mut *handoffs,
                    },
                    in_flight,
                    ask,
                )
                .await
                {
                    return Waited::Again;
                }
            }
            () = admission.serve_politeness() => {}
        }
    }
}

/// What a crawl with no attempt in flight does next.
enum Idle {
    /// Admit the work items its queues now hold.
    Admit,
    /// Wait until its admission is ready or the Run stops.
    Wait,
    /// Finish: no work item is pending.
    Done,
}

/// What a crawl with no attempt in flight does next: its queues filled
/// again from the pending work items when they hold none ready, once any
/// work item an admission left with no domain key is keyed, which lets
/// the pending work items go from memory (#2169). Its reads decide with no
/// seal, knowing in memory each change of the open batch (ADR 0142).
async fn when_idle(
    run: &CrawlRun,
    admission: &mut Admission,
    state: &mut RunState,
    continuous: bool,
) -> Result<Idle, StateError> {
    if admission.ready_at(run.identity().clock().now()).is_some() {
        return Ok(Idle::Wait);
    }
    if state.key_unkeyed(admission, Unkeyed::Running).await? {
        state.spill();
    }
    fill(state, admission, None).await?;
    if continuous && !run.is_let_finish() {
        enqueue_due_revisits(run, admission, state).await?;
    }
    if admission.ready_at(run.identity().clock().now()).is_some() {
        return Ok(Idle::Admit);
    }
    Ok(if state.any_pending().await? {
        Idle::Wait
    } else {
        Idle::Done
    })
}
