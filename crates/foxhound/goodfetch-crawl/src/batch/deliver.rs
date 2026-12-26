//! `batch.deliver` handler (spec #4753, #4819, #4820): reads committed batch
//! deliveries in strict ascending `delivery_seq` order with count and byte
//! caps, per-read caller reauthorization, SHA-256 continuity-cursor
//! verification, and non-blocking `wait` via `RunReader`.

use goodfetch_engine::run::{run_error, through_owner};
use goodfetch_engine::runs::RunError;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_protocol::foxhound::batch::{
    BATCH_DELIVER, BatchDeliverParams, BatchDeliveriesPage, BatchDeliveryItem,
};

use super::{PageCaps, cursor_invalid_error};
use crate::batch_ledger::{
    CallerAuthority, StoredDeliveryRow, authorize_batch, encode_cursor, read_deliveries_after,
    read_meta, verify_cursor,
};

/// Returns the RPC handler for `batch.deliver`.
pub(crate) fn handler() -> Handler {
    Handler::new(&BATCH_DELIVER, deliver)
}

async fn deliver(
    params: BatchDeliverParams,
    context: CallContext,
) -> Result<BatchDeliveriesPage, CallError> {
    let caps = PageCaps::new(params.limit, params.max_bytes)?;
    if let Some(answer) = through_owner(&context, &BATCH_DELIVER, &params.run_id, &params).await? {
        return Ok(answer);
    }

    let caller = CallerAuthority::from_context(&context);
    let failed = |error: RunError| run_error(error, &context);
    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;

    // Reauthorize caller BEFORE inspecting or reporting cursor validity.
    let run_id_check = params.run_id.clone();
    let caller_check = caller.clone();
    let after_cursor = params.after.clone();
    let after_seq: u64 = reader
        .read(move |connection| {
            let meta = read_meta(connection)?;
            if let Err(err) = authorize_batch(&run_id_check, meta.as_ref(), &caller_check) {
                return Ok(Err(err));
            }
            let Some(cursor) = after_cursor.as_ref() else {
                return Ok(Ok(0));
            };
            match verify_cursor(connection, &run_id_check, cursor)? {
                Ok(seq) => Ok(Ok(seq)),
                Err(rejection) => Ok(Err(cursor_invalid_error(&run_id_check, rejection))),
            }
        })
        .await
        .map_err(failed)??;

    let fetch_limit = caps.fetch_limit();
    let mut last_cursor = params.after;
    loop {
        context.check_authority()?;
        let live = reader.probe_live().await.map_err(failed)?;
        let run_id_page = params.run_id.clone();
        let caller_page = caller.clone();
        let rows: Vec<StoredDeliveryRow> = reader
            .read(move |connection| {
                let transaction = connection.unchecked_transaction()?;
                let meta = read_meta(&transaction)?;
                if let Err(err) = authorize_batch(&run_id_page, meta.as_ref(), &caller_page) {
                    transaction.finish()?;
                    return Ok(Err(err));
                }
                let rows = read_deliveries_after(&transaction, after_seq, fetch_limit)?;
                transaction.finish()?;
                Ok(Ok(rows))
            })
            .await
            .map_err(failed)??;

        let (items, has_more) = caps.pack(rows.into_iter().map(|row| BatchDeliveryItem {
            delivery_seq: row.delivery_seq,
            cursor: encode_cursor(&params.run_id, row.delivery_seq, &row.chain_digest),
            position: row.position,
            input_url: row.input_url,
            kind: row.kind,
            correlation: row.correlation,
            attempt_superseded: row.attempt_superseded,
            outcome: row.outcome,
            record_refs: row.record_refs,
        }));
        if let Some(last) = items.last() {
            last_cursor = Some(last.cursor.clone());
        }
        if !items.is_empty() || !live || !params.wait {
            return Ok(BatchDeliveriesPage {
                run_id: params.run_id,
                items,
                next: last_cursor,
                ended: !live && !has_more,
            });
        }
        reader.changed().await;
    }
}
