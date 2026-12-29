//! A Foxhound crawl's Datasets and their Records (ADRs 0082, 0087 and
//! 0103): the Datasets a crawl declares at its start, each with its JSON
//! Schema and its key, refused with `dataset_duplicate` or
//! `dataset_key_invalid` before the Run begins and kept in its run file;
//! the check a pushed Record passes before it is staged with its attempt
//! (`dataset_unknown`, `record_invalid`), which only a [`Checked`] value
//! proves; and each Dataset's numbering of the Records an attempt commits,
//! from 1, in commit order, with no gaps; `run.records`, the cursor that
//! reads them back, live, without slowing the crawl; and each Dataset's
//! rejection table, which a Record the check refused at push enters with
//! its attempt, and `run.rejected_records`, its reader. The crawl's
//! delivery (area 3) stages and commits; this crate says what may be
//! committed, numbers it and reads it. A resume checks the crawl's
//! declarations against those the Run began with, and a changed schema is
//! recorded for the Records committed from then on, each keeping its
//! schema's hash. Its own crate under `crates/foxhound/`, since only
//! Foxhound links it
//! (STYLE.md, reason 2).

mod declaration;
mod encoding;
mod erase;
mod export;
mod handlers;
mod open;
mod page;
mod pipeline;
mod reader;
mod records;
mod rejected_records;
mod rejections;
mod resume;
mod retention;
mod run_tables;
mod sequences;
mod sync;

pub use declaration::{Datasets, Declarations, Refused, counted_validator, required_fields};
pub use encoding::{CsvHeaderCollision, EncodingError, ExportOptions};
pub use handlers::{ExportRunOfCall, contribution};
pub use open::{open_dataset, open_run};
pub use pipeline::{PartColumns, PartEncoder, PartRecord, WriteExportError, write_export};
pub use records::{
    Checked, Committing, Query, RECORD_COLUMNS, StagedRecord, StagedRecords, StagedRecordsIter,
    acknowledge_sink, commit, dataset_record, prune_acknowledged, read, register_sink,
    warm_search_index,
};
pub use rejections::{Rejection, RequestUrl, fuzz_rejection};
pub use resume::Began;
pub use retention::{
    configured as configured_retentions, prune_expired, start_pruning as start_retention_pruning,
};
pub use run_tables::{ColumnType, RUN_FILE_TABLES, RunColumn, RunFileTable, RunTable, TABLES};
