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
use super::outcomes::{Finished, PlannedOutcome, QueueOutcomeArgs, Scored, queue_outcome};
use super::politeness::{domain_ending, held_past_bound};
use super::revisit::{planned_claim_judgement, planned_revisit, source_read_options};
use super::websub;
use super::{Serving, count_retry, journal, now_ms_of, show_counted, wall_ms, warn_rotated};
use crate::crawl_run::CrawlRun;
use crate::policy::CrawlPolicy;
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

pub(super) struct CompletedSettlement {
    settlings: Vec<Settling>,
    finished: Vec<Finished>,
}

/// A group of ended attempts whose outcomes are queued with the run
/// state's writer: once each is answered, what each one's settling keeps
/// and what its outcome left the delivery to do, in their order.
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

struct ScoredAttempts {
    attempts: Vec<Attempt>,
    settlings: Vec<Settling>,
    scores: Vec<Scored>,
}

struct WarcSettlementArgs<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    read: Read,
    state: &'a RunState,
    fetching: &'a Fetching<'a>,
    websub: Option<&'a websub::WebSubManager>,
    scored: ScoredAttempts,
    now_ms: u64,
}

struct PreparedWarcAttempt {
    policy: CrawlPolicy,
    held: bool,
    attempt: Attempt,
    planned: PlannedOutcome,
}

/// Settles the attempts that ended, `ended`, in the order they ended,
/// under the Run's policy and pool settings, resolved as it opened (ADR
/// 0138): scores each one's Session; queues each one's outcome as one job of the run state's
/// writer, in their order, so the writer takes them in one group rather
/// than the loop waiting for each in turn (#1765), and each one's failure
/// rolls back its own alone (ADR 0138). It answers the group's
/// settlement, which the loop polls beside its other work rather than
/// waiting for it (#2168): at `batch` an outcome rides the writer's open
/// batch, and no page waits for the writer. [`completed`] finishes it.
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
    let (attempts, settlings, scores) = scored(run, read, &mut *state, servers, ended);
    if let Some(context) = attempts
        .first()
        .map(|first| &servers[first.server].context)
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
    if run.has_warc() {
        return warc_settlement(WarcSettlementArgs {
            run,
            read,
            state,
            fetching,
            websub,
            scored: ScoredAttempts {
                attempts,
                settlings,
                scores,
            },
            now_ms,
        });
    }
    let mut queued = Vec::with_capacity(attempts.len());
    for ((attempt, settling), scored) in attempts.into_iter().zip(&settlings).zip(scores) {
        let held = settling.held.is_some();
        // A Label's own `crawl.retry.handler_failed` replaces the Run's
        // for its requests' handler and Hooks (ADR 0104).
        let policy = read.policy.under_label(
            fetching
                .labels
                .retries_handler_failed(&attempt.leased.crawl_request.label),
        );
        let revisit_row = planned_revisit(run, read, state, fetching, &attempt, now_ms);
        let claim_judgement =
            planned_claim_judgement(read, fetching, &attempt, revisit_row.as_ref());
        let source_options =
            source_read_options(run, read, state, fetching, websub, &attempt, now_ms);
        queued.push(
            queue_outcome(QueueOutcomeArgs {
                run,
                file: &outcomes,
                policy,
                held,
                touch_visited: read.forget_after_enabled,
                attempt,
                planned: PlannedOutcome {
                    scored,
                    revisit: revisit_row,
                    claim_judgement,
                    source_options,
                },
            })
            .await,
        );
    }
    Box::pin(async move {
        let finished = join_all(queued.into_iter().map(|queued| queued.finished(&outcomes))).await;
        CompletedSettlement {
            settlings,
            finished,
        }
    })
}

/// Builds a sequential [`Settlement`] for WARC-enabled crawls so each attempt's
/// SQLite outcome settles (or triggers `warc_rollback`) before the next attempt
/// appends to the WARC file (ADR 0122).
fn warc_settlement(args: WarcSettlementArgs<'_>) -> Settlement {
    let WarcSettlementArgs {
        run,
        read,
        state,
        fetching,
        websub,
        scored:
            ScoredAttempts {
                attempts,
                settlings,
                scores,
            },
        now_ms,
    } = args;
    let outcomes = state.outcome_writer();
    let mut prepared = Vec::with_capacity(attempts.len());
    for ((attempt, settling), scored) in attempts.into_iter().zip(&settlings).zip(scores) {
        let held = settling.held.is_some();
        let policy = read.policy.under_label(
            fetching
                .labels
                .retries_handler_failed(&attempt.leased.crawl_request.label),
        );
        let revisit_row = planned_revisit(run, read, state, fetching, &attempt, now_ms);
        let claim_judgement =
            planned_claim_judgement(read, fetching, &attempt, revisit_row.as_ref());
        let source_options =
            source_read_options(run, read, state, fetching, websub, &attempt, now_ms);
        prepared.push(PreparedWarcAttempt {
            policy,
            held,
            attempt,
            planned: PlannedOutcome {
                scored,
                revisit: revisit_row,
                claim_judgement,
                source_options,
            },
        });
    }
    let run = std::sync::Arc::clone(run);
    let touch_visited = read.forget_after_enabled;
    Box::pin(async move {
        let mut finished = Vec::with_capacity(prepared.len());
        for PreparedWarcAttempt {
            policy,
            held,
            attempt,
            planned,
        } in prepared
        {
            let outcome = queue_outcome(QueueOutcomeArgs {
                run: &run,
                file: &outcomes,
                policy,
                held,
                touch_visited,
                attempt,
                planned,
            })
            .await;
            finished.push(outcome.finished(&outcomes).await);
        }
        CompletedSettlement {
            settlings,
            finished,
        }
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

/// Finishes a settlement once its outcomes were written: frees each
/// attempt's place on its Connection, which its page holds until then so
/// that a Connection's handler concurrency counts the pages it has not
/// settled and a retried work item goes back before its place is leased
/// again; counts what they changed of the crawl's requests by state and
/// shows it with the attempts out of the requests in flight, as one change
/// of the Run's progress (#2167); then returns each one's domain turn and
/// puts each retried work item back in its queue, in their order, offers
/// its domain's queue each work item an outcome added, keyed as it was
/// added, and journals what the queues changed.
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
        written: CompletedSettlement {
            settlings,
            finished,
        },
    } = args;
    let mut again = Vec::with_capacity(finished.len());
    let mut keyed = Vec::new();
    let mut lastmod_generated = false;
    let mut discovered_hubs = Vec::new();
    let synced_now = *synced_commits.borrow();
    for (outcome, settling) in finished.into_iter().zip(&settlings) {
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
            settling,
            leased: outcome.leased,
            again: outcome.again,
            commits: outcome.commits,
        });
        again.push(next_again);
        keyed.extend(state.added(outcome.keyed, outcome.commits));
        state.changed(outcome.changed);
    }
    if let Some(router) = state.partition_router() {
        for settling in &settlings {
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
    let ended = settlings
        .iter()
        .map(|settling| settling.waiting.id.as_str());
    show_counted(run, state, &fetching.in_flight, ended).await;
    returned(run, admission, settlings.into_iter().zip(again)).await;
    for waiting in keyed {
        admission.enqueue(waiting);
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

/// Marks the Connection of each attempt of `ended` gone when its client
/// went, and scores its Session in `state`'s pool under what the loop
/// `read`, in their order, answering them with what each one's settling
/// keeps and what its outcome writes of its score and tier choice. Each
/// stays among the requests in flight its Run's progress shows until its
/// outcome is written.
fn scored(
    run: &CrawlRun,
    read: Read,
    state: &mut RunState,
    servers: &mut [Serving],
    ended: Vec<Attempt>,
) -> (Vec<Attempt>, Vec<Settling>, Vec<Scored>) {
    let mut attempts = Vec::with_capacity(ended.len());
    let mut settlings = Vec::with_capacity(ended.len());
    let mut scores = Vec::with_capacity(ended.len());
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
        // An attempt that escalated from its Session's own transport ran
        // again in a Session of the browser, whose answer is the attempt's:
        // the first met what only a browser serves, which says nothing of
        // how its client fares. One its site refused on the transport
        // retires its Session and moves no proxy tier (#2419).
        let effect = if attempt.refused {
            Effect::TransportRefused
        } else {
            effect(&attempt.answer)
        };
        // The Session whose run answered takes the score, and every other
        // one the attempt drew none: a sample's `http` run sent from a
        // Session of its own, whose attempt's answer is its browser run's,
        // or a race's first request sent from one, unless its answer is
        // the attempt's (#2421).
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
        settlings.push(Settling {
            server: attempt.server,
            waiting,
            domain_key: attempt.domain_key.clone(),
            domain,
            held,
        });
        scores.push(Scored {
            changes,
            chosen,
            escalate_retry,
            resample_release,
        });
        attempts.push(attempt);
    }
    (attempts, settlings, scores)
}

/// Returns, in their order, each settled attempt's domain turn to
/// `admission`, holding its domain first until the time its response asked
/// past the Run's longest wait, and puts its work item back in its queue
/// when it waits again, counting a retry but not a release.
async fn returned(
    run: &CrawlRun,
    admission: &mut Admission,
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
            admission.enqueue(waiting);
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
                admission.enqueue(item.waiting);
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
