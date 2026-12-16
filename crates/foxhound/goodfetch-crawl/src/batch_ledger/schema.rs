//! SQLite tables for indexed batch execution and delivery-cursor continuity
//! (`goodfetch-crawl-batch`, ADR 0103, spec #4753, #4819, #4820).

use goodfetch_engine::run_state::RunStateTables;

/// Run-state tables owned by indexed batch execution:
/// - `batch_meta`: singleton row marking a Run as a batch and recording its
///   authorized owner principal and detached flag (non-batch crawls leave this
///   table empty and skip all batch ledger writes at zero cost).
/// - `batch_positions`: immutable zero-based [`InputPosition`] rows with
///   Frontier admission correlation (never reused on retry).
/// - `batch_deliveries`: append-only delivery-order continuity log with a
///   cumulative SHA-256 `chain_digest` (excluding `run_epoch` so clean writer
///   epoch migration preserves cursors while Checkpoint rollback invalidates
///   replaced history; never embeds deleted Record payloads or per-reader acks).
pub(crate) const TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-crawl-batch",
    statements: &[
        "CREATE TABLE IF NOT EXISTS batch_meta (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            owner_principal TEXT NOT NULL,
            owner_account_id TEXT,
            detached INTEGER NOT NULL DEFAULT 0,
            default_label TEXT NOT NULL DEFAULT 'page'
        )",
        "CREATE TABLE IF NOT EXISTS batch_positions (
            position INTEGER PRIMARY KEY,
            input_url TEXT NOT NULL,
            correlation_json TEXT NOT NULL,
            crawl_request_id TEXT,
            duplicate_of_request_id TEXT,
            duplicate_proof_identity TEXT,
            refusal_reason TEXT,
            invalid_reason TEXT,
            latest_delivery_seq INTEGER
        )",
        "CREATE INDEX IF NOT EXISTS idx_batch_positions_crawl_request
            ON batch_positions (crawl_request_id)
            WHERE crawl_request_id IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_batch_positions_duplicate_of
            ON batch_positions (duplicate_of_request_id)
            WHERE duplicate_of_request_id IS NOT NULL",
        "CREATE TABLE IF NOT EXISTS batch_deliveries (
            delivery_seq INTEGER PRIMARY KEY,
            position INTEGER NOT NULL,
            crawl_request_id TEXT,
            outcome_position INTEGER,
            kind TEXT NOT NULL,
            attempt_superseded INTEGER NOT NULL DEFAULT 0,
            correlation_json TEXT NOT NULL,
            record_refs_json TEXT NOT NULL,
            chain_digest BLOB NOT NULL
        )",
        "CREATE INDEX IF NOT EXISTS idx_batch_deliveries_position
            ON batch_deliveries (position, delivery_seq DESC)",
    ],
};
