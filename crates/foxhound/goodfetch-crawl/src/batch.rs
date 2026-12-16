//! Indexed batch execution and delivery-cursor resume (`batch.start`,
//! `batch.append`, `batch.deliver`, `batch.snapshot`, `batch.retry`; ADR 0103,
//! spec #4753, #4819, #4820).
//!
//! Non-batch crawls leave `batch_meta` empty and gate all `F2` attempt-outcome
//! hooks behind `batch_enabled: bool` for zero SQL and zero allocation cost.

mod append;
mod auth;
mod deliver;
mod ledger;
mod retry;
mod schema;
mod snapshot;
mod start;

use goodfetch_engine::Handler;

use crate::redeclare::Redeclared;
use crate::serving::Crawls;

pub(crate) use auth::{CallerAuthority, authorize_batch};
pub(crate) use ledger::{
    BatchAdmitResult, admit_inputs, init_meta, is_batch_run, positions_for_work_items, read_meta,
    record_work_item_outcome, work_item_ids_for_positions,
};
pub(crate) use schema::TABLES;
pub(crate) use start::{BatchStartInit, finish as finish_start, prepare as prepare_start};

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
