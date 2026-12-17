//! Queuing and finishing settled attempt outcomes on the Run-state writer,
//! including WARC rollback and lost-outcome recovery (ADRs 0093, 0122 and 0138).

use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_frontier::backoff_classes::Class;
use goodfetch_frontier::revisit::RevisitRow;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::{
    CLIENT_GONE, CrawlRequestHandled, HANDLER_LOST, LEASE_LOST,
};
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::foxhound::outcomes::{OutcomeKind, SkipReason};
use goodfetch_protocol::foxhound::report::RATE_LIMIT_RETRY_UNPROVED;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::{BLOCKED, SITE_PREFERENCES_REFUSED};
use goodfetch_protocol::run::RunWarning;
use goodfetch_session_pool::Changes;
use serde_json::Value;

use super::attempt::{Answer, Attempt};
use super::document_answer;
use super::failure::{AttemptFailure, RETRY_AFTER_FIX, Why, kept_failure, retried_or_failed};
use crate::attempt_outcome::{self, Outcome};
use crate::crawl_run::CrawlRun;
use crate::lease::{CommitError, WorkItemLease};
use crate::policy::CrawlPolicy;
use crate::run_state::{OutcomeWriter, QueuedEnd, Ran};
use crate::tier_choice::Unit;
use crate::work_items::{Again, AttemptKey, Changed, Failure, Leased, Unsuccessful};

/// What one ended attempt's outcome writes beside its work item's end:
/// what its Session's score changed, and its tier choice once its sample
/// was classified.
pub(super) struct Scored {
    pub(super) changes: Changes,
    pub(super) chosen: Option<(String, String, Unit)>,
    pub(super) escalate_retry: bool,
    pub(super) resample_release: bool,
}

/// An ended attempt's outcome, queued as one job of the run state's
/// writer, and what finishing it needs once that job answers.
pub(super) struct QueuedOutcome {
    leased: Leased,
    lease: WorkItemLease,
    run: std::sync::Arc<CrawlRun>,
    /// The retry rule its attempt ends under when its job fails.
    policy: CrawlPolicy,
    /// Whether it commits its answer.
    commits: bool,
    /// Whether this attempt appended bytes to the Run's WARC output that must
    /// be rolled back if SQLite does not commit it.
    wrote_warc: bool,
    /// Revisit row and outcome written with this attempt if it settles (ADR 0139).
    revisit: Option<(RevisitRow, crate::work_items::CountedAs)>,
    written: QueuedEnd,
}

/// What an attempt's outcome left the delivery to do once it was written:
/// its work item as its lease took it, each work item it added keyed, in
/// order, as its first lease takes it, whether its work item waits again,
/// for a retry or released, and what its job changed of the crawl's
/// requests by state, with the commits the writer had acknowledged when
/// that job ran (#2679).
pub(super) struct Finished {
    pub(super) leased: Leased,
    pub(super) keyed: Vec<Leased>,
    pub(super) again: Again,
    pub(super) changed: Changed,
    pub(super) commits: u64,
    pub(super) revisit: Option<(RevisitRow, crate::work_items::CountedAs)>,
    pub(super) brought_forward: Vec<RevisitRow>,
    pub(super) forgotten_work_items: Vec<String>,
    pub(super) lastmod_generated: bool,
    pub(super) discovered_hub: Option<goodfetch_frontier::Url>,
}

/// Queues `attempt`'s outcome as one job of the run state's writer (ADR
/// 0138), with what its Session's score changed and its tier choice,
/// `scored`: its Records committed once while its lease holds, its
/// links admitted and keyed, or its handler's skip, its block, or its work
/// item retried or failed, under `policy`, its Label's own, with no retry when its
/// failure's site asked for a time further away than the Run waits
/// (`held`), or its sitemap's entries admitted and keyed, the fetch ended
/// with no outcome (ADR 0093).
/// Builds the `handler_lost` failure for an expired lease, naming the Resource
/// governor admission wait in its message and details when the lease ran out
/// during one (ADR 0040).
fn handler_lost_failure(waiting_for_admission: Option<WorkKind>) -> Failure {
    let Some(kind) = waiting_for_admission else {
        return Failure::new(HANDLER_LOST.name, HANDLER_LOST.description);
    };
    let mut failure = Failure::new(
        HANDLER_LOST.name,
        &format!(
            "The attempt's lease ran out while waiting for the Resource governor's `{}` admission.",
            kind.as_str()
        ),
    )
    .with_fix(
        "Close open pages before opening another, or raise `governor.browser_page.floor` or `governor.pressure`.",
    );
    failure.details.insert(
        "reason".to_owned(),
        Value::String("waiting_for_admission".to_owned()),
    );
    failure.details.insert(
        "work_kind".to_owned(),
        Value::String(kind.as_str().to_owned()),
    );
    failure
}

#[derive(Clone, Copy)]
struct OutcomeTarget<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    file: &'a OutcomeWriter,
    policy: CrawlPolicy,
}

struct AttemptLease {
    leased: Leased,
    lease: WorkItemLease,
}

pub(super) struct PlannedOutcome {
    pub(super) scored: Scored,
    pub(super) revisit: Option<RevisitRow>,
    pub(super) claim_judgement: Option<attempt_outcome::ClaimJudgement>,
    pub(super) source_options: Option<attempt_outcome::SourceReadOptions>,
}

pub(super) struct QueueOutcomeArgs<'a> {
    pub(super) run: &'a std::sync::Arc<CrawlRun>,
    pub(super) file: &'a OutcomeWriter,
    pub(super) policy: CrawlPolicy,
    pub(super) held: bool,
    pub(super) touch_visited: bool,
    pub(super) attempt: Attempt,
    pub(super) planned: PlannedOutcome,
}

#[expect(
    clippy::too_many_lines,
    reason = "maps every Answer variant into its Run-state writer Ending"
)]
pub(super) async fn queue_outcome(args: QueueOutcomeArgs<'_>) -> QueuedOutcome {
    let QueueOutcomeArgs {
        run,
        file,
        policy,
        held,
        touch_visited,
        attempt,
        planned:
            PlannedOutcome {
                scored,
                revisit,
                claim_judgement,
                source_options,
            },
    } = args;
    let Attempt {
        leased,
        lease,
        answer,
        document,
        refused: transport_refused,
        response_origin,
        rate_limit,
        discovered_feeds,
        warc_exchanges,
        waiting_for_admission,
        ..
    } = attempt;
    let rate_limit_qualified = policy.retry_rate_limit
        && !held
        && policy.may_retry(leased.tries)
        && !leased.is_source()
        && leased.crawl_request.method == HttpMethod::get()
        && leased.crawl_request.body.is_none()
        && !run.is_replaying()
        && response_origin.is_none()
        && rate_limit.permits_rate_limit_retry()
        && !lease.declares_effect()
        && matches!(
            &answer,
            Answer::Failed(failed)
                if failed.code == BLOCKED.name
                    && failed.why() == &Why::Blocked(BlockCause::RateLimit)
        )
        && document.as_ref().is_some_and(|doc| {
            doc.response.status == 429
                && document_answer::asked(
                    &doc.response,
                    doc.forwarded,
                    run.identity().clock().wall(),
                )
                .class
                    == Class::TooManyRequests
        });
    let mut withheld_unprovable_rate_limit = false;
    let (work_item, lease_epoch) = (leased.crawl_request.id.clone(), leased.lease_epoch);
    let masks = run.keys().secrets().mask().masks().clone();
    let tries = leased.tries;
    let target = OutcomeTarget { run, file, policy };
    let failure = move |failure, why: &Why, retryable| {
        retried_or_failed(policy, tries, failure, why, retryable)
    };
    let mut commits = false;
    let ended_reason = match &answer {
        Answer::Handled(CrawlRequestHandled {
            skipped: Some(_), ..
        })
        | Answer::HookSkipped(_) => "skipped",
        Answer::Handled(_) => "returned",
        Answer::LeaseEnded => "lease_lost",
        Answer::ClientGone | Answer::Released => "run_closed",
        Answer::Failed(failed) => match failed.code.as_str() {
            "retry_requested" => "retry_requested",
            "handler_failed" => "handler_failed",
            "deadline_exceeded" => "handler_timeout",
            _ => "failed",
        },
        _ => "ended",
    };
    let unsuccessful = match answer {
        Answer::Handled(CrawlRequestHandled {
            skipped: Some(skip),
            ..
        }) => Unsuccessful::Skipped {
            reason: SkipReason::Handler,
            message: Some(skip.message),
        },
        Answer::Refused(reason) => refused(reason),
        Answer::HookSkipped(message) => Unsuccessful::Skipped {
            reason: SkipReason::Hook,
            message: Some(message),
        },
        Answer::RobotsTxtUnreachable(message) | Answer::HopsRobotsTxtUnreachable(message)
            if policy.may_retry(leased.tries) =>
        {
            Unsuccessful::Retried(Failure::new(SITE_PREFERENCES_REFUSED.name, &message))
        }
        Answer::RobotsTxtUnreachable(_) | Answer::HopsRobotsTxtUnreachable(_) => {
            refused(SkipReason::RobotsTxt)
        }
        Answer::SourceRead(document) => {
            let warc_files = if run.has_warc() && !warc_exchanges.is_empty() {
                let Ok(touched) = Box::pin(run.warc_append(warc_exchanges)).await else {
                    return Box::pin(release_after_warc_failure(
                        target,
                        AttemptLease { leased, lease },
                        scored,
                    ))
                    .await;
                };
                touched
            } else {
                Vec::new()
            };
            let ending = file.source_read(
                AttemptKey::new(work_item, lease_epoch),
                *document,
                source_options.unwrap_or_default(),
            );
            return queued(
                target,
                AttemptLease { leased, lease },
                QueuedParts {
                    scored,
                    revisit: None,
                    touch_visited: false,
                    claim_judgement: None,
                    discovered_feeds: None,
                    warc_files,
                    ending,
                },
                false,
            )
            .await;
        }
        Answer::Unchanged => Unsuccessful::Unchanged,
        Answer::Gone => Unsuccessful::Gone,
        Answer::Handled(_) => {
            match lease.committing(run.state(), &masks, run.identity().point_in_time()) {
                Ok(commit) => {
                    let warc_files = if run.has_warc() && !warc_exchanges.is_empty() {
                        let Ok(touched) = Box::pin(run.warc_append(warc_exchanges)).await else {
                            return Box::pin(release_after_warc_failure(
                                target,
                                AttemptLease { leased, lease },
                                scored,
                            ))
                            .await;
                        };
                        touched
                    } else {
                        Vec::new()
                    };
                    commits = true;
                    let ending = attempt_outcome::Ending::Commit(commit);
                    let revisit = revisit.map(|row| (row, (OutcomeKind::Succeeded, String::new())));
                    let discovered_feeds =
                        file.discovered_feeds(discovered_feeds, leased.crawl_request.label.clone());
                    return queued(
                        target,
                        AttemptLease { leased, lease },
                        QueuedParts {
                            scored,
                            revisit,
                            touch_visited,
                            claim_judgement,
                            discovered_feeds,
                            warc_files,
                            ending,
                        },
                        commits,
                    )
                    .await;
                }
                Err(_) => failure(
                    Failure::new(LEASE_LOST.name, LEASE_LOST.description),
                    &Why::Other,
                    LEASE_LOST.retryable,
                ),
            }
        }
        Answer::ClientGone => failure(
            Failure::new(CLIENT_GONE.name, CLIENT_GONE.description),
            &Why::Other,
            CLIENT_GONE.retryable,
        ),
        Answer::LeaseEnded => failure(
            handler_lost_failure(waiting_for_admission),
            &Why::Other,
            HANDLER_LOST.retryable,
        ),
        Answer::Released => Unsuccessful::Released,
        Answer::Failed(failed) => {
            let can_prove = rate_limit_qualified && file.can_prove_durable_batch();
            let outcome = unsuccessful_from_failed(
                &masks,
                policy,
                tries,
                held,
                transport_refused,
                &scored,
                can_prove,
                *failed,
            );
            if rate_limit_qualified
                && !can_prove
                && matches!(outcome, Unsuccessful::Blocked(BlockCause::RateLimit))
            {
                withheld_unprovable_rate_limit = true;
            }
            outcome
        }
    };
    if withheld_unprovable_rate_limit {
        let _ = run
            .warnings()
            .warn_once_deferred(RunWarning {
                code: RATE_LIMIT_RETRY_UNPROVED.to_owned(),
                message: "Withheld `crawl.retry.rate_limit` retry and retained `blocked` (`rate_limit`) because the Run's `run_state.batch.sync` policy cannot prove durable batch consumption before dispatch.".to_owned(),
                sessions: Vec::new(),
                folder: None,
                path: None,
                details: None,
            })
            .await;
    }
    let revisit = revisit.zip(unsuccessful_revisit_outcome(&unsuccessful));
    let ending = attempt_outcome::Ending::End {
        work_item,
        lease_epoch,
        unsuccessful,
        ended_at: run.identity().point_in_time(),
    };
    lease.release_with_reason(ended_reason);
    queued(
        target,
        AttemptLease { leased, lease },
        QueuedParts {
            scored,
            revisit,
            touch_visited,
            claim_judgement,
            discovered_feeds: None,
            warc_files: Vec::new(),
            ending,
        },
        commits,
    )
    .await
}

/// Releases an attempt without committing when its WARC write failed, so
/// resuming after fixing storage retries the work item cleanly (ADR 0122).
async fn release_after_warc_failure(
    target: OutcomeTarget<'_>,
    attempt: AttemptLease,
    scored: Scored,
) -> QueuedOutcome {
    let ending = attempt_outcome::Ending::End {
        work_item: attempt.leased.crawl_request.id.clone(),
        lease_epoch: attempt.leased.lease_epoch,
        unsuccessful: Unsuccessful::Released,
        ended_at: target.run.identity().point_in_time(),
    };
    queued(
        target,
        attempt,
        QueuedParts {
            scored,
            revisit: None,
            touch_visited: false,
            claim_judgement: None,
            discovered_feeds: None,
            warc_files: Vec::new(),
            ending,
        },
        false,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "single pure classification step for failed attempts"
)]
fn unsuccessful_from_failed(
    masks: &goodfetch_engine::mask::Masks,
    policy: CrawlPolicy,
    tries: u32,
    held: bool,
    transport_refused: bool,
    scored: &Scored,
    allow_rate_limit_retry: bool,
    failed: AttemptFailure,
) -> Unsuccessful {
    let (why, retryable) = (failed.why().clone(), failed.retryable);
    let kept = kept_failure(masks, failed.code, &failed.message, failed.details);
    match why {
        // A refusal of the transport runs again as a sample of its
        // Label, whose comparison may move it off the transport
        // (#2419), without spending `crawl.retry.max` (ADR 0093; #1145).
        Why::Blocked(_) if transport_refused && scored.resample_release => Unsuccessful::Released,
        // Proxy-tier escalation or rotation re-admits the request on
        // the replacement Session without spending `crawl.retry.max`
        // (ADR 0021; ADR 0093; spec #600).
        Why::Blocked(_) if scored.escalate_retry => Unsuccessful::Released,
        Why::Blocked(BlockCause::RateLimit) if allow_rate_limit_retry => {
            Unsuccessful::RateLimitRetry(kept)
        }
        Why::Blocked(cause) => Unsuccessful::Blocked(cause),
        _ if held => Unsuccessful::Failed(kept.with_fix(RETRY_AFTER_FIX)),
        why => retried_or_failed(policy, tries, kept, &why, retryable),
    }
}

/// The outcome recorded for a revisit row when an attempt settles via
/// `Unsuccessful`, or `None` when the attempt is retried or released.
fn unsuccessful_revisit_outcome(
    unsuccessful: &Unsuccessful,
) -> Option<crate::work_items::CountedAs> {
    match unsuccessful {
        Unsuccessful::Unchanged => Some((OutcomeKind::Unchanged, String::new())),
        Unsuccessful::Gone => Some((OutcomeKind::Gone, String::new())),
        Unsuccessful::Failed(failure) => Some((OutcomeKind::Failed, failure.code.clone())),
        Unsuccessful::Blocked(cause) => Some((OutcomeKind::Blocked, cause.as_str().to_owned())),
        Unsuccessful::Skipped { reason, .. } => {
            let name = match serde_json::to_value(reason) {
                Ok(serde_json::Value::String(name)) => name,
                _ => String::new(),
            };
            Some((OutcomeKind::Skipped, name))
        }
        Unsuccessful::RateLimitRetry(_) => Some((
            OutcomeKind::Blocked,
            BlockCause::RateLimit.as_str().to_owned(),
        )),
        Unsuccessful::Retried(_) | Unsuccessful::Released => None,
    }
}

struct QueuedParts {
    scored: Scored,
    revisit: Option<(RevisitRow, crate::work_items::CountedAs)>,
    touch_visited: bool,
    claim_judgement: Option<attempt_outcome::ClaimJudgement>,
    discovered_feeds: Option<attempt_outcome::DiscoveredFeeds>,
    warc_files: Vec<goodfetch_engine::run_trace::CommittedWarcFile>,
    ending: attempt_outcome::Ending,
}

/// Queues the outcome of `leased`'s attempt under `lease`, ending as
/// `ending` says beside `scored`, in the run state's writer's queue now.
async fn queued(
    target: OutcomeTarget<'_>,
    attempt: AttemptLease,
    parts: QueuedParts,
    commits: bool,
) -> QueuedOutcome {
    let OutcomeTarget { run, file, policy } = target;
    let AttemptLease { leased, lease } = attempt;
    let QueuedParts {
        scored,
        revisit,
        touch_visited,
        claim_judgement,
        discovered_feeds,
        warc_files,
        ending,
    } = parts;
    let wrote_warc = !warc_files.is_empty();
    let outcome = Outcome {
        scored: scored.changes,
        chosen: scored.chosen,
        revisit: revisit.as_ref().map(|(row, _)| row.clone()),
        touch_visited,
        claim_judgement,
        discovered_feeds,
        warc_files,
        ending,
    };
    let written = file.end(outcome).await;
    QueuedOutcome {
        leased,
        lease,
        run: std::sync::Arc::clone(run),
        policy,
        commits,
        wrote_warc,
        revisit,
        written,
    }
}

impl QueuedOutcome {
    /// Waits for its job's answer, then releases its lease and finishes
    /// what the job committed: a committed attempt's suspected trap links'
    /// Provenance and the files it took out, and the failure an attempt
    /// ended with counted in its Run's outcomes. A job that failed ends
    /// its attempt as one whose outcome was not written, in a job of its
    /// own ([`outcome_lost`]): its work item never stays leased.
    #[expect(
        clippy::too_many_lines,
        reason = "handles every Ended variant and releases the attempt lease"
    )]
    pub(super) async fn finished(self, outcomes: &OutcomeWriter) -> Finished {
        let Self {
            leased,
            lease,
            run,
            policy,
            commits,
            wrote_warc,
            revisit,
            written,
        } = self;
        let written = match written.await {
            Ok(written) => written,
            Err(error) => {
                if wrote_warc {
                    run.warc_rollback().await;
                }
                let cause = error.to_string();
                if commits {
                    // Traced as a commit the run file refused.
                    if let Err(CommitError::RunState(error)) =
                        lease.committed(Err(error.run_file()))
                    {
                        tracing::warn!(%error, run_id = %run.identity().id(), "an attempt's outcome was not committed");
                    }
                } else {
                    tracing::warn!(%error, run_id = %run.identity().id(), "an attempt's outcome was not committed");
                }
                let lost = outcome_lost(&run, outcomes, policy, &leased, &cause).await;
                lease.release();
                let ((again, changed), keyed) = (lost.answer, Vec::new());
                let commits = lost.commits;
                return Finished {
                    leased,
                    keyed,
                    again,
                    changed,
                    commits,
                    revisit: None,
                    brought_forward: Vec::new(),
                    forgotten_work_items: Vec::new(),
                    lastmod_generated: false,
                    discovered_hub: None,
                };
            }
        };
        let mut finished = Finished {
            leased: leased.clone(),
            keyed: Vec::new(),
            again: Again::Not,
            changed: written.answer.changed,
            commits: written.commits,
            revisit: None,
            brought_forward: Vec::new(),
            forgotten_work_items: Vec::new(),
            lastmod_generated: false,
            discovered_hub: None,
        };
        match written.answer.ended {
            attempt_outcome::Ended::Committed(committed) => {
                let committed = lease
                    .committed(Ok(Some(committed)))
                    .expect("invariant: a commit written is committed");
                lease.release();
                crate::enqueue::links::mark_suspected(
                    run.trace(),
                    &leased.crawl_request.id,
                    &committed.suspected,
                )
                .await;
                goodfetch_engine::key_value_store::forget_files(
                    run.identity(),
                    run.state(),
                    committed.files,
                )
                .await;
                finished.keyed = committed.keyed;
                finished.revisit = revisit;
            }
            attempt_outcome::Ended::LeaseLost => {
                if wrote_warc {
                    run.warc_rollback().await;
                }
                let _ = lease.committed(Ok(None));
                lease.release();
            }
            attempt_outcome::Ended::Unsuccessful {
                ended,
                recorded,
                again,
            } => {
                if wrote_warc {
                    run.warc_rollback().await;
                }
                lease.release();
                if ended {
                    if let Some(code) = recorded {
                        record_outcome(run.identity(), &code);
                    }
                    finished.again = again;
                    if matches!(again, Again::Not) {
                        finished.revisit = revisit;
                    }
                } else {
                    tracing::debug!(run_id = %run.identity().id(), work_item = %leased.crawl_request.id, "an attempt past its lease commits nothing");
                }
            }
            attempt_outcome::Ended::SitemapRead {
                added,
                revisit,
                brought_forward,
                forgotten_work_items,
                lastmod_generated,
                discovered_hub,
            } => {
                if added.is_none() && wrote_warc {
                    run.warc_rollback().await;
                }
                lease.release();
                finished.forgotten_work_items = forgotten_work_items;
                if let Some(keyed) = added {
                    finished.keyed = keyed;
                    finished.revisit =
                        revisit.map(|row| (*row, (OutcomeKind::Succeeded, String::new())));
                    finished.brought_forward = brought_forward;
                    finished.lastmod_generated = lastmod_generated;
                    finished.discovered_hub = discovered_hub;
                } else {
                    tracing::debug!(run_id = %run.identity().id(), work_item = %leased.crawl_request.id, "a sitemap's fetch past its lease reads nothing");
                }
            }
        }
        finished
    }
}

/// Ends the attempt of `leased` whose outcome's job failed for `cause`,
/// in a job of its own: retried while `policy` leaves it retries, failed
/// with that cause otherwise, as any attempt that failed. Answers whether
/// it waits again, for a retry, and what the job changed of the crawl's
/// requests by state. When this job fails too, its work item stays leased
/// until the crawl's finish, which gives it back ([`drained`]).
async fn outcome_lost(
    run: &CrawlRun,
    outcomes: &OutcomeWriter,
    policy: CrawlPolicy,
    leased: &Leased,
    cause: &str,
) -> Ran<(Again, Changed)> {
    let lost = AttemptFailure::outcome_not_written(cause);
    let (why, retryable) = (lost.why().clone(), lost.retryable);
    let masks = run.keys().secrets().mask().masks().clone();
    let kept = kept_failure(&masks, lost.code, &lost.message, lost.details);
    let unsuccessful = retried_or_failed(policy, leased.tries, kept, &why, retryable);
    let ended = outcomes
        .end_lost(
            leased.attempt_key().owned(),
            unsuccessful,
            run.identity().point_in_time(),
        )
        .await;
    let Ran {
        answer: (ended, changed),
        commits,
    } = match ended {
        Ok(ran) => ran,
        Err(error) => {
            tracing::warn!(%error, run_id = %run.identity().id(), work_item = %leased.crawl_request.id, "an attempt whose outcome was not committed was not ended: its work item stays leased until the crawl's finish");
            // No job ran: its work item stays leased, out of every read.
            let (answer, commits) = ((Again::Not, Changed::default()), outcomes.commits());
            return Ran { answer, commits };
        }
    };
    let again = match ended {
        attempt_outcome::Ended::Unsuccessful {
            ended: true,
            recorded,
            again,
        } => {
            if let Some(code) = recorded {
                record_outcome(run.identity(), &code);
            }
            again
        }
        _ => Again::Not,
    };
    let answer = (again, changed);
    Ran { answer, commits }
}

/// A request the site's preferences refused before its handler ran,
/// skipped with `reason` (ADR 0086).
fn refused(reason: SkipReason) -> Unsuccessful {
    Unsuccessful::Skipped {
        reason,
        message: None,
    }
}
