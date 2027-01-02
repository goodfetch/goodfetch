//! A Foxhound crawl's Run (ADRs 0003, 0087, 0093 and 0102): `crawl.start`
//! begins it from its seeds, each a work item in its run state, and its
//! delivery leases each work item to the program's handler as a
//! `crawl_request.handle` request, commits the Records the handler staged
//! once while the lease holds, retries an attempt that failed or got no
//! answer under the Run's policy, and finishes the Run once every work item
//! is done; `crawl.serve` joins another Connection's handler to it, as
//! `workers=N` handler processes do. Each work item's ending commits its
//! outcome, which `run.outcomes` and `run.failed_requests` read from
//! committed state. A handler's `crawl_request.enqueue` adds a request
//! from inside its attempt through the Frontier, as
//! `crawl_request.enqueue_links` adds every link a locator matches on the
//! attempt's page, answering each element, a handler's
//! `crawl_request.push` checks and stages the Records it gives with its attempt,
//! `run.add_seed` and
//! `run.add_seeds` add seeds to the running crawl, and what the crawl adds
//! to its Run's report goes in as the Run ends. Its own crate under
//! `crates/foxhound/`, since only
//! Foxhound links it (STYLE.md, reason 2); it fills the engine's
//! interfaces: a Run's driver, the tables a contribution keeps in every
//! run file, and reads of them.

mod attempt_outcome;
mod batch;
mod batch_ledger;
mod code_free;
mod completeness;
mod crawl_run;
mod dataset_list;
mod delivery;
mod direct_read;
mod enqueue;
mod ephemeral;
mod feed_staging;
mod hooks;
mod intake;
mod invariants;
mod kept_responses;
mod labels;
mod lease;
mod map;
mod outcomes;
pub mod partition;
mod policy;
mod preflight;
mod progress;
mod push;
mod quality_compare;
mod redeclare;
mod report;
mod retry;
mod run_handler;
mod run_hook;
mod run_state;
mod runtime;
mod seeding;
mod servable;
mod serving;
mod staging;
mod start;
mod static_export;
mod sync;
mod tier_choice;
mod tier_race;
mod warc;
mod work_item_row;
mod work_items;
mod yield_check;

pub use dataset_list::read_dataset_summaries;
pub use delivery::count_hook_wire_message;
pub use feed_staging::{
    FeedRowInput, FeedRowSource, FeedStageRequest, FeedStagingTarget, default_feed_row_source,
};
pub use runtime::{CrawlRuntime, IncomingHold};
pub use start::{contribution, contribution_with};
pub use work_items::url_of;
