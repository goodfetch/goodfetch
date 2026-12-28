//! The in-binary SQLite Sink (`SqliteSink = RowStoreSink<SqliteDialect>`,
//! ADRs 0008, 0026, 0103, 0127 and 0129): each Record is a row of the target
//! table with all 11 canonical `_goodfetch_*` system columns and normalized
//! `snake_case` typed field columns, and three unified metadata tables
//! (`_goodfetch_deliveries`, `_goodfetch_delivery_log`, `_goodfetch_swaps`).
//! Every batch checks the fence, evolves the table per `schema.contract` and
//! `schema.flatten`, admits delivery IDs, and writes its rows in one
//! `IMMEDIATE` transaction using `prepare_cached` statements (`F6.transactions == 1`).

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use goodfetch_engine::sqlite_store::has_table;
use goodfetch_protocol::foxhound::sink::{SinkSchema, WriteMode};
use rusqlite::types::Value as SqlValue;
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params_from_iter,
};

use crate::contract::{Batch, Failure, FailureKind, GuaranteeClass, Probe, RunCopy, Written};
use crate::row_store::{
    CANONICAL_SYSTEM_COLUMNS, PlannedRow, ReplaceOutcome, RowStoreConfig, RowStoreDialect,
    RowStoreSink, conflict_key_columns, plan_admitted_rows,
};
use crate::schema::{
    ColumnType, ColumnValue, PreparedBatch, SchemaChange, TableSchema, quote_ident as quoted,
    write_table,
};

#[cfg(test)]
mod tests;

/// A failure from the SQLite Sink before translation into [`Failure`].
#[derive(Debug, thiserror::Error)]
pub enum SqliteError {
    /// SQLite returned an error.
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    /// The Sink's `freeze` schema contract or keyed-mode check refused a Record (ADR 0026).
    #[error("schema contract `freeze` refused Record: {0}")]
    SchemaFrozen(String),
    /// A concurrent writer added or altered a column with an incompatible
    /// SQLite type before this batch acquired the write transaction.
    #[error("SQLite table schema drifted concurrently on column `{0}`")]
    SchemaDrift(String),
}

/// SQLite SQL dialect beneath [`RowStoreSink`].
pub struct SqliteDialect {
    connection: Connection,
    tables_ensured: bool,
    cached_insert_sql: Option<(usize, String)>,
}

impl fmt::Debug for SqliteDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteDialect")
            .field("tables_ensured", &self.tables_ensured)
            .finish_non_exhaustive()
    }
}

/// A SQLite database a crawl delivers Records into (type alias over
/// [`RowStoreSink<SqliteDialect>`]).
pub type SqliteSink = RowStoreSink<SqliteDialect>;

impl SqliteSink {
    /// The Sink delivering into the table `target` of the database
    /// `connection` opened, made at the first probe, under `append` and
    /// `evolve`.
    #[must_use]
    pub fn new(connection: Connection, target: &str) -> Self {
        Self::from_dialect(
            SqliteDialect {
                connection,
                tables_ensured: false,
                cached_insert_sql: None,
            },
            target.to_owned(),
            WriteMode::Append,
            SinkSchema::default(),
        )
    }

    /// The same Sink under the write mode `mode`.
    #[must_use]
    pub fn with_mode(mut self, mode: WriteMode) -> Self {
        self.set_mode(mode);
        self
    }

    /// The same Sink with `schema` (`schema.contract` and `schema.flatten`,
    /// ADR 0026).
    #[must_use]
    pub fn with_schema(mut self, schema: SinkSchema) -> Self {
        self.set_schema_settings(schema);
        self
    }

    /// Borrows the SQLite connection backing this Sink.
    #[must_use]
    pub const fn connection(&self) -> &Connection {
        &self.dialect().connection
    }

    /// The highest `run_epoch` already recorded in `_goodfetch_deliveries` for
    /// `run_id` against this Sink's target, if any. Used by post-Run delivery
    /// operations (`sink.deliver`) so redelivering or replaying does not raise
    /// the epoch above already-delivered rows and wipe them.
    #[must_use]
    pub fn current_epoch(&self, run_id: &str) -> Option<u64> {
        self.dialect().current_epoch_readonly(self.target(), run_id)
    }
}

impl SqliteDialect {
    fn current_epoch_readonly(&self, target: &str, run_id: &str) -> Option<u64> {
        if !has_table(&self.connection, "_goodfetch_deliveries").ok()? {
            return None;
        }
        let epoch: Option<i64> = self
            .connection
            .prepare_cached(
                "SELECT run_epoch FROM _goodfetch_deliveries WHERE target = ?1 AND run_id = ?2",
            )
            .ok()?
            .query_row((target, run_id), |row| row.get(0))
            .optional()
            .ok()?;
        epoch.and_then(|value| u64::try_from(value).ok())
    }

    fn create_data_table(
        &self,
        name: &str,
        table_quoted: &str,
        mode: WriteMode,
        keyed: bool,
    ) -> rusqlite::Result<()> {
        self.connection.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table_quoted} (
                 _goodfetch_delivery_id TEXT NOT NULL PRIMARY KEY,
                 _goodfetch_dataset TEXT NOT NULL,
                 _goodfetch_record_number INTEGER NOT NULL,
                 _goodfetch_run_id TEXT NOT NULL,
                 _goodfetch_run_epoch INTEGER NOT NULL,
                 _goodfetch_committed_at TEXT NOT NULL,
                 _goodfetch_meta TEXT,
                 _goodfetch_key TEXT,
                 _goodfetch_deleted INTEGER NOT NULL DEFAULT 0,
                 _goodfetch_valid_from TEXT,
                 _goodfetch_valid_to TEXT
             ) STRICT;"
        ))?;
        ensure_indexes(&self.connection, name, table_quoted, mode, keyed)
    }
}

impl RowStoreDialect for SqliteDialect {
    type Error = SqliteError;

    fn on_mode_changed(&mut self) {
        self.tables_ensured = false;
        self.cached_insert_sql = None;
    }

    fn ensure_ready(&mut self, config: &RowStoreConfig<'_>) -> Result<(), SqliteError> {
        if self.tables_ensured {
            return Ok(());
        }
        self.connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS _goodfetch_deliveries (
                 target TEXT NOT NULL,
                 run_id TEXT NOT NULL,
                 run_epoch INTEGER NOT NULL,
                 PRIMARY KEY (target, run_id)
             ) STRICT, WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS _goodfetch_delivery_log (
                 target TEXT NOT NULL,
                 delivery_id TEXT NOT NULL,
                 run_id TEXT NOT NULL,
                 run_epoch INTEGER NOT NULL,
                 dataset TEXT NOT NULL,
                 record_number INTEGER NOT NULL,
                 PRIMARY KEY (target, delivery_id)
             ) STRICT, WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS idx_gf_delivery_log_run
                 ON _goodfetch_delivery_log (target, run_id, run_epoch, dataset, record_number);
             CREATE TABLE IF NOT EXISTS _goodfetch_swaps (
                 target TEXT NOT NULL,
                 run_id TEXT NOT NULL,
                 run_epoch INTEGER NOT NULL,
                 PRIMARY KEY (target, run_id)
             ) STRICT, WITHOUT ROWID;",
        )?;
        let keyed = config.mode != WriteMode::Append;
        if config.mode == WriteMode::Replace {
            let target_quoted = quoted(config.target);
            self.create_data_table(config.target, &target_quoted, config.mode, false)?;
            let staging_name = write_table(config.target, config.mode);
            let staging_quoted = quoted(&staging_name);
            self.create_data_table(&staging_name, &staging_quoted, config.mode, true)?;
        } else {
            let target_quoted = quoted(config.target);
            self.create_data_table(config.target, &target_quoted, config.mode, keyed)?;
        }
        self.tables_ensured = true;
        Ok(())
    }

    fn load_schema(&mut self, config: &RowStoreConfig<'_>) -> Result<TableSchema, SqliteError> {
        self.cached_insert_sql = None;
        let written_name = write_table(config.target, config.mode);
        let existing_user: Vec<(String, ColumnType)> =
            read_table_columns(&self.connection, &written_name)?
                .into_iter()
                .filter(|(name, _)| !name.starts_with("_goodfetch_"))
                .map(|(name, sql_type)| (name, ColumnType::from_sqlite_type(&sql_type)))
                .collect();
        Ok(TableSchema::from_existing(&existing_user))
    }

    fn probe_and_fence(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<Probe, SqliteError> {
        if run.run_id.is_empty() {
            // Ad-hoc `sink.probe` / `sink.list` outside any Run stays strictly
            // read-only with zero writes to `_goodfetch_deliveries`.
            let _: i64 = self
                .connection
                .prepare_cached("SELECT 1")?
                .query_row([], |row| row.get(0))?;
            return Ok(Probe {
                class: GuaranteeClass::Fenced,
                delivered: BTreeMap::new(),
                superseded_by: None,
            });
        }

        let written_name = write_table(config.target, config.mode);
        let written_quoted = quoted(&written_name);
        let run_epoch = integer(run.run_epoch);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(newer) = check_and_bump_fence(
            &transaction,
            config.target,
            &written_quoted,
            config.mode,
            &run.run_id,
            run_epoch,
        )? {
            return Ok(Probe {
                class: GuaranteeClass::Fenced,
                delivered: BTreeMap::new(),
                superseded_by: Some(newer),
            });
        }
        let delivered = {
            let mut positions = transaction.prepare_cached(
                "SELECT dataset, MAX(record_number)
                 FROM _goodfetch_delivery_log
                 WHERE target = ?1 AND run_id = ?2 AND run_epoch = ?3
                 GROUP BY dataset",
            )?;
            positions
                .query_map((config.target, &run.run_id, run_epoch), |row| {
                    let last: i64 = row.get(1)?;
                    Ok((row.get(0)?, u64::try_from(last).unwrap_or_default()))
                })?
                .collect::<rusqlite::Result<BTreeMap<String, u64>>>()?
        };
        transaction.commit()?;
        Ok(Probe {
            class: GuaranteeClass::Fenced,
            delivered,
            superseded_by: None,
        })
    }

    fn apply_batch(
        &mut self,
        config: &RowStoreConfig<'_>,
        batch: &Batch,
        schema: &TableSchema,
        prepared: &PreparedBatch<'_>,
    ) -> Result<Written, SqliteError> {
        let written_name = write_table(config.target, config.mode);
        let written_quoted = quoted(&written_name);
        let keyed = config.mode != WriteMode::Append;
        let run_epoch = integer(batch.run.run_epoch);
        let user_columns = schema.columns();

        if !prepared.changes.is_empty() {
            self.cached_insert_sql = None;
        }
        let mut built_sql = None;
        let insert_sql: &str = match &self.cached_insert_sql {
            Some((col_count, sql)) if *col_count == user_columns.len() => sql.as_str(),
            _ => built_sql.insert(build_insert_sql(
                &written_quoted,
                config.mode,
                &user_columns,
            )),
        };

        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(newer) = check_and_bump_fence(
            &transaction,
            config.target,
            &written_quoted,
            config.mode,
            &batch.run.run_id,
            run_epoch,
        )? {
            return Ok(Written::Superseded { run_epoch: newer });
        }
        {
            apply_changes(
                &transaction,
                &written_name,
                &written_quoted,
                config.mode,
                keyed,
                &prepared.changes,
            )?;

            let mut admit = transaction.prepare_cached(
                "INSERT OR IGNORE INTO _goodfetch_delivery_log
                     (target, delivery_id, run_id, run_epoch, dataset, record_number)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut admitted: HashSet<&str> = HashSet::with_capacity(prepared.rows.len());
            for (record, row_opt) in &prepared.rows {
                let inserted = admit.execute((
                    config.target,
                    record.delivery_id.as_str(),
                    &batch.run.run_id,
                    run_epoch,
                    &batch.dataset,
                    integer(record.number),
                ))?;
                if inserted > 0 {
                    admitted.insert(record.delivery_id.as_str());
                } else if config.mode == WriteMode::Append && row_opt.is_some() {
                    let present: Option<i64> = transaction
                        .prepare_cached(&format!(
                            "SELECT 1 FROM {written_quoted} WHERE _goodfetch_delivery_id = ?1 LIMIT 1"
                        ))?
                        .query_row([record.delivery_id.as_str()], |row| row.get(0))
                        .optional()?;
                    if present.is_none() {
                        admitted.insert(record.delivery_id.as_str());
                    }
                }
            }

            let planned =
                plan_admitted_rows(config.mode, &prepared.rows, |id| admitted.contains(id));

            if config.mode == WriteMode::History && !planned.history_closes.is_empty() {
                let mut close_stmt = transaction.prepare_cached(&format!(
                    "UPDATE {written_quoted}
                     SET _goodfetch_valid_to = ?1
                     WHERE _goodfetch_dataset = ?2
                       AND _goodfetch_key = ?3
                       AND _goodfetch_valid_to IS NULL"
                ))?;
                for (key_text, first_committed_at) in &planned.history_closes {
                    close_stmt.execute((*first_committed_at, &batch.dataset, key_text))?;
                }
            }

            if !planned.rows.is_empty() {
                let mut insert = transaction.prepare_cached(insert_sql)?;
                for row in &planned.rows {
                    let params = row_params(batch, config.mode, run_epoch, row, &user_columns);
                    insert.execute(params_from_iter(&params))?;
                }
            }
        }
        transaction.commit()?;
        if let Some(sql) = built_sql {
            self.cached_insert_sql = Some((user_columns.len(), sql));
        }
        Ok(Written::Delivered)
    }

    fn finish_replace(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<ReplaceOutcome, SqliteError> {
        let target_quoted = quoted(config.target);
        let written_name = write_table(config.target, WriteMode::Replace);
        let written_quoted = quoted(&written_name);
        let run_epoch = integer(run.run_epoch);

        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(newer) = check_and_bump_fence(
            &transaction,
            config.target,
            &written_quoted,
            WriteMode::Replace,
            &run.run_id,
            run_epoch,
        )? {
            return Ok(ReplaceOutcome::Superseded { run_epoch: newer });
        }
        let swapped: Option<i64> = transaction
            .prepare_cached(
                "SELECT run_epoch FROM _goodfetch_swaps WHERE target = ?1 AND run_id = ?2",
            )?
            .query_row((config.target, &run.run_id), |row| row.get(0))
            .optional()?;
        if let Some(prev) = swapped {
            if prev > run_epoch {
                return Ok(ReplaceOutcome::Superseded {
                    run_epoch: u64::try_from(prev).unwrap_or(u64::MAX),
                });
            }
            if prev == run_epoch {
                transaction.commit()?;
                return Ok(ReplaceOutcome::Swapped { rows: 0 });
            }
        }

        let columns =
            sync_target_columns(&transaction, &written_name, config.target, &target_quoted)?;
        let col_list: String = columns
            .iter()
            .map(|c| quoted(c))
            .collect::<Vec<_>>()
            .join(", ");
        transaction.execute_batch(&format!("DELETE FROM {target_quoted}"))?;
        let rows = transaction
            .prepare_cached(&format!(
                "INSERT INTO {target_quoted} ({col_list}) SELECT {col_list} FROM {written_quoted}
                 WHERE _goodfetch_run_id = ?1 AND _goodfetch_run_epoch = ?2
                 ORDER BY _goodfetch_dataset, _goodfetch_record_number"
            ))?
            .execute((&run.run_id, run_epoch))?;
        transaction
            .prepare_cached(&format!(
                "DELETE FROM {written_quoted} WHERE _goodfetch_run_id = ?1"
            ))?
            .execute([&run.run_id])?;
        transaction
            .prepare_cached(
                "INSERT INTO _goodfetch_swaps (target, run_id, run_epoch) VALUES (?1, ?2, ?3)
                 ON CONFLICT (target, run_id) DO UPDATE SET run_epoch = excluded.run_epoch",
            )?
            .execute((config.target, &run.run_id, run_epoch))?;
        transaction.commit()?;
        Ok(ReplaceOutcome::Swapped {
            rows: u64::try_from(rows).unwrap_or(u64::MAX),
        })
    }

    fn current_epoch(
        &mut self,
        config: &RowStoreConfig<'_>,
        run_id: &str,
    ) -> Result<Option<u64>, SqliteError> {
        Ok(self.current_epoch_readonly(config.target, run_id))
    }

    fn rejected_record(reason: String) -> SqliteError {
        SqliteError::SchemaFrozen(reason)
    }

    fn is_schema_drift(&self, error: &SqliteError) -> bool {
        matches!(error, SqliteError::SchemaDrift(_))
    }

    fn map_failure(&self, error: SqliteError) -> Failure {
        match error {
            SqliteError::SchemaFrozen(reason) => Failure::new(FailureKind::RejectedRecords, reason),
            SqliteError::SchemaDrift(column) => Failure::new(
                FailureKind::Transient,
                format!("SQLite table schema drifted concurrently on column `{column}`"),
            ),
            SqliteError::Sqlite(error) => {
                let kind = match &error {
                    rusqlite::Error::SqliteFailure(failure, _) => kind(failure.code),
                    _ => FailureKind::Unrecognized,
                };
                Failure::new(kind, error.to_string())
            }
        }
    }
}

/// Builds the `INSERT` statement for all 11 canonical system columns plus
/// `user_columns` under `mode`.
fn build_insert_sql(
    written_quoted: &str,
    mode: WriteMode,
    user_columns: &[(&str, ColumnType)],
) -> String {
    let mut names: Vec<String> = CANONICAL_SYSTEM_COLUMNS
        .iter()
        .map(|c| (*c).to_owned())
        .collect();
    for (name, _) in user_columns {
        names.push(quoted(name));
    }
    let col_list = names.join(", ");
    let total = CANONICAL_SYSTEM_COLUMNS.len() + user_columns.len();
    let placeholders: Vec<String> = (1..=total).map(|i| format!("?{i}")).collect();
    let val_list = placeholders.join(", ");
    let identity = conflict_key_columns(mode).join(", ");
    match mode {
        WriteMode::Append | WriteMode::History => format!(
            "INSERT INTO {written_quoted} ({col_list}) VALUES ({val_list})
             ON CONFLICT (_goodfetch_delivery_id) DO NOTHING"
        ),
        WriteMode::Upsert | WriteMode::Replace => {
            let mut sets = vec![
                "_goodfetch_delivery_id = excluded._goodfetch_delivery_id".to_owned(),
                "_goodfetch_dataset = excluded._goodfetch_dataset".to_owned(),
                "_goodfetch_record_number = excluded._goodfetch_record_number".to_owned(),
                "_goodfetch_run_id = excluded._goodfetch_run_id".to_owned(),
                "_goodfetch_run_epoch = excluded._goodfetch_run_epoch".to_owned(),
                "_goodfetch_committed_at = excluded._goodfetch_committed_at".to_owned(),
                "_goodfetch_meta = excluded._goodfetch_meta".to_owned(),
                "_goodfetch_deleted = excluded._goodfetch_deleted".to_owned(),
            ];
            for (name, _) in user_columns {
                let q = quoted(name);
                sets.push(format!("{q} = excluded.{q}"));
            }
            format!(
                "INSERT INTO {written_quoted} ({col_list}) VALUES ({val_list})
                 ON CONFLICT ({identity}) WHERE _goodfetch_key IS NOT NULL
                 DO UPDATE SET {}",
                sets.join(", ")
            )
        }
        WriteMode::InsertOnly => format!(
            "INSERT INTO {written_quoted} ({col_list}) VALUES ({val_list}) ON CONFLICT DO NOTHING"
        ),
    }
}

/// Creates the mode's unique index(es) on `table`.
fn ensure_indexes(
    connection: &Connection,
    name: &str,
    table: &str,
    mode: WriteMode,
    keyed: bool,
) -> rusqlite::Result<()> {
    if !keyed {
        return Ok(());
    }
    let key_index = quoted(&format!("{name}__goodfetch_key"));
    if mode == WriteMode::History {
        connection.execute_batch(&format!(
            "DROP INDEX IF EXISTS {key_index};
             CREATE UNIQUE INDEX IF NOT EXISTS {current} ON {table}
                 (_goodfetch_dataset, _goodfetch_key)
                 WHERE _goodfetch_key IS NOT NULL AND _goodfetch_valid_to IS NULL;",
            current = quoted(&format!("{name}__goodfetch_current")),
        ))
    } else {
        let identity = conflict_key_columns(mode).join(", ");
        connection.execute_batch(&format!(
            "CREATE UNIQUE INDEX IF NOT EXISTS {key_index} ON {table}
                 ({identity}) WHERE _goodfetch_key IS NOT NULL;",
        ))
    }
}

/// Atomically checks and bumps the Run-epoch fence in `_goodfetch_deliveries`,
/// cleaning stale-epoch entries and reopening affected `history` versions on
/// takeover.
fn check_and_bump_fence(
    transaction: &Transaction<'_>,
    target: &str,
    written_quoted: &str,
    mode: WriteMode,
    run_id: &str,
    run_epoch: i64,
) -> rusqlite::Result<Option<u64>> {
    let current: Option<i64> = transaction
        .prepare_cached(
            "SELECT run_epoch FROM _goodfetch_deliveries WHERE target = ?1 AND run_id = ?2",
        )?
        .query_row((target, run_id), |row| row.get(0))
        .optional()?;
    match current {
        None => {
            transaction
                .prepare_cached(
                    "INSERT INTO _goodfetch_deliveries (target, run_id, run_epoch)
                     VALUES (?1, ?2, ?3)",
                )?
                .execute((target, run_id, run_epoch))?;
            Ok(None)
        }
        Some(cur) if cur > run_epoch => Ok(Some(u64::try_from(cur).unwrap_or(u64::MAX))),
        Some(cur) => {
            if run_epoch > cur {
                transaction
                    .prepare_cached(
                        "UPDATE _goodfetch_deliveries SET run_epoch = ?3
                         WHERE target = ?1 AND run_id = ?2",
                    )?
                    .execute((target, run_id, run_epoch))?;
                let affected_keys: Vec<(String, String)> = if mode == WriteMode::History {
                    transaction
                        .prepare_cached(&format!(
                            "SELECT DISTINCT _goodfetch_dataset, _goodfetch_key
                             FROM {written_quoted}
                             WHERE _goodfetch_run_id = ?1
                               AND _goodfetch_run_epoch < ?2
                               AND _goodfetch_key IS NOT NULL"
                        ))?
                        .query_map((run_id, run_epoch), |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect::<rusqlite::Result<_>>()?
                } else {
                    Vec::new()
                };
                transaction
                    .prepare_cached(&format!(
                        "DELETE FROM {written_quoted}
                         WHERE _goodfetch_run_id = ?1 AND _goodfetch_run_epoch < ?2"
                    ))?
                    .execute((run_id, run_epoch))?;
                transaction
                    .prepare_cached(
                        "DELETE FROM _goodfetch_delivery_log
                         WHERE target = ?1 AND run_id = ?2 AND run_epoch < ?3",
                    )?
                    .execute((target, run_id, run_epoch))?;
                if mode == WriteMode::History {
                    reopen_history_keys(transaction, written_quoted, &affected_keys)?;
                }
            }
            Ok(None)
        }
    }
}

/// For each `(dataset, key)` whose stale-epoch rows were deleted on takeover,
/// reopens its single latest remaining version (portable order, no `rowid`)
/// only when no open version (`_goodfetch_valid_to IS NULL`) remains.
fn reopen_history_keys(
    transaction: &Transaction<'_>,
    written_quoted: &str,
    affected_keys: &[(String, String)],
) -> rusqlite::Result<()> {
    if affected_keys.is_empty() {
        return Ok(());
    }
    let mut has_open = transaction.prepare_cached(&format!(
        "SELECT 1 FROM {written_quoted}
         WHERE _goodfetch_dataset = ?1
           AND _goodfetch_key = ?2
           AND _goodfetch_valid_to IS NULL
         LIMIT 1"
    ))?;
    let mut latest_closed = transaction.prepare_cached(&format!(
        "SELECT _goodfetch_delivery_id FROM {written_quoted}
         WHERE _goodfetch_dataset = ?1
           AND _goodfetch_key = ?2
         ORDER BY _goodfetch_valid_to DESC,
                  _goodfetch_valid_from DESC,
                  _goodfetch_record_number DESC,
                  _goodfetch_delivery_id DESC
         LIMIT 1"
    ))?;
    let mut reopen = transaction.prepare_cached(&format!(
        "UPDATE {written_quoted}
         SET _goodfetch_valid_to = NULL
         WHERE _goodfetch_delivery_id = ?1"
    ))?;
    for (dataset, key) in affected_keys {
        let open_exists: Option<i64> = has_open
            .query_row((dataset, key), |row| row.get(0))
            .optional()?;
        if open_exists.is_some() {
            continue;
        }
        let winner: Option<String> = latest_closed
            .query_row((dataset, key), |row| row.get(0))
            .optional()?;
        if let Some(delivery_id) = winner {
            reopen.execute([delivery_id])?;
        }
    }
    Ok(())
}

/// Reads `(name, declared_type)` for every column of `table_name`.
fn read_table_columns(
    connection: &Connection,
    table_name: &str,
) -> rusqlite::Result<Vec<(String, String)>> {
    connection
        .prepare_cached("SELECT name, type FROM pragma_table_info(?1) ORDER BY cid")?
        .query_map([table_name], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

/// Whether an existing SQLite `STRICT` column declared as `existing_sql_type`
/// losslessly accepts values bound for `incoming` without altering the table.
fn sqlite_type_accepts(existing_sql_type: &str, incoming: ColumnType) -> bool {
    existing_sql_type.eq_ignore_ascii_case(incoming.sqlite_type())
        || (existing_sql_type.eq_ignore_ascii_case("REAL") && incoming == ColumnType::Integer)
}

/// Applies `changes` to `table_name` inside `transaction`, adding columns
/// or atomically rebuilding the `STRICT` table on a column widening.
///
/// Inspects existing columns only when `changes` is non-empty (zero steady-state
/// overhead): skips columns already added concurrently with a compatible SQLite
/// type and returns [`SqliteError::SchemaDrift`] on an incompatible existing
/// column so [`RowStoreSink`] reloads the live schema and re-prepares cleanly.
fn apply_changes(
    transaction: &Transaction<'_>,
    table_name: &str,
    table_quoted: &str,
    mode: WriteMode,
    keyed: bool,
    changes: &[SchemaChange],
) -> Result<(), SqliteError> {
    if changes.is_empty() {
        return Ok(());
    }
    let mut existing: BTreeMap<String, String> = read_table_columns(transaction, table_name)?
        .into_iter()
        .collect();
    for change in changes {
        match change {
            SchemaChange::AddedColumn { name, column_type }
            | SchemaChange::AddedVariantColumn {
                name, column_type, ..
            } => {
                let sql_type = column_type.sqlite_type();
                if let Some(existing_type) = existing.get(name) {
                    if sqlite_type_accepts(existing_type, *column_type) {
                        continue;
                    }
                    return Err(SqliteError::SchemaDrift(name.clone()));
                }
                let col = quoted(name);
                transaction.execute_batch(&format!(
                    "ALTER TABLE {table_quoted} ADD COLUMN {col} {sql_type};"
                ))?;
                existing.insert(name.clone(), sql_type.to_owned());
                tracing::info!(
                    target: "goodfetch::sink::schema",
                    table = table_name,
                    column = name,
                    column_type = column_type.variant_suffix(),
                    "added column to Sink table"
                );
            }
            SchemaChange::WidenedColumn { name, from, to } => {
                let to_sql_type = to.sqlite_type();
                match existing.get(name) {
                    Some(existing_type) if existing_type.eq_ignore_ascii_case(to_sql_type) => {
                        continue;
                    }
                    Some(existing_type)
                        if existing_type.eq_ignore_ascii_case(from.sqlite_type()) => {}
                    _ => return Err(SqliteError::SchemaDrift(name.clone())),
                }
                widen_sqlite_column(
                    transaction,
                    table_name,
                    table_quoted,
                    mode,
                    keyed,
                    name,
                    *to,
                )?;
                existing.insert(name.clone(), to_sql_type.to_owned());
                tracing::info!(
                    target: "goodfetch::sink::schema",
                    table = table_name,
                    column = name,
                    from = from.variant_suffix(),
                    to = to.variant_suffix(),
                    "widened column in Sink table"
                );
            }
        }
    }
    Ok(())
}

/// Widens `column_name` in `STRICT` SQLite table `table_name` to `new_type`
/// atomically inside `transaction`.
fn widen_sqlite_column(
    transaction: &Transaction<'_>,
    table_name: &str,
    table_quoted: &str,
    mode: WriteMode,
    keyed: bool,
    column_name: &str,
    new_type: ColumnType,
) -> rusqlite::Result<()> {
    let existing = read_table_columns(transaction, table_name)?;
    let temp_name = format!("{table_name}__goodfetch_widen");
    let temp_quoted = quoted(&temp_name);
    let defs: Vec<String> = existing
        .iter()
        .map(|(name, sql_type)| {
            let ty = if name == column_name {
                new_type.sqlite_type()
            } else {
                sql_type.as_str()
            };
            let q = quoted(name);
            if name == "_goodfetch_delivery_id" {
                format!("{q} {ty} NOT NULL PRIMARY KEY")
            } else if name == "_goodfetch_deleted" {
                format!("{q} {ty} NOT NULL DEFAULT 0")
            } else if matches!(
                name.as_str(),
                "_goodfetch_dataset"
                    | "_goodfetch_record_number"
                    | "_goodfetch_run_id"
                    | "_goodfetch_run_epoch"
                    | "_goodfetch_committed_at"
            ) {
                format!("{q} {ty} NOT NULL")
            } else {
                format!("{q} {ty}")
            }
        })
        .collect();
    let names: Vec<String> = existing.iter().map(|(name, _)| quoted(name)).collect();
    let col_list = names.join(", ");
    transaction.execute_batch(&format!(
        "DROP TABLE IF EXISTS {temp_quoted};
         CREATE TABLE {temp_quoted} ({defs}) STRICT;
         INSERT INTO {temp_quoted} ({col_list}) SELECT {col_list} FROM {table_quoted};
         DROP TABLE {table_quoted};
         ALTER TABLE {temp_quoted} RENAME TO {table_quoted};",
        defs = defs.join(", "),
    ))?;
    ensure_indexes(transaction, table_name, table_quoted, mode, keyed)
}

/// Ensures `target_name` holds every column of `source_name` with matching
/// types before a `replace` swap copies staging rows into the target.
fn sync_target_columns(
    transaction: &Transaction<'_>,
    source_name: &str,
    target_name: &str,
    target_quoted: &str,
) -> rusqlite::Result<Vec<String>> {
    let source_cols = read_table_columns(transaction, source_name)?;
    let target_cols = read_table_columns(transaction, target_name)?;
    let target_map: BTreeMap<String, String> = target_cols.into_iter().collect();
    for (name, sql_type) in &source_cols {
        match target_map.get(name) {
            None => {
                let q = quoted(name);
                transaction.execute_batch(&format!(
                    "ALTER TABLE {target_quoted} ADD COLUMN {q} {sql_type};"
                ))?;
            }
            Some(existing_type) if existing_type != sql_type && sql_type == "REAL" => {
                widen_sqlite_column(
                    transaction,
                    target_name,
                    target_quoted,
                    WriteMode::Replace,
                    false,
                    name,
                    ColumnType::Float,
                )?;
            }
            Some(_) => {}
        }
    }
    Ok(source_cols.into_iter().map(|(name, _)| name).collect())
}

/// Converts a [`ColumnValue`] into SQLite's owned dynamic parameter value.
fn to_sql_value(value: &ColumnValue) -> SqlValue {
    match value {
        ColumnValue::Null => SqlValue::Null,
        ColumnValue::Bool(b) => SqlValue::Integer(i64::from(*b)),
        ColumnValue::Integer(i) => SqlValue::Integer(*i),
        ColumnValue::Float(f) => SqlValue::Real(*f),
        ColumnValue::Text(s) | ColumnValue::Json(s) => SqlValue::Text(s.clone()),
    }
}

/// Builds the parameter vector for a single Record insert: all 11 canonical
/// system columns followed by each user column in `user_columns`'s order.
fn row_params(
    batch: &Batch,
    mode: WriteMode,
    run_epoch: i64,
    planned: &PlannedRow<'_>,
    user_columns: &[(&str, ColumnType)],
) -> Vec<SqlValue> {
    let mut params = Vec::with_capacity(CANONICAL_SYSTEM_COLUMNS.len() + user_columns.len());
    params.push(SqlValue::Text(
        planned.record.delivery_id.as_str().to_owned(),
    ));
    params.push(SqlValue::Text(batch.dataset.clone()));
    params.push(SqlValue::Integer(integer(planned.record.number)));
    params.push(SqlValue::Text(batch.run.run_id.clone()));
    params.push(SqlValue::Integer(run_epoch));
    params.push(SqlValue::Text(planned.record.committed_at.clone()));
    params.push(
        planned
            .row
            .meta
            .as_ref()
            .map_or(SqlValue::Null, |meta| SqlValue::Text(meta.to_string())),
    );
    params.push(
        planned
            .key_text
            .as_ref()
            .map_or(SqlValue::Null, |key| SqlValue::Text(key.clone())),
    );
    params.push(SqlValue::Integer(0));
    params.push(if mode == WriteMode::History {
        SqlValue::Text(planned.record.committed_at.clone())
    } else {
        SqlValue::Null
    });
    params.push(
        planned
            .valid_to
            .map_or(SqlValue::Null, |ts| SqlValue::Text(ts.to_owned())),
    );
    for (col_name, _) in user_columns {
        let sql_val = planned
            .row
            .columns
            .get(*col_name)
            .map_or(SqlValue::Null, to_sql_value);
        params.push(sql_val);
    }
    params
}

/// A count or number as SQLite's integer.
fn integer(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// What SQLite's result `code` leads to.
fn kind(code: ErrorCode) -> FailureKind {
    match code {
        ErrorCode::DatabaseBusy
        | ErrorCode::DatabaseLocked
        | ErrorCode::DiskFull
        | ErrorCode::SystemIoFailure
        | ErrorCode::OutOfMemory => FailureKind::Transient,
        ErrorCode::ReadOnly
        | ErrorCode::PermissionDenied
        | ErrorCode::AuthorizationForStatementDenied => FailureKind::Auth,
        ErrorCode::CannotOpen | ErrorCode::NotADatabase => FailureKind::Gone,
        ErrorCode::ConstraintViolation | ErrorCode::TooBig | ErrorCode::TypeMismatch => {
            FailureKind::RejectedRecords
        }
        _ => FailureKind::Unrecognized,
    }
}
