//! Foxhound's SQL tab (ADRs 0031 and 0057; spec #593): `dataset.query`,
//! one read-only SQL statement over the runs a person selects, at most
//! 100. Each run's tables are DuckDB table functions reading its run file
//! read-only through `rusqlite` (`tables`); the connection has external
//! access, extension autoloading and installing off and its configuration
//! locked as it opens, and runs only one `SELECT` or `WITH` under the
//! memory and row limits (`sandbox`); the query runs under
//! `timeout.dataset_query`, past which it is interrupted; and DuckDB's
//! failures are translated in one place (`errors`, ADR 0127). The full-text
//! search of a run's Records, `dataset.search`, and of the Records of the
//! runs a person selects, `record.search`, read the FTS5 index each Record's
//! commit fills; the latter runs on DuckDB under the same limits
//! (`search`). Its own
//! crate under `crates/foxhound/`: Collie must not link DuckDB, which is
//! heavy and rarely changes (STYLE.md, reasons 2 and 3).

mod errors;
mod handlers;
mod sandbox;
mod search;
mod sync;
mod tables;

pub use errors::Failure;
pub use handlers::contribution;
pub use sandbox::{Answer, Limits, Sandbox, Stop};
pub use search::Matching;
pub use tables::OpenRun;
