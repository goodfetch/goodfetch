//! `batch.retry` handler (spec #4753, #4819, #4820): re-admits failed (and
//! with `blocked: true`, blocked) crawl requests for the requested input
//! positions (or all batch positions when empty) without creating new
//! [`InputPosition`] rows.

use goodfetch_engine::run::{
    checkpoint_interval, prepare_resumed_driver, run_error, run_layer, settings_error,
    through_owner,
};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::runs::{Resume, Resumed, RunError};
use goodfetch_engine::settings::Opening;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_frontier::payload::PayloadRules;
use goodfetch_protocol::foxhound::batch::{
    BATCH_RETRY, BatchRetried, BatchRetryParams, InputPosition,
};
use goodfetch_protocol::run::{
    Lifecycle, RUN_INTERRUPTED, RUN_STATE_UNAVAILABLE, RunDetails, RunId,
};
use goodfetch_protocol::settings::{RunOrigin, TIMEOUT_RUN};
use rusqlite::Connection;

use super::auth::{CallerAuthority, authorize_batch};
use super::ledger::{positions_for_work_items, read_meta, work_item_ids_for_positions};
use crate::redeclare::Redeclared;
use crate::run_state::StateError;
use crate::serving::{Crawls, LiveCrawl};
use crate::work_items::{self, Changed};

/// Returns the RPC handler for `batch.retry`.
pub(crate) fn handler(crawls: Crawls, redeclared: Redeclared) -> Handler {
    Handler::new(&BATCH_RETRY, move |params, context| {
        retry_batch(params, context, crawls.clone(), redeclared.clone())
    })
}

async fn retry_batch(
    params: BatchRetryParams,
    context: CallContext,
    crawls: Crawls,
    redeclared: Redeclared,
) -> Result<BatchRetried, CallError> {
    let caller = CallerAuthority::from_context(&context);

    if let Some(LiveCrawl { run, asking, .. }) = crawls.live(&params.run_id).await {
        match asking
            .batch_retry(
                params.run_id.clone(),
                params.positions.clone(),
                params.blocked,
                caller.clone(),
            )
            .await
        {
            Ok(Some(result)) => {
                let (retried_requests, retried_positions) = result?;
                return Ok(BatchRetried {
                    run_id: params.run_id,
                    retried_requests,
                    retried_positions,
                });
            }
            Ok(None) | Err(StateError::Closed) => {}
            Err(error) => return Err(unwritten(run.identity(), &error)),
        }
        if let Err(error) = context.runs().ended(params.run_id.clone()).await {
            tracing::debug!(
                %error,
                run_id = %params.run_id,
                "ending batch crawl report could not be read before retry reopen"
            );
        }
    }

    if let Some(answer) = through_owner(&context, &BATCH_RETRY, &params.run_id, &params).await? {
        return Ok(answer);
    }

    let failed = |error: RunError| run_error(error, &context);
    let run_id_check = params.run_id.clone();
    let positions_check = params.positions.clone();
    let blocked = params.blocked;
    let caller_check = caller.clone();
    let target_ids: Vec<String> = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?
        .read(move |connection| {
            let meta = read_meta(connection)?;
            if let Err(err) = authorize_batch(&run_id_check, meta.as_ref(), &caller_check) {
                return Ok(Err(err));
            }
            readmittable_batch_ids(connection, &positions_check, blocked)
        })
        .await
        .map_err(failed)??;

    if target_ids.is_empty() {
        return Ok(BatchRetried {
            run_id: params.run_id,
            retried_requests: 0,
            retried_positions: Vec::new(),
        });
    }

    reopened(params, target_ids, context, &redeclared).await
}

fn readmittable_batch_ids(
    connection: &Connection,
    positions: &[InputPosition],
    blocked: bool,
) -> rusqlite::Result<Result<Vec<String>, CallError>> {
    let candidates = work_item_ids_for_positions(connection, positions)?;
    if candidates.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let eligible = work_items::filter_readmittable_ids(connection, &candidates, blocked)?;
    if eligible.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let labels = work_items::readmitted_labels_for_ids(connection, &eligible, blocked)?;
    Ok(PayloadRules::read(connection)?
        .readmits(&labels)
        .map(|()| eligible))
}

async fn reopened(
    params: BatchRetryParams,
    target_ids: Vec<String>,
    context: CallContext,
    redeclared: &Redeclared,
) -> Result<BatchRetried, CallError> {
    let BatchRetryParams {
        run_id,
        blocked,
        settings,
        project,
        ..
    } = params;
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
    let claim = redeclared.claim(&run_id);
    let resumed = match context
        .runs()
        .resume(Resume {
            run_id: run_id.clone(),
            checkpoint: None,
            checkpoint_interval: checkpoint_interval(settings.resolved()),
            timeout: settings.resolved().get(&TIMEOUT_RUN),
            settings: Some(settings.clone()),
            retry_failed: true,
            redeclared: claim.is_some(),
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
            let identity = &run.identity;
            let driver =
                prepare_resumed_driver(&context, identity.id(), kind, settings.resolved()).await?;
            let (retried_requests, retried_positions) =
                readmit_batch(identity, &run.state, target_ids, blocked).await?;
            if let Some(driver) = driver {
                if let Some(claim) = claim {
                    claim.deliver();
                }
                identity.spawn(driver(*run.clone(), context.clone(), settings));
            } else if let Some(claim) = claim {
                claim.restore();
            }
            Ok(BatchRetried {
                run_id,
                retried_requests,
                retried_positions,
            })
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
        Resumed::Unchanged { .. } => {
            if let Some(claim) = claim {
                claim.restore();
            }
            Ok(BatchRetried {
                run_id,
                retried_requests: 0,
                retried_positions: Vec::new(),
            })
        }
    }
}

async fn readmit_batch(
    run: &RunIdentity,
    state: &RunState,
    target_ids: Vec<String>,
    blocked: bool,
) -> Result<(u64, Vec<InputPosition>), CallError> {
    state
        .write_one_off(move |connection| {
            let ids =
                work_items::readmit_ids(connection, &target_ids, blocked, &mut Changed::default())?;
            let positions = positions_for_work_items(connection, &ids)?;
            Ok((u64::try_from(ids.len()).unwrap_or(u64::MAX), positions))
        })
        .await
        .map_err(|error| unwritten(run, &error))
}

fn unwritten(run: &RunIdentity, error: &dyn std::fmt::Display) -> CallError {
    CallError::new(
        &RUN_STATE_UNAVAILABLE,
        format!(
            "The state of batch Run `{}` could not take the re-admission: {error}",
            run.id()
        ),
        &RunDetails {
            run_id: run.id().clone(),
            path: Some(run.folder().display().to_string()),
        },
    )
}

fn interrupted(run_id: &RunId) -> CallError {
    CallError::new(
        &RUN_INTERRUPTED,
        format!(
            "Batch Run `{run_id}` is marked running without an active writer; resume it before retrying."
        ),
        &RunDetails {
            run_id: run_id.clone(),
            path: None,
        },
    )
}
