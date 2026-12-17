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

use goodfetch_engine::run::{
    checkpoint_interval, prepare_resumed_driver, run_error, run_layer, settings_error,
    through_owner, verify_strict_replay_resume,
};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::runs::{Resume, Resumed, RunError};
use goodfetch_engine::settings::Opening;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_frontier::payload::PayloadRules;
use goodfetch_protocol::foxhound::outcomes::{
    RUN_RETRY_FAILED, RetriedFailed, RunRetryFailedParams,
};
use goodfetch_protocol::run::{
    Lifecycle, RUN_INTERRUPTED, RUN_STATE_UNAVAILABLE, RunDetails, RunId,
};
use goodfetch_protocol::settings::{RunOrigin, TIMEOUT_RUN};
use rusqlite::Connection;

use crate::redeclare::Redeclared;
use crate::run_state::StateError;
use crate::serving::{Crawls, LiveCrawl};
use crate::work_items::{self, Changed};

/// The handler of `run.retry_failed` on the crawls of `crawls`, the
/// declarations a start kept in `redeclared`.
pub(crate) fn handler(crawls: Crawls, redeclared: Redeclared) -> Handler {
    Handler::new(&RUN_RETRY_FAILED, move |params, context| {
        retry_failed(params, context, crawls.clone(), redeclared.clone())
    })
}

async fn retry_failed(
    params: RunRetryFailedParams,
    context: CallContext,
    crawls: Crawls,
    redeclared: Redeclared,
) -> Result<RetriedFailed, CallError> {
    if let Some(LiveCrawl { run, asking, .. }) = crawls.live(&params.run_id).await {
        match asking.readmit(params.blocked).await {
            Ok(Some(readmitted)) => {
                return readmitted.map(|readmitted| RetriedFailed { readmitted });
            }
            // Its intake closed, or it ended since.
            Ok(None) | Err(StateError::Closed) => {}
            Err(error) => return Err(unwritten(run.identity(), &error)),
        }
        // The crawl is ending its Run: once it ended, its failures are
        // re-admitted as an ended Run's are.
        if let Err(error) = context.runs().ended(params.run_id.clone()).await {
            tracing::debug!(%error, run_id = %params.run_id, "the ending crawl's report could not be read");
        }
    }
    if let Some(answer) =
        through_owner(&context, &RUN_RETRY_FAILED, &params.run_id, &params).await?
    {
        return Ok(answer);
    }
    let failed = |error: RunError| run_error(error, &context);
    let blocked = params.blocked;
    let run_id_for_check = params.run_id.clone();
    let waiting = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?
        .read(move |connection| {
            // Check interruption before returning a zero count (spec #4752, #4846):
            // a Run whose state still says `running` with no live owner must be
            // resumed before any retry check can claim 0 failures.
            if matches!(
                goodfetch_engine::run_state::run_row::lifecycle(connection),
                Ok(Lifecycle::Running)
            ) {
                return Ok(Err(interrupted(&run_id_for_check)));
            }
            readmittable(connection, blocked)
        })
        .await
        .map_err(failed)??;
    if waiting == 0 {
        return Ok(RetriedFailed { readmitted: 0 });
    }
    reopened(params, context, &redeclared).await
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

/// Reopens the ended crawl `params` names under the Run's event
/// `RetryFailed`, re-admits its failures and starts its driver again, with
/// the calling Connection as its server; its Hooks in code are checked as
/// Reopens an ended Run for retry, runs `readmit` against its `RunState` before
/// launching the resumed driver, and returns `None` if the Run remained ended.
pub(crate) async fn reopen_with_readmit<T, F, Fut>(
    run_id: RunId,
    settings: serde_json::Map<String, serde_json::Value>,
    project: Option<goodfetch_protocol::settings::ProjectSettings>,
    context: CallContext,
    redeclared: &Redeclared,
    readmit_fn: F,
) -> Result<Option<T>, CallError>
where
    F: FnOnce(RunIdentity, RunState) -> Fut,
    Fut: std::future::Future<Output = Result<T, CallError>>,
{
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: None,
            project,
            recipe: None,
            settings: run_layer(&settings, &context)?,
            origin: Some(RunOrigin::Settings),
            registered: context.registered_settings().clone(),
            acting_for_model: context.surface().acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, &context))?;
    let recorded_recording = context.runs().recorded_recording(&run_id, None).await;
    let preverified_recording = match recorded_recording.as_ref() {
        Some(recording_val) => {
            verify_strict_replay_resume(&run_id, recording_val, settings.resolved(), None, &context)
                .await?
        }
        None => None,
    };
    // Atomically claim any declarations kept by a prior `crawl.start` so at
    // most one concurrent reopen can authorize them (#3542). If reopening
    // fails before a driver starts, restore the claim for a subsequent retry.
    let claim = redeclared.claim(&run_id);
    if let Some(labels) = claim.as_ref().and_then(crate::redeclare::Claim::labels)
        && let Err(error) =
            crate::servable::check_reopen_settings(settings.resolved(), labels, Some(&context))
    {
        if let Some(claim) = claim {
            claim.restore();
        }
        return Err(error);
    }
    let resumed = match context
        .runs()
        .resume(Resume {
            run_id: run_id.clone(),
            checkpoint: None,
            checkpoint_interval: checkpoint_interval(settings.resolved()),
            timeout: settings.resolved().get(&TIMEOUT_RUN),
            settings: Some(settings.clone()),
            retry_failed: true,
            redeclared: goodfetch_engine::runs::ReopenRedeclared::all(claim.is_some()),
            detached: false,
            accept_plugin_change: Vec::new(),
            accepted_by: None,
        })
        .await
    {
        Ok(resumed) => resumed,
        Err(error) => {
            if let Some(claim) = claim {
                claim.restore();
            }
            return Err(run_error(error, &context));
        }
    };
    match resumed {
        Resumed::New { run, kind, .. } => {
            if let Some(replayed) = preverified_recording {
                context
                    .engine()
                    .recordings()
                    .attach(run.identity.id().clone(), replayed);
            }
            let identity = &run.identity;
            // Until delivery the claim restores its declarations on drop.
            let driver =
                prepare_resumed_driver(&context, identity.id(), kind, settings.resolved()).await?;
            let result = readmit_fn(identity.clone(), run.state.clone()).await;
            if let Some(driver) = driver {
                if let Some(claim) = claim {
                    claim.deliver();
                }
                identity.spawn(driver(*run.clone(), context.clone(), settings));
            } else if let Some(claim) = claim {
                claim.restore();
            }
            result.map(Some)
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

/// declared again when `redeclared` holds a start's declarations, read
/// last, just before the reopen.
async fn reopened(
    params: RunRetryFailedParams,
    context: CallContext,
    redeclared: &Redeclared,
) -> Result<RetriedFailed, CallError> {
    let RunRetryFailedParams {
        run_id,
        blocked,
        settings,
        project,
    } = params;
    let readmitted = reopen_with_readmit(
        run_id,
        settings,
        project,
        context,
        redeclared,
        |identity, state| async move { readmit(&identity, &state, blocked).await },
    )
    .await?
    .unwrap_or(0);
    Ok(RetriedFailed { readmitted })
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
