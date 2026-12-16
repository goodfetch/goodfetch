//! `batch.snapshot` handler (spec #4753, #4819, #4820): returns a bounded
//! position-ordered view of a batch Run pinned to page 1's committed delivery
//! upper bound (`through_delivery`, `through_digest`, `total_positions`) so
//! concurrent appends and retries stay invisible across pages until a fresh
//! view is opened.

use goodfetch_engine::run::{run_error, through_owner};
use goodfetch_engine::runs::RunError;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_protocol::foxhound::batch::{
    BATCH_SNAPSHOT, BatchSnapshotEntry, BatchSnapshotPage, BatchSnapshotParams, InputPosition,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::auth::{CallerAuthority, authorize_batch};
use super::deliver::{cursor_invalid_error, validate_page_caps};
use super::ledger::{
    CursorRejection, StoredSnapshotRow, count_positions, read_meta, read_snapshot_entries,
    read_snapshot_head, snapshot_is_complete, verify_snapshot_pin,
};

/// Returns the RPC handler for `batch.snapshot`.
pub(crate) fn handler() -> Handler {
    Handler::new(&BATCH_SNAPSHOT, snapshot)
}

async fn snapshot(
    params: BatchSnapshotParams,
    context: CallContext,
) -> Result<BatchSnapshotPage, CallError> {
    let (limit, max_bytes) = validate_page_caps(params.limit, params.max_bytes)?;
    if params.through_delivery.is_none()
        && (params.through_digest.is_some()
            || params.through_positions.is_some()
            || params.after_position.is_some())
    {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`through_digest`, `through_positions`, and `after_position` require `through_delivery` from page 1.".to_owned(),
        ));
    }
    if let Some(answer) = through_owner(&context, &BATCH_SNAPSHOT, &params.run_id, &params).await? {
        return Ok(answer);
    }

    let caller = CallerAuthority::from_context(&context);
    let failed = |error: RunError| run_error(error, &context);
    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;

    let run_id = params.run_id.clone();
    let through_delivery_param = params.through_delivery;
    let through_digest_param = params.through_digest;
    let through_positions_param = params.through_positions;
    let after_position = params.after_position;
    let fetch_limit = limit.saturating_add(1);

    let (through_delivery, through_digest, total_positions, rows, complete) = reader
        .read(move |connection| {
            let transaction = connection.unchecked_transaction()?;
            let meta = read_meta(&transaction)?;
            if let Err(err) = authorize_batch(&run_id, meta.as_ref(), &caller) {
                transaction.finish()?;
                return Ok(Err(err));
            }

            let (through_delivery, through_digest, total_positions) = match through_delivery_param {
                None => read_snapshot_head(&transaction)?,
                Some(pinned_delivery) => {
                    if let Err(rejection) = verify_snapshot_pin(
                        &transaction,
                        pinned_delivery,
                        through_digest_param.as_deref(),
                    )? {
                        transaction.finish()?;
                        return Ok(Err(cursor_invalid_error(&run_id, rejection)));
                    }
                    let actual_positions = count_positions(&transaction)?;
                    let total_positions = match through_positions_param {
                        Some(pinned_positions) if pinned_positions > actual_positions => {
                            transaction.finish()?;
                            return Ok(Err(cursor_invalid_error(
                                &run_id,
                                CursorRejection {
                                    reason: format!(
                                        "pinned position count {pinned_positions} exceeds committed positions {actual_positions}"
                                    ),
                                },
                            )));
                        }
                        Some(pinned_positions) => pinned_positions,
                        None => actual_positions,
                    };
                    (pinned_delivery, through_digest_param, total_positions)
                }
            };

            let rows = read_snapshot_entries(
                &transaction,
                through_delivery,
                total_positions,
                after_position,
                fetch_limit,
            )?;
            let complete = snapshot_is_complete(&transaction, through_delivery, total_positions)?;
            transaction.finish()?;
            Ok(Ok((
                through_delivery,
                through_digest,
                total_positions,
                rows,
                complete,
            )))
        })
        .await
        .map_err(failed)??;

    let (entries, has_more) = pack_snapshot_page(rows, limit, max_bytes);
    let next_after_position: Option<InputPosition> = has_more
        .then(|| entries.last().map(|entry| entry.position))
        .flatten();

    Ok(BatchSnapshotPage {
        run_id: params.run_id,
        through_delivery,
        through_digest,
        total_positions,
        entries,
        next_after_position,
        complete,
    })
}

fn pack_snapshot_page(
    rows: Vec<StoredSnapshotRow>,
    limit: u32,
    max_bytes: u64,
) -> (Vec<BatchSnapshotEntry>, bool) {
    let cap = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut entries = Vec::with_capacity(rows.len().min(cap));
    let mut used_bytes: u64 = 0;
    let mut has_more = false;

    for row in rows {
        if entries.len() >= cap {
            has_more = true;
            break;
        }
        let entry = BatchSnapshotEntry {
            position: row.position,
            input_url: row.input_url,
            correlation: row.correlation,
            delivery_seq: row.delivery_seq,
            kind: row.kind,
            attempt_superseded: row.attempt_superseded,
            outcome: row.outcome,
            record_refs: row.record_refs,
        };
        let entry_bytes = serde_json::to_vec(&entry)
            .map_or(0, |buf| u64::try_from(buf.len()).unwrap_or(u64::MAX));
        if !entries.is_empty() && used_bytes.saturating_add(entry_bytes) > max_bytes {
            has_more = true;
            break;
        }
        used_bytes = used_bytes.saturating_add(entry_bytes);
        entries.push(entry);
    }

    (entries, has_more)
}
