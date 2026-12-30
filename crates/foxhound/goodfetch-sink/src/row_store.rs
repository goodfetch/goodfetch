//! Shared SQL row-store Sink driver (`RowStoreSink<D: RowStoreDialect>`,
//! ADRs 0026 and 0129): owns all shared SQL row-store orchestration once
//! beneath `goodfetch-sink`'s delivery driver so SQLite, DuckDB, PostgreSQL,
//! and MySQL/MariaDB never drift in schema preparation, keyed-mode
//! enforcement, intra-batch conflict deduplication, per-Run `replace` staging
//! isolation, swap accounting, or `finish` orchestration.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

use goodfetch_protocol::foxhound::sink::{SchemaContract, SinkSchema, WriteMode};
use sha2::{Digest as _, Sha256};

use crate::contract::{
    Batch, Delivered, Failure, Primitives, Probe, ProbeOutcome, RunCopy, SwappedRecords, Written,
};
use crate::schema::{PreparedBatch, PreparedRow, SchemaChange, SchemaCounters, TableSchema};

/// Canonical 11 system columns present unconditionally on every built-in SQL
/// row-store target and staging table, in exact canonical order (ADR 0026).
pub(crate) const CANONICAL_SYSTEM_COLUMNS: [&str; 11] = [
    "_goodfetch_delivery_id",
    "_goodfetch_dataset",
    "_goodfetch_record_number",
    "_goodfetch_run_id",
    "_goodfetch_run_epoch",
    "_goodfetch_committed_at",
    "_goodfetch_meta",
    "_goodfetch_key",
    "_goodfetch_deleted",
    "_goodfetch_valid_from",
    "_goodfetch_valid_to",
];

/// Columns that uniquely identify a keyed Record in the written table under
/// `mode`: `replace` stages rows per Run in `<target>__goodfetch_staging` so
/// concurrent Runs never collide before `finish` (ADR 0026).
pub(crate) const fn conflict_key_columns(mode: WriteMode) -> &'static [&'static str] {
    match mode {
        WriteMode::Replace => &["_goodfetch_run_id", "_goodfetch_dataset", "_goodfetch_key"],
        WriteMode::Append | WriteMode::Upsert | WriteMode::InsertOnly | WriteMode::History => {
            &["_goodfetch_dataset", "_goodfetch_key"]
        }
    }
}

/// Domain tag prefixed to every [`conflict_key_digest`] hash input so digests
/// never collide with unframed or differently versioned SHA-256 values
/// (ADR 0026).
const CONFLICT_KEY_DIGEST_DOMAIN: &[u8] = b"gf-key-v1";

/// Computes the canonical 32-byte SHA-256 complete-key identity digest for a
/// keyed Record under `mode` (ADR 0026):
/// - `WriteMode::Replace` (staging): 3-segment length-prefixed framing over
///   `(run_id, dataset, key)` so concurrent Runs stay isolated in staging.
/// - `WriteMode::Upsert`, `WriteMode::InsertOnly`, `WriteMode::History` (and
///   `WriteMode::Append`): 2-segment length-prefixed framing over
///   `(dataset, key)` independent of `run_id`.
///
/// Every digest feeds domain tag `"gf-key-v1"`, the segment count as `u64`
/// little-endian bytes, and each segment as its UTF-8 byte length (`u64`
/// little-endian) followed by its raw bytes, eliminating concatenation
/// collisions such as `("a", "bc")` vs `("ab", "c")`.
#[must_use]
pub fn conflict_key_digest(mode: WriteMode, run_id: &str, dataset: &str, key: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(CONFLICT_KEY_DIGEST_DOMAIN);
    let segments: &[&str] = match mode {
        WriteMode::Replace => &[run_id, dataset, key],
        WriteMode::Append | WriteMode::Upsert | WriteMode::InsertOnly | WriteMode::History => {
            &[dataset, key]
        }
    };
    let segment_count = u64::try_from(segments.len()).unwrap_or(u64::MAX);
    hasher.update(segment_count.to_le_bytes());
    for segment in segments {
        let len = u64::try_from(segment.len()).unwrap_or(u64::MAX);
        hasher.update(len.to_le_bytes());
        hasher.update(segment.as_bytes());
    }
    hasher.finalize().into()
}

/// Immutable target and mode context passed to [`RowStoreDialect`] primitives.
#[derive(Clone, Copy, Debug)]
pub struct RowStoreConfig<'a> {
    /// Target table name (unquoted).
    pub target: &'a str,
    /// Active write mode.
    pub mode: WriteMode,
}

/// Outcome of a dialect's atomic `replace` swap during [`RowStoreSink::finish`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaceOutcome {
    /// Replacement swap completed (or was already recorded for this epoch),
    /// publishing `rows` Records into the target table.
    Swapped {
        /// Number of rows copied into the target table by this call (`0` on
        /// an idempotent retry of an already-recorded swap).
        rows: u64,
    },
    /// A higher run epoch already holds the fence and refused the swap.
    Superseded {
        /// The later copy's run epoch.
        run_epoch: u64,
    },
}

/// One admitted data row ready for dialect-specific persistence, after
/// intra-batch conflict deduplication and `history` `valid_to` chaining.
pub(crate) struct PlannedRow<'a> {
    /// Source delivered Record metadata.
    pub(crate) record: &'a Delivered,
    /// Prepared user columns and `_goodfetch_meta`.
    pub(crate) row: &'a PreparedRow,
    /// Serialized JSON array key (`None` under `append`).
    pub(crate) key_text: Option<String>,
    /// Under `history`, the closing timestamp when superseded by a later
    /// Record of the same key within the same batch; `None` when open.
    pub(crate) valid_to: Option<&'a str>,
}

/// Result of [`plan_admitted_rows`]: deduplicated rows to write and, under
/// `WriteMode::History`, the `(key, first_committed_at)` pairs whose
/// pre-existing open rows in the destination must be closed before insert.
pub(crate) struct PlannedBatch<'a> {
    /// Admitted rows ready to insert, in deterministic batch order.
    pub(crate) rows: Vec<PlannedRow<'a>>,
    /// Distinct `(key_json, first_committed_at)` pairs to close in the
    /// destination table before inserting `rows` under `WriteMode::History`.
    pub(crate) history_closes: Vec<(String, &'a str)>,
}

/// Filters `prepared_records` to newly admitted delivery IDs (`is_admitted`),
/// drops `DiscardRow` entries (`None`), and applies the shared intra-batch
/// conflict policy:
/// - `Append`: keep all admitted rows in order.
/// - `Upsert` / `Replace`: last-write-wins per conflict key within the batch.
/// - `InsertOnly`: first-write-wins per conflict key within the batch.
/// - `History`: chain intra-batch duplicate keys (`valid_to` = next version's
///   `committed_at`) and collect `(key, first_committed_at)` for closing
///   pre-existing open versions in the destination.
pub(crate) fn plan_admitted_rows<'a>(
    mode: WriteMode,
    prepared_records: &'a [(&'a Delivered, Option<PreparedRow>)],
    is_admitted: impl Fn(&str) -> bool,
) -> PlannedBatch<'a> {
    let mut rows: Vec<PlannedRow<'a>> = Vec::with_capacity(prepared_records.len());
    let mut consumed_ids: HashSet<&'a str> = HashSet::with_capacity(prepared_records.len());
    for (record, row_opt) in prepared_records {
        let id = record.delivery_id.as_str();
        if !is_admitted(id) || !consumed_ids.insert(id) {
            continue;
        }
        if let Some(row) = row_opt {
            rows.push(PlannedRow {
                record,
                row,
                key_text: record
                    .key
                    .as_ref()
                    .map(|k| serde_json::to_string(k).unwrap_or_default()),
                valid_to: None,
            });
        }
    }

    match mode {
        WriteMode::Append => PlannedBatch {
            rows,
            history_closes: Vec::new(),
        },
        WriteMode::Upsert | WriteMode::Replace => {
            let mut last_by_key: HashMap<String, usize> = HashMap::new();
            for (idx, pending) in rows.iter().enumerate() {
                if let Some(ref key) = pending.key_text {
                    last_by_key.insert(key.clone(), idx);
                }
            }
            let deduped = rows
                .into_iter()
                .enumerate()
                .filter(|(idx, pending)| {
                    pending
                        .key_text
                        .as_deref()
                        .is_none_or(|key| last_by_key.get(key).copied() == Some(*idx))
                })
                .map(|(_, pending)| pending)
                .collect();
            PlannedBatch {
                rows: deduped,
                history_closes: Vec::new(),
            }
        }
        WriteMode::InsertOnly => {
            let mut seen_keys: HashSet<String> = HashSet::new();
            let deduped = rows
                .into_iter()
                .filter(|pending| {
                    pending
                        .key_text
                        .as_deref()
                        .is_none_or(|key| seen_keys.insert(key.to_owned()))
                })
                .collect();
            PlannedBatch {
                rows: deduped,
                history_closes: Vec::new(),
            }
        }
        WriteMode::History => {
            let mut first_seen: Vec<(String, &'a str)> = Vec::new();
            let mut prev_idx_by_key: HashMap<String, usize> = HashMap::new();
            for idx in 0..rows.len() {
                let Some(key) = rows[idx].key_text.clone() else {
                    continue;
                };
                let committed_at = rows[idx].record.committed_at.as_str();
                if let Some(prev_idx) = prev_idx_by_key.insert(key.clone(), idx) {
                    rows[prev_idx].valid_to = Some(committed_at);
                } else {
                    first_seen.push((key, committed_at));
                }
            }
            PlannedBatch {
                rows,
                history_closes: first_seen,
            }
        }
    }
}

/// Narrow batch-oriented SQL dialect primitives beneath [`RowStoreSink`]
/// (ADR 0129). Dialects never implement [`Primitives`] directly.
pub trait RowStoreDialect {
    /// Dialect-specific failure before translation into [`Failure`].
    type Error;

    /// Ensures the destination connection and required metadata/data tables
    /// exist (cached per setup so steady-state batches execute zero table DDL).
    ///
    /// # Errors
    ///
    /// Dialect connection or DDL failure.
    fn ensure_ready(&mut self, config: &RowStoreConfig<'_>) -> Result<(), Self::Error>;

    /// Loads existing non-system user columns from the written table into a
    /// [`TableSchema`].
    ///
    /// # Errors
    ///
    /// Dialect metadata query failure.
    fn load_schema(&mut self, config: &RowStoreConfig<'_>) -> Result<TableSchema, Self::Error>;

    /// Probes destination reachability and guarantee class.
    ///
    /// When `run.run_id` is empty (ad-hoc `sink.probe` / `sink.list`), MUST
    /// stay strictly read-only without mutating `_goodfetch_deliveries`.
    /// When `run.run_id` is non-empty, atomically checks and bumps the
    /// Run-epoch fence (cleaning stale epochs and reopening affected `history`
    /// keys on takeover) and returns delivered watermarks or `superseded_by`.
    ///
    /// # Errors
    ///
    /// Dialect connectivity, auth, or transaction failure.
    fn probe_and_fence(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<Probe, Self::Error>;

    /// Atomically checks/bumps the Run-epoch fence, applies `prepared.changes`
    /// schema evolution (checking the fence before any implicit-commit DDL),
    /// admits delivery IDs into `_goodfetch_delivery_log`, and writes the
    /// admitted rows via the dialect's native batch path.
    ///
    /// # Errors
    ///
    /// Dialect DDL, write, or transaction failure.
    fn apply_batch(
        &mut self,
        config: &RowStoreConfig<'_>,
        batch: &Batch,
        schema: &TableSchema,
        prepared: &PreparedBatch<'_>,
    ) -> Result<Written, Self::Error>;

    /// Atomically swaps `run`'s staged rows into `config.target` under
    /// `WriteMode::Replace`, checking the Run-epoch fence before any
    /// implicit-commit DDL and deduplicating via `_goodfetch_swaps`.
    ///
    /// # Errors
    ///
    /// Dialect DDL, swap, or transaction failure.
    fn finish_replace(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<ReplaceOutcome, Self::Error>;

    /// Returns the highest recorded `run_epoch` for `(config.target, run_id)`
    /// if present.
    ///
    /// # Errors
    ///
    /// Dialect connectivity or query failure.
    fn current_epoch(
        &mut self,
        config: &RowStoreConfig<'_>,
        run_id: &str,
    ) -> Result<Option<u64>, Self::Error>;

    /// Constructs the dialect's rejected-record error for a missing key or
    /// `freeze` schema violation detected by [`RowStoreSink`].
    fn rejected_record(reason: String) -> Self::Error;

    /// Translates a dialect error into the delivery driver's [`Failure`]
    /// (ADR 0127).
    fn map_failure(&self, error: Self::Error) -> Failure;

    /// Invoked when [`RowStoreSink`] switches write mode via a builder method,
    /// allowing the dialect to invalidate cached mode-dependent DDL/SQL state.
    fn on_mode_changed(&mut self) {}

    /// Reports whether `error` from [`Self::apply_batch`] indicates that a
    /// concurrent writer evolved the table schema incompatibly since
    /// [`Self::load_schema`] ran, so [`RowStoreSink::write`] should reload the
    /// live schema and re-prepare the batch once.
    fn is_schema_drift(&self, _error: &Self::Error) -> bool {
        false
    }
}

/// Concrete shared driver for all built-in SQL row-store Sinks (`SqliteSink`,
/// `DuckDbSink`, `PostgresSink`, `MySqlSink`; ADRs 0026 and 0129).
pub struct RowStoreSink<D> {
    dialect: D,
    target: String,
    mode: WriteMode,
    swaps: SwappedRecords,
    schema_settings: SinkSchema,
    schema: Option<TableSchema>,
    declared_applied: BTreeSet<String>,
    schema_changes: Vec<SchemaChange>,
    schema_counters: SchemaCounters,
}

impl<D: fmt::Debug> fmt::Debug for RowStoreSink<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RowStoreSink")
            .field("dialect", &self.dialect)
            .field("target", &self.target)
            .field("mode", &self.mode)
            .field("schema_settings", &self.schema_settings)
            .finish_non_exhaustive()
    }
}

impl<D> RowStoreSink<D> {
    /// Wraps `dialect` in a [`RowStoreSink`] targeting `target` under `mode`
    /// and `schema_settings`.
    pub(crate) fn from_dialect(
        dialect: D,
        target: String,
        mode: WriteMode,
        schema_settings: SinkSchema,
    ) -> Self {
        Self {
            dialect,
            target,
            mode,
            swaps: SwappedRecords::default(),
            schema_settings,
            schema: None,
            declared_applied: BTreeSet::new(),
            schema_changes: Vec::new(),
            schema_counters: SchemaCounters::default(),
        }
    }

    /// Borrows the underlying SQL dialect.
    pub(crate) const fn dialect(&self) -> &D {
        &self.dialect
    }

    /// Mutably borrows the underlying SQL dialect alongside the target table name.
    pub(crate) fn target_and_dialect_mut(&mut self) -> (&str, &mut D) {
        (&self.target, &mut self.dialect)
    }

    /// Target table name.
    pub(crate) fn target(&self) -> &str {
        &self.target
    }

    /// Every schema change this Sink has applied so far.
    #[must_use]
    pub fn schema_changes(&self) -> &[SchemaChange] {
        &self.schema_changes
    }

    /// Rows and values dropped by non-evolving schema contracts so far.
    #[must_use]
    pub const fn schema_counters(&self) -> SchemaCounters {
        self.schema_counters
    }

    /// Updates `schema_settings` (`schema.contract` and `schema.flatten`).
    pub(crate) fn set_schema_settings(&mut self, schema_settings: SinkSchema) {
        self.schema_settings = schema_settings;
    }

    fn contract(&self) -> SchemaContract {
        self.schema_settings.contract.unwrap_or_default()
    }

    fn flatten(&self) -> bool {
        self.schema_settings.flatten.unwrap_or(false)
    }
}

impl<D: RowStoreDialect> RowStoreSink<D> {
    /// Updates the write mode and invalidates cached schema/dialect state.
    pub(crate) fn set_mode(&mut self, mode: WriteMode) {
        self.mode = mode;
        self.schema = None;
        self.declared_applied.clear();
        self.dialect.on_mode_changed();
    }

    /// Single SQL replacement-swap orchestration seam for `WriteMode::Replace`
    /// (`#4869` plugs publication completeness, Verdict, and target-version
    /// conflict checks here once for all SQL row-store Sinks).
    ///
    /// # Errors
    ///
    /// Dialect readiness or replacement-swap failure.
    pub(crate) fn finish_replacement(&mut self, run: &RunCopy) -> Result<Written, D::Error> {
        if self.mode != WriteMode::Replace {
            return Ok(Written::Delivered);
        }
        let config = RowStoreConfig {
            target: &self.target,
            mode: self.mode,
        };
        self.dialect.ensure_ready(&config)?;
        match self.dialect.finish_replace(&config, run)? {
            ReplaceOutcome::Swapped { rows } => {
                self.swaps.committed(rows);
                Ok(Written::Delivered)
            }
            ReplaceOutcome::Superseded { run_epoch } => Ok(Written::Superseded { run_epoch }),
        }
    }
    fn probe_inner(&mut self, run: &RunCopy) -> Result<Probe, D::Error> {
        let config = RowStoreConfig {
            target: &self.target,
            mode: self.mode,
        };
        if run.run_id.is_empty() {
            // Ad-hoc `sink.probe` / `sink.list` outside any Run stays strictly
            // read-only without running table DDL or mutating `_goodfetch_deliveries`.
            return self.dialect.probe_and_fence(&config, run);
        }
        self.dialect.ensure_ready(&config)?;
        let probe = self.dialect.probe_and_fence(&config, run)?;
        if probe.superseded_by.is_none() {
            self.schema = Some(self.dialect.load_schema(&config)?);
            self.declared_applied.clear();
        }
        Ok(probe)
    }

    fn reprobe_inner(&mut self, run: &RunCopy) -> Result<ProbeOutcome, D::Error> {
        let config = RowStoreConfig {
            target: &self.target,
            mode: self.mode,
        };
        if run.run_id.is_empty() {
            return self
                .dialect
                .probe_and_fence(&config, run)
                .map(|probe| probe.outcome());
        }
        self.dialect.ensure_ready(&config)?;
        self.dialect
            .probe_and_fence(&config, run)
            .map(|probe| probe.outcome())
    }

    fn write_inner(&mut self, batch: &Batch) -> Result<Written, D::Error> {
        if batch.records.is_empty() {
            return Ok(Written::Delivered);
        }
        let config = RowStoreConfig {
            target: &self.target,
            mode: self.mode,
        };
        self.dialect.ensure_ready(&config)?;
        let contract = self.contract();
        let flatten = self.flatten();
        let require_keys = self.mode != WriteMode::Append;

        let mut reloaded_on_drift = false;
        loop {
            let mut working_schema = if let Some(schema) = &self.schema {
                schema.clone()
            } else {
                let loaded = self.dialect.load_schema(&config)?;
                self.schema = Some(loaded.clone());
                loaded
            };
            let mut working_applied = self.declared_applied.clone();
            let prepared = working_schema
                .prepare_batch(&mut working_applied, batch, require_keys, contract, flatten)
                .map_err(D::rejected_record)?;

            match self
                .dialect
                .apply_batch(&config, batch, &working_schema, &prepared)
            {
                Ok(written) => {
                    if matches!(written, Written::Delivered) {
                        self.schema = Some(working_schema);
                        self.declared_applied = working_applied;
                        self.schema_changes.extend(prepared.changes);
                        self.schema_counters.add(prepared.counters);
                    }
                    return Ok(written);
                }
                Err(error) if !reloaded_on_drift && self.dialect.is_schema_drift(&error) => {
                    reloaded_on_drift = true;
                    self.schema = Some(self.dialect.load_schema(&config)?);
                    self.declared_applied.clear();
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl<D: RowStoreDialect> Primitives for RowStoreSink<D> {
    fn published_records(&self) -> Option<u64> {
        self.swaps.published(self.mode)
    }

    fn probe(&mut self, run: &RunCopy) -> Result<Probe, Failure> {
        self.probe_inner(run)
            .map_err(|error| self.dialect.map_failure(error))
    }

    fn reprobe(&mut self, run: &RunCopy) -> Result<ProbeOutcome, Failure> {
        self.reprobe_inner(run)
            .map_err(|error| self.dialect.map_failure(error))
    }

    fn write(&mut self, batch: &Batch) -> Result<Written, Failure> {
        self.write_inner(batch)
            .map_err(|error| self.dialect.map_failure(error))
    }

    fn finish(&mut self, run: &RunCopy) -> Result<Written, Failure> {
        self.finish_replacement(run)
            .map_err(|error| self.dialect.map_failure(error))
    }
}

#[cfg(test)]
mod tests;
