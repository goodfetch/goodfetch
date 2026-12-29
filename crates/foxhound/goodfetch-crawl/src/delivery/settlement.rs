//! Scoring ended attempts, queuing Run-state outcomes (including sequential
//! WARC settlements), completing settlements, and returning Politeness turns
//! (ADRs 0021, 0086, 0118, 0122, 0138 and 0142).

use std::pin::Pin;
use std::time::SystemTime;

use futures_util::StreamExt as _;
use futures_util::future::join_all;
use futures_util::stream::FuturesUnordered;
use goodfetch_engine::admission::{Ended, Waiting};
use goodfetch_protocol::foxhound::crawl::CrawlRequestHandled;
use goodfetch_protocol::foxhound::report::{LASTMOD_GENERATED, RATE_LIMIT_RETRY_UNPROVED};
use goodfetch_protocol::run::RunWarning;
use goodfetch_session_pool::Effect;
use tokio::time::Instant;

use super::attempt::{Answer, Attempt, effect};
use super::outcomes::{Finished, PlannedOutcome, Scored, queue_outcome};
use super::politeness::{domain_ending, held_past_bound};
use super::revisit::{planned_claim_judgement, planned_revisit, source_read_options};
use super::{Driver, count_retry, now_ms_of, wall_ms};
use crate::run_state::AttemptSessions;
use crate::tier_choice::Unit;
use crate::work_items::{Again, Leased};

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
/// answer, which the delivery driver polls beside its other work and never
/// waits for alone (#2168).
pub(super) type Settlements = FuturesUnordered<Settlement>;

pub(super) struct CompletedSettlement(Vec<(Settling, Finished)>);

/// The delivery driver can poll a group of outcomes alongside other work.
pub(super) type Settlement = Pin<Box<dyn Future<Output = CompletedSettlement> + Send>>;

struct ScoredAttempt {
    attempt: Attempt,
    settling: Settling,
    scored: Scored,
}

impl Driver {
    /// Records the tier-choice update for a settled `attempt` (sample
    /// classification, forced wall-probe outcome, or invalidation on transport
    /// refusal / declared-total mismatch) for the attempt's outcome batch.
    fn tier_choice_update(&mut self, attempt: &mut Attempt) -> Option<(String, String, Unit)> {
        let was_sample = attempt.sampled.is_some() || attempt.forced.is_some();
        let mut chosen = attempt
            .sampled
            .take()
            .map(|(sampled, weighed, blocking_off)| {
                let unit = self.state.classify(
                    &sampled,
                    weighed,
                    blocking_off,
                    wall_ms(self.run.identity()),
                );
                (sampled.label, sampled.domain_key, unit)
            })
            .or_else(|| {
                attempt.forced.take().map(|(sample, outcome)| {
                    let unit = self
                        .state
                        .record_forced(&sample.label, &sample.domain_key, outcome);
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
            chosen = self
                .state
                .invalidate(label, domain_key)
                .map(|unit| (label.clone(), domain_key.clone(), unit));
        }
        chosen
    }

    /// Score Sessions in completion order before planning any writes. Normally
    /// all jobs enter the writer's open batch before the delivery driver polls
    /// their settlement alongside its other work (#1765, #2168, ADR 0138).
    pub(super) async fn settled(&mut self, ended: Vec<Attempt>) -> Settlement {
        let attempts = self.score_ended(ended);
        if let Some(server_idx) = attempts
            .first()
            .map(|first| first.attempt.server)
            .or_else(|| (!self.servers.is_empty()).then_some(0))
        {
            let notices = self.state.drain_pool_notices();
            for rotated in notices.rotated {
                self.warn_rotated(rotated).await;
            }
            self.fetching
                .close_sessions(notices.closable, &self.servers[server_idx].context)
                .await;
        }
        let now_ms = wall_ms(self.run.identity());
        let outcomes = self.state.outcome_writer();
        let planned: Vec<_> = attempts
            .into_iter()
            .map(|scored_attempt| {
                let ScoredAttempt {
                    attempt,
                    settling,
                    scored,
                } = scored_attempt;
                // A Label can override the Run's retry policy for handlers and Hooks (ADR 0104).
                let policy = self.read.policy.under_label(
                    self.fetching
                        .labels
                        .retries_handler_failed(&attempt.leased.crawl_request.label),
                );
                let revisit = planned_revisit(
                    &self.run,
                    self.read,
                    &self.state,
                    &self.fetching,
                    &attempt,
                    now_ms,
                    settling.held,
                );
                let claim_judgement =
                    planned_claim_judgement(self.read, &self.fetching, &attempt, revisit.as_ref());
                let source_options = source_read_options(
                    &self.run,
                    self.read,
                    &self.state,
                    &self.fetching,
                    self.websub.as_deref(),
                    &attempt,
                    now_ms,
                );
                let outcome = PlannedOutcome {
                    policy,
                    held: settling.held.is_some(),
                    touch_visited: self.read.forget_after_enabled,
                    attempt,
                    scored,
                    revisit,
                    claim_judgement,
                    source_options,
                };
                (settling, outcome)
            })
            .collect();

        if self.run.has_warc() {
            // Each SQLite outcome must commit or roll back its WARC append
            // before the next attempt touches the file (ADR 0122).
            let run = std::sync::Arc::clone(&self.run);
            return Box::pin(async move {
                let mut finished = Vec::with_capacity(planned.len());
                for (settling, outcome) in planned {
                    let queued = queue_outcome(&run, &outcomes, outcome).await;
                    finished.push((settling, queued.finished(&outcomes).await));
                }
                CompletedSettlement(finished)
            });
        }

        let mut queued = Vec::with_capacity(planned.len());
        for (settling, outcome) in planned {
            queued.push((settling, queue_outcome(&self.run, &outcomes, outcome).await));
        }
        Box::pin(async move {
            let writer = &outcomes;
            let finishing = queued.into_iter().map(|(settling, outcome)| async move {
                (settling, outcome.finished(writer).await)
            });
            CompletedSettlement(join_all(finishing).await)
        })
    }

    /// Each page holds its Connection slot until the writer answers. Update
    /// request counts and in-flight progress together (#2167), then return
    /// domain turns and requeue retries in order before admitting new work.
    pub(super) async fn completed(&mut self, CompletedSettlement(finished): CompletedSettlement) {
        let mut returning = Vec::with_capacity(finished.len());
        let mut keyed = Vec::new();
        let mut lastmod_generated = false;
        let mut hub_updates = Vec::new();
        let synced_now = *self.synced_commits.borrow();
        for (settling, outcome) in finished {
            self.servers[settling.server].in_flight -= 1;
            if let Some((revisit_row, outcome_kind)) = outcome.revisit {
                self.state.record_revisit(
                    outcome.leased.clone(),
                    revisit_row,
                    outcome_kind,
                    outcome.commits,
                );
            }
            for row in outcome.brought_forward {
                self.state.bring_revisit_forward(row, outcome.commits);
            }
            self.state.forget_revisits(&outcome.forgotten_work_items);
            if self.websub.is_some()
                && let Some(update) = outcome.hub_update
            {
                hub_updates.push((
                    outcome.leased.crawl_request.id.clone(),
                    outcome.leased.crawl_request.url.clone(),
                    update,
                ));
            }
            lastmod_generated |= outcome.lastmod_generated;
            let next_again = self.settle_outcome_again(
                synced_now,
                &settling.waiting,
                outcome.leased,
                outcome.again,
                outcome.commits,
            );
            returning.push((settling, next_again));
            keyed.extend(self.state.added(outcome.keyed, outcome.commits));
            self.state.changed(outcome.changed);
        }
        if let Some(router) = self.state.partition_router() {
            for (settling, _) in &returning {
                router.on_finish_fetch(&settling.waiting.key);
            }
        }
        if let Some(ws) = &mut self.websub {
            let http = self.fetching.http.clone().map(std::sync::Arc::new);
            let now_ms = now_ms_of(&self.run);
            for (work_item, topic, update) in hub_updates {
                ws.on_hub_update(&self.run, http.as_ref(), &work_item, &topic, update, now_ms)
                    .await;
            }
        }
        if lastmod_generated {
            let _ = self
                .run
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
        self.show_counted(ended).await;
        self.return_settled(returning.into_iter()).await;
        self.state.enqueue_pending(keyed);
        self.journal().await;
    }

    fn settle_outcome_again(
        &mut self,
        synced_now: u64,
        waiting: &Waiting,
        leased: Leased,
        again: Again,
        commits: u64,
    ) -> Again {
        if again != Again::RateLimitRetried {
            self.state.settled(leased, again, commits);
            return again;
        }
        if synced_now > commits {
            self.state.settled(leased, Again::Retried, commits);
            return Again::Retried;
        }
        // Hold out of `admission` and `Kept::Pending` until the
        // existing batch syncs durably (never forcing a flush).
        let deadline = self.run.identity().clock().now() + self.state.durable_proof_wait();
        self.pending_rate_limit.push(PendingRateLimitRetry {
            leased,
            waiting: waiting.clone(),
            written_commits: commits,
            deadline,
        });
        Again::Not
    }

    /// Waits for every in-flight settlement, finishing none: the crawl was
    /// cancelled, and its leases are released next.
    pub(super) async fn abandon_settlements(&mut self) {
        while self.settling.next().await.is_some() {}
    }

    /// Scoring changes the Session pool immediately. The attempt stays in
    /// flight until its outcome is written.
    fn score_ended(&mut self, ended: Vec<Attempt>) -> Vec<ScoredAttempt> {
        let mut attempts = Vec::with_capacity(ended.len());
        for mut attempt in ended {
            let chosen = self.tier_choice_update(&mut attempt);
            if let Some((raced, latency)) = attempt.raced.take() {
                self.state.time(&raced.label, &raced.domain_key, latency);
            }
            if let Answer::ClientGone = attempt.answer {
                self.servers[attempt.server].gone = true;
            }
            let waiting = attempt.leased.waiting.clone();
            let replaying = self.run.is_replaying();
            let domain = if replaying {
                goodfetch_engine::admission::Ended::Done
            } else {
                let wall = self.run.identity().clock().wall();
                let asked = attempt.handed_at.unwrap_or(wall);
                domain_ending(
                    &attempt.answer,
                    attempt.document.as_ref(),
                    self.run.identity().clock().now(),
                    wall,
                    asked,
                )
            };
            if attempt.moved {
                self.state.moved_to_browser(&waiting.key);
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
            let now = self.run.identity().clock().wall();
            let (changes, escalate_retry) = self.state.settle_sessions(
                AttemptSessions {
                    session: &attempt.session,
                    escalated: attempt.escalated.as_ref(),
                    transport: attempt.transport.as_ref(),
                    site_files: attempt.site_files.as_ref(),
                    transport_answered: attempt.transport_answered,
                },
                &attempt.leased,
                effect,
                &self.read.pool,
                now,
            );
            let resample_release = if attempt.refused {
                self.state.record_transport_refusal(&waiting.id)
            } else {
                self.state.clear_transport_refusal(&waiting.id);
                false
            };
            let held = if replaying {
                None
            } else {
                held_past_bound(
                    &attempt.answer,
                    attempt
                        .handed_at
                        .unwrap_or_else(|| self.run.identity().clock().wall()),
                    self.read.longest_wait,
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

    /// Returns, in their order, each settled attempt's domain turn to `state`,
    /// holding its domain first until the time its response asked past the
    /// Run's longest wait, and puts its work item back in its queue when it
    /// waits again, counting a retry but not a release.
    async fn return_settled(&mut self, settled: impl Iterator<Item = (Settling, Again)>) {
        let clock = self.run.identity().clock();
        for (settling, again) in settled {
            let Settling {
                waiting,
                domain_key,
                domain,
                held,
                ..
            } = settling;
            if again == Again::Retried || again == Again::RateLimitRetried {
                count_retry(self.run.identity());
            }
            self.state
                .return_turn(
                    waiting,
                    domain_key.as_deref(),
                    clock.now(),
                    clock.wall(),
                    domain,
                    held,
                    !matches!(again, Again::Not),
                )
                .await;
        }
    }

    /// Releases any pending `crawl.retry.rate_limit` items whose durable batch
    /// has synced (`synced_commits > written_commits`), or withholds and
    /// restores `Blocked(RateLimit)` when timely proof fails (deadline, stop,
    /// storage fault, or closed writer) without forcing a flush (ADR 0118;
    /// #4851).
    pub(super) async fn resolve_pending_rate_limit(&mut self) {
        if self.pending_rate_limit.is_empty() {
            return;
        }
        let synced = *self.synced_commits.borrow_and_update();
        let now = self.run.identity().clock().now();
        let storage_failed = self.run.state().storage_failures().borrow().is_some();
        let halting = self.halt.is_some();
        let writer_closed = self.synced_writer_closed;
        let mut remaining = Vec::new();
        let mut withheld = false;
        for item in std::mem::take(&mut self.pending_rate_limit) {
            if synced > item.written_commits {
                self.state
                    .settled(item.leased, Again::Retried, item.written_commits);
                if !halting {
                    count_retry(self.run.identity());
                    self.state.enqueue_pending([item.waiting]);
                }
                continue;
            }
            if halting || storage_failed || writer_closed || now >= item.deadline {
                withheld = true;
                let ended_at = self.run.identity().point_in_time();
                match self
                    .state
                    .finalize_unproved_rate_limit_block(
                        item.leased.crawl_request.id.clone(),
                        ended_at,
                    )
                    .await
                {
                    Ok(ran) => {
                        self.state.settled(item.leased, Again::Not, ran.commits);
                        self.state.changed(ran.answer);
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            run_id = %self.run.identity().id(),
                            work_item = %item.leased.crawl_request.id,
                            "unproved rate_limit retry could not finalize terminal block"
                        );
                        self.state
                            .settled(item.leased, Again::Not, item.written_commits);
                    }
                }
                continue;
            }
            remaining.push(item);
        }
        self.pending_rate_limit = remaining;
        if withheld {
            let _ = self
                .run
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
            self.show_counted([]).await;
        }
    }
}
