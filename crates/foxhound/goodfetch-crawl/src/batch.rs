//! RPC handlers for indexed batch execution and delivery-cursor resume
//! (`batch.start`, `batch.append`, `batch.deliver`, `batch.snapshot`,
//! `batch.retry`; ADR 0103, spec #4753, #4819, #4820).

mod append;
mod deliver;
mod retry;
mod snapshot;
mod start;

use goodfetch_engine::Handler;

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

#[cfg(test)]
mod tests;
