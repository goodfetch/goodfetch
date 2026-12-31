//! `run.retry_failed` (ADRs 0102 and 0118; spec #581's `readmit_failed`):
//! re-admits, in the same Run and its Datasets, every work item whose
//! latest outcome is `failed`, and with `blocked` also `blocked`, the same
//! predicate `run.failed_requests` lists by. Each keeps its ID, Label,
//! Payload and depth, its attempts counting on from a fresh
//! `crawl.retry.max`, and the call answers how many. A crawl this engine
//! runs takes them at once, through its Run state, which its delivery
//! loop owns and the call asks (ADR 0142), while its intake is open, and
//! none of them when one names a Label the crawl no longer declares, which
//! a resume may drop (`label_unknown`, ADRs 0093 and 0102); once
//! the crawl closed it to end its Run, or ended, the
//! call waits for that end and re-admits as for an ended Run, so a
//! re-admission is never answered and then left pending (#1005).
//! On an ended Run with something to retry, none of which names a Label
//! its run file does not record (`label_unknown`, #2825), the engine
//! reopens it under the
//! Run's event `RetryFailed`, as a resume takes its writer role, the
//! re-admission commits under that writer, and the crawl's driver starts
//! again with the calling Connection as its server; with nothing to retry
//! the Run stays as it is and the answer is 0. A Run whose run file
//! records Hooks in code is reopened only after a start under its ID
//! declared them again, else the call is refused with `hook_undeclared`
//! before it reopens (ADR 0104's note of #2912).

use std::future::Future;
use std::sync::Arc;

use goodfetch_engine::ResumePurpose;
use goodfetch_engine::run::{
    ReopenOptions, Reopened, prepare_resume, prepare_resumed_driver, run_error, through_owner,
};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::runs::{Resumed, RunError, RunParts};
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_frontier::payload::PayloadRules;
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::foxhound::outcomes::{
    RUN_RETRY_FAILED, RetriedFailed, RunRetryFailedParams,
};
use goodfetch_protocol::run::{
    Lifecycle, RUN_INTERRUPTED, RUN_STATE_UNAVAILABLE, RunDetails, RunId, RunKind, StopReason,
};
use goodfetch_protocol::settings::{ProjectSettings, RunOrigin};
use rusqlite::Connection;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::redeclare::{BoundDelivery, PendingDelivery, Redeclared};
use crate::run_state::{Asking, StateError};
use crate::serving::{Crawls, LiveCrawl};
use crate::work_items::{self, Changed};

type ResumedCrawlSpawner =
    Arc<dyn Fn(RunParts, CallContext, RunSettings, Option<BoundDelivery>) + Send + Sync>;

/// Narrow runtime handle passed from `start` into `retry` and `batch` so both
/// reopen and spawn resumed crawls without importing `crate::start` (ADR 0126).
#[derive(Clone)]
pub(crate) struct RetryRuntime {
    crawls: Crawls,
    redeclared: Redeclared,
    spawn_resumed_crawl: ResumedCrawlSpawner,
}

impl RetryRuntime {
    pub(crate) fn new(
        crawls: Crawls,
        redeclared: Redeclared,
        spawn_resumed_crawl: ResumedCrawlSpawner,
    ) -> Self {
        Self {
            crawls,
            redeclared,
            spawn_resumed_crawl,
        }
    }

    pub(crate) fn crawls(&self) -> &Crawls {
        &self.crawls
    }

    pub(crate) fn redeclared(&self) -> &Redeclared {
        &self.redeclared
    }

    pub(crate) fn spawn_resumed_crawl(
        &self,
        run: RunParts,
        context: CallContext,
        settings: RunSettings,
        bound: Option<BoundDelivery>,
    ) {
        (self.spawn_resumed_crawl)(run, context, settings, bound);
    }
}

/// Common routing and ownership context shared by `run.retry_failed` and
/// `batch.retry`.
pub(crate) struct RetryContext<'a> {
    pub(crate) operation: &'static Operation,
    pub(crate) run_id: RunId,
    pub(crate) context: CallContext,
    pub(crate) runtime: &'a RetryRuntime,
}

/// Operation-specific hooks executed by [`retry_or_reopen`].
pub(crate) struct RetrySteps<Live, Authorize, PlanCheck, Readmit, Empty> {
    pub(crate) ask_live: Live,
    pub(crate) authorize_ended: Authorize,
    pub(crate) check_ended: PlanCheck,
    pub(crate) readmit_reopened: Readmit,
    pub(crate) empty: Empty,
}

/// The handler of `run.retry_failed` on `runtime`.
pub(crate) fn handler(runtime: RetryRuntime) -> Handler {
    Handler::new(&RUN_RETRY_FAILED, move |params, context| {
        retry_failed(params, context, runtime.clone())
    })
}

/// Shared orchestration for `run.retry_failed` and `batch.retry`: asks a live
/// crawl first (waiting for its end if its intake closed), forwards to a
/// remote Run owner via `through_owner`, authorizes and checks for an
/// interrupted Run (`Lifecycle::Running` with no live writer ->
/// `run_interrupted`, spec #4752/#4846), checks ended-run eligibility, and
/// reopens with readmission when eligible items exist.
pub(crate) async fn retry_or_reopen<
    P,
    R,
    Plan,
    Live,
    LiveFut,
    Authorize,
    PlanCheck,
    Readmit,
    ReadmitFut,
    Empty,
>(
    target: RetryContext<'_>,
    params: P,
    reopen_config: impl FnOnce(P) -> (Map<String, Value>, Option<ProjectSettings>),
    steps: RetrySteps<Live, Authorize, PlanCheck, Readmit, Empty>,
) -> Result<R, CallError>
where
    P: Serialize,
    R: DeserializeOwned,
    Plan: Send + 'static,
    Live: FnOnce(Asking) -> LiveFut,
    LiveFut: Future<Output = Result<Option<Result<R, CallError>>, StateError>>,
    Authorize: FnOnce(&Connection) -> rusqlite::Result<Result<(), CallError>> + Send + 'static,
    PlanCheck:
        FnOnce(&Connection) -> rusqlite::Result<Result<Option<Plan>, CallError>> + Send + 'static,
    Readmit: FnOnce(RunIdentity, RunState, Plan) -> ReadmitFut,
    ReadmitFut: Future<Output = Result<R, CallError>>,
    Empty: FnOnce() -> R,
{
    if let Some(LiveCrawl { run, asking, .. }) = target.runtime.crawls().live(&target.run_id).await
    {
        match (steps.ask_live)(asking).await {
            Ok(Some(result)) => return result,
            // Its intake closed, or it ended since.
            Ok(None) | Err(StateError::Closed) => {}
            Err(error) => return Err(unwritten(run.identity(), &error)),
        }
        // The crawl is ending its Run: once it ended, its failures are
        // re-admitted as an ended Run's are.
        if let Err(error) = target.context.runs().ended(target.run_id.clone()).await {
            tracing::debug!(
                %error,
                run_id = %target.run_id,
                "the ending crawl's report could not be read"
            );
        }
    }
    if let Some(answer) =
        through_owner(&target.context, target.operation, &target.run_id, &params).await?
    {
        return Ok(answer);
    }
    let failed = |error: RunError| run_error(error, &target.context);
    let run_id_for_check = target.run_id.clone();
    let authorize_ended = steps.authorize_ended;
    let check_ended = steps.check_ended;
    let plan = target
        .context
        .runs()
        .reader(target.run_id.clone())
        .await
        .map_err(failed)?
        .read(move |connection| {
            if let Err(err) = authorize_ended(connection)? {
                return Ok(Err(err));
            }
            // Check interruption before returning a zero count (spec #4752, #4846):
            // a Run whose state still says `running` with no live owner must be
            // resumed before any retry check can claim 0 failures.
            if matches!(
                goodfetch_engine::run_state::run_row::lifecycle(connection),
                Ok(Lifecycle::Running)
            ) {
                return Ok(Err(interrupted(&run_id_for_check)));
            }
            check_ended(connection)
        })
        .await
        .map_err(failed)??;
    let Some(plan) = plan else {
        return Ok((steps.empty)());
    };
    let (settings, project) = reopen_config(params);
    Ok(reopen_with_readmit(
        target.run_id,
        settings,
        project,
        target.context,
        target.runtime,
        |identity, state| (steps.readmit_reopened)(identity, state, plan),
    )
    .await?
    .unwrap_or_else(steps.empty))
}

async fn retry_failed(
    params: RunRetryFailedParams,
    context: CallContext,
    runtime: RetryRuntime,
) -> Result<RetriedFailed, CallError> {
    let run_id = params.run_id.clone();
    let blocked = params.blocked;
    retry_or_reopen(
        RetryContext {
            operation: &RUN_RETRY_FAILED,
            run_id,
            context,
            runtime: &runtime,
        },
        params,
        |p| (p.settings, p.project),
        RetrySteps {
            ask_live: move |asking: Asking| async move {
                asking
                    .readmit(blocked)
                    .await
                    .map(|opt| opt.map(|res| res.map(|readmitted| RetriedFailed { readmitted })))
            },
            authorize_ended: |_: &Connection| Ok(Ok(())),
            check_ended: move |connection: &Connection| {
                Ok(readmittable(connection, blocked)?.map(|waiting| (waiting > 0).then_some(())))
            },
            readmit_reopened: move |identity, state, ()| async move {
                Ok(RetriedFailed {
                    readmitted: readmit(&identity, &state, blocked).await?,
                })
            },
            empty: || RetriedFailed { readmitted: 0 },
        },
    )
    .await
}

/// How many work items of the ended Run `connection` reads a retry with
/// `blocked` would re-admit, or `label_unknown` when one names a Label its
/// run file does not record, as its latest start declared them (#2825):
/// the Run is not reopened then (ADR 0093).
fn readmittable(
    connection: &Connection,
    blocked: bool,
) -> rusqlite::Result<Result<u64, CallError>> {
    let waiting = work_items::readmittable(connection, blocked)?;
    if waiting == 0 {
        return Ok(Ok(0));
    }
    let retried = work_items::readmitted_labels(connection, blocked)?;
    Ok(PayloadRules::read(connection)?
        .readmits(&retried)
        .map(|()| waiting))
}

/// Reopens an ended Run for retry, runs `readmit_fn` against its `RunState`
/// before launching the resumed driver, and returns `None` if the Run remained
/// ended.
async fn reopen_with_readmit<T, F, Fut>(
    run_id: RunId,
    settings: Map<String, Value>,
    project: Option<ProjectSettings>,
    context: CallContext,
    runtime: &RetryRuntime,
    readmit_fn: F,
) -> Result<Option<T>, CallError>
where
    F: FnOnce(RunIdentity, RunState) -> Fut,
    Fut: Future<Output = Result<T, CallError>>,
{
    let redeclared = runtime.redeclared();
    let reopen_own_sinks = crate::redeclare::run_own_sinks(&settings);
    let checked = prepare_resume(
        &context,
        &run_id,
        &settings,
        project,
        None,
        RunOrigin::Settings,
    )
    .await?;
    // Atomically claim any declarations kept by a prior `crawl.start` so at
    // most one concurrent reopen can authorize them (#3542). Until delivery,
    // `claim` restores its declarations on drop if reopening fails.
    let claim = redeclared.claim(&run_id);
    if let Some(labels) = claim.as_ref().and_then(crate::redeclare::Claim::labels) {
        crate::servable::check_reopen_settings(checked.resolved(), labels, Some(&context))?;
    }
    let Reopened { resumed, settings } = checked
        .reopen(
            &context,
            ReopenOptions {
                retry_failed: true,
                redeclared: goodfetch_engine::runs::ReopenRedeclared::all(claim.is_some()),
                ..ReopenOptions::default()
            },
        )
        .await?;
    match resumed {
        Resumed::New { run, kind, .. } => {
            let identity = &run.identity;
            let driver = prepare_resumed_driver(
                &context,
                identity.id(),
                kind,
                settings.resolved(),
                ResumePurpose::Standalone,
            )
            .await?;
            let result = match readmit_fn(identity.clone(), run.state.clone()).await {
                Ok(result) => result,
                Err(error) => {
                    if let Err(stop_error) = context
                        .runs()
                        .stop(identity.id().clone(), StopReason::Pause, None)
                        .await
                    {
                        tracing::error!(
                            run_id = %identity.id(),
                            error = %stop_error,
                            "could not stop a Run after retry_failed readmission failed"
                        );
                    }
                    return Err(error);
                }
            };
            if let Some(driver) = driver {
                let pending = match claim {
                    Some(claim) => claim.deliver(reopen_own_sinks),
                    None if !reopen_own_sinks.is_empty() => {
                        Some(redeclared.stage_own_sinks(identity.id(), reopen_own_sinks))
                    }
                    None => None,
                };
                if kind == RunKind::Crawl {
                    let bound = pending.and_then(PendingDelivery::bind);
                    runtime.spawn_resumed_crawl(*run.clone(), context.clone(), settings, bound);
                } else {
                    if let Some(pending) = pending {
                        pending.cancel();
                    }
                    identity.spawn(driver(*run.clone(), context.clone(), settings));
                }
            } else if let Some(claim) = claim {
                claim.restore();
            }
            Ok(Some(result))
        }
        Resumed::Live { .. }
        | Resumed::Unchanged {
            lifecycle: Lifecycle::Running,
            ..
        } => {
            if let Some(claim) = claim {
                claim.restore();
            }
            Err(interrupted(&run_id))
        }
        // Never, as the Run's table reopens every ended Run: nothing to
        // retry in a Run that stays as it is.
        Resumed::Unchanged { .. } => {
            if let Some(claim) = claim {
                claim.restore();
            }
            Ok(None)
        }
    }
}

/// Re-admits the failures of `run`, reopened and not driven yet, and with
/// `blocked` its blocked requests, in one write of its state through
/// `state`, and answers how many: no loop owns its Run state before its
/// driver starts, which then builds it from the run file.
async fn readmit(run: &RunIdentity, state: &RunState, blocked: bool) -> Result<u64, CallError> {
    let readmitted = state
        .write_one_off(move |connection| {
            // Its Run state, built after this write, counts its requests
            // on from what the run file then holds.
            work_items::readmit(connection, blocked, &mut Changed::default())
        })
        .await
        .map_err(|error| unwritten(run, &error))?;
    Ok(u64::try_from(readmitted.len()).unwrap_or(u64::MAX))
}

/// `run_state_unavailable` for a re-admission `run`'s state did not take.
pub(crate) fn unwritten(run: &RunIdentity, error: &dyn std::fmt::Display) -> CallError {
    CallError::new(
        &RUN_STATE_UNAVAILABLE,
        format!(
            "The state of the Run `{}` could not take the re-admission: {error}",
            run.id()
        ),
        &RunDetails {
            run_id: run.id().clone(),
            path: Some(run.folder().display().to_string()),
        },
    )
}

/// `run_interrupted` for a Run whose state says `running` with no writer
/// in this engine: a resume takes its writer role first.
fn interrupted(run_id: &RunId) -> CallError {
    CallError::new(
        &RUN_INTERRUPTED,
        format!(
            "The Run `{run_id}` has no live writer and has not ended, so nothing re-admits its failures: resume it with its Run ID, then retry them."
        ),
        &RunDetails {
            run_id: run_id.clone(),
            path: None,
        },
    )
}
