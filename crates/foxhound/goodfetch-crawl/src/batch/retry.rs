//! `batch.retry` handler (spec #4753, #4819, #4820): re-admits failed (and
//! with `blocked: true`, blocked) crawl requests for the requested input
//! positions (or all batch positions when empty) without creating new
//! [`InputPosition`] rows.

use goodfetch_engine::run::{run_error, through_owner};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::runs::RunError;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_frontier::payload::PayloadRules;
use goodfetch_protocol::foxhound::batch::{
    BATCH_RETRY, BatchRetried, BatchRetryParams, InputPosition,
};
use rusqlite::Connection;

use crate::batch_ledger::{
    CallerAuthority, authorize_batch, positions_for_work_items, read_meta,
    work_item_ids_for_positions,
};
use crate::redeclare::Redeclared;
use crate::retry::{reopen_with_readmit, unwritten};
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
    let (retried_requests, retried_positions) = reopen_with_readmit(
        run_id.clone(),
        settings,
        project,
        context,
        redeclared,
        |identity, state| async move {
            readmit_batch(&identity, &state, target_ids, blocked).await
        },
    )
    .await?
    .unwrap_or_else(|| (0, Vec::new()));
    Ok(BatchRetried {
        run_id,
        retried_requests,
        retried_positions,
    })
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
