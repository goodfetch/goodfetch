//! `batch.deliver` handler (spec #4753, #4819, #4820): reads committed batch
//! deliveries in strict ascending `delivery_seq` order with count and byte
//! caps, per-read caller reauthorization, SHA-256 continuity-cursor
//! verification, and non-blocking `wait` via `RunReader`.

use goodfetch_engine::run::{run_error, through_owner};
use goodfetch_engine::runs::RunError;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_protocol::foxhound::batch::{
    BATCH_DEFAULT_MAX_BYTES, BATCH_DEFAULT_PAGE_LIMIT, BATCH_DELIVER, BATCH_MAX_PAGE_LIMIT,
    BatchDeliverParams, BatchDeliveriesPage, BatchDeliveryItem, CURSOR_INVALID,
    CursorInvalidDetails, DeliveryCursor,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::RunId;

use crate::batch_ledger::{
    CallerAuthority, CursorRejection, StoredDeliveryRow, authorize_batch, encode_cursor,
    read_deliveries_after, read_meta, verify_cursor,
};

/// Returns the RPC handler for `batch.deliver`.
pub(crate) fn handler() -> Handler {
    Handler::new(&BATCH_DELIVER, deliver)
}

pub(super) fn validate_page_caps(
    limit: Option<u32>,
    max_bytes: Option<u64>,
) -> Result<(u32, u64), CallError> {
    let limit = limit.unwrap_or(BATCH_DEFAULT_PAGE_LIMIT);
    if limit == 0 || limit > BATCH_MAX_PAGE_LIMIT {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("`limit` must be between 1 and {BATCH_MAX_PAGE_LIMIT} (got {limit})."),
        ));
    }
    let max_bytes = max_bytes.unwrap_or(BATCH_DEFAULT_MAX_BYTES);
    if max_bytes == 0 {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`max_bytes` must be at least 1.".to_owned(),
        ));
    }
    Ok((limit, max_bytes))
}

pub(super) fn cursor_invalid_error(run_id: &RunId, rejection: CursorRejection) -> CallError {
    CallError::new(
        &CURSOR_INVALID,
        format!(
            "Delivery cursor rejected for batch `{run_id}`: {}",
            rejection.reason
        ),
        &CursorInvalidDetails {
            run_id: run_id.clone(),
            reason: rejection.reason,
        },
    )
}

async fn deliver(
    params: BatchDeliverParams,
    context: CallContext,
) -> Result<BatchDeliveriesPage, CallError> {
    let (limit, max_bytes) = validate_page_caps(params.limit, params.max_bytes)?;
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

    let fetch_limit = limit.saturating_add(1);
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

        let (items, has_more) = pack_delivery_page(&params.run_id, rows, limit, max_bytes);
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

fn pack_delivery_page(
    run_id: &RunId,
    rows: Vec<StoredDeliveryRow>,
    limit: u32,
    max_bytes: u64,
) -> (Vec<BatchDeliveryItem>, bool) {
    let cap = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut items = Vec::with_capacity(rows.len().min(cap));
    let mut used_bytes: u64 = 0;
    let mut has_more = false;

    for row in rows {
        if items.len() >= cap {
            has_more = true;
            break;
        }
        let cursor: DeliveryCursor = encode_cursor(run_id, row.delivery_seq, &row.chain_digest);
        let item = BatchDeliveryItem {
            delivery_seq: row.delivery_seq,
            cursor,
            position: row.position,
            input_url: row.input_url,
            kind: row.kind,
            correlation: row.correlation,
            attempt_superseded: row.attempt_superseded,
            outcome: row.outcome,
            record_refs: row.record_refs,
        };
        let item_bytes = serialized_size(&item);
        if !items.is_empty() && used_bytes.saturating_add(item_bytes) > max_bytes {
            has_more = true;
            break;
        }
        used_bytes = used_bytes.saturating_add(item_bytes);
        items.push(item);
    }

    (items, has_more)
}

fn serialized_size<T: serde::Serialize>(value: &T) -> u64 {
    serde_json::to_vec(value).map_or(0, |buf| u64::try_from(buf.len()).unwrap_or(u64::MAX))
}
