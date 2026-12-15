//! DuckDB in-binary Sink (ADRs 0008, 0026, 0103 and 0127; issue 1163):
//! delivers committed Records into a local DuckDB database file in every write
//! mode (`append`, `upsert`, `insert_only`, `replace`, `history`) with
//! transactional epoch fencing (`GuaranteeClass::Fenced`), schema evolution via
//! [`TableSchema`], and ADR 0127 error translation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use duckdb::types::Value as DuckValue;
use duckdb::{Connection, appender_params_from_iter, params_from_iter};
use goodfetch_protocol::foxhound::sink::{SchemaContract, WriteMode};

use crate::contract::{
    Batch, Delivered, Failure, FailureKind, GuaranteeClass, Primitives, Probe, RunCopy,
    SwappedRecords, Written,
};
use crate::schema::{ColumnType, ColumnValue, PreparedRow, SchemaChange, TableSchema};

/// Default DuckDB target table when `target` is omitted.
pub const DEFAULT_DUCKDB_TARGET: &str = "records";

/// Errors returned by [`DuckDbSink`] before translation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DuckDbError {
    /// Invalid configuration (empty path or table name).
    #[error("invalid DuckDB Sink configuration: {0}")]
    Config(String),
    /// Error from the `duckdb` crate.
    #[error("{0}")]
    Db(#[from] duckdb::Error),
    /// Record missing required key or refused by `freeze` contract.
    #[error("rejected record: {0}")]
    RejectedRecord(String),
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn duckdb_type(ty: ColumnType) -> &'static str {
    match ty {
        ColumnType::Bool => "BOOLEAN",
        ColumnType::Integer => "BIGINT",
        ColumnType::Float => "DOUBLE",
        ColumnType::Text | ColumnType::Json => "VARCHAR",
    }
}

fn from_duckdb_type(ty: &str) -> ColumnType {
    match ty.to_ascii_uppercase().as_str() {
        "BOOLEAN" | "BOOL" => ColumnType::Bool,
        "BIGINT" | "INTEGER" | "INT" | "SMALLINT" => ColumnType::Integer,
        "DOUBLE" | "FLOAT" | "REAL" => ColumnType::Float,
        _ => ColumnType::Text,
    }
}

/// Built-in DuckDB Sink implementing [`Primitives`].
pub struct DuckDbSink {
    conn: Connection,
    target: String,
    mode: WriteMode,
    swaps: SwappedRecords,
    contract: SchemaContract,
    flatten: bool,
    schema: Option<TableSchema>,
    schema_applied_for: BTreeMap<String, bool>,
}

impl std::fmt::Debug for DuckDbSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DuckDbSink")
            .field("target", &self.target)
            .field("mode", &self.mode)
            .field("contract", &self.contract)
            .field("flatten", &self.flatten)
            .finish_non_exhaustive()
    }
}

impl DuckDbSink {
    /// Opens a DuckDB Sink at `path` (stripping an optional `duckdb://` or
    /// `file://` prefix) targeting `table`.
    ///
    /// # Errors
    ///
    /// [`DuckDbError::Config`] or [`DuckDbError::Db`].
    pub fn open(
        destination: &str,
        table: impl Into<String>,
        mode: WriteMode,
        contract: SchemaContract,
        flatten: bool,
    ) -> Result<Self, DuckDbError> {
        let table = table.into();
        if table.trim().is_empty() {
            return Err(DuckDbError::Config("target table must not be empty".into()));
        }
        let cleaned = destination
            .strip_prefix("duckdb://")
            .or_else(|| destination.strip_prefix("file://"))
            .unwrap_or(destination)
            .trim();
        if cleaned.is_empty() {
            return Err(DuckDbError::Config(
                "destination path must not be empty".into(),
            ));
        }
        let conn = if cleaned == ":memory:" {
            Connection::open_in_memory()?
        } else {
            Connection::open(PathBuf::from(cleaned))?
        };
        let mut sink = Self {
            conn,
            target: table,
            mode,
            swaps: SwappedRecords::default(),
            contract,
            flatten,
            schema: None,
            schema_applied_for: BTreeMap::new(),
        };
        sink.ensure_tables()?;
        Ok(sink)
    }

    fn staging_table(&self) -> String {
        format!("{}__goodfetch_staging", self.target)
    }

    fn write_table(&self) -> String {
        if self.mode == WriteMode::Replace {
            self.staging_table()
        } else {
            self.target.clone()
        }
    }

    /// Returns the highest recorded `run_epoch` for `(self.target, run_id)` if
    /// present.
    ///
    /// # Errors
    ///
    /// Query error from DuckDB.
    pub fn current_epoch(&self, run_id: &str) -> Result<Option<u64>, DuckDbError> {
        let mut stmt = self.conn.prepare(
            "SELECT run_epoch FROM _goodfetch_deliveries WHERE target = ? AND run_id = ?",
        )?;
        let existing: Option<i64> = stmt
            .query_map(duckdb::params![&self.target, run_id], |r| r.get(0))?
            .next()
            .transpose()?;
        Ok(existing.and_then(|v| u64::try_from(v).ok()))
    }

    fn ensure_tables(&mut self) -> Result<(), DuckDbError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS _goodfetch_deliveries (
                target VARCHAR NOT NULL,
                run_id VARCHAR NOT NULL,
                run_epoch BIGINT NOT NULL,
                PRIMARY KEY (target, run_id)
            );
            CREATE TABLE IF NOT EXISTS _goodfetch_delivery_log (
                target VARCHAR NOT NULL,
                delivery_id VARCHAR NOT NULL,
                run_id VARCHAR NOT NULL,
                run_epoch BIGINT NOT NULL,
                dataset VARCHAR NOT NULL,
                record_number BIGINT NOT NULL,
                PRIMARY KEY (target, delivery_id)
            );
            CREATE TABLE IF NOT EXISTS _goodfetch_swaps (
                target VARCHAR NOT NULL,
                run_id VARCHAR NOT NULL,
                run_epoch BIGINT NOT NULL,
                PRIMARY KEY (target, run_id)
            );",
        )?;
        create_duckdb_table(&self.conn, &self.target)?;
        if self.mode == WriteMode::Replace {
            create_duckdb_table(&self.conn, &self.staging_table())?;
        }
        Ok(())
    }

    fn load_schema(&mut self) -> Result<(), DuckDbError> {
        if self.schema.is_some() {
            return Ok(());
        }
        let table = self.write_table();
        let mut stmt = self.conn.prepare(
            "SELECT column_name, data_type
             FROM information_schema.columns
             WHERE table_name = ?
             ORDER BY ordinal_position",
        )?;
        let rows = stmt.query_map([&table], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut existing = Vec::new();
        for row in rows {
            let (name, ty) = row?;
            if !name.starts_with("_goodfetch_") {
                existing.push((name, from_duckdb_type(&ty)));
            }
        }
        self.schema = Some(TableSchema::from_existing(&existing));
        Ok(())
    }

    fn check_and_bump_fence(&self, run: &RunCopy) -> Result<Option<u64>, DuckDbError> {
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            "SELECT run_epoch FROM _goodfetch_deliveries WHERE target = ? AND run_id = ?",
        )?;
        let existing: Option<i64> = stmt
            .query_map(duckdb::params![&self.target, &run.run_id], |r| r.get(0))?
            .next()
            .transpose()?;
        match existing {
            None => {
                self.conn.execute(
                    "INSERT INTO _goodfetch_deliveries (target, run_id, run_epoch) VALUES (?, ?, ?)",
                    duckdb::params![&self.target, &run.run_id, epoch_i64],
                )?;
                Ok(None)
            }
            Some(current) if current > epoch_i64 => {
                Ok(Some(u64::try_from(current).unwrap_or(u64::MAX)))
            }
            Some(current) => {
                if epoch_i64 > current {
                    self.conn.execute(
                        "UPDATE _goodfetch_deliveries SET run_epoch = ? WHERE target = ? AND run_id = ?",
                        duckdb::params![epoch_i64, &self.target, &run.run_id],
                    )?;
                    let write_q = quote_ident(&self.write_table());
                    self.conn.execute(
                        &format!(
                            "DELETE FROM {write_q} WHERE _goodfetch_run_id = ? AND _goodfetch_run_epoch < ?"
                        ),
                        duckdb::params![&run.run_id, epoch_i64],
                    )?;
                    self.conn.execute(
                        "DELETE FROM _goodfetch_delivery_log WHERE target = ? AND run_id = ? AND run_epoch < ?",
                        duckdb::params![&self.target, &run.run_id, epoch_i64],
                    )?;
                    if self.mode == WriteMode::History {
                        self.conn.execute(
                            &format!(
                                "UPDATE {write_q} SET _goodfetch_valid_to = NULL
                                 WHERE _goodfetch_run_id = ? AND _goodfetch_valid_to IS NOT NULL"
                            ),
                            duckdb::params![&run.run_id],
                        )?;
                    }
                }
                Ok(None)
            }
        }
    }

    fn apply_changes(&self, table: &str, changes: &[SchemaChange]) -> Result<(), DuckDbError> {
        let table_q = quote_ident(table);
        for change in changes {
            match change {
                SchemaChange::AddedColumn { name, column_type }
                | SchemaChange::AddedVariantColumn {
                    name, column_type, ..
                } => {
                    let col_q = quote_ident(name);
                    let ty = duckdb_type(*column_type);
                    self.conn.execute(
                        &format!("ALTER TABLE {table_q} ADD COLUMN IF NOT EXISTS {col_q} {ty}"),
                        [],
                    )?;
                }
                SchemaChange::WidenedColumn { name, to, .. } => {
                    let col_q = quote_ident(name);
                    let ty = duckdb_type(*to);
                    self.conn.execute(
                        &format!("ALTER TABLE {table_q} ALTER COLUMN {col_q} SET DATA TYPE {ty}"),
                        [],
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn create_duckdb_table(conn: &Connection, table: &str) -> Result<(), DuckDbError> {
    let table_q = quote_ident(table);
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {table_q} (
            _goodfetch_delivery_id VARCHAR PRIMARY KEY,
            _goodfetch_dataset VARCHAR NOT NULL,
            _goodfetch_record_number BIGINT NOT NULL,
            _goodfetch_run_id VARCHAR NOT NULL,
            _goodfetch_run_epoch BIGINT NOT NULL,
            _goodfetch_committed_at VARCHAR NOT NULL,
            _goodfetch_meta VARCHAR,
            _goodfetch_key VARCHAR,
            _goodfetch_deleted BOOLEAN NOT NULL DEFAULT FALSE,
            _goodfetch_valid_from VARCHAR,
            _goodfetch_valid_to VARCHAR
        );"
    ))?;
    Ok(())
}

impl Primitives for DuckDbSink {
    type Error = DuckDbError;

    fn published_records(&self) -> Option<u64> {
        self.swaps.published(self.mode)
    }

    fn probe(&mut self, run: &RunCopy) -> Result<Probe, Self::Error> {
        self.load_schema()?;
        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let res = (|| {
            let _ = self.check_and_bump_fence(run)?;
            let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
            let mut stmt = self.conn.prepare(
                "SELECT dataset, MAX(record_number)
                 FROM _goodfetch_delivery_log
                 WHERE target = ? AND run_id = ? AND run_epoch = ?
                 GROUP BY dataset",
            )?;
            let mut delivered = BTreeMap::new();
            let rows = stmt
                .query_map(duckdb::params![&self.target, &run.run_id, epoch_i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?;
            for row in rows {
                let (ds, max_num) = row?;
                if let Ok(num) = u64::try_from(max_num) {
                    delivered.insert(ds, num);
                }
            }
            Ok::<_, DuckDbError>(delivered)
        })();
        match res {
            Ok(delivered) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(Probe {
                    class: GuaranteeClass::Fenced,
                    delivered,
                })
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    fn write(&mut self, batch: &Batch) -> Result<Written, Self::Error> {
        self.load_schema()?;
        let mut working_schema = self
            .schema
            .as_ref()
            .expect("invariant: schema loaded")
            .clone();
        let mut working_applied = self.schema_applied_for.clone();
        let (prepared, pending_changes) = working_schema
            .prepare_batch(
                &mut working_applied,
                batch,
                self.mode,
                self.contract,
                self.flatten,
            )
            .map_err(DuckDbError::RejectedRecord)?;

        let write_table = self.write_table();
        let target_table = self.target.clone();
        let mode = self.mode;

        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let outcome = (|| {
            if let Some(newer) = self.check_and_bump_fence(&batch.run)? {
                return Ok(Written::Superseded { run_epoch: newer });
            }
            self.apply_changes(&write_table, &pending_changes)?;
            if mode == WriteMode::Replace {
                self.apply_changes(&target_table, &pending_changes)?;
            }
            let epoch_i64 = i64::try_from(batch.run.run_epoch).unwrap_or(i64::MAX);
            let existing_ids = fetch_existing_delivery_ids(&self.conn, &target_table, &prepared)?;
            let mut seen_in_batch = HashSet::with_capacity(prepared.len());
            let mut admitted: Vec<(&Delivered, Option<PreparedRow>)> =
                Vec::with_capacity(prepared.len());
            for (record, row_opt) in prepared {
                let id = record.delivery_id.as_str();
                if existing_ids.contains(id) || !seen_in_batch.insert(id) {
                    continue;
                }
                admitted.push((record, row_opt));
            }
            if !admitted.is_empty() {
                append_delivery_log(
                    &self.conn,
                    &target_table,
                    &batch.run.run_id,
                    epoch_i64,
                    &batch.dataset,
                    &admitted,
                )?;
                append_duckdb_rows(
                    &self.conn,
                    &write_table,
                    mode,
                    &batch.run,
                    &batch.dataset,
                    &working_schema,
                    &admitted,
                )?;
            }
            Ok::<_, DuckDbError>(Written::Delivered)
        })();

        match outcome {
            Ok(written) => {
                self.conn.execute_batch("COMMIT")?;
                if matches!(written, Written::Delivered) {
                    self.schema = Some(working_schema);
                    self.schema_applied_for = working_applied;
                }
                Ok(written)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    fn finish(&mut self, run: &RunCopy) -> Result<Written, Self::Error> {
        if self.mode != WriteMode::Replace {
            return Ok(Written::Delivered);
        }
        let target_q = quote_ident(&self.target);
        let staging = self.staging_table();
        let staging_q = quote_ident(&staging);
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let outcome = (|| {
            if let Some(newer) = self.check_and_bump_fence(run)? {
                return Ok((Written::Superseded { run_epoch: newer }, 0));
            }
            let prev: Option<i64> = self
                .conn
                .prepare("SELECT run_epoch FROM _goodfetch_swaps WHERE target = ? AND run_id = ?")?
                .query_map(duckdb::params![&self.target, &run.run_id], |r| r.get(0))?
                .next()
                .transpose()?;
            if prev.is_some_and(|p| p >= epoch_i64) {
                return Ok((Written::Delivered, 0));
            }
            let mut stmt = self.conn.prepare(
                "SELECT column_name, data_type
                 FROM information_schema.columns
                 WHERE table_name = ?
                 ORDER BY ordinal_position",
            )?;
            let staging_cols: Vec<(String, String)> = stmt
                .query_map([&staging], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<Result<_, _>>()?;
            drop(stmt);
            let mut col_names = Vec::with_capacity(staging_cols.len());
            for (name, ty) in &staging_cols {
                if !name.starts_with("_goodfetch_") {
                    let col_q = quote_ident(name);
                    let sql_ty = duckdb_type(from_duckdb_type(ty));
                    self.conn.execute(
                        &format!(
                            "ALTER TABLE {target_q} ADD COLUMN IF NOT EXISTS {col_q} {sql_ty}"
                        ),
                        [],
                    )?;
                }
                col_names.push(quote_ident(name));
            }
            let col_list = col_names.join(", ");
            self.conn.execute(&format!("DELETE FROM {target_q}"), [])?;
            let inserted = self.conn.execute(
                &format!(
                    "INSERT INTO {target_q} ({col_list}) SELECT {col_list} FROM {staging_q} WHERE _goodfetch_run_id = ? AND _goodfetch_run_epoch = ?"
                ),
                duckdb::params![&run.run_id, epoch_i64],
            )?;
            self.conn.execute(
                &format!("DELETE FROM {staging_q} WHERE _goodfetch_run_id = ?"),
                [&run.run_id],
            )?;
            self.conn.execute(
                "INSERT INTO _goodfetch_swaps (target, run_id, run_epoch) VALUES (?, ?, ?)
                 ON CONFLICT (target, run_id) DO UPDATE SET run_epoch = excluded.run_epoch",
                duckdb::params![&self.target, &run.run_id, epoch_i64],
            )?;
            Ok::<_, DuckDbError>((Written::Delivered, inserted))
        })();
        match outcome {
            Ok((written, inserted)) => {
                self.conn.execute_batch("COMMIT")?;
                self.swaps.committed(inserted);
                Ok(written)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        map_duckdb_error(error)
    }
}

/// Maximum bind parameters per `IN (?, ...)` lookup/delete chunk.
const SQL_IN_CHUNK_SIZE: usize = 512;

/// Fixed system columns supplied to DuckDB's `Appender` on every data write.
const DUCKDB_SYSTEM_COLUMNS: [&str; 11] = [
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

fn fetch_existing_delivery_ids(
    conn: &Connection,
    target_table: &str,
    prepared: &[(&Delivered, Option<PreparedRow>)],
) -> Result<HashSet<String>, DuckDbError> {
    let mut existing = HashSet::new();
    for chunk in prepared.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT delivery_id FROM _goodfetch_delivery_log
             WHERE target = ? AND delivery_id IN ({placeholders})"
        );
        let mut params: Vec<DuckValue> = Vec::with_capacity(chunk.len() + 1);
        params.push(DuckValue::Text(target_table.to_owned()));
        for (record, _) in chunk {
            params.push(DuckValue::Text(record.delivery_id.as_str().to_owned()));
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), |r| r.get::<_, String>(0))?;
        for row in rows {
            existing.insert(row?);
        }
    }
    Ok(existing)
}

fn append_delivery_log(
    conn: &Connection,
    target_table: &str,
    run_id: &str,
    epoch_i64: i64,
    dataset: &str,
    admitted: &[(&Delivered, Option<PreparedRow>)],
) -> Result<(), DuckDbError> {
    let mut appender = conn.appender("_goodfetch_delivery_log")?;
    for (record, _) in admitted {
        let num_i64 = i64::try_from(record.number).unwrap_or(i64::MAX);
        appender.append_row(duckdb::params![
            target_table,
            record.delivery_id.as_str(),
            run_id,
            epoch_i64,
            dataset,
            num_i64,
        ])?;
    }
    appender.flush()?;
    Ok(())
}

struct PendingDuckRow<'a> {
    record: &'a Delivered,
    row: &'a PreparedRow,
    key_text: Option<String>,
    valid_to: Option<&'a str>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "widening an integer column to DOUBLE matches DuckDB and SQLite schema evolution"
)]
fn to_duck_value(val: &ColumnValue, target_type: Option<ColumnType>) -> DuckValue {
    match (val, target_type) {
        (ColumnValue::Null, _) => DuckValue::Null,
        (ColumnValue::Bool(b), _) => DuckValue::Boolean(*b),
        (ColumnValue::Integer(i), Some(ColumnType::Float)) => DuckValue::Double(*i as f64),
        (ColumnValue::Integer(i), _) => DuckValue::BigInt(*i),
        (ColumnValue::Float(f), _) => DuckValue::Double(*f),
        (ColumnValue::Text(s) | ColumnValue::Json(s), _) => DuckValue::Text(s.clone()),
    }
}

fn delete_existing_keys(
    conn: &Connection,
    table_q: &str,
    dataset: &str,
    keys: &[&str],
) -> Result<(), DuckDbError> {
    for chunk in keys.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "DELETE FROM {table_q} WHERE _goodfetch_dataset = ? AND _goodfetch_key IN ({placeholders})"
        );
        let mut params: Vec<DuckValue> = Vec::with_capacity(chunk.len() + 1);
        params.push(DuckValue::Text(dataset.to_owned()));
        for key in chunk {
            params.push(DuckValue::Text((*key).to_owned()));
        }
        conn.execute(&sql, params_from_iter(params))?;
    }
    Ok(())
}

fn fetch_existing_keys(
    conn: &Connection,
    table_q: &str,
    dataset: &str,
    keys: &[&str],
) -> Result<HashSet<String>, DuckDbError> {
    let mut existing = HashSet::new();
    for chunk in keys.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT DISTINCT _goodfetch_key FROM {table_q}
             WHERE _goodfetch_dataset = ? AND _goodfetch_key IN ({placeholders})"
        );
        let mut params: Vec<DuckValue> = Vec::with_capacity(chunk.len() + 1);
        params.push(DuckValue::Text(dataset.to_owned()));
        for key in chunk {
            params.push(DuckValue::Text((*key).to_owned()));
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), |r| r.get::<_, String>(0))?;
        for row in rows {
            existing.insert(row?);
        }
    }
    Ok(existing)
}

fn prepare_rows_for_write_mode<'a>(
    conn: &Connection,
    table: &str,
    mode: WriteMode,
    dataset: &str,
    mut rows: Vec<PendingDuckRow<'a>>,
) -> Result<Vec<PendingDuckRow<'a>>, DuckDbError> {
    let table_q = quote_ident(table);
    match mode {
        WriteMode::Append => {}
        WriteMode::Upsert | WriteMode::Replace => {
            // Keep only the last occurrence of each conflict key within the
            // batch (last-write-wins) and delete matching pre-existing rows
            // in bulk before appending.
            let mut last_by_key: BTreeMap<String, usize> = BTreeMap::new();
            for (idx, pending) in rows.iter().enumerate() {
                if let Some(ref key) = pending.key_text {
                    last_by_key.insert(key.clone(), idx);
                }
            }
            if !last_by_key.is_empty() {
                let unique_keys: Vec<&str> = last_by_key.keys().map(String::as_str).collect();
                delete_existing_keys(conn, &table_q, dataset, &unique_keys)?;
                let mut filtered = Vec::with_capacity(rows.len());
                for (idx, pending) in rows.into_iter().enumerate() {
                    let keep = pending
                        .key_text
                        .as_deref()
                        .is_none_or(|key| last_by_key.get(key).copied() == Some(idx));
                    if keep {
                        filtered.push(pending);
                    }
                }
                rows = filtered;
            }
        }
        WriteMode::InsertOnly => {
            let unique_keys: Vec<&str> = rows
                .iter()
                .filter_map(|r| r.key_text.as_deref())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if !unique_keys.is_empty() {
                let mut seen = fetch_existing_keys(conn, &table_q, dataset, &unique_keys)?;
                let mut filtered = Vec::with_capacity(rows.len());
                for pending in rows {
                    let keep = match &pending.key_text {
                        Some(key) => seen.insert(key.clone()),
                        None => true,
                    };
                    if keep {
                        filtered.push(pending);
                    }
                }
                rows = filtered;
            }
        }
        WriteMode::History => {
            // Close pre-existing open rows using the first occurrence's
            // `committed_at`, and chain intra-batch duplicate keys so every
            // superseded row carries the next version's `committed_at`.
            let mut first_seen: BTreeMap<String, &str> = BTreeMap::new();
            let mut prev_idx_by_key: HashMap<String, usize> = HashMap::new();
            for idx in 0..rows.len() {
                let Some(key) = rows[idx].key_text.clone() else {
                    continue;
                };
                let committed_at = rows[idx].record.committed_at.as_str();
                first_seen.entry(key.clone()).or_insert(committed_at);
                if let Some(prev_idx) = prev_idx_by_key.insert(key, idx) {
                    rows[prev_idx].valid_to = Some(committed_at);
                }
            }
            if !first_seen.is_empty() {
                let entries: Vec<(&str, &str)> =
                    first_seen.iter().map(|(k, v)| (k.as_str(), *v)).collect();
                for chunk in entries.chunks(SQL_IN_CHUNK_SIZE / 2) {
                    let values_sql = vec!["(?, ?)"; chunk.len()].join(", ");
                    let sql = format!(
                        "UPDATE {table_q} AS t
                         SET _goodfetch_valid_to = v.valid_to
                         FROM (VALUES {values_sql}) AS v(k, valid_to)
                         WHERE t._goodfetch_dataset = ? AND t._goodfetch_key = v.k AND t._goodfetch_valid_to IS NULL"
                    );
                    let mut params: Vec<DuckValue> = Vec::with_capacity(chunk.len() * 2 + 1);
                    for (key, first_committed_at) in chunk {
                        params.push(DuckValue::Text((*key).to_owned()));
                        params.push(DuckValue::Text((*first_committed_at).to_owned()));
                    }
                    params.push(DuckValue::Text(dataset.to_owned()));
                    conn.execute(&sql, params_from_iter(params))?;
                }
            }
        }
    }
    Ok(rows)
}

fn append_duckdb_rows(
    conn: &Connection,
    table: &str,
    mode: WriteMode,
    run: &RunCopy,
    dataset: &str,
    schema: &TableSchema,
    admitted: &[(&Delivered, Option<PreparedRow>)],
) -> Result<(), DuckDbError> {
    let rows: Vec<PendingDuckRow<'_>> = admitted
        .iter()
        .filter_map(|(record, row_opt)| {
            row_opt.as_ref().map(|row| PendingDuckRow {
                record,
                row,
                key_text: record
                    .key
                    .as_ref()
                    .map(|k| serde_json::to_string(k).unwrap_or_default()),
                valid_to: None,
            })
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }

    let rows = prepare_rows_for_write_mode(conn, table, mode, dataset, rows)?;
    if rows.is_empty() {
        return Ok(());
    }

    let mut data_cols: BTreeSet<&str> = BTreeSet::new();
    for pending in &rows {
        for col in pending.row.columns.keys() {
            data_cols.insert(col.as_str());
        }
    }
    let data_col_list: Vec<(&str, Option<ColumnType>)> = data_cols
        .into_iter()
        .map(|col| (col, schema.column_type(col)))
        .collect();
    let mut active_cols: Vec<&str> =
        Vec::with_capacity(DUCKDB_SYSTEM_COLUMNS.len() + data_col_list.len());
    active_cols.extend_from_slice(&DUCKDB_SYSTEM_COLUMNS);
    for (col, _) in &data_col_list {
        active_cols.push(col);
    }

    let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
    let mut appender = conn.appender_with_columns(table, &active_cols)?;
    let mut vals: Vec<DuckValue> = Vec::with_capacity(active_cols.len());
    for pending in &rows {
        vals.clear();
        vals.push(DuckValue::Text(
            pending.record.delivery_id.as_str().to_owned(),
        ));
        vals.push(DuckValue::Text(dataset.to_owned()));
        vals.push(DuckValue::BigInt(
            i64::try_from(pending.record.number).unwrap_or(i64::MAX),
        ));
        vals.push(DuckValue::Text(run.run_id.clone()));
        vals.push(DuckValue::BigInt(epoch_i64));
        vals.push(DuckValue::Text(pending.record.committed_at.clone()));
        vals.push(
            pending
                .row
                .meta
                .as_ref()
                .map_or(DuckValue::Null, |m| DuckValue::Text(m.to_string())),
        );
        vals.push(
            pending
                .key_text
                .as_ref()
                .map_or(DuckValue::Null, |k| DuckValue::Text(k.clone())),
        );
        vals.push(DuckValue::Boolean(false));
        vals.push(if mode == WriteMode::History {
            DuckValue::Text(pending.record.committed_at.clone())
        } else {
            DuckValue::Null
        });
        vals.push(
            pending
                .valid_to
                .map_or(DuckValue::Null, |ts| DuckValue::Text(ts.to_owned())),
        );
        for (col, col_type) in &data_col_list {
            let value = pending
                .row
                .columns
                .get(*col)
                .map_or(DuckValue::Null, |v| to_duck_value(v, *col_type));
            vals.push(value);
        }
        appender.append_row(appender_params_from_iter(vals.iter()))?;
    }
    appender.flush()?;
    Ok(())
}

/// Translates [`DuckDbError`] into the driver's [`Failure`] (ADR 0127).
pub fn map_duckdb_error(error: DuckDbError) -> Failure {
    match error {
        DuckDbError::Config(msg) => Failure::new(FailureKind::Permanent, msg),
        DuckDbError::RejectedRecord(msg) => Failure::new(FailureKind::RejectedRecords, msg),
        DuckDbError::Db(err) => {
            let text = err.to_string();
            if text.contains("Constraint Error") || text.contains("Conversion Error") {
                Failure::new(FailureKind::RejectedRecords, text)
            } else if text.contains("Permission denied") {
                Failure::new(FailureKind::Auth, text)
            } else if text.contains("lock") || text.contains("busy") {
                Failure::new(FailureKind::Transient, text)
            } else {
                tracing::warn!(error = %text, "unrecognized DuckDB failure; treating as transient");
                Failure::new(FailureKind::Unrecognized, text)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::config(DuckDbError::Config("empty".into()), FailureKind::Permanent)]
    #[case::rejected(DuckDbError::RejectedRecord("missing key".into()), FailureKind::RejectedRecords)]
    #[case::db_unrecognized(
        DuckDbError::Db(duckdb::Error::InvalidQuery),
        FailureKind::Unrecognized
    )]
    fn map_duckdb_error_classifies_known_and_unrecognized(
        #[case] err: DuckDbError,
        #[case] expected: FailureKind,
    ) {
        assert_eq!(map_duckdb_error(err).kind(), expected);
    }
}
