//! Scoring ended attempts, queuing Run-state outcomes (including sequential
//! WARC settlements), completing settlements, and returning Politeness turns
//! (ADRs 0021, 0086, 0118, 0122, 0138 and 0142).

use std::pin::Pin;
use std::time::SystemTime;

use futures_util::StreamExt as _;
use futures_util::future::join_all;
use futures_util::stream::FuturesUnordered;
use goodfetch_engine::admission::{Admission, Ended, Waiting};
use goodfetch_protocol::foxhound::crawl::CrawlRequestHandled;
use goodfetch_protocol::foxhound::report::{LASTMOD_GENERATED, RATE_LIMIT_RETRY_UNPROVED};
use goodfetch_protocol::run::RunWarning;
use goodfetch_session_pool::Effect;

use super::attempt::{Answer, Attempt, effect};
use super::fetching::{Fetching, Read};
use super::outcomes::{Finished, PlannedOutcome, Scored, queue_outcome};
use super::politeness::{domain_ending, held_past_bound};
use super::revisit::{planned_claim_judgement, planned_revisit, source_read_options};
use super::websub;
use super::{Serving, count_retry, journal, now_ms_of, show_counted, wall_ms, warn_rotated};
use crate::crawl_run::CrawlRun;
use crate::run_state::{AttemptSessions, RunState};
use crate::tier_choice::Unit;
use crate::work_items::{Again, Leased};
use tokio::sync::watch;
use tokio::time::Instant;

/// A staged `crawl.retry.rate_limit` recovery held out of admission until its
/// existing attempt batch syncs durably to disk (`synced_commits > written_commits`),
/// or until proof times out / the Run stops, in which case the original
/// `Blocked(RateLimit)` is retained without forcing a flush (ADR 0118; #4851).
pub(super) struct PendingRateLimitRetry {
    pub(super) leased: Leased,
    pub(super) waiting: Waiting,
    pub(super) written_commits: u64,
    pub(super) deadline: Instant,
}

/// Records the tier-choice update for a settled `attempt` (sample
/// classification, forced wall-probe outcome, or invalidation on transport
/// refusal / declared-total mismatch) for the attempt's outcome batch.
fn tier_choice_update(
    run: &CrawlRun,
    state: &mut RunState,
    attempt: &mut Attempt,
) -> Option<(String, String, Unit)> {
    let was_sample = attempt.sampled.is_some() || attempt.forced.is_some();
    let mut chosen = attempt
        .sampled
        .take()
        .map(|(sampled, weighed, blocking_off)| {
            let unit = state.classify(&sampled, weighed, blocking_off, wall_ms(run.identity()));
            (sampled.label, sampled.domain_key, unit)
        })
        .or_else(|| {
            attempt.forced.take().map(|(sample, outcome)| {
                let unit = state.record_forced(&sample.label, &sample.domain_key, outcome);
                (sample.label, sample.domain_key, unit)
            })
        });
    let total_mismatch = !was_sample
        && matches!(
            &attempt.answer,
            Answer::Handled(CrawlRequestHandled {
                skipped: None,
                expected_records: Some(expected),
            }) if u64::try_from(attempt.lease.staged_record_count()) != Ok(*expected)
        );
    if attempt.refused || total_mismatch {
        let (label, domain_key) = (
            &attempt.leased.crawl_request.label,
            &attempt.leased.waiting.key,
        );
        chosen = state
            .invalidate(label, domain_key)
            .map(|unit| (label.clone(), domain_key.clone(), unit));
    }
    chosen
}

/// What settling one ended attempt keeps of it once its Session is scored,
/// for its Connection's place, its domain's turn and queue after its
/// outcome is written.
struct Settling {
    server: usize,
    waiting: Waiting,
    domain_key: Option<String>,
    domain: Ended,
    held: Option<SystemTime>,
}

/// The settlements whose outcomes the run state's writer has yet to
/// answer, which the delivery loop polls beside its other work and never
/// waits for alone (#2168).
pub(super) type Settlements = FuturesUnordered<Settlement>;

pub(super) struct CompletedSettlement(Vec<(Settling, Finished)>);

/// The delivery loop can poll a group of outcomes alongside other work.
pub(super) type Settlement = Pin<Box<dyn Future<Output = CompletedSettlement> + Send>>;

pub(super) struct SettledArgs<'a> {
    pub(super) run: &'a std::sync::Arc<CrawlRun>,
    pub(super) read: Read,
    pub(super) state: &'a mut RunState,
    pub(super) fetching: &'a Fetching<'a>,
    pub(super) servers: &'a mut [Serving],
    pub(super) websub: Option<&'a websub::WebSubManager>,
    pub(super) ended: Vec<Attempt>,
}

struct ScoredAttempt {
    attempt: Attempt,
    settling: Settling,
    scored: Scored,
}

/// Score Sessions in completion order before planning any writes. Normally
/// all jobs enter the writer's open batch before the delivery loop polls
/// their settlement alongside its other work (#1765, #2168, ADR 0138).
pub(super) async fn settled(args: SettledArgs<'_>) -> Settlement {
    let SettledArgs {
        run,
        read,
        state,
        fetching,
        servers,
        websub,
        ended,
    } = args;
    let attempts = scored(run, read, state, servers, ended);
    if let Some(context) = attempts
        .first()
        .map(|first| &servers[first.attempt.server].context)
        .or_else(|| servers.first().map(|server| &server.context))
    {
        let notices = state.drain_pool_notices();
        for rotated in notices.rotated {
            warn_rotated(run, rotated).await;
        }
        fetching
            .close_sessions(run.identity(), notices.closable, context)
            .await;
    }
    let now_ms = wall_ms(run.identity());
    let outcomes = state.outcome_writer();
    let planned = attempts.into_iter().map(|scored_attempt| {
        let ScoredAttempt {
            attempt,
            settling,
            scored,
        } = scored_attempt;
        // A Label can override the Run's retry policy for handlers and Hooks (ADR 0104).
        let policy = read.policy.under_label(
            fetching
                .labels
                .retries_handler_failed(&attempt.leased.crawl_request.label),
        );
        let revisit = planned_revisit(run, read, state, fetching, &attempt, now_ms);
        let claim_judgement = planned_claim_judgement(read, fetching, &attempt, revisit.as_ref());
        let source_options =
            source_read_options(run, read, state, fetching, websub, &attempt, now_ms);
        let outcome = PlannedOutcome {
            policy,
            held: settling.held.is_some(),
            touch_visited: read.forget_after_enabled,
            attempt,
            scored,
            revisit,
            claim_judgement,
            source_options,
        };
        (settling, outcome)
    });

    if run.has_warc() {
        // Each SQLite outcome must commit or roll back its WARC append before
        // the next attempt touches the file (ADR 0122).
        let prepared: Vec<_> = planned.collect();
        let run = std::sync::Arc::clone(run);
        return Box::pin(async move {
            let mut finished = Vec::with_capacity(prepared.len());
            for (settling, outcome) in prepared {
                let queued = queue_outcome(&run, &outcomes, outcome).await;
                finished.push((settling, queued.finished(&outcomes).await));
            }
            CompletedSettlement(finished)
        });
    }

    let mut queued = Vec::with_capacity(planned.len());
    for (settling, outcome) in planned {
        queued.push((settling, queue_outcome(run, &outcomes, outcome).await));
    }
    Box::pin(async move {
        let writer = &outcomes;
        let finishing = queued
            .into_iter()
            .map(|(settling, outcome)| async move { (settling, outcome.finished(writer).await) });
        CompletedSettlement(join_all(finishing).await)
    })
}

pub(super) struct CompletedArgs<'a> {
    pub(super) run: &'a CrawlRun,
    pub(super) admission: &'a mut Admission,
    pub(super) servers: &'a mut [Serving],
    pub(super) state: &'a mut RunState,
    pub(super) fetching: &'a Fetching<'a>,
    pub(super) websub: Option<&'a mut websub::WebSubManager>,
    pub(super) pending_rate_limit: &'a mut Vec<PendingRateLimitRetry>,
    pub(super) synced_commits: &'a watch::Receiver<u64>,
    pub(super) written: CompletedSettlement,
}

/// Each page holds its Connection slot until the writer answers. Update
/// request counts and in-flight progress together (#2167), then return
/// domain turns and requeue retries in order before admitting new work.
pub(super) async fn completed(args: CompletedArgs<'_>) {
    let CompletedArgs {
        run,
        admission,
        servers,
        state,
        fetching,
        websub,
        pending_rate_limit,
        synced_commits,
        written: CompletedSettlement(finished),
    } = args;
    let mut returning = Vec::with_capacity(finished.len());
    let mut keyed = Vec::new();
    let mut lastmod_generated = false;
    let mut discovered_hubs = Vec::new();
    let synced_now = *synced_commits.borrow();
    for (settling, outcome) in finished {
        servers[settling.server].in_flight -= 1;
        if let Some((revisit_row, outcome_kind)) = outcome.revisit {
            state.record_revisit(
                outcome.leased.clone(),
                revisit_row,
                outcome_kind,
                outcome.commits,
            );
        } else if outcome.leased.is_revisit {
            state.revisit_unsuccessful(&outcome.leased.crawl_request.id);
        }
        for row in outcome.brought_forward {
            state.bring_revisit_forward(row, outcome.commits);
        }
        state.forget_revisits(&outcome.forgotten_work_items);
        if let Some(hub) = outcome.discovered_hub {
            discovered_hubs.push((
                outcome.leased.crawl_request.id.clone(),
                outcome.leased.crawl_request.url.clone(),
                hub,
            ));
        }
        lastmod_generated |= outcome.lastmod_generated;
        let next_again = settle_outcome_again(SettleOutcomeAgainArgs {
            run,
            state,
            pending_rate_limit,
            synced_now,
            settling: &settling,
            leased: outcome.leased,
            again: outcome.again,
            commits: outcome.commits,
        });
        returning.push((settling, next_again));
        keyed.extend(state.added(outcome.keyed, outcome.commits));
        state.changed(outcome.changed);
    }
    if let Some(router) = state.partition_router() {
        for (settling, _) in &returning {
            router.on_finish_fetch(&settling.waiting.key);
        }
    }
    if let Some(ws) = websub {
        let http = fetching.http.cloned().map(std::sync::Arc::new);
        let now_ms = now_ms_of(run);
        for (work_item, topic, hub) in discovered_hubs {
            ws.on_hub_discovered(run, http.clone(), &work_item, &topic, hub, now_ms)
                .await;
        }
    }
    if lastmod_generated {
        let _ = run
            .warnings()
            .warn_once_deferred(RunWarning {
                code: LASTMOD_GENERATED.to_owned(),
                message: "At least one sitemap file carried the same <lastmod> date on 90 % or more of its entries (at least 10 entries), so its dates were ignored as generated at build time.".to_owned(),
                sessions: Vec::new(),
                folder: None,
                path: None,
                details: None,
            })
            .await;
    }
    let ended = returning
        .iter()
        .map(|(settling, _)| settling.waiting.id.as_str());
    show_counted(run, state, &fetching.in_flight, ended).await;
    returned(run, admission, state, returning.into_iter()).await;
    for waiting in keyed {
        state.enqueued(admission.enqueue(waiting));
    }
    journal(run, state, admission).await;
}

struct SettleOutcomeAgainArgs<'a> {
    run: &'a CrawlRun,
    state: &'a mut RunState,
    pending_rate_limit: &'a mut Vec<PendingRateLimitRetry>,
    synced_now: u64,
    settling: &'a Settling,
    leased: Leased,
    again: Again,
    commits: u64,
}

fn settle_outcome_again(args: SettleOutcomeAgainArgs<'_>) -> Again {
    let SettleOutcomeAgainArgs {
        run,
        state,
        pending_rate_limit,
        synced_now,
        settling,
        leased,
        again,
        commits,
    } = args;
    if again != Again::RateLimitRetried {
        state.settled(leased, again, commits);
        return again;
    }
    if synced_now > commits {
        state.settled(leased, Again::Retried, commits);
        return Again::Retried;
    }
    // Hold out of `admission` and `Kept::Pending` until the
    // existing batch syncs durably (never forcing a flush).
    let deadline = run.identity().clock().now() + state.durable_proof_wait();
    pending_rate_limit.push(PendingRateLimitRetry {
        leased,
        waiting: settling.waiting.clone(),
        written_commits: commits,
        deadline,
    });
    Again::Not
}

/// Waits for every settlement in `settling`, finishing none: the crawl was
/// cancelled, and its leases are released next.
pub(super) async fn abandoned(settling: &mut Settlements) {
    while settling.next().await.is_some() {}
}

/// Scoring changes the Session pool immediately. The attempt stays in
/// flight until its outcome is written.
fn scored(
    run: &CrawlRun,
    read: Read,
    state: &mut RunState,
    servers: &mut [Serving],
    ended: Vec<Attempt>,
) -> Vec<ScoredAttempt> {
    let mut attempts = Vec::with_capacity(ended.len());
    for mut attempt in ended {
        let chosen = tier_choice_update(run, state, &mut attempt);
        if let Some((raced, latency)) = attempt.raced.take() {
            state.time(&raced.label, &raced.domain_key, latency);
        }
        if let Answer::ClientGone = attempt.answer {
            servers[attempt.server].gone = true;
        }
        let waiting = attempt.leased.waiting.clone();
        let replaying = run.is_replaying();
        let domain = if replaying {
            goodfetch_engine::admission::Ended::Done
        } else {
            let wall = run.identity().clock().wall();
            let asked = attempt.handed_at.unwrap_or(wall);
            domain_ending(
                &attempt.answer,
                attempt.document.as_ref(),
                run.identity().clock().now(),
                wall,
                asked,
            )
        };
        if attempt.moved {
            state.moved_to_browser(&waiting.key);
        }
        // A browser-only page says nothing about the transport Session's
        // health. A transport refusal retires it without changing proxy tier (#2419).
        let effect = if attempt.refused {
            Effect::TransportRefused
        } else {
            effect(&attempt.answer)
        };
        // Only the Session that supplied the final answer takes a score,
        // even when a sample or race used several Sessions (#2421).
        let now = run.identity().clock().wall();
        let (changes, escalate_retry) = state.settle_sessions(
            AttemptSessions {
                session: &attempt.session,
                escalated: attempt.escalated.as_ref(),
                transport: attempt.transport.as_ref(),
                site_files: attempt.site_files.as_ref(),
                transport_answered: attempt.transport_answered,
            },
            &attempt.leased,
            effect,
            &read.pool,
            now,
        );
        let resample_release = if attempt.refused {
            state.record_transport_refusal(&waiting.id)
        } else {
            state.clear_transport_refusal(&waiting.id);
            false
        };
        let held = if replaying {
            None
        } else {
            held_past_bound(
                &attempt.answer,
                attempt
                    .handed_at
                    .unwrap_or_else(|| run.identity().clock().wall()),
                read.longest_wait,
            )
        };
        attempts.push(ScoredAttempt {
            settling: Settling {
                server: attempt.server,
                waiting,
                domain_key: attempt.domain_key.clone(),
                domain,
                held,
            },
            scored: Scored {
                changes,
                chosen,
                escalate_retry,
                resample_release,
            },
            attempt,
        });
    }
    attempts
}

/// Returns, in their order, each settled attempt's domain turn to
/// `admission`, holding its domain first until the time its response asked
/// past the Run's longest wait, and puts its work item back in its queue
/// when it waits again, counting a retry but not a release.
async fn returned(
    run: &CrawlRun,
    admission: &mut Admission,
    state: &mut RunState,
    settled: impl Iterator<Item = (Settling, Again)>,
) {
    for (settling, again) in settled {
        let Settling {
            waiting,
            domain_key,
            domain,
            held,
            ..
        } = settling;
        let effective_key = domain_key.as_deref().unwrap_or(&waiting.key);
        if let Some(asked) = held {
            let clock = run.identity().clock();
            if let Ok(wait) = asked.duration_since(clock.wall()) {
                admission.refuse(
                    effective_key,
                    goodfetch_engine::retry_after::saturating_add_instant(clock.now(), wait),
                    asked,
                );
            }
        }
        admission
            .ended(
                &waiting.id,
                &waiting.key,
                domain_key.as_deref(),
                run.identity().clock().now(),
                domain,
            )
            .await;
        if again == Again::Retried || again == Again::RateLimitRetried {
            count_retry(run.identity());
        }
        if !matches!(again, Again::Not) {
            state.enqueued(admission.enqueue(waiting));
        }
    }
}

/// Arguments for [`resolve_pending_rate_limit`].
pub(super) struct ResolvePendingRateLimitArgs<'a> {
    pub(super) run: &'a CrawlRun,
    pub(super) admission: &'a mut Admission,
    pub(super) state: &'a mut RunState,
    pub(super) in_flight: &'a crate::progress::SharedInFlight,
    pub(super) pending: &'a mut Vec<PendingRateLimitRetry>,
    pub(super) synced_commits: &'a mut watch::Receiver<u64>,
    pub(super) halting: bool,
    pub(super) writer_closed: bool,
}

/// Releases any pending `crawl.retry.rate_limit` items whose durable batch has
/// synced (`synced_commits > written_commits`), or withholds and restores
/// `Blocked(RateLimit)` when timely proof fails (deadline, stop, storage fault,
/// or closed writer) without forcing a flush (ADR 0118; #4851).
pub(super) async fn resolve_pending_rate_limit(args: ResolvePendingRateLimitArgs<'_>) {
    let ResolvePendingRateLimitArgs {
        run,
        admission,
        state,
        in_flight,
        pending,
        synced_commits,
        halting,
        writer_closed,
    } = args;
    if pending.is_empty() {
        return;
    }
    let synced = *synced_commits.borrow_and_update();
    let now = run.identity().clock().now();
    let storage_failed = run.state().storage_failures().borrow().is_some();
    let mut remaining = Vec::new();
    let mut withheld = false;
    for item in std::mem::take(pending) {
        if synced > item.written_commits {
            state.settled(item.leased, Again::Retried, item.written_commits);
            if !halting {
                count_retry(run.identity());
                state.enqueued(admission.enqueue(item.waiting));
            }
            continue;
        }
        if halting || storage_failed || writer_closed || now >= item.deadline {
            withheld = true;
            let ended_at = run.identity().point_in_time();
            match state
                .finalize_unproved_rate_limit_block(item.leased.crawl_request.id.clone(), ended_at)
                .await
            {
                Ok(ran) => {
                    state.settled(item.leased, Again::Not, ran.commits);
                    state.changed(ran.answer);
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        run_id = %run.identity().id(),
                        work_item = %item.leased.crawl_request.id,
                        "unproved rate_limit retry could not finalize terminal block"
                    );
                    state.settled(item.leased, Again::Not, item.written_commits);
                }
            }
            continue;
        }
        remaining.push(item);
    }
    *pending = remaining;
    if withheld {
        let _ = run
            .warnings()
            .warn_once_deferred(RunWarning {
                code: RATE_LIMIT_RETRY_UNPROVED.to_owned(),
                message: "Withheld `crawl.retry.rate_limit` retry and retained `blocked` (`rate_limit`) because durable batch proof did not complete in time.".to_owned(),
                sessions: Vec::new(),
                folder: None,
                path: None,
                details: None,
            })
            .await;
        show_counted(run, state, in_flight, []).await;
    }
}
