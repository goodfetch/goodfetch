//! DuckDB in-binary Sink (`DuckDbSink = RowStoreSink<DuckDbDialect>`,
//! ADRs 0008, 0026, 0103, 0127 and 0129; issue 1163): delivers committed
//! Records into a local DuckDB database file in every write mode (`append`,
//! `upsert`, `insert_only`, `replace`, `history`) using DuckDB's columnar
//! `Appender`, transactional epoch fencing (`GuaranteeClass::Fenced`),
//! per-Run `replace` staging isolation, scoped `history` takeover reopening,
//! and ADR 0127 error translation.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::PathBuf;

use duckdb::types::Value as DuckValue;
use duckdb::{Connection, appender_params_from_iter, params_from_iter};
use goodfetch_protocol::foxhound::sink::{SchemaContract, SinkSchema, WriteMode};

use crate::contract::{
    Batch, Delivered, Failure, FailureKind, GuaranteeClass, Probe, RunCopy, Written,
};
use crate::row_store::{
    CANONICAL_SYSTEM_COLUMNS, PlannedBatch, ReplaceOutcome, RowStoreConfig, RowStoreDialect,
    RowStoreSink, plan_admitted_rows,
};
use crate::schema::{
    self, ColumnType, ColumnValue, PreparedBatch, PreparedRow, SchemaChange, TableSchema,
    quote_ident,
};

/// Default DuckDB target table when `target` is omitted.
pub const DEFAULT_DUCKDB_TARGET: &str = "records";

/// Errors returned by [`DuckDbSink`] before translation.
#[derive(Debug, thiserror::Error)]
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

/// DuckDB SQL dialect beneath [`RowStoreSink`].
pub struct DuckDbDialect {
    conn: Connection,
    tables_ensured: bool,
}

impl fmt::Debug for DuckDbDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DuckDbDialect")
            .field("tables_ensured", &self.tables_ensured)
            .finish_non_exhaustive()
    }
}

/// Built-in DuckDB Sink (type alias over [`RowStoreSink<DuckDbDialect>`]).
pub type DuckDbSink = RowStoreSink<DuckDbDialect>;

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
        Ok(Self::from_dialect(
            DuckDbDialect {
                conn,
                tables_ensured: false,
            },
            table,
            mode,
            SinkSchema {
                contract: Some(contract),
                flatten: Some(flatten),
            },
        ))
    }

    /// Returns the highest recorded `run_epoch` for `(self.target, run_id)` if
    /// present.
    ///
    /// # Errors
    ///
    /// Query error from DuckDB.
    pub fn current_epoch(&self, run_id: &str) -> Result<Option<u64>, DuckDbError> {
        self.dialect().current_epoch_readonly(self.target(), run_id)
    }
}

impl DuckDbDialect {
    fn current_epoch_readonly(
        &self,
        target: &str,
        run_id: &str,
    ) -> Result<Option<u64>, DuckDbError> {
        let exists: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = '_goodfetch_deliveries'",
            [],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare(
            "SELECT run_epoch FROM _goodfetch_deliveries WHERE target = ? AND run_id = ?",
        )?;
        let existing: Option<i64> = stmt
            .query_map(duckdb::params![target, run_id], |r| r.get(0))?
            .next()
            .transpose()?;
        Ok(existing.and_then(|v| u64::try_from(v).ok()))
    }

    fn check_and_bump_fence(
        &self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<Option<u64>, DuckDbError> {
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            "SELECT run_epoch FROM _goodfetch_deliveries WHERE target = ? AND run_id = ?",
        )?;
        let existing: Option<i64> = stmt
            .query_map(duckdb::params![config.target, &run.run_id], |r| r.get(0))?
            .next()
            .transpose()?;
        match existing {
            None => {
                self.conn.execute(
                    "INSERT INTO _goodfetch_deliveries (target, run_id, run_epoch) VALUES (?, ?, ?)",
                    duckdb::params![config.target, &run.run_id, epoch_i64],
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
                        duckdb::params![epoch_i64, config.target, &run.run_id],
                    )?;
                    let write_q = quote_ident(&schema::write_table(config.target, config.mode));
                    let affected_keys: Vec<(String, String)> = if config.mode == WriteMode::History
                    {
                        let mut key_stmt = self.conn.prepare(&format!(
                            "SELECT DISTINCT _goodfetch_dataset, _goodfetch_key
                                 FROM {write_q}
                                 WHERE _goodfetch_run_id = ?
                                   AND _goodfetch_run_epoch < ?
                                   AND _goodfetch_key IS NOT NULL"
                        ))?;
                        key_stmt
                            .query_map(duckdb::params![&run.run_id, epoch_i64], |r| {
                                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                            })?
                            .collect::<Result<Vec<_>, _>>()?
                    } else {
                        Vec::new()
                    };
                    self.conn.execute(
                        &format!(
                            "DELETE FROM {write_q} WHERE _goodfetch_run_id = ? AND _goodfetch_run_epoch < ?"
                        ),
                        duckdb::params![&run.run_id, epoch_i64],
                    )?;
                    self.conn.execute(
                        "DELETE FROM _goodfetch_delivery_log WHERE target = ? AND run_id = ? AND run_epoch < ?",
                        duckdb::params![config.target, &run.run_id, epoch_i64],
                    )?;
                    if config.mode == WriteMode::History {
                        reopen_duckdb_history_keys(&self.conn, &write_q, &affected_keys)?;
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

impl RowStoreDialect for DuckDbDialect {
    type Error = DuckDbError;

    fn on_mode_changed(&mut self) {
        self.tables_ensured = false;
    }

    fn ensure_ready(&mut self, config: &RowStoreConfig<'_>) -> Result<(), DuckDbError> {
        if self.tables_ensured {
            return Ok(());
        }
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
        create_duckdb_table(&self.conn, config.target)?;
        if config.mode == WriteMode::Replace {
            create_duckdb_table(&self.conn, &schema::staging_table(config.target))?;
        }
        self.tables_ensured = true;
        Ok(())
    }

    fn load_schema(&mut self, config: &RowStoreConfig<'_>) -> Result<TableSchema, DuckDbError> {
        let table = schema::write_table(config.target, config.mode);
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
        Ok(TableSchema::from_existing(&existing))
    }

    fn probe_and_fence(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<Probe, DuckDbError> {
        if run.run_id.is_empty() {
            // Ad-hoc `sink.probe` / `sink.list` outside any Run stays strictly
            // read-only with zero writes to `_goodfetch_deliveries`.
            let _: i64 = self.conn.query_row("SELECT 1", [], |r| r.get(0))?;
            return Ok(Probe {
                class: GuaranteeClass::Fenced,
                delivered: BTreeMap::new(),
                superseded_by: None,
            });
        }

        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let res = (|| {
            if let Some(newer) = self.check_and_bump_fence(config, run)? {
                return Ok::<_, DuckDbError>((BTreeMap::new(), Some(newer)));
            }
            let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
            let mut stmt = self.conn.prepare(
                "SELECT dataset, MAX(record_number)
                 FROM _goodfetch_delivery_log
                 WHERE target = ? AND run_id = ? AND run_epoch = ?
                 GROUP BY dataset",
            )?;
            let mut delivered = BTreeMap::new();
            let rows = stmt.query_map(
                duckdb::params![config.target, &run.run_id, epoch_i64],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )?;
            for row in rows {
                let (ds, max_num) = row?;
                if let Ok(num) = u64::try_from(max_num) {
                    delivered.insert(ds, num);
                }
            }
            Ok((delivered, None))
        })();
        match res {
            Ok((delivered, Some(newer))) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Ok(Probe {
                    class: GuaranteeClass::Fenced,
                    delivered,
                    superseded_by: Some(newer),
                })
            }
            Ok((delivered, None)) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(Probe {
                    class: GuaranteeClass::Fenced,
                    delivered,
                    superseded_by: None,
                })
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    fn apply_batch(
        &mut self,
        config: &RowStoreConfig<'_>,
        batch: &Batch,
        schema: &TableSchema,
        prepared: &PreparedBatch<'_>,
    ) -> Result<Written, DuckDbError> {
        let write_table = schema::write_table(config.target, config.mode);

        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let outcome = (|| {
            if let Some(newer) = self.check_and_bump_fence(config, &batch.run)? {
                return Ok(Written::Superseded { run_epoch: newer });
            }
            self.apply_changes(&write_table, &prepared.changes)?;
            if config.mode == WriteMode::Replace {
                self.apply_changes(config.target, &prepared.changes)?;
            }
            let epoch_i64 = i64::try_from(batch.run.run_epoch).unwrap_or(i64::MAX);
            let existing_ids =
                fetch_existing_delivery_ids(&self.conn, config.target, &prepared.rows)?;
            let mut seen_in_batch = HashSet::with_capacity(prepared.rows.len());
            let mut newly_logged_records: Vec<&Delivered> = Vec::with_capacity(prepared.rows.len());
            let mut admitted_ids: HashSet<&str> = HashSet::with_capacity(prepared.rows.len());
            let mut logged_append_candidates: Vec<&str> = Vec::new();
            for (record, row_opt) in &prepared.rows {
                let id = record.delivery_id.as_str();
                if !seen_in_batch.insert(id) {
                    continue;
                }
                if existing_ids.contains(id) {
                    if config.mode == WriteMode::Append && row_opt.is_some() {
                        logged_append_candidates.push(id);
                    }
                    continue;
                }
                newly_logged_records.push(record);
                admitted_ids.insert(id);
            }
            if !logged_append_candidates.is_empty() {
                let write_q = quote_ident(&write_table);
                let present_in_target =
                    fetch_existing_target_ids(&self.conn, &write_q, &logged_append_candidates)?;
                for id in logged_append_candidates {
                    if !present_in_target.contains(id) {
                        admitted_ids.insert(id);
                    }
                }
            }
            if !newly_logged_records.is_empty() {
                append_delivery_log(
                    &self.conn,
                    config.target,
                    &batch.run.run_id,
                    epoch_i64,
                    &batch.dataset,
                    &newly_logged_records,
                )?;
            }
            if !admitted_ids.is_empty() {
                let planned =
                    plan_admitted_rows(config.mode, &prepared.rows, |id| admitted_ids.contains(id));
                append_duckdb_rows(
                    &self.conn,
                    &write_table,
                    config.mode,
                    &batch.run,
                    &batch.dataset,
                    schema,
                    planned,
                )?;
            }
            Ok::<_, DuckDbError>(Written::Delivered)
        })();

        match outcome {
            Ok(written) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(written)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    fn finish_replace(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<ReplaceOutcome, DuckDbError> {
        let target_q = quote_ident(config.target);
        let staging = schema::staging_table(config.target);
        let staging_q = quote_ident(&staging);
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let outcome = (|| {
            if let Some(newer) = self.check_and_bump_fence(config, run)? {
                return Ok(ReplaceOutcome::Superseded { run_epoch: newer });
            }
            let prev: Option<i64> = self
                .conn
                .prepare("SELECT run_epoch FROM _goodfetch_swaps WHERE target = ? AND run_id = ?")?
                .query_map(duckdb::params![config.target, &run.run_id], |r| r.get(0))?
                .next()
                .transpose()?;
            if let Some(p) = prev {
                if p > epoch_i64 {
                    return Ok(ReplaceOutcome::Superseded {
                        run_epoch: u64::try_from(p).unwrap_or(u64::MAX),
                    });
                }
                if p == epoch_i64 {
                    return Ok(ReplaceOutcome::Swapped { rows: 0 });
                }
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
                duckdb::params![config.target, &run.run_id, epoch_i64],
            )?;
            Ok::<_, DuckDbError>(ReplaceOutcome::Swapped {
                rows: u64::try_from(inserted).unwrap_or(u64::MAX),
            })
        })();
        match outcome {
            Ok(ReplaceOutcome::Superseded { run_epoch }) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Ok(ReplaceOutcome::Superseded { run_epoch })
            }
            Ok(swapped) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(swapped)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    fn current_epoch(
        &mut self,
        config: &RowStoreConfig<'_>,
        run_id: &str,
    ) -> Result<Option<u64>, DuckDbError> {
        self.current_epoch_readonly(config.target, run_id)
    }

    fn rejected_record(reason: String) -> DuckDbError {
        DuckDbError::RejectedRecord(reason)
    }

    fn map_failure(&self, error: DuckDbError) -> Failure {
        map_duckdb_error(error)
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

/// For each `(dataset, key)` whose stale-epoch rows were deleted on takeover,
/// reopens its single latest remaining version in portable order only when no
/// open version (`_goodfetch_valid_to IS NULL`) remains.
fn reopen_duckdb_history_keys(
    conn: &Connection,
    write_q: &str,
    affected_keys: &[(String, String)],
) -> Result<(), DuckDbError> {
    if affected_keys.is_empty() {
        return Ok(());
    }
    let mut has_open = conn.prepare(&format!(
        "SELECT 1 FROM {write_q}
         WHERE _goodfetch_dataset = ?
           AND _goodfetch_key = ?
           AND _goodfetch_valid_to IS NULL
         LIMIT 1"
    ))?;
    let mut latest_closed = conn.prepare(&format!(
        "SELECT _goodfetch_delivery_id FROM {write_q}
         WHERE _goodfetch_dataset = ?
           AND _goodfetch_key = ?
         ORDER BY _goodfetch_valid_to DESC,
                  _goodfetch_valid_from DESC,
                  _goodfetch_record_number DESC,
                  _goodfetch_delivery_id DESC
         LIMIT 1"
    ))?;
    let mut reopen = conn.prepare(&format!(
        "UPDATE {write_q}
         SET _goodfetch_valid_to = NULL
         WHERE _goodfetch_delivery_id = ?"
    ))?;
    for (dataset, key) in affected_keys {
        let open_exists: Option<i64> = has_open
            .query_map(duckdb::params![dataset, key], |r| r.get(0))?
            .next()
            .transpose()?;
        if open_exists.is_some() {
            continue;
        }
        let winner: Option<String> = latest_closed
            .query_map(duckdb::params![dataset, key], |r| r.get(0))?
            .next()
            .transpose()?;
        if let Some(delivery_id) = winner {
            reopen.execute([delivery_id])?;
        }
    }
    Ok(())
}

/// Maximum bind parameters per `IN (?, ...)` lookup/delete chunk.
const SQL_IN_CHUNK_SIZE: usize = 512;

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

fn fetch_existing_target_ids(
    conn: &Connection,
    write_q: &str,
    ids: &[&str],
) -> Result<HashSet<String>, DuckDbError> {
    let mut existing = HashSet::new();
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT _goodfetch_delivery_id FROM {write_q}
             WHERE _goodfetch_delivery_id IN ({placeholders})"
        );
        let params: Vec<DuckValue> = chunk
            .iter()
            .map(|id| DuckValue::Text((*id).to_owned()))
            .collect();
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
    admitted: &[&Delivered],
) -> Result<(), DuckDbError> {
    let mut appender = conn.appender("_goodfetch_delivery_log")?;
    for record in admitted {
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
    run_id_scope: Option<&str>,
    dataset: &str,
    keys: &[&str],
) -> Result<(), DuckDbError> {
    for chunk in keys.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let (sql, mut params) = if let Some(run_id) = run_id_scope {
            let mut p: Vec<DuckValue> = Vec::with_capacity(chunk.len() + 2);
            p.push(DuckValue::Text(run_id.to_owned()));
            p.push(DuckValue::Text(dataset.to_owned()));
            (
                format!(
                    "DELETE FROM {table_q}
                     WHERE _goodfetch_run_id = ?
                       AND _goodfetch_dataset = ?
                       AND _goodfetch_key IN ({placeholders})"
                ),
                p,
            )
        } else {
            let mut p: Vec<DuckValue> = Vec::with_capacity(chunk.len() + 1);
            p.push(DuckValue::Text(dataset.to_owned()));
            (
                format!(
                    "DELETE FROM {table_q}
                     WHERE _goodfetch_dataset = ?
                       AND _goodfetch_key IN ({placeholders})"
                ),
                p,
            )
        };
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

fn prepare_duckdb_mode_rows<'a>(
    conn: &Connection,
    table_q: &str,
    mode: WriteMode,
    run: &RunCopy,
    dataset: &str,
    planned: PlannedBatch<'a>,
) -> Result<Vec<crate::row_store::PlannedRow<'a>>, DuckDbError> {
    let mut rows = planned.rows;
    if rows.is_empty() {
        return Ok(rows);
    }

    match mode {
        WriteMode::Append => {}
        WriteMode::Upsert | WriteMode::Replace => {
            let unique_keys: Vec<&str> =
                rows.iter().filter_map(|r| r.key_text.as_deref()).collect();
            if !unique_keys.is_empty() {
                let run_scope = (mode == WriteMode::Replace).then_some(run.run_id.as_str());
                delete_existing_keys(conn, table_q, run_scope, dataset, &unique_keys)?;
            }
        }
        WriteMode::InsertOnly => {
            let unique_keys: Vec<&str> =
                rows.iter().filter_map(|r| r.key_text.as_deref()).collect();
            if !unique_keys.is_empty() {
                let existing = fetch_existing_keys(conn, table_q, dataset, &unique_keys)?;
                rows.retain(|pending| {
                    pending
                        .key_text
                        .as_deref()
                        .is_none_or(|key| !existing.contains(key))
                });
            }
        }
        WriteMode::History => {
            if !planned.history_closes.is_empty() {
                for chunk in planned.history_closes.chunks(SQL_IN_CHUNK_SIZE / 2) {
                    let values_sql = vec!["(?, ?)"; chunk.len()].join(", ");
                    let sql = format!(
                        "UPDATE {table_q} AS t
                         SET _goodfetch_valid_to = v.valid_to
                         FROM (VALUES {values_sql}) AS v(k, valid_to)
                         WHERE t._goodfetch_dataset = ?
                           AND t._goodfetch_key = v.k
                           AND t._goodfetch_valid_to IS NULL"
                    );
                    let mut params: Vec<DuckValue> = Vec::with_capacity(chunk.len() * 2 + 1);
                    for (key, first_committed_at) in chunk {
                        params.push(DuckValue::Text(key.clone()));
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
    planned: PlannedBatch<'_>,
) -> Result<(), DuckDbError> {
    let table_q = quote_ident(table);
    let rows = prepare_duckdb_mode_rows(conn, &table_q, mode, run, dataset, planned)?;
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
        Vec::with_capacity(CANONICAL_SYSTEM_COLUMNS.len() + data_col_list.len());
    active_cols.extend_from_slice(&CANONICAL_SYSTEM_COLUMNS);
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
