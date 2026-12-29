//! MySQL and MariaDB in-binary Sink
//! (`MySqlSink = RowStoreSink<MySqlDialect>`, ADRs 0008, 0026, 0103, 0127 and
//! 0129; issue 1163): delivers committed Records into MySQL or MariaDB over
//! `mysql_async` in every write mode (`append`, `upsert`, `insert_only`,
//! `replace`, `history`) with transactional `SELECT ... FOR UPDATE` epoch
//! fencing (`GuaranteeClass::Fenced`), readiness-cached table DDL,
//! fence-before-DDL checks on both `write` and `finish`, per-Run `replace`
//! staging isolation, scoped `history` takeover reopening, schema evolution
//! via [`TableSchema`], and ADR 0127 error translation.

mod sql;

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use goodfetch_protocol::foxhound::sink::{SchemaContract, SinkSchema, WriteMode};
use mysql_async::prelude::Queryable as _;
use mysql_async::{Opts, OptsBuilder, Pool, TxOpts};
use secrecy::{ExposeSecret as _, SecretString};

use sql::{
    apply_mysql_changes, build_mysql_insert_sql, close_mysql_history_keys, create_mysql_table,
    insert_mysql_row, list_mysql_columns, quote_ident, reopen_mysql_history_keys,
    sync_mysql_target_columns,
};

use crate::contract::{
    Batch, Failure, FailureKind, GuaranteeClass, Probe, RunCopy, Written, block_on_current,
};
use crate::row_store::{
    ReplaceOutcome, RowStoreConfig, RowStoreDialect, RowStoreSink, plan_admitted_rows,
};
use crate::schema::{self, ColumnType, PreparedBatch, TableSchema};

/// Default MySQL/MariaDB target table when `target` is omitted.
pub const DEFAULT_MYSQL_TARGET: &str = "records";

/// Maximum `_goodfetch_delivery_id` character length accepted by MySQL/MariaDB
/// (`VARCHAR(512)` primary key; ADR 0026). Checked in Rust before writing so
/// non-strict servers never silently truncate oversized delivery IDs.
const MAX_MYSQL_DELIVERY_ID_CHARS: usize = 512;

/// Errors returned by [`MySqlSink`] before translation.
#[derive(Debug, thiserror::Error)]
pub enum MySqlError {
    /// Invalid configuration (bad URL or empty table name).
    #[error("invalid MySQL Sink configuration: {0}")]
    Config(String),
    /// Error from `mysql_async`.
    #[error("{0}")]
    Db(#[from] mysql_async::Error),
    /// Record missing required key or refused by `freeze` contract.
    #[error("rejected record: {0}")]
    RejectedRecord(String),
    /// No active Tokio runtime available when called synchronously.
    #[error("MySQL Sink requires an active Tokio runtime")]
    NoRuntime,
}

fn build_mysql_opts(dsn: &str) -> Result<Opts, MySqlError> {
    let parsed = Opts::from_url(dsn)
        .map_err(|_| MySqlError::Config("invalid MySQL destination DSN".into()))?;
    // Enforce `client_found_rows(false)` regardless of DSN query parameters so
    // `INSERT ... ON DUPLICATE KEY UPDATE` no-ops always report `affected_rows() == 0`
    // on duplicates and `1` on newly inserted rows across MySQL 8.0/8.4 and MariaDB 11.
    Ok(Opts::from(
        OptsBuilder::from_opts(parsed).client_found_rows(false),
    ))
}

fn validate_mysql_delivery_id(delivery_id: &str) -> Result<(), MySqlError> {
    let chars = delivery_id.chars().count();
    if chars > MAX_MYSQL_DELIVERY_ID_CHARS {
        return Err(MySqlError::RejectedRecord(format!(
            "delivery_id length ({chars} chars) exceeds MySQL VARCHAR({MAX_MYSQL_DELIVERY_ID_CHARS}) limit"
        )));
    }
    Ok(())
}

/// MySQL / MariaDB SQL dialect beneath [`RowStoreSink`].
pub struct MySqlDialect {
    dsn: SecretString,
    pool: Option<Pool>,
    tables_ensured: bool,
}

impl fmt::Debug for MySqlDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MySqlDialect")
            .field("dsn", &"<redacted>")
            .field("tables_ensured", &self.tables_ensured)
            .finish_non_exhaustive()
    }
}

/// Built-in MySQL / MariaDB Sink (type alias over
/// [`RowStoreSink<MySqlDialect>`]).
pub type MySqlSink = RowStoreSink<MySqlDialect>;

impl MySqlSink {
    /// Creates a MySQL/MariaDB Sink from a `mysql://...` DSN targeting `table`.
    ///
    /// # Errors
    ///
    /// [`MySqlError::Config`] if `dsn` or `table` is empty or unparsable.
    pub fn new(
        dsn: impl Into<String>,
        table: impl Into<String>,
        mode: WriteMode,
        contract: SchemaContract,
        flatten: bool,
    ) -> Result<Self, MySqlError> {
        Self::from_secret(
            SecretString::from(dsn.into()),
            table,
            mode,
            contract,
            flatten,
        )
    }

    /// Creates a MySQL/MariaDB Sink from a [`SecretString`] DSN targeting `table`.
    ///
    /// # Errors
    ///
    /// [`MySqlError::Config`] if `dsn` or `table` is empty or unparsable.
    pub fn from_secret(
        dsn: SecretString,
        table: impl Into<String>,
        mode: WriteMode,
        contract: SchemaContract,
        flatten: bool,
    ) -> Result<Self, MySqlError> {
        let table = table.into();
        if dsn.expose_secret().trim().is_empty() {
            return Err(MySqlError::Config(
                "destination DSN must not be empty".into(),
            ));
        }
        if table.trim().is_empty() {
            return Err(MySqlError::Config("target table must not be empty".into()));
        }
        let _ = build_mysql_opts(dsn.expose_secret())?;
        Ok(Self::from_dialect(
            MySqlDialect {
                dsn,
                pool: None,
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
    /// Connection or query errors from MySQL/MariaDB.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the in-flight query without modifying state.
    pub async fn current_epoch(&mut self, run_id: &str) -> Result<Option<u64>, MySqlError> {
        let (target, dialect) = self.target_and_dialect_mut();
        dialect.current_epoch_async(target, run_id).await
    }
}

impl MySqlDialect {
    fn pool(&mut self) -> Result<Pool, MySqlError> {
        if let Some(pool) = &self.pool {
            return Ok(pool.clone());
        }
        let opts = build_mysql_opts(self.dsn.expose_secret())?;
        let pool = Pool::new(opts);
        self.pool = Some(pool.clone());
        self.tables_ensured = false;
        Ok(pool)
    }

    async fn ensure_tables(&mut self, config: &RowStoreConfig<'_>) -> Result<(), MySqlError> {
        if self.tables_ensured {
            return Ok(());
        }
        let pool = self.pool()?;
        let mut conn = pool.get_conn().await?;
        conn.query_drop(
            "CREATE TABLE IF NOT EXISTS `_goodfetch_deliveries` (
                `target` VARCHAR(191) NOT NULL,
                `run_id` VARCHAR(191) NOT NULL,
                `run_epoch` BIGINT NOT NULL,
                PRIMARY KEY (`target`, `run_id`)
            ) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin",
        )
        .await?;
        conn.query_drop(
            "CREATE TABLE IF NOT EXISTS `_goodfetch_delivery_log` (
                `target` VARCHAR(191) NOT NULL,
                `delivery_id` VARCHAR(512) NOT NULL,
                `run_id` VARCHAR(191) NOT NULL,
                `run_epoch` BIGINT NOT NULL,
                `dataset` LONGTEXT NOT NULL,
                `record_number` BIGINT NOT NULL,
                PRIMARY KEY (`target`, `delivery_id`),
                INDEX `idx_gf_log_run` (`target`, `run_id`, `run_epoch`, `record_number`)
            ) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin",
        )
        .await?;
        conn.query_drop(
            "CREATE TABLE IF NOT EXISTS `_goodfetch_swaps` (
                `target` VARCHAR(191) NOT NULL,
                `run_id` VARCHAR(191) NOT NULL,
                `run_epoch` BIGINT NOT NULL,
                PRIMARY KEY (`target`, `run_id`)
            ) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin",
        )
        .await?;
        create_mysql_table(
            &mut conn,
            config.target,
            config.mode,
            !matches!(config.mode, WriteMode::Append | WriteMode::Replace),
        )
        .await?;
        if config.mode == WriteMode::Replace {
            let staging = schema::staging_table(config.target);
            create_mysql_table(&mut conn, &staging, WriteMode::Replace, true).await?;
        }
        self.tables_ensured = true;
        Ok(())
    }

    async fn load_schema_async(
        &mut self,
        config: &RowStoreConfig<'_>,
    ) -> Result<TableSchema, MySqlError> {
        let table = schema::write_table(config.target, config.mode);
        let pool = self.pool()?;
        let mut conn = pool.get_conn().await?;
        let existing: Vec<(String, ColumnType)> = list_mysql_columns(&mut conn, &table)
            .await?
            .into_iter()
            .filter(|(name, _)| !name.starts_with("_goodfetch_"))
            .collect();
        Ok(TableSchema::from_existing(&existing))
    }

    async fn current_epoch_async(
        &mut self,
        target: &str,
        run_id: &str,
    ) -> Result<Option<u64>, MySqlError> {
        let pool = self.pool()?;
        let mut conn = pool.get_conn().await?;
        let exists: Option<i64> = conn
            .exec_first(
                "SELECT 1 FROM INFORMATION_SCHEMA.TABLES
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '_goodfetch_deliveries'
                 LIMIT 1",
                (),
            )
            .await?;
        if exists.is_none() {
            return Ok(None);
        }
        let row: Option<i64> = conn
            .exec_first(
                "SELECT `run_epoch` FROM `_goodfetch_deliveries` WHERE `target` = ? AND `run_id` = ?",
                (target, run_id),
            )
            .await?;
        Ok(row.and_then(|v| u64::try_from(v).ok()))
    }

    async fn probe_and_fence_async(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<Probe, MySqlError> {
        let pool = self.pool()?;
        let mut conn = pool.get_conn().await?;
        if run.run_id.is_empty() {
            // Ad-hoc `sink.probe` / `sink.list` outside any Run stays strictly
            // read-only without running table DDL or mutating `_goodfetch_deliveries`.
            let _: Option<i64> = conn.query_first("SELECT 1").await?;
            return Ok(Probe {
                class: GuaranteeClass::Fenced,
                delivered: BTreeMap::new(),
                superseded_by: None,
            });
        }

        let write_table = schema::write_table(config.target, config.mode);
        let mut tx = conn.start_transaction(TxOpts::default()).await?;
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
        if let Some(newer) = check_and_bump_mysql_fence(
            &mut tx,
            config.target,
            &write_table,
            config.mode,
            &run.run_id,
            epoch_i64,
        )
        .await?
        {
            tx.rollback().await?;
            return Ok(Probe {
                class: GuaranteeClass::Fenced,
                delivered: BTreeMap::new(),
                superseded_by: Some(newer),
            });
        }
        let delivered_rows: Vec<(String, i64)> = tx
            .exec(
                "SELECT `dataset`, MAX(`record_number`)
                 FROM `_goodfetch_delivery_log`
                 WHERE `target` = ? AND `run_id` = ? AND `run_epoch` = ?
                 GROUP BY `dataset`",
                (config.target, &run.run_id, epoch_i64),
            )
            .await?;
        tx.commit().await?;

        let mut delivered = BTreeMap::new();
        for (ds, max_num) in delivered_rows {
            if let Ok(num) = u64::try_from(max_num) {
                delivered.insert(ds, num);
            }
        }
        Ok(Probe {
            class: GuaranteeClass::Fenced,
            delivered,
            superseded_by: None,
        })
    }

    async fn apply_batch_async(
        &mut self,
        config: &RowStoreConfig<'_>,
        batch: &Batch,
        schema: &TableSchema,
        prepared: &PreparedBatch<'_>,
    ) -> Result<Written, MySqlError> {
        for (record, _) in &prepared.rows {
            validate_mysql_delivery_id(record.delivery_id.as_str())?;
        }

        let write_table = schema::write_table(config.target, config.mode);
        let pool = self.pool()?;
        let mut conn = pool.get_conn().await?;
        let epoch_i64 = i64::try_from(batch.run.run_epoch).unwrap_or(i64::MAX);

        if !prepared.changes.is_empty() {
            // Pre-check fence before any implicit-commit `ALTER TABLE` so a
            // superseded zombie never alters the live target or staging table.
            if let Some(newer) =
                check_mysql_fence_readonly(&mut conn, config.target, &batch.run.run_id, epoch_i64)
                    .await?
            {
                return Ok(Written::Superseded { run_epoch: newer });
            }
            apply_mysql_changes(&mut conn, &write_table, &prepared.changes).await?;
            if config.mode == WriteMode::Replace {
                apply_mysql_changes(&mut conn, config.target, &prepared.changes).await?;
            }
        }

        let mut tx = conn.start_transaction(TxOpts::default()).await?;
        if let Some(newer) = check_and_bump_mysql_fence(
            &mut tx,
            config.target,
            &write_table,
            config.mode,
            &batch.run.run_id,
            epoch_i64,
        )
        .await?
        {
            tx.rollback().await?;
            return Ok(Written::Superseded { run_epoch: newer });
        }

        let table_q = quote_ident(&write_table);
        let mut admitted: HashSet<&str> = HashSet::with_capacity(prepared.rows.len());
        for (record, row_opt) in &prepared.rows {
            let num_i64 = i64::try_from(record.number).unwrap_or(i64::MAX);
            tx.exec_drop(
                "INSERT INTO `_goodfetch_delivery_log` (`target`, `delivery_id`, `run_id`, `run_epoch`, `dataset`, `record_number`)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON DUPLICATE KEY UPDATE `target` = `target`",
                (
                    config.target,
                    record.delivery_id.as_str(),
                    &batch.run.run_id,
                    epoch_i64,
                    &batch.dataset,
                    num_i64,
                ),
            )
            .await?;
            if tx.affected_rows() > 0 {
                admitted.insert(record.delivery_id.as_str());
            } else if config.mode == WriteMode::Append && row_opt.is_some() {
                let present: Option<i64> = tx
                    .exec_first(
                        format!(
                            "SELECT 1 FROM {table_q} WHERE `_goodfetch_delivery_id` = ? LIMIT 1"
                        ),
                        (record.delivery_id.as_str(),),
                    )
                    .await?;
                if present.is_none() {
                    admitted.insert(record.delivery_id.as_str());
                }
            }
        }

        let planned = plan_admitted_rows(config.mode, &prepared.rows, |id| admitted.contains(id));

        if config.mode == WriteMode::History && !planned.history_closes.is_empty() {
            close_mysql_history_keys(
                &mut tx,
                &table_q,
                &batch.run.run_id,
                &batch.dataset,
                &planned.history_closes,
            )
            .await?;
        }

        let user_cols = schema.columns();
        let insert_sql = build_mysql_insert_sql(&table_q, config.mode, &user_cols);
        for planned_row in &planned.rows {
            insert_mysql_row(
                &mut tx,
                &insert_sql,
                config.mode,
                &batch.run,
                &batch.dataset,
                planned_row,
                &user_cols,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(Written::Delivered)
    }

    async fn finish_replace_async(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<ReplaceOutcome, MySqlError> {
        let staging = schema::staging_table(config.target);
        let target_q = quote_ident(config.target);
        let staging_q = quote_ident(&staging);
        let pool = self.pool()?;
        let mut conn = pool.get_conn().await?;
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);

        // Pre-check fence BEFORE any implicit-commit `ALTER TABLE` so a
        // superseded copy can never alter the live target table schema.
        if let Some(newer) =
            check_mysql_fence_readonly(&mut conn, config.target, &run.run_id, epoch_i64).await?
        {
            return Ok(ReplaceOutcome::Superseded { run_epoch: newer });
        }

        let col_list =
            sync_mysql_target_columns(&mut conn, &staging, config.target, &target_q).await?;

        let mut tx = conn.start_transaction(TxOpts::default()).await?;
        if let Some(newer) = check_and_bump_mysql_fence(
            &mut tx,
            config.target,
            &staging,
            WriteMode::Replace,
            &run.run_id,
            epoch_i64,
        )
        .await?
        {
            tx.rollback().await?;
            return Ok(ReplaceOutcome::Superseded { run_epoch: newer });
        }
        let prev: Option<i64> = tx
            .exec_first(
                "SELECT `run_epoch` FROM `_goodfetch_swaps` WHERE `target` = ? AND `run_id` = ? FOR UPDATE",
                (config.target, &run.run_id),
            )
            .await?;
        if let Some(p) = prev {
            if p > epoch_i64 {
                tx.rollback().await?;
                return Ok(ReplaceOutcome::Superseded {
                    run_epoch: u64::try_from(p).unwrap_or(u64::MAX),
                });
            }
            if p == epoch_i64 {
                tx.commit().await?;
                return Ok(ReplaceOutcome::Swapped { rows: 0 });
            }
        }
        tx.query_drop(format!("DELETE FROM {target_q}")).await?;
        tx.exec_drop(
            format!(
                "INSERT INTO {target_q} ({col_list}) SELECT {col_list} FROM {staging_q} WHERE `_goodfetch_run_id` = ? AND `_goodfetch_run_epoch` = ?"
            ),
            (&run.run_id, epoch_i64),
        )
        .await?;
        let inserted = tx.affected_rows();
        tx.exec_drop(
            format!("DELETE FROM {staging_q} WHERE `_goodfetch_run_id` = ?"),
            (&run.run_id,),
        )
        .await?;
        tx.exec_drop(
            "INSERT INTO `_goodfetch_swaps` (`target`, `run_id`, `run_epoch`) VALUES (?, ?, ?)
             ON DUPLICATE KEY UPDATE `run_epoch` = VALUES(`run_epoch`)",
            (config.target, &run.run_id, epoch_i64),
        )
        .await?;
        tx.commit().await?;
        Ok(ReplaceOutcome::Swapped { rows: inserted })
    }
}

impl RowStoreDialect for MySqlDialect {
    type Error = MySqlError;

    fn on_mode_changed(&mut self) {
        self.tables_ensured = false;
    }

    fn ensure_ready(&mut self, config: &RowStoreConfig<'_>) -> Result<(), Self::Error> {
        block_on_current(MySqlError::NoRuntime, self.ensure_tables(config))
    }

    fn load_schema(&mut self, config: &RowStoreConfig<'_>) -> Result<TableSchema, Self::Error> {
        block_on_current(MySqlError::NoRuntime, self.load_schema_async(config))
    }

    fn probe_and_fence(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<Probe, Self::Error> {
        block_on_current(
            MySqlError::NoRuntime,
            self.probe_and_fence_async(config, run),
        )
    }

    fn apply_batch(
        &mut self,
        config: &RowStoreConfig<'_>,
        batch: &Batch,
        schema: &TableSchema,
        prepared: &PreparedBatch<'_>,
    ) -> Result<Written, Self::Error> {
        block_on_current(
            MySqlError::NoRuntime,
            self.apply_batch_async(config, batch, schema, prepared),
        )
    }

    fn finish_replace(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<ReplaceOutcome, Self::Error> {
        block_on_current(
            MySqlError::NoRuntime,
            self.finish_replace_async(config, run),
        )
    }

    fn current_epoch(
        &mut self,
        config: &RowStoreConfig<'_>,
        run_id: &str,
    ) -> Result<Option<u64>, Self::Error> {
        block_on_current(
            MySqlError::NoRuntime,
            self.current_epoch_async(config.target, run_id),
        )
    }

    fn rejected_record(reason: String) -> Self::Error {
        MySqlError::RejectedRecord(reason)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        map_mysql_error(error)
    }
}

async fn check_mysql_fence_readonly(
    conn: &mut mysql_async::Conn,
    target: &str,
    run_id: &str,
    epoch_i64: i64,
) -> Result<Option<u64>, MySqlError> {
    let current: Option<i64> = conn
        .exec_first(
            "SELECT `run_epoch` FROM `_goodfetch_deliveries` WHERE `target` = ? AND `run_id` = ?",
            (target, run_id),
        )
        .await?;
    Ok(current.and_then(|cur| (cur > epoch_i64).then(|| u64::try_from(cur).unwrap_or(u64::MAX))))
}

async fn check_and_bump_mysql_fence(
    tx: &mut mysql_async::Transaction<'_>,
    target: &str,
    write_table: &str,
    mode: WriteMode,
    run_id: &str,
    epoch_i64: i64,
) -> Result<Option<u64>, MySqlError> {
    let current: Option<i64> = tx
        .exec_first(
            "SELECT `run_epoch` FROM `_goodfetch_deliveries` WHERE `target` = ? AND `run_id` = ? FOR UPDATE",
            (target, run_id),
        )
        .await?;
    match current {
        None => {
            tx.exec_drop(
                "INSERT INTO `_goodfetch_deliveries` (`target`, `run_id`, `run_epoch`) VALUES (?, ?, ?)",
                (target, run_id, epoch_i64),
            )
            .await?;
            Ok(None)
        }
        Some(cur) if cur > epoch_i64 => Ok(Some(u64::try_from(cur).unwrap_or(u64::MAX))),
        Some(cur) => {
            if epoch_i64 > cur {
                tx.exec_drop(
                    "UPDATE `_goodfetch_deliveries` SET `run_epoch` = ? WHERE `target` = ? AND `run_id` = ?",
                    (epoch_i64, target, run_id),
                )
                .await?;
                let write_q = quote_ident(write_table);
                let affected_keys: Vec<(String, String)> = if mode == WriteMode::History {
                    tx.exec(
                        format!(
                            "SELECT DISTINCT `_goodfetch_dataset`, `_goodfetch_key`
                             FROM {write_q}
                             WHERE `_goodfetch_run_id` = ?
                               AND `_goodfetch_run_epoch` < ?
                               AND `_goodfetch_key` IS NOT NULL"
                        ),
                        (run_id, epoch_i64),
                    )
                    .await?
                } else {
                    Vec::new()
                };
                tx.exec_drop(
                    format!(
                        "DELETE FROM {write_q} WHERE `_goodfetch_run_id` = ? AND `_goodfetch_run_epoch` < ?"
                    ),
                    (run_id, epoch_i64),
                )
                .await?;
                tx.exec_drop(
                    "DELETE FROM `_goodfetch_delivery_log` WHERE `target` = ? AND `run_id` = ? AND `run_epoch` < ?",
                    (target, run_id, epoch_i64),
                )
                .await?;
                if mode == WriteMode::History && !affected_keys.is_empty() {
                    reopen_mysql_history_keys(tx, &write_q, &affected_keys).await?;
                }
            }
            Ok(None)
        }
    }
}

/// Translates [`MySqlError`] into the driver's [`Failure`] (ADR 0127).
pub fn map_mysql_error(error: MySqlError) -> Failure {
    match error {
        MySqlError::Config(msg) => Failure::new(FailureKind::Permanent, msg),
        MySqlError::NoRuntime => Failure::new(
            FailureKind::Permanent,
            "MySQL Sink requires an active Tokio runtime",
        ),
        MySqlError::RejectedRecord(msg) => Failure::new(FailureKind::RejectedRecords, msg),
        MySqlError::Db(err) => {
            let text = err.to_string();
            match err {
                mysql_async::Error::Server(server) => match server.code {
                    1044 | 1045 => Failure::new(FailureKind::Auth, text),
                    1062 | 1048 | 1366 | 1406 | 3819 => {
                        Failure::new(FailureKind::RejectedRecords, text)
                    }
                    1205 | 1213 | 1040 => Failure::new(FailureKind::Transient, text),
                    1064 | 1146 | 1054 => Failure::new(FailureKind::Permanent, text),
                    _ => {
                        tracing::warn!(error = %text, "unrecognized MySQL server error; treating as transient");
                        Failure::new(FailureKind::Unrecognized, text)
                    }
                },
                mysql_async::Error::Io(_) => Failure::new(FailureKind::Transient, text),
                _ => {
                    tracing::warn!(error = %text, "unrecognized MySQL error; treating as transient");
                    Failure::new(FailureKind::Unrecognized, text)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::sql::mysql_table_index_clause;
    use super::*;
    use crate::contract::Primitives as _;
    use crate::row_store::conflict_key_digest;

    fn server_err(code: u16) -> MySqlError {
        MySqlError::Db(mysql_async::Error::Server(mysql_async::ServerError {
            code,
            message: format!("code {code}"),
            state: "HY000".into(),
        }))
    }

    #[rstest]
    #[case::config(MySqlError::Config("bad dsn".into()), FailureKind::Permanent)]
    #[case::no_runtime(MySqlError::NoRuntime, FailureKind::Permanent)]
    #[case::rejected(MySqlError::RejectedRecord("missing key".into()), FailureKind::RejectedRecords)]
    #[case::auth_1045(server_err(1045), FailureKind::Auth)]
    #[case::rejected_1062(server_err(1062), FailureKind::RejectedRecords)]
    #[case::transient_1213(server_err(1213), FailureKind::Transient)]
    #[case::permanent_1146(server_err(1146), FailureKind::Permanent)]
    #[case::unrecognized_server(server_err(9999), FailureKind::Unrecognized)]
    fn map_mysql_error_classifies_known_and_unrecognized(
        #[case] err: MySqlError,
        #[case] expected: FailureKind,
    ) {
        assert_eq!(map_mysql_error(err).kind(), expected);
    }

    #[test]
    fn probe_without_a_runtime_returns_the_mysql_error_before_connecting() {
        let mut sink = MySqlSink::new(
            "mysql://localhost:3306/db",
            "records",
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let run = RunCopy {
            run_id: "r1".to_owned(),
            run_epoch: 1,
        };

        assert!(matches!(
            sink.target_and_dialect_mut().1.probe_and_fence(
                &RowStoreConfig {
                    target: "records",
                    mode: WriteMode::Append,
                },
                &run,
            ),
            Err(MySqlError::NoRuntime)
        ));
        assert_eq!(sink.probe(&run).unwrap_err().kind(), FailureKind::Permanent);
    }

    #[test]
    fn debug_redacts_mysql_dsn() {
        let sink = MySqlSink::new(
            "mysql://alice:super-secret-mysql-pass@localhost:3306/db",
            "records",
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let rendered = format!("{sink:?}");
        assert!(!rendered.contains("super-secret-mysql-pass"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn mysql_replace_staging_unique_key_includes_run_id_dataset_and_key() {
        let clause = mysql_table_index_clause(WriteMode::Replace, true);
        assert_eq!(
            clause, ", UNIQUE KEY `uq_gf_key` (`_goodfetch_key_hash`)",
            "Replace staging unique key must index complete-key digest _goodfetch_key_hash: {clause}"
        );
        assert!(
            mysql_table_index_clause(WriteMode::Replace, false).is_empty(),
            "Replace target table must not carry staging unique key"
        );
        // Complete-key digest for Replace isolates by run_id, dataset, and key.
        assert_ne!(
            conflict_key_digest(WriteMode::Replace, "r1", "ds", "k"),
            conflict_key_digest(WriteMode::Replace, "r2", "ds", "k"),
        );
        assert_ne!(
            conflict_key_digest(WriteMode::Replace, "r1", "ds1", "k"),
            conflict_key_digest(WriteMode::Replace, "r1", "ds2", "k"),
        );
        assert_ne!(
            conflict_key_digest(WriteMode::Replace, "r1", "ds", "k1"),
            conflict_key_digest(WriteMode::Replace, "r1", "ds", "k2"),
        );
    }

    #[rstest]
    #[case::upsert(
        WriteMode::Upsert,
        true,
        ", UNIQUE KEY `uq_gf_key` (`_goodfetch_key_hash`)"
    )]
    #[case::insert_only(
        WriteMode::InsertOnly,
        true,
        ", UNIQUE KEY `uq_gf_key` (`_goodfetch_key_hash`)"
    )]
    #[case::replace_staging(
        WriteMode::Replace,
        true,
        ", UNIQUE KEY `uq_gf_key` (`_goodfetch_key_hash`)"
    )]
    #[case::replace_target(WriteMode::Replace, false, "")]
    #[case::history(
        WriteMode::History,
        true,
        ", INDEX `idx_gf_history` (`_goodfetch_key_hash`, `_goodfetch_valid_to`)"
    )]
    #[case::append(WriteMode::Append, false, "")]
    #[case::append_keyed_flag(WriteMode::Append, true, "")]
    fn mysql_table_index_clause_uses_key_hash_without_prefix_truncation(
        #[case] mode: WriteMode,
        #[case] keyed: bool,
        #[case] expected: &str,
    ) {
        let clause = mysql_table_index_clause(mode, keyed);
        assert_eq!(clause, expected);
        assert!(!clause.contains("(128)"));
        assert!(!clause.contains("(191)"));
        assert!(!clause.contains("(255)"));
    }

    #[test]
    fn mysql_pool_opts_forces_client_found_rows_false() {
        let opts =
            build_mysql_opts("mysql://alice:pw@localhost:3306/db?client_found_rows=true").unwrap();
        assert!(
            !opts.client_found_rows(),
            "MySqlDialect::pool must enforce client_found_rows(false) regardless of DSN query"
        );
    }

    #[test]
    fn mysql_delivery_id_validation_rejects_over_512_chars_and_allows_512() {
        let exact_ascii = "a".repeat(512);
        assert!(validate_mysql_delivery_id(&exact_ascii).is_ok());

        let exact_multibyte = "é".repeat(512);
        assert!(
            validate_mysql_delivery_id(&exact_multibyte).is_ok(),
            "VARCHAR(512) counts characters, not UTF-8 bytes"
        );

        let over_512 = "a".repeat(513);
        let err = validate_mysql_delivery_id(&over_512).unwrap_err();
        assert_eq!(map_mysql_error(err).kind(), FailureKind::RejectedRecords);
    }

    #[rstest]
    #[case::append(WriteMode::Append, false)]
    #[case::history(WriteMode::History, false)]
    #[case::insert_only(WriteMode::InsertOnly, false)]
    #[case::upsert(WriteMode::Upsert, true)]
    #[case::replace(WriteMode::Replace, true)]
    fn mysql_insert_sql_uses_strict_on_duplicate_key_and_includes_key_hash_and_deleted(
        #[case] mode: WriteMode,
        #[case] updates_row: bool,
    ) {
        let sql = build_mysql_insert_sql("`records`", mode, &[("sku", ColumnType::Text)]);
        assert!(
            !sql.contains("INSERT IGNORE"),
            "mode {mode:?} must not use INSERT IGNORE: {sql}"
        );
        assert!(
            sql.contains("`_goodfetch_deleted`"),
            "missing _goodfetch_deleted: {sql}"
        );
        assert!(
            sql.contains("`_goodfetch_key_hash`"),
            "missing _goodfetch_key_hash: {sql}"
        );
        assert!(
            sql.contains("ON DUPLICATE KEY UPDATE"),
            "mode {mode:?} must use strict ON DUPLICATE KEY UPDATE: {sql}"
        );
        if updates_row {
            assert!(sql.contains("`_goodfetch_key` = VALUES(`_goodfetch_key`)"));
            assert!(sql.contains("`_goodfetch_deleted` = VALUES(`_goodfetch_deleted`)"));
            assert!(sql.contains("`sku` = VALUES(`sku`)"));
        } else {
            assert!(sql.contains(
                "ON DUPLICATE KEY UPDATE `_goodfetch_delivery_id` = `_goodfetch_delivery_id`"
            ));
        }
    }
}
