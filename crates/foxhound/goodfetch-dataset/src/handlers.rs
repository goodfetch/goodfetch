//! Register the Datasets' operations and run-state tables with Foxhound's engine (ADR 0087).

use goodfetch_engine::Contribution;

use crate::rejections::RequestUrl;
use crate::run_tables::TABLES;
use crate::{erase, export, page, reader, rejected_records};

/// What Datasets add to the engine: [`TABLES`], `run.records`,
/// `run.rejected_records`, which reads each entry's URL through
/// `request_url`, the crawl's reader of its work items, `run.export`
/// with `export.save_as` and `export.stream`, and `dataset.erase`.
pub fn contribution(request_url: RequestUrl) -> Contribution {
    export::handlers().into_iter().fold(
        Contribution::new("goodfetch-dataset")
            .with_run_state_tables(TABLES)
            .with_handler(reader::handler())
            .with_http_records_operation(&goodfetch_protocol::foxhound::dataset::RUN_RECORDS)
            .with_handler(page::handler())
            .with_handler(erase::handler())
            .with_handler(erase::run_handler())
            .with_handler(rejected_records::handler(request_url)),
        Contribution::with_handler,
    )
}
