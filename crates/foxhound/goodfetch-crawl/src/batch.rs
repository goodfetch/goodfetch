//! RPC handlers for indexed batch execution and delivery-cursor resume
//! (`batch.start`, `batch.append`, `batch.deliver`, `batch.snapshot`,
//! `batch.retry`; ADR 0103, spec #4753, #4819, #4820).

mod append;
mod deliver;
mod retry;
mod snapshot;
mod start;

use goodfetch_engine::{CallError, Handler};
use goodfetch_protocol::foxhound::batch::{
    BATCH_DEFAULT_MAX_BYTES, BATCH_DEFAULT_PAGE_LIMIT, BATCH_MAX_PAGE_LIMIT, CURSOR_INVALID,
    CursorInvalidDetails,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::RunId;

use crate::batch_ledger::CursorRejection;
use crate::redeclare::Redeclared;
use crate::serving::Crawls;

pub(crate) use start::{
    BatchStartInit, BatchStartResult, finish as finish_start, prepare as prepare_start,
};

/// Returns the RPC handlers for `batch.append`, `batch.deliver`,
/// `batch.snapshot`, and `batch.retry` (`batch.start` is wired in `start.rs`
/// alongside `crawl.start` and `crawl.read`).
pub(crate) fn handlers(crawls: &Crawls, redeclared: Redeclared) -> [Handler; 4] {
    [
        append::handler(crawls.clone()),
        deliver::handler(),
        snapshot::handler(),
        retry::handler(crawls.clone(), redeclared),
    ]
}

#[derive(Debug)]
struct PageCaps {
    limit: u32,
    max_bytes: u64,
}

impl PageCaps {
    fn new(limit: Option<u32>, max_bytes: Option<u64>) -> Result<Self, CallError> {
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
        Ok(Self { limit, max_bytes })
    }

    /// Fetch one extra row to detect continuation without a second query.
    fn fetch_limit(&self) -> u32 {
        self.limit.saturating_add(1)
    }

    fn pack<Item: serde::Serialize>(
        &self,
        rows: impl ExactSizeIterator<Item = Item>,
    ) -> (Vec<Item>, bool) {
        let cap = usize::try_from(self.limit).unwrap_or(usize::MAX);
        let count = rows.len();
        let mut items = Vec::with_capacity(count.min(cap));
        let mut used_bytes: u64 = 0;
        for item in rows.take(cap) {
            let item_bytes = serde_json::to_vec(&item)
                .map_or(0, |buf| u64::try_from(buf.len()).unwrap_or(u64::MAX));
            // An oversized first item must still advance the cursor.
            used_bytes = used_bytes.saturating_add(item_bytes);
            if !items.is_empty() && used_bytes > self.max_bytes {
                return (items, true);
            }
            items.push(item);
        }
        (items, count > cap)
    }
}

fn cursor_invalid_error(run_id: &RunId, rejection: CursorRejection) -> CallError {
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

#[cfg(test)]
mod tests;
