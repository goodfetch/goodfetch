//! `batch.append` handler (spec #4753, #4819, #4820): appends inputs to an
//! open live batch Run under count and byte caps, linearized through
//! `Intake::admitting` inside the `RunState` writer actor so final intake
//! closure never leaves orphaned positions.

use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_protocol::foxhound::batch::{
    BATCH_APPEND, BATCH_APPEND_MAX_BYTES, BATCH_APPEND_MAX_INPUTS, BatchAppendParams, BatchAppended,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{RUN_STATE_UNAVAILABLE, RunDetails, RunId};

use crate::batch_ledger::{CallerAuthority, batch_not_found};
use crate::run_state::StateError;
use crate::serving::{Crawls, LiveCrawl};

/// Returns the RPC handler for `batch.append`.
pub(crate) fn handler(crawls: Crawls) -> Handler {
    Handler::new(&BATCH_APPEND, move |params, context| {
        append(params, context, crawls.clone())
    })
}

async fn append(
    params: BatchAppendParams,
    context: CallContext,
    crawls: Crawls,
) -> Result<BatchAppended, CallError> {
    if params.inputs.is_empty() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`batch.append` requires at least one input.".to_owned(),
        ));
    }
    if params.inputs.len() > BATCH_APPEND_MAX_INPUTS {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "`batch.append` accepts at most {BATCH_APPEND_MAX_INPUTS} inputs per call (got {}).",
                params.inputs.len()
            ),
        ));
    }
    let payload_bytes = serde_json::to_vec(&params.inputs).map_or(0, |buf| buf.len());
    if payload_bytes > BATCH_APPEND_MAX_BYTES {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "`batch.append` payload of {payload_bytes} bytes exceeds the {BATCH_APPEND_MAX_BYTES}-byte limit."
            ),
        ));
    }

    let Some(LiveCrawl { asking, .. }) = crawls.live(&params.run_id).await else {
        return Err(batch_not_found(&params.run_id));
    };
    let caller = CallerAuthority::from_context(&context);
    let BatchAppendParams { run_id, inputs } = params;
    let admitted = asking
        .batch_append(run_id.clone(), inputs, caller)
        .await
        .map_err(|error| untaken(&run_id, &error))?
        .ok_or_else(|| batch_not_found(&run_id))??;

    Ok(BatchAppended {
        run_id,
        first_position: admitted.first_position,
        accepted_positions: u64::try_from(admitted.receipts.len()).unwrap_or(u64::MAX),
        positions: admitted.receipts,
    })
}

fn untaken(run_id: &RunId, error: &StateError) -> CallError {
    if let StateError::Closed = error {
        return batch_not_found(run_id);
    }
    CallError::new(
        &RUN_STATE_UNAVAILABLE,
        format!("The state of batch Run `{run_id}` could not append inputs: {error}"),
        &RunDetails {
            run_id: run_id.clone(),
            path: None,
        },
    )
}
