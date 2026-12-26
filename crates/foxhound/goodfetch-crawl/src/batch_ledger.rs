//! Pure SQLite batch ledger, caller authorization, and SHA-256 continuity
//! cursor verification (ADR 0103, spec #4753, #4819, #4820).
//!
//! Kept independent of `run_state` and `serving` so `attempt_outcome`,
//! `run_state`, `delivery`, and the `batch` RPC handlers share an acyclic
//! dependency graph (ADR 0126).

mod auth;
mod cursor;
mod ledger;
mod schema;

pub(crate) use auth::{CallerAuthority, authorize_batch, batch_not_found};
pub(crate) use cursor::{CursorRejection, encode_cursor, verify_cursor, verify_snapshot_pin};
pub(crate) use ledger::{
    BatchAdmitResult, BatchMeta, StoredDeliveryRow, admit_inputs, count_positions, init_meta,
    is_batch_run, positions_for_work_items, read_deliveries_after, read_existing_batch, read_meta,
    read_snapshot_entries, read_snapshot_head, record_missing_outcomes, record_work_item_outcome,
    snapshot_is_complete, work_item_ids_for_positions,
};
pub(crate) use schema::TABLES;
