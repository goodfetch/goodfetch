//! PostgreSQL and Supabase in-binary Sinks
//! (`PostgresSink = RowStoreSink<PostgresDialect>`, ADRs 0008, 0026, 0103,
//! 0127 and 0129; issue 1162): delivers committed Records to PostgreSQL or
//! Supabase (direct PostgreSQL connection) in every write mode (`append`,
//! `upsert`, `insert_only`, `replace`, `history`) with transactional epoch
//! fencing (`GuaranteeClass::Fenced`), batched `UNNEST` writes (`<= 3` SQL
//! round trips per batch), per-Run `replace` staging isolation, scoped
//! `history` takeover reopening, schema evolution via [`TableSchema`], and
//! `SqlState` failure translation.
//!
//! Size: one concern, the PostgreSQL/Supabase transactional SQL dialect
//! beneath [`RowStoreSink`] (connection/TLS setup, epoch fence, scoped history
//! takeover reopening, coalesced schema evolution, batched `UNNEST` SQL
//! planner and executor, prepared-statement cache, and error translation).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{self, Write as _};

use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner, TaskStarter};
use goodfetch_protocol::foxhound::sink::{SchemaContract, SinkSchema, WriteMode};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Statement, Transaction};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::contract::{
    Batch, Delivered, Failure, FailureKind, GuaranteeClass, Probe, RunCopy, Written,
    tls_client_config,
};
use crate::row_store::{
    PlannedBatch, PlannedRow, ReplaceOutcome, RowStoreConfig, RowStoreDialect, RowStoreSink,
    conflict_key_columns, plan_admitted_rows,
};
use crate::schema::{
    self, ColumnType, ColumnValue, PreparedBatch, PreparedRow, SchemaChange, TableSchema,
    quote_ident,
};

/// Default PostgreSQL target table when `target` is omitted.
pub const DEFAULT_POSTGRES_TARGET: &str = "records";

/// Errors returned by [`PostgresSink`] before translation.
#[derive(Debug, thiserror::Error)]
pub enum PostgresError {
    /// Invalid destination connection string or table identifier.
    #[error("invalid PostgreSQL Sink configuration: {0}")]
    Config(String),
    /// Error returned by `tokio-postgres`.
    #[error("{0}")]
    Db(#[from] tokio_postgres::Error),
    /// A keyed Record lacked its key or violated a `freeze` schema contract.
    #[error("rejected record: {0}")]
    RejectedRecord(String),
    /// No active Tokio runtime available when called synchronously.
    #[error("PostgreSQL Sink requires an active Tokio runtime")]
    NoRuntime,
}

/// Owned SQL parameter value implementing `ToSql` for batched `UNNEST` queries.
enum PgParam {
    TextScalar(String),
    I64Scalar(i64),
    BoolArray(Vec<Option<bool>>),
    I64Array(Vec<Option<i64>>),
    F64Array(Vec<Option<f64>>),
    TextArray(Vec<Option<String>>),
    JsonArray(Vec<Option<Value>>),
}

impl PgParam {
    fn as_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::TextScalar(v) => v,
            Self::I64Scalar(v) => v,
            Self::BoolArray(v) => v,
            Self::I64Array(v) => v,
            Self::F64Array(v) => v,
            Self::TextArray(v) => v,
            Self::JsonArray(v) => v,
        }
    }
}

/// PostgreSQL / Supabase SQL dialect beneath [`RowStoreSink`].
pub struct PostgresDialect {
    dsn: SecretString,
    client: Option<Client>,
    tables_ensured: bool,
    statements: HashMap<String, Statement>,
    owned_tasks: Option<TaskOwner>,
    starter: TaskStarter,
    last_batch_round_trips: u64,
}

impl fmt::Debug for PostgresDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresDialect")
            .field("dsn", &"<redacted>")
            .field("tables_ensured", &self.tables_ensured)
            .finish_non_exhaustive()
    }
}

/// Built-in PostgreSQL / Supabase Sink (type alias over
/// [`RowStoreSink<PostgresDialect>`]).
pub type PostgresSink = RowStoreSink<PostgresDialect>;

impl PostgresSink {
    /// Creates a new PostgreSQL (or Supabase direct) Sink targeting `table`,
    /// spawning its connection task on `starter`.
    ///
    /// # Errors
    ///
    /// [`PostgresError::Config`] if `dsn` or `table` is empty.
    pub fn with_starter(
        dsn: SecretString,
        table: impl Into<String>,
        mode: WriteMode,
        contract: SchemaContract,
        flatten: bool,
        starter: TaskStarter,
    ) -> Result<Self, PostgresError> {
        let table = table.into();
        if dsn.expose_secret().trim().is_empty() {
            return Err(PostgresError::Config(
                "destination DSN must not be empty".to_owned(),
            ));
        }
        if table.trim().is_empty() {
            return Err(PostgresError::Config(
                "target table name must not be empty".to_owned(),
            ));
        }
        Ok(Self::from_dialect(
            PostgresDialect {
                dsn,
                client: None,
                tables_ensured: false,
                statements: HashMap::new(),
                owned_tasks: None,
                starter,
                last_batch_round_trips: 0,
            },
            table,
            mode,
            SinkSchema {
                contract: Some(contract),
                flatten: Some(flatten),
            },
        ))
    }

    /// Number of SQL round trips executed inside the transaction of the most
    /// recent `write` call (for `F6.postgres_round_trips_per_batch`).
    #[must_use]
    pub const fn last_batch_round_trips(&self) -> u64 {
        self.dialect().last_batch_round_trips
    }

    /// Creates a new PostgreSQL (or Supabase direct) Sink targeting `table`
    /// with its own task owner (for standalone callers and tests).
    ///
    /// # Errors
    ///
    /// [`PostgresError::Config`] if `dsn` or `table` is empty.
    pub fn new(
        dsn: impl Into<String>,
        table: impl Into<String>,
        mode: WriteMode,
        contract: SchemaContract,
        flatten: bool,
    ) -> Result<Self, PostgresError> {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let starter = (*owner).clone();
        let mut sink = Self::with_starter(
            SecretString::from(dsn.into()),
            table,
            mode,
            contract,
            flatten,
            starter,
        )?;
        sink.target_and_dialect_mut().1.owned_tasks = Some(owner);
        Ok(sink)
    }

    /// Returns the highest recorded `run_epoch` for `(self.target, run_id)` if
    /// present, used by post-Run `sink.deliver` to preserve the destination's
    /// epoch.
    ///
    /// # Errors
    ///
    /// Connection or query errors from PostgreSQL.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the in-flight query without modifying state.
    pub async fn current_epoch(&mut self, run_id: &str) -> Result<Option<u64>, PostgresError> {
        let (target, dialect) = self.target_and_dialect_mut();
        dialect.current_epoch_async(target, run_id).await
    }
}

impl PostgresDialect {
    async fn ensure_connected(&mut self) -> Result<(), PostgresError> {
        if self.client.is_some() {
            return Ok(());
        }
        let tls_config = tls_client_config()
            .map_err(|err| PostgresError::Config(format!("TLS config error: {err}")))?;
        let tls = MakeRustlsConnect::new(tls_config);
        let (client, connection) = tokio_postgres::connect(self.dsn.expose_secret(), tls).await?;
        self.starter.spawn(async move {
            if let Err(err) = connection.await {
                tracing::warn!(error = %err, "PostgreSQL Sink connection task ended with error");
            }
        });
        self.client = Some(client);
        self.tables_ensured = false;
        self.statements.clear();
        Ok(())
    }

    async fn ensure_tables(&mut self, config: &RowStoreConfig<'_>) -> Result<(), PostgresError> {
        self.ensure_connected().await?;
        if self.tables_ensured {
            return Ok(());
        }
        let target_q = quote_ident(config.target);
        let mode = config.mode;
        let client = self
            .client
            .as_ref()
            .expect("invariant: connected immediately above");

        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS _goodfetch_deliveries (
                    target TEXT NOT NULL,
                    run_id TEXT NOT NULL,
                    run_epoch BIGINT NOT NULL,
                    PRIMARY KEY (target, run_id)
                );
                CREATE TABLE IF NOT EXISTS _goodfetch_delivery_log (
                    target TEXT NOT NULL,
                    delivery_id TEXT NOT NULL,
                    run_id TEXT NOT NULL,
                    run_epoch BIGINT NOT NULL,
                    dataset TEXT NOT NULL,
                    record_number BIGINT NOT NULL,
                    PRIMARY KEY (target, delivery_id)
                );
                CREATE INDEX IF NOT EXISTS idx_gf_delivery_log_run
                    ON _goodfetch_delivery_log (target, run_id, run_epoch, dataset, record_number);
                CREATE TABLE IF NOT EXISTS _goodfetch_swaps (
                    target TEXT NOT NULL,
                    run_id TEXT NOT NULL,
                    run_epoch BIGINT NOT NULL,
                    PRIMARY KEY (target, run_id)
                );",
            )
            .await?;

        if mode == WriteMode::Replace {
            create_data_table(client, config.target, &target_q, mode, false).await?;
            let staging = schema::staging_table(config.target);
            create_data_table(
                client,
                &staging,
                &quote_ident(&staging),
                WriteMode::Replace,
                true,
            )
            .await?;
        } else {
            create_data_table(
                client,
                config.target,
                &target_q,
                mode,
                mode != WriteMode::Append,
            )
            .await?;
        }
        self.tables_ensured = true;
        Ok(())
    }

    async fn load_schema_async(
        &mut self,
        config: &RowStoreConfig<'_>,
    ) -> Result<TableSchema, PostgresError> {
        let table = schema::write_table(config.target, config.mode);
        let client = self
            .client
            .as_ref()
            .expect("invariant: connected before load_schema");
        let rows = client
            .query(
                "SELECT column_name, data_type
                 FROM information_schema.columns
                 WHERE table_schema = current_schema() AND table_name = $1
                 ORDER BY ordinal_position",
                &[&table],
            )
            .await?;
        let existing: Vec<(String, ColumnType)> = rows
            .into_iter()
            .filter_map(|row| {
                let name: String = row.get(0);
                if name.starts_with("_goodfetch_") {
                    return None;
                }
                let data_type: String = row.get(1);
                Some((name, ColumnType::from_postgres_type(&data_type)))
            })
            .collect();
        Ok(TableSchema::from_existing(&existing))
    }

    async fn current_epoch_async(
        &mut self,
        target: &str,
        run_id: &str,
    ) -> Result<Option<u64>, PostgresError> {
        self.ensure_connected().await?;
        let client = self
            .client
            .as_ref()
            .expect("invariant: connected immediately above");
        let exists: bool = client
            .query_one(
                "SELECT EXISTS (
                    SELECT 1 FROM information_schema.tables
                    WHERE table_schema = current_schema() AND table_name = '_goodfetch_deliveries'
                )",
                &[],
            )
            .await?
            .get(0);
        if !exists {
            return Ok(None);
        }
        let row = client
            .query_opt(
                "SELECT run_epoch FROM _goodfetch_deliveries WHERE target = $1 AND run_id = $2",
                &[&target, &run_id],
            )
            .await?;
        Ok(row.and_then(|r| u64::try_from(r.get::<_, i64>(0)).ok()))
    }

    async fn probe_and_fence_async(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<Probe, PostgresError> {
        if run.run_id.is_empty() {
            // Ad-hoc `sink.probe` / `sink.list` outside any Run stays strictly
            // read-only without running table DDL or mutating `_goodfetch_deliveries`.
            self.ensure_connected().await?;
            let client = self
                .client
                .as_ref()
                .expect("invariant: connected immediately above");
            let _: i32 = client.query_one("SELECT 1", &[]).await?.get(0);
            return Ok(Probe {
                class: GuaranteeClass::Fenced,
                delivered: BTreeMap::new(),
                superseded_by: None,
            });
        }

        let write_table = schema::write_table(config.target, config.mode);
        let client = self
            .client
            .as_mut()
            .expect("invariant: connected in ensure_ready");
        let tx = client.transaction().await?;
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
        let mut probe_rt = 0_u64;
        if let Some(newer) = check_and_bump_fence(
            &tx,
            &mut self.statements,
            config.target,
            &write_table,
            config.mode,
            &run.run_id,
            epoch_i64,
            &mut probe_rt,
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
        let delivered_rows = tx
            .query(
                "SELECT dataset, MAX(record_number)
                 FROM _goodfetch_delivery_log
                 WHERE target = $1 AND run_id = $2 AND run_epoch = $3
                 GROUP BY dataset",
                &[&config.target, &run.run_id, &epoch_i64],
            )
            .await?;
        tx.commit().await?;

        let mut delivered = BTreeMap::new();
        for r in delivered_rows {
            let ds: String = r.get(0);
            let max_num: i64 = r.get(1);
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
    ) -> Result<Written, PostgresError> {
        let write_table = schema::write_table(config.target, config.mode);
        if !prepared.changes.is_empty() {
            self.statements.clear();
        }
        let client = self
            .client
            .as_mut()
            .expect("invariant: connected in ensure_ready");
        let tx = client.transaction().await?;
        let mut round_trips = 0_u64;

        let epoch_i64 = i64::try_from(batch.run.run_epoch).unwrap_or(i64::MAX);
        if let Some(superseded) = check_and_bump_fence(
            &tx,
            &mut self.statements,
            config.target,
            &write_table,
            config.mode,
            &batch.run.run_id,
            epoch_i64,
            &mut round_trips,
        )
        .await?
        {
            tx.rollback().await?;
            self.last_batch_round_trips = round_trips;
            return Ok(Written::Superseded {
                run_epoch: superseded,
            });
        }

        if !prepared.changes.is_empty() {
            round_trips += apply_schema_changes(&tx, &write_table, &prepared.changes).await?;
            if config.mode == WriteMode::Replace {
                round_trips += apply_schema_changes(&tx, config.target, &prepared.changes).await?;
            }
        }

        if !prepared.rows.is_empty() {
            let mut admitted = admit_delivery_log_batch(
                &tx,
                &mut self.statements,
                config.target,
                &batch.run.run_id,
                epoch_i64,
                &batch.dataset,
                &prepared.rows,
            )
            .await?;
            round_trips += 1;

            if config.mode == WriteMode::Append {
                round_trips +=
                    admit_missing_append_rows(&tx, &write_table, &prepared.rows, &mut admitted)
                        .await?;
            }

            if !admitted.is_empty() {
                let planned =
                    plan_admitted_rows(config.mode, &prepared.rows, |id| admitted.contains(id));
                let inserted_round_trip = insert_rows_batched(
                    &tx,
                    &mut self.statements,
                    &write_table,
                    config.mode,
                    &batch.run,
                    &batch.dataset,
                    schema,
                    planned,
                )
                .await?;
                if inserted_round_trip {
                    round_trips += 1;
                }
            }
        }

        tx.commit().await?;
        self.last_batch_round_trips = round_trips;
        Ok(Written::Delivered)
    }

    async fn finish_replace_async(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<ReplaceOutcome, PostgresError> {
        let staging = schema::staging_table(config.target);
        let target_q = quote_ident(config.target);
        let staging_q = quote_ident(&staging);
        let client = self
            .client
            .as_mut()
            .expect("invariant: connected in ensure_ready");
        let tx = client.transaction().await?;
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);

        let mut finish_rt = 0_u64;
        if let Some(superseded) = check_and_bump_fence(
            &tx,
            &mut self.statements,
            config.target,
            &staging,
            WriteMode::Replace,
            &run.run_id,
            epoch_i64,
            &mut finish_rt,
        )
        .await?
        {
            tx.rollback().await?;
            return Ok(ReplaceOutcome::Superseded {
                run_epoch: superseded,
            });
        }
        let swapped = tx
            .query_opt(
                "SELECT run_epoch FROM _goodfetch_swaps WHERE target = $1 AND run_id = $2 FOR UPDATE",
                &[&config.target, &run.run_id],
            )
            .await?;
        if let Some(row) = swapped {
            let prev: i64 = row.get(0);
            if prev > epoch_i64 {
                tx.rollback().await?;
                return Ok(ReplaceOutcome::Superseded {
                    run_epoch: u64::try_from(prev).unwrap_or(u64::MAX),
                });
            }
            if prev == epoch_i64 {
                tx.commit().await?;
                return Ok(ReplaceOutcome::Swapped { rows: 0 });
            }
        }

        let col_list =
            sync_postgres_target_columns(&tx, &staging, config.target, &target_q).await?;

        tx.execute(&format!("DELETE FROM {target_q}"), &[]).await?;
        let inserted = tx
            .execute(
                &format!(
                    "INSERT INTO {target_q} ({col_list}) SELECT {col_list} FROM {staging_q} WHERE _goodfetch_run_id = $1 AND _goodfetch_run_epoch = $2"
                ),
                &[&run.run_id, &epoch_i64],
            )
            .await?;
        tx.execute(
            &format!("DELETE FROM {staging_q} WHERE _goodfetch_run_id = $1"),
            &[&run.run_id],
        )
        .await?;
        tx.execute(
            "INSERT INTO _goodfetch_swaps (target, run_id, run_epoch) VALUES ($1, $2, $3)
             ON CONFLICT (target, run_id) DO UPDATE SET run_epoch = EXCLUDED.run_epoch",
            &[&config.target, &run.run_id, &epoch_i64],
        )
        .await?;
        tx.commit().await?;
        Ok(ReplaceOutcome::Swapped { rows: inserted })
    }
}

impl RowStoreDialect for PostgresDialect {
    type Error = PostgresError;

    fn on_mode_changed(&mut self) {
        self.tables_ensured = false;
        self.statements.clear();
    }

    fn ensure_ready(&mut self, config: &RowStoreConfig<'_>) -> Result<(), Self::Error> {
        crate::contract::block_on_current(PostgresError::NoRuntime, self.ensure_tables(config))
    }

    fn load_schema(&mut self, config: &RowStoreConfig<'_>) -> Result<TableSchema, Self::Error> {
        crate::contract::block_on_current(PostgresError::NoRuntime, self.load_schema_async(config))
    }

    fn probe_and_fence(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<Probe, Self::Error> {
        crate::contract::block_on_current(
            PostgresError::NoRuntime,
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
        crate::contract::block_on_current(
            PostgresError::NoRuntime,
            self.apply_batch_async(config, batch, schema, prepared),
        )
    }

    fn finish_replace(
        &mut self,
        config: &RowStoreConfig<'_>,
        run: &RunCopy,
    ) -> Result<ReplaceOutcome, Self::Error> {
        crate::contract::block_on_current(
            PostgresError::NoRuntime,
            self.finish_replace_async(config, run),
        )
    }

    fn current_epoch(
        &mut self,
        config: &RowStoreConfig<'_>,
        run_id: &str,
    ) -> Result<Option<u64>, Self::Error> {
        crate::contract::block_on_current(
            PostgresError::NoRuntime,
            self.current_epoch_async(config.target, run_id),
        )
    }

    fn rejected_record(reason: String) -> Self::Error {
        PostgresError::RejectedRecord(reason)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        map_postgres_error(error)
    }
}

async fn sync_postgres_target_columns(
    tx: &Transaction<'_>,
    staging: &str,
    target: &str,
    target_q: &str,
) -> Result<String, PostgresError> {
    let staging_cols = tx
        .query(
            "SELECT column_name, data_type
             FROM information_schema.columns
             WHERE table_schema = current_schema() AND table_name = $1
             ORDER BY ordinal_position",
            &[&staging],
        )
        .await?;
    let target_cols: HashMap<String, ColumnType> = tx
        .query(
            "SELECT column_name, data_type
             FROM information_schema.columns
             WHERE table_schema = current_schema() AND table_name = $1",
            &[&target],
        )
        .await?
        .into_iter()
        .map(|r| {
            let name: String = r.get(0);
            let dt: String = r.get(1);
            (name, ColumnType::from_postgres_type(&dt))
        })
        .collect();

    let mut col_names = Vec::with_capacity(staging_cols.len());
    for row in &staging_cols {
        let name: String = row.get(0);
        let data_type: String = row.get(1);
        if !name.starts_with("_goodfetch_") {
            let col_q = quote_ident(&name);
            let stage_ty = ColumnType::from_postgres_type(&data_type);
            match target_cols.get(&name).copied() {
                None => {
                    let sql_ty = stage_ty.postgres_type();
                    tx.execute(
                        &format!(
                            "ALTER TABLE {target_q} ADD COLUMN IF NOT EXISTS {col_q} {sql_ty}"
                        ),
                        &[],
                    )
                    .await?;
                }
                Some(existing_ty) if existing_ty != stage_ty => {
                    let sql_ty = stage_ty.postgres_type();
                    tx.execute(
                        &format!("ALTER TABLE {target_q} ALTER COLUMN {col_q} TYPE {sql_ty}"),
                        &[],
                    )
                    .await?;
                }
                Some(_) => {}
            }
        }
        col_names.push(quote_ident(&name));
    }
    Ok(col_names.join(", "))
}

async fn create_data_table(
    client: &Client,
    table_name: &str,
    table_q: &str,
    mode: WriteMode,
    keyed: bool,
) -> Result<(), PostgresError> {
    let mut ddl = format!(
        "CREATE TABLE IF NOT EXISTS {table_q} (
            _goodfetch_delivery_id TEXT PRIMARY KEY,
            _goodfetch_dataset TEXT NOT NULL,
            _goodfetch_record_number BIGINT NOT NULL,
            _goodfetch_run_id TEXT NOT NULL,
            _goodfetch_run_epoch BIGINT NOT NULL,
            _goodfetch_committed_at TEXT NOT NULL,
            _goodfetch_meta JSONB,
            _goodfetch_key TEXT,
            _goodfetch_deleted BOOLEAN NOT NULL DEFAULT FALSE,
            _goodfetch_valid_from TEXT,
            _goodfetch_valid_to TEXT
        );"
    );
    if keyed
        && matches!(
            mode,
            WriteMode::Upsert | WriteMode::InsertOnly | WriteMode::Replace
        )
    {
        let idx = quote_ident(&format!("idx_{table_name}_gf_key"));
        let identity = conflict_key_columns(mode).join(", ");
        let _ = write!(
            ddl,
            "CREATE UNIQUE INDEX IF NOT EXISTS {idx}
             ON {table_q} ({identity})
             WHERE _goodfetch_key IS NOT NULL;"
        );
    } else if keyed && mode == WriteMode::History {
        let idx = quote_ident(&format!("idx_{table_name}_gf_history_open"));
        let _ = write!(
            ddl,
            "CREATE INDEX IF NOT EXISTS {idx}
             ON {table_q} (_goodfetch_dataset, _goodfetch_key)
             WHERE _goodfetch_valid_to IS NULL;"
        );
    }
    client.batch_execute(&ddl).await?;
    Ok(())
}

const FENCE_SQL: &str = "INSERT INTO _goodfetch_deliveries (target, run_id, run_epoch)
     VALUES ($1, $2, $3)
     ON CONFLICT (target, run_id)
     DO UPDATE SET run_epoch = _goodfetch_deliveries.run_epoch
     RETURNING run_epoch";

const ADMIT_DELIVERY_LOG_SQL: &str =
    "INSERT INTO _goodfetch_delivery_log (target, delivery_id, run_id, run_epoch, dataset, record_number)
     SELECT $1, d_id, $2, $3, $4, rec_num
     FROM UNNEST($5::TEXT[], $6::BIGINT[]) AS t(d_id, rec_num)
     ON CONFLICT (target, delivery_id) DO NOTHING
     RETURNING delivery_id";

async fn prepare_cached(
    tx: &Transaction<'_>,
    cache: &mut HashMap<String, Statement>,
    sql: &str,
) -> Result<Statement, PostgresError> {
    if let Some(stmt) = cache.get(sql) {
        return Ok(stmt.clone());
    }
    let stmt = tx.prepare(sql).await?;
    cache.insert(sql.to_owned(), stmt.clone());
    Ok(stmt)
}

#[expect(
    clippy::too_many_arguments,
    reason = "epoch fence check threads transaction, statement cache, target/write tables, mode, run identity and round-trip counter"
)]
async fn check_and_bump_fence(
    tx: &Transaction<'_>,
    statements: &mut HashMap<String, Statement>,
    target: &str,
    write_table: &str,
    mode: WriteMode,
    run_id: &str,
    epoch_i64: i64,
    round_trips: &mut u64,
) -> Result<Option<u64>, PostgresError> {
    let stmt = prepare_cached(tx, statements, FENCE_SQL).await?;
    let row = tx.query_one(&stmt, &[&target, &run_id, &epoch_i64]).await?;
    *round_trips += 1;
    let current: i64 = row.get(0);
    if current > epoch_i64 {
        return Ok(Some(u64::try_from(current).unwrap_or(u64::MAX)));
    }
    if epoch_i64 > current {
        tx.execute(
            "UPDATE _goodfetch_deliveries SET run_epoch = $3 WHERE target = $1 AND run_id = $2",
            &[&target, &run_id, &epoch_i64],
        )
        .await?;
        let write_q = quote_ident(write_table);
        let affected_keys: BTreeSet<(String, String)> = if mode == WriteMode::History {
            let deleted = tx
                .query(
                    &format!(
                        "DELETE FROM {write_q}
                         WHERE _goodfetch_run_id = $1 AND _goodfetch_run_epoch < $2
                         RETURNING _goodfetch_dataset, _goodfetch_key"
                    ),
                    &[&run_id, &epoch_i64],
                )
                .await?;
            deleted
                .into_iter()
                .filter_map(|r| {
                    let key: Option<String> = r.get(1);
                    key.map(|k| (r.get::<_, String>(0), k))
                })
                .collect()
        } else {
            tx.execute(
                &format!(
                    "DELETE FROM {write_q} WHERE _goodfetch_run_id = $1 AND _goodfetch_run_epoch < $2"
                ),
                &[&run_id, &epoch_i64],
            )
            .await?;
            BTreeSet::new()
        };
        tx.execute(
            "DELETE FROM _goodfetch_delivery_log WHERE target = $1 AND run_id = $2 AND run_epoch < $3",
            &[&target, &run_id, &epoch_i64],
        )
        .await?;
        *round_trips += 3;
        if mode == WriteMode::History && !affected_keys.is_empty() {
            reopen_postgres_history_keys(tx, &write_q, &affected_keys).await?;
            *round_trips += 1;
        }
    }
    Ok(None)
}

/// For each `(dataset, key)` whose stale-epoch rows were deleted on takeover,
/// reopens its single latest remaining version in portable order only when no
/// open version (`_goodfetch_valid_to IS NULL`) remains.
async fn reopen_postgres_history_keys(
    tx: &Transaction<'_>,
    write_q: &str,
    affected_keys: &BTreeSet<(String, String)>,
) -> Result<(), PostgresError> {
    let datasets: Vec<&str> = affected_keys.iter().map(|(ds, _)| ds.as_str()).collect();
    let keys: Vec<&str> = affected_keys.iter().map(|(_, k)| k.as_str()).collect();
    let sql = format!(
        "WITH affected(dataset, key_val) AS (
            SELECT * FROM UNNEST($1::TEXT[], $2::TEXT[])
         ),
         needs_reopen AS (
            SELECT a.dataset, a.key_val
            FROM affected a
            WHERE NOT EXISTS (
                SELECT 1
                FROM {write_q} o
                WHERE o._goodfetch_dataset = a.dataset
                  AND o._goodfetch_key = a.key_val
                  AND o._goodfetch_valid_to IS NULL
            )
         ),
         winners AS (
            SELECT DISTINCT ON (t._goodfetch_dataset, t._goodfetch_key)
                t._goodfetch_delivery_id
            FROM {write_q} t
            INNER JOIN needs_reopen n
                ON t._goodfetch_dataset = n.dataset
               AND t._goodfetch_key = n.key_val
            ORDER BY t._goodfetch_dataset,
                     t._goodfetch_key,
                     t._goodfetch_valid_to DESC NULLS LAST,
                     t._goodfetch_valid_from DESC NULLS LAST,
                     t._goodfetch_record_number DESC,
                     t._goodfetch_delivery_id DESC
         )
         UPDATE {write_q}
         SET _goodfetch_valid_to = NULL
         WHERE _goodfetch_delivery_id IN (SELECT _goodfetch_delivery_id FROM winners)"
    );
    tx.execute(&sql, &[&datasets, &keys]).await?;
    Ok(())
}

async fn apply_schema_changes(
    tx: &Transaction<'_>,
    table: &str,
    changes: &[SchemaChange],
) -> Result<u64, PostgresError> {
    if changes.is_empty() {
        return Ok(0);
    }
    // Coalesce per-column changes within the batch so adding a column and
    // widening it in the same batch emits a single `ADD COLUMN ... <widened>`
    // instead of conflicting `ADD COLUMN` + `ALTER COLUMN` clauses.
    let mut added: BTreeMap<&str, ColumnType> = BTreeMap::new();
    let mut widened: BTreeMap<&str, ColumnType> = BTreeMap::new();
    for change in changes {
        match change {
            SchemaChange::AddedColumn { name, column_type }
            | SchemaChange::AddedVariantColumn {
                name, column_type, ..
            } => {
                added.insert(name.as_str(), *column_type);
            }
            SchemaChange::WidenedColumn { name, to, .. } => {
                if let Some(ty) = added.get_mut(name.as_str()) {
                    *ty = *to;
                } else {
                    widened.insert(name.as_str(), *to);
                }
            }
        }
    }
    let table_q = quote_ident(table);
    let mut actions = Vec::with_capacity(added.len() + widened.len());
    for (name, column_type) in added {
        let col_q = quote_ident(name);
        let sql_ty = column_type.postgres_type();
        actions.push(format!("ADD COLUMN IF NOT EXISTS {col_q} {sql_ty}"));
    }
    for (name, to) in widened {
        let col_q = quote_ident(name);
        let sql_ty = to.postgres_type();
        actions.push(format!("ALTER COLUMN {col_q} TYPE {sql_ty}"));
    }
    let sql = format!("ALTER TABLE {table_q} {}", actions.join(", "));
    tx.execute(&sql, &[]).await?;
    Ok(1)
}

async fn admit_delivery_log_batch(
    tx: &Transaction<'_>,
    statements: &mut HashMap<String, Statement>,
    target_table: &str,
    run_id: &str,
    epoch_i64: i64,
    dataset: &str,
    prepared_records: &[(&Delivered, Option<PreparedRow>)],
) -> Result<HashSet<String>, PostgresError> {
    let mut seen = HashSet::with_capacity(prepared_records.len());
    let mut delivery_ids: Vec<&str> = Vec::with_capacity(prepared_records.len());
    let mut record_numbers: Vec<i64> = Vec::with_capacity(prepared_records.len());
    for (record, _) in prepared_records {
        let id = record.delivery_id.as_str();
        if seen.insert(id) {
            delivery_ids.push(id);
            record_numbers.push(i64::try_from(record.number).unwrap_or(i64::MAX));
        }
    }
    let stmt = prepare_cached(tx, statements, ADMIT_DELIVERY_LOG_SQL).await?;
    let rows = tx
        .query(
            &stmt,
            &[
                &target_table,
                &run_id,
                &epoch_i64,
                &dataset,
                &delivery_ids,
                &record_numbers,
            ],
        )
        .await?;
    let mut admitted = HashSet::with_capacity(rows.len());
    for row in rows {
        admitted.insert(row.get::<_, String>(0));
    }
    Ok(admitted)
}

/// Under `WriteMode::Append`, checks whether any non-discarded delivery ID
/// already present in `_goodfetch_delivery_log` is missing from `write_table`
/// (e.g. deleted before `sink.deliver` `redeliver`) and re-admits missing IDs.
/// Executes zero queries in steady state when every batch ID is newly logged.
async fn admit_missing_append_rows(
    tx: &Transaction<'_>,
    write_table: &str,
    prepared_records: &[(&Delivered, Option<PreparedRow>)],
    admitted: &mut HashSet<String>,
) -> Result<u64, PostgresError> {
    let mut seen_logged = HashSet::new();
    let already_logged: Vec<&str> = prepared_records
        .iter()
        .filter_map(|(record, row_opt)| {
            let id = record.delivery_id.as_str();
            (row_opt.is_some() && !admitted.contains(id) && seen_logged.insert(id)).then_some(id)
        })
        .collect();
    if already_logged.is_empty() {
        return Ok(0);
    }
    let table_q = quote_ident(write_table);
    let present_rows = tx
        .query(
            &format!(
                "SELECT _goodfetch_delivery_id FROM {table_q}
                 WHERE _goodfetch_delivery_id = ANY($1)"
            ),
            &[&already_logged],
        )
        .await?;
    let present: HashSet<String> = present_rows
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect();
    for id in already_logged {
        if !present.contains(id) {
            admitted.insert(id.to_owned());
        }
    }
    Ok(1)
}

fn push_user_column_array(
    params: &mut Vec<PgParam>,
    rows: &[PlannedRow<'_>],
    col: &str,
    col_ty: ColumnType,
) {
    match col_ty {
        ColumnType::Bool => {
            let values = rows
                .iter()
                .map(|p| match p.row.columns.get(col) {
                    Some(ColumnValue::Bool(b)) => Some(*b),
                    _ => None,
                })
                .collect();
            params.push(PgParam::BoolArray(values));
        }
        ColumnType::Integer => {
            let values = rows
                .iter()
                .map(|p| match p.row.columns.get(col) {
                    Some(ColumnValue::Integer(i)) => Some(*i),
                    _ => None,
                })
                .collect();
            params.push(PgParam::I64Array(values));
        }
        ColumnType::Float => {
            #[expect(
                clippy::cast_precision_loss,
                reason = "widened DOUBLE PRECISION column receives integer value as f64"
            )]
            let values = rows
                .iter()
                .map(|p| match p.row.columns.get(col) {
                    Some(ColumnValue::Float(f)) => Some(*f),
                    Some(ColumnValue::Integer(i)) => Some(*i as f64),
                    _ => None,
                })
                .collect();
            params.push(PgParam::F64Array(values));
        }
        ColumnType::Text => {
            let values = rows
                .iter()
                .map(|p| match p.row.columns.get(col) {
                    Some(ColumnValue::Text(s) | ColumnValue::Json(s)) => Some(s.clone()),
                    Some(ColumnValue::Bool(b)) => Some(b.to_string()),
                    Some(ColumnValue::Integer(i)) => Some(i.to_string()),
                    Some(ColumnValue::Float(f)) => Some(f.to_string()),
                    Some(ColumnValue::Null) | None => None,
                })
                .collect();
            params.push(PgParam::TextArray(values));
        }
        ColumnType::Json => {
            let values = rows
                .iter()
                .map(|p| match p.row.columns.get(col) {
                    Some(ColumnValue::Json(j)) => {
                        Some(serde_json::from_str(j).unwrap_or_else(|_| Value::String(j.clone())))
                    }
                    Some(ColumnValue::Text(s)) => Some(Value::String(s.clone())),
                    Some(ColumnValue::Bool(b)) => Some(Value::Bool(*b)),
                    Some(ColumnValue::Integer(i)) => Some(Value::from(*i)),
                    Some(ColumnValue::Float(f)) => {
                        serde_json::Number::from_f64(*f).map(Value::Number)
                    }
                    Some(ColumnValue::Null) | None => None,
                })
                .collect();
            params.push(PgParam::JsonArray(values));
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "batched UNNEST insert carries transaction, statement cache, target table, mode, run identity, dataset, schema and planned rows"
)]
async fn insert_rows_batched(
    tx: &Transaction<'_>,
    statements: &mut HashMap<String, Statement>,
    table: &str,
    mode: WriteMode,
    run: &RunCopy,
    dataset: &str,
    schema: &TableSchema,
    planned: PlannedBatch<'_>,
) -> Result<bool, PostgresError> {
    let rows = planned.rows;
    if rows.is_empty() {
        return Ok(false);
    }

    let user_cols = schema.columns();
    let has_history_close = mode == WriteMode::History && !planned.history_closes.is_empty();
    let table_q = quote_ident(table);
    let sql = build_unnest_insert_sql(&table_q, mode, &user_cols, has_history_close);

    let mut params: Vec<PgParam> = Vec::with_capacity(10 + user_cols.len() + 2);
    params.push(PgParam::TextScalar(dataset.to_owned()));
    params.push(PgParam::TextScalar(run.run_id.clone()));
    params.push(PgParam::I64Scalar(
        i64::try_from(run.run_epoch).unwrap_or(i64::MAX),
    ));
    params.push(PgParam::TextArray(
        rows.iter()
            .map(|p| Some(p.record.delivery_id.as_str().to_owned()))
            .collect(),
    ));
    params.push(PgParam::I64Array(
        rows.iter()
            .map(|p| Some(i64::try_from(p.record.number).unwrap_or(i64::MAX)))
            .collect(),
    ));
    params.push(PgParam::TextArray(
        rows.iter()
            .map(|p| Some(p.record.committed_at.clone()))
            .collect(),
    ));
    params.push(PgParam::JsonArray(
        rows.iter().map(|p| p.row.meta.clone()).collect(),
    ));
    params.push(PgParam::TextArray(
        rows.iter().map(|p| p.key_text.clone()).collect(),
    ));
    params.push(PgParam::TextArray(
        rows.iter()
            .map(|p| (mode == WriteMode::History).then(|| p.record.committed_at.clone()))
            .collect(),
    ));
    params.push(PgParam::TextArray(
        rows.iter().map(|p| p.valid_to.map(str::to_owned)).collect(),
    ));
    for (col, col_ty) in &user_cols {
        push_user_column_array(&mut params, &rows, col, *col_ty);
    }
    if has_history_close {
        let mut close_keys = Vec::with_capacity(planned.history_closes.len());
        let mut close_ts = Vec::with_capacity(planned.history_closes.len());
        for (key, ts) in planned.history_closes {
            close_keys.push(Some(key));
            close_ts.push(Some(ts.to_owned()));
        }
        params.push(PgParam::TextArray(close_keys));
        params.push(PgParam::TextArray(close_ts));
    }

    let stmt = prepare_cached(tx, statements, &sql).await?;
    let param_refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(PgParam::as_sql).collect();
    tx.execute(&stmt, &param_refs).await?;
    Ok(true)
}

fn build_unnest_insert_sql(
    table_q: &str,
    mode: WriteMode,
    user_cols: &[(&str, ColumnType)],
    has_history_close: bool,
) -> String {
    let mut insert_cols: Vec<String> = vec![
        quote_ident("_goodfetch_delivery_id"),
        quote_ident("_goodfetch_dataset"),
        quote_ident("_goodfetch_record_number"),
        quote_ident("_goodfetch_run_id"),
        quote_ident("_goodfetch_run_epoch"),
        quote_ident("_goodfetch_committed_at"),
        quote_ident("_goodfetch_meta"),
        quote_ident("_goodfetch_key"),
        quote_ident("_goodfetch_valid_from"),
        quote_ident("_goodfetch_valid_to"),
    ];
    let mut select_exprs: Vec<String> = vec![
        "u.delivery_id".to_owned(),
        "$1".to_owned(),
        "u.record_number".to_owned(),
        "$2".to_owned(),
        "$3".to_owned(),
        "u.committed_at".to_owned(),
        "u.meta".to_owned(),
        "u.key_val".to_owned(),
        "u.valid_from".to_owned(),
        "u.valid_to".to_owned(),
    ];
    let mut unnest_args: Vec<String> = vec![
        "$4::TEXT[]".to_owned(),
        "$5::BIGINT[]".to_owned(),
        "$6::TEXT[]".to_owned(),
        "$7::JSONB[]".to_owned(),
        "$8::TEXT[]".to_owned(),
        "$9::TEXT[]".to_owned(),
        "$10::TEXT[]".to_owned(),
    ];
    let mut unnest_aliases: Vec<String> = vec![
        "delivery_id".to_owned(),
        "record_number".to_owned(),
        "committed_at".to_owned(),
        "meta".to_owned(),
        "key_val".to_owned(),
        "valid_from".to_owned(),
        "valid_to".to_owned(),
    ];

    let mut next_param = 11_usize;
    for (idx, (col, col_ty)) in user_cols.iter().enumerate() {
        let alias = format!("c_{idx}");
        insert_cols.push(quote_ident(col));
        select_exprs.push(format!("u.{alias}"));
        unnest_args.push(format!("${next_param}::{}[]", col_ty.postgres_type()));
        unnest_aliases.push(alias);
        next_param += 1;
    }

    let mut sql = String::new();
    if has_history_close {
        let close_keys_param = next_param;
        let close_ts_param = next_param + 1;
        let _ = write!(
            sql,
            "WITH closed AS (
                UPDATE {table_q} AS t
                SET _goodfetch_valid_to = c.valid_to
                FROM UNNEST(${close_keys_param}::TEXT[], ${close_ts_param}::TEXT[]) AS c(k, valid_to)
                WHERE t._goodfetch_dataset = $1
                  AND t._goodfetch_key = c.k
                  AND t._goodfetch_valid_to IS NULL
                RETURNING 1
             ) "
        );
    }

    let _ = write!(
        sql,
        "INSERT INTO {table_q} ({}) SELECT {} FROM UNNEST({}) AS u({})",
        insert_cols.join(", "),
        select_exprs.join(", "),
        unnest_args.join(", "),
        unnest_aliases.join(", "),
    );
    append_on_conflict_clause(&mut sql, mode, user_cols);
    sql
}

fn append_on_conflict_clause(sql: &mut String, mode: WriteMode, user_cols: &[(&str, ColumnType)]) {
    match mode {
        WriteMode::Append | WriteMode::History => {
            sql.push_str(" ON CONFLICT (_goodfetch_delivery_id) DO NOTHING");
        }
        WriteMode::InsertOnly => {
            sql.push_str(
                " ON CONFLICT (_goodfetch_dataset, _goodfetch_key) WHERE _goodfetch_key IS NOT NULL DO NOTHING",
            );
        }
        WriteMode::Upsert | WriteMode::Replace => {
            let identity = conflict_key_columns(mode).join(", ");
            let mut updates = vec![
                "_goodfetch_delivery_id = EXCLUDED._goodfetch_delivery_id".to_owned(),
                "_goodfetch_record_number = EXCLUDED._goodfetch_record_number".to_owned(),
                "_goodfetch_run_id = EXCLUDED._goodfetch_run_id".to_owned(),
                "_goodfetch_run_epoch = EXCLUDED._goodfetch_run_epoch".to_owned(),
                "_goodfetch_committed_at = EXCLUDED._goodfetch_committed_at".to_owned(),
                "_goodfetch_meta = EXCLUDED._goodfetch_meta".to_owned(),
            ];
            for (col, _) in user_cols {
                let q = quote_ident(col);
                updates.push(format!("{q} = EXCLUDED.{q}"));
            }
            let _ = write!(
                sql,
                " ON CONFLICT ({identity}) WHERE _goodfetch_key IS NOT NULL DO UPDATE SET {}",
                updates.join(", ")
            );
        }
    }
}

fn classify_postgres_sqlstate(code: &SqlState) -> Option<FailureKind> {
    if *code == SqlState::INVALID_PASSWORD
        || *code == SqlState::INVALID_AUTHORIZATION_SPECIFICATION
        || *code == SqlState::INSUFFICIENT_PRIVILEGE
    {
        return Some(FailureKind::Auth);
    }
    if *code == SqlState::CHECK_VIOLATION
        || *code == SqlState::NOT_NULL_VIOLATION
        || *code == SqlState::UNIQUE_VIOLATION
        || *code == SqlState::INVALID_TEXT_REPRESENTATION
        || *code == SqlState::STRING_DATA_RIGHT_TRUNCATION
        || *code == SqlState::PROGRAM_LIMIT_EXCEEDED
    {
        return Some(FailureKind::RejectedRecords);
    }
    if *code == SqlState::T_R_SERIALIZATION_FAILURE
        || *code == SqlState::T_R_DEADLOCK_DETECTED
        || *code == SqlState::TOO_MANY_CONNECTIONS
        || *code == SqlState::ADMIN_SHUTDOWN
        || *code == SqlState::CRASH_SHUTDOWN
        || *code == SqlState::CANNOT_CONNECT_NOW
        || code.code().starts_with("08")
    {
        return Some(FailureKind::Transient);
    }
    if *code == SqlState::UNDEFINED_TABLE
        || *code == SqlState::SYNTAX_ERROR
        || *code == SqlState::UNDEFINED_COLUMN
    {
        return Some(FailureKind::Permanent);
    }
    None
}

/// Translates [`PostgresError`] into the driver's [`Failure`] (ADR 0127).
pub fn map_postgres_error(error: PostgresError) -> Failure {
    match error {
        PostgresError::Config(msg) => Failure::new(FailureKind::Permanent, msg),
        PostgresError::NoRuntime => Failure::new(
            FailureKind::Permanent,
            "PostgreSQL Sink requires an active Tokio runtime",
        ),
        PostgresError::RejectedRecord(msg) => Failure::new(FailureKind::RejectedRecords, msg),
        PostgresError::Db(err) => {
            let text = err.to_string();
            if let Some(kind) = err.code().and_then(classify_postgres_sqlstate) {
                return Failure::new(kind, text);
            }
            if err.is_closed() {
                return Failure::new(FailureKind::Transient, text);
            }
            tracing::warn!(error = %text, "unrecognized PostgreSQL failure; treating as transient");
            Failure::new(FailureKind::Unrecognized, text)
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::config(PostgresError::Config("bad dsn".into()), FailureKind::Permanent)]
    #[case::no_runtime(PostgresError::NoRuntime, FailureKind::Permanent)]
    #[case::rejected(PostgresError::RejectedRecord("missing key".into()), FailureKind::RejectedRecords)]
    fn map_postgres_error_classifies_local_errors(
        #[case] err: PostgresError,
        #[case] expected: FailureKind,
    ) {
        assert_eq!(map_postgres_error(err).kind(), expected);
    }

    #[rstest]
    #[case::auth_password(SqlState::INVALID_PASSWORD, Some(FailureKind::Auth))]
    #[case::auth_privilege(SqlState::INSUFFICIENT_PRIVILEGE, Some(FailureKind::Auth))]
    #[case::rejected_check(SqlState::CHECK_VIOLATION, Some(FailureKind::RejectedRecords))]
    #[case::rejected_unique(SqlState::UNIQUE_VIOLATION, Some(FailureKind::RejectedRecords))]
    #[case::rejected_truncation(
        SqlState::STRING_DATA_RIGHT_TRUNCATION,
        Some(FailureKind::RejectedRecords)
    )]
    #[case::rejected_program_limit_54000(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        Some(FailureKind::RejectedRecords)
    )]
    #[case::transient_deadlock(SqlState::T_R_DEADLOCK_DETECTED, Some(FailureKind::Transient))]
    #[case::transient_connection(SqlState::CONNECTION_FAILURE, Some(FailureKind::Transient))]
    #[case::permanent_undefined_table(SqlState::UNDEFINED_TABLE, Some(FailureKind::Permanent))]
    #[case::unrecognized(SqlState::INTERNAL_ERROR, None)]
    fn classify_postgres_sqlstate_maps_54000_to_rejected_records(
        #[case] state: SqlState,
        #[case] expected: Option<FailureKind>,
    ) {
        assert_eq!(classify_postgres_sqlstate(&state), expected);
    }

    #[test]
    fn debug_redacts_postgres_dsn() {
        let sink = PostgresSink::new(
            "postgres://alice:super-secret-pg-pass@localhost:5432/db",
            "records",
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let rendered = format!("{sink:?}");
        assert!(!rendered.contains("super-secret-pg-pass"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn unnest_upsert_sql_is_invariant_across_sparse_column_subsets() {
        let mut schema = TableSchema::default();
        let _ = schema.prepare_record(
            &serde_json::json!({ "sku": "K1", "price": 10, "note": "initial", "tag": "a" }),
            SchemaContract::Evolve,
            false,
        );
        let cols_full = schema.columns();
        let sql_full = build_unnest_insert_sql("\"items\"", WriteMode::Upsert, &cols_full, false);

        // Even after preparing a sparse record that omits `note` and `tag`,
        // `schema.columns()` produces the exact same SQL statement so
        // `self.statements` stays O(1) bounded and Upsert semantics stay
        // batch-boundary-invariant.
        let _ = schema.prepare_record(
            &serde_json::json!({ "sku": "K1", "price": 20 }),
            SchemaContract::Evolve,
            false,
        );
        let cols_sparse = schema.columns();
        let sql_sparse =
            build_unnest_insert_sql("\"items\"", WriteMode::Upsert, &cols_sparse, false);

        assert_eq!(sql_sparse, sql_full);
        assert!(sql_sparse.contains("\"note\" = EXCLUDED.\"note\""));
        assert!(sql_sparse.contains("\"tag\" = EXCLUDED.\"tag\""));
    }

    #[test]
    fn unnest_replace_staging_keys_conflict_by_run_id_dataset_and_key() {
        let mut schema = TableSchema::default();
        let _ = schema.prepare_record(
            &serde_json::json!({ "sku": "K1", "price": 10 }),
            SchemaContract::Evolve,
            false,
        );
        let cols = schema.columns();
        let sql = build_unnest_insert_sql(
            "\"items__goodfetch_staging\"",
            WriteMode::Replace,
            &cols,
            false,
        );
        assert!(
            sql.contains(
                "ON CONFLICT (_goodfetch_run_id, _goodfetch_dataset, _goodfetch_key) WHERE _goodfetch_key IS NOT NULL DO UPDATE SET"
            ),
            "Replace staging conflict target must include _goodfetch_run_id: {sql}"
        );
    }
}
