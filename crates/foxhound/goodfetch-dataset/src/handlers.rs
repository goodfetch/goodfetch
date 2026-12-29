//! Register the Datasets' operations and run-state tables with Foxhound's engine (ADR 0087).

use std::pin::Pin;
use std::sync::Arc;

use goodfetch_engine::{Contribution, RunOfCall};
use goodfetch_protocol::foxhound::export::ExportId;
use goodfetch_protocol::run::RunId;

use crate::rejections::RequestUrl;
use crate::run_tables::TABLES;
use crate::{erase, export, page, reader, rejected_records};

/// Resolves the owning [`RunId`] from an [`ExportId`] string for Run-scoped
/// Export streaming operations (`export.stream`, `export.save_as`,
/// `static_export.save_as`; ADR 0055).
#[derive(Clone, Copy, Debug, Default)]
pub struct ExportRunOfCall;

impl RunOfCall for ExportRunOfCall {
    fn page_run<'a>(
        &'a self,
        _page_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
        Box::pin(std::future::ready(None))
    }

    fn session_run(&self, _session_id: &str) -> Option<RunId> {
        None
    }

    fn export_run(&self, export_id: &str) -> Option<RunId> {
        ExportId(export_id.to_owned())
            .split()
            .map(|(run_id, _, _)| run_id)
    }
}

/// What Datasets add to the engine: [`TABLES`], `run.records`,
/// `run.rejected_records`, which reads each entry's URL through
/// `request_url`, the crawl's reader of its work items, `run.export`
/// with `export.save_as` and `export.stream`, and `dataset.erase`.
pub fn contribution(request_url: RequestUrl) -> Contribution {
    export::handlers().into_iter().fold(
        Contribution::new("goodfetch-dataset")
            .with_run_state_tables(TABLES)
            .with_run_of_call(Arc::new(ExportRunOfCall))
            .with_handler(reader::handler())
            .with_http_records_operation(&goodfetch_protocol::foxhound::dataset::RUN_RECORDS)
            .with_handler(page::handler())
            .with_handler(erase::handler())
            .with_handler(erase::run_handler())
            .with_handler(rejected_records::handler(request_url)),
        Contribution::with_handler,
    )
}
