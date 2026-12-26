//! `batch.retry` handler (spec #4753, #4819, #4820): re-admits failed (and
//! with `blocked: true`, blocked) crawl requests for the requested input
//! positions (or all batch positions when empty) without creating new
//! [`InputPosition`] rows.

use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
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
use crate::retry::{RetryContext, RetrySteps, retry_or_reopen, unwritten};
use crate::run_state::Asking;
use crate::serving::Crawls;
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
    let run_id = params.run_id.clone();
    let live_run_id = run_id.clone();
    let auth_run_id = run_id.clone();
    let reopened_run_id = run_id.clone();
    let empty_run_id = run_id.clone();
    let live_positions = params.positions.clone();
    let check_positions = params.positions.clone();
    let blocked = params.blocked;
    let live_caller = caller.clone();

    retry_or_reopen(
        RetryContext {
            operation: &BATCH_RETRY,
            run_id,
            context,
            crawls: &crawls,
            redeclared: &redeclared,
        },
        params,
        |p| (p.settings, p.project),
        RetrySteps {
            ask_live: move |asking: Asking| async move {
                asking
                    .batch_retry(live_run_id.clone(), live_positions, blocked, live_caller)
                    .await
                    .map(|opt| {
                        opt.map(|res| {
                            res.map(|(retried_requests, retried_positions)| BatchRetried {
                                run_id: live_run_id,
                                retried_requests,
                                retried_positions,
                            })
                        })
                    })
            },
            authorize_ended: move |connection: &Connection| {
                let meta = read_meta(connection)?;
                Ok(authorize_batch(&auth_run_id, meta.as_ref(), &caller))
            },
            check_ended: move |connection: &Connection| {
                Ok(
                    readmittable_batch_ids(connection, &check_positions, blocked)?
                        .map(|ids| (!ids.is_empty()).then_some(ids)),
                )
            },
            readmit_reopened: move |identity, state, target_ids| async move {
                let (retried_requests, retried_positions) =
                    readmit_batch(&identity, &state, target_ids, blocked).await?;
                Ok(BatchRetried {
                    run_id: reopened_run_id,
                    retried_requests,
                    retried_positions,
                })
            },
            empty: move || BatchRetried {
                run_id: empty_run_id,
                retried_requests: 0,
                retried_positions: Vec::new(),
            },
        },
    )
    .await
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
