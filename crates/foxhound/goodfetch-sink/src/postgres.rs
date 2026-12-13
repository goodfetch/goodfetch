//! PostgreSQL and Supabase in-binary Sinks (ADRs 0008, 0026, 0103 and 0127;
//! issue 1162): delivers committed Records to PostgreSQL or Supabase (direct
//! PostgreSQL connection) in every write mode (`append`, `upsert`,
//! `insert_only`, `replace`, `history`) with transactional epoch fencing
//! (`GuaranteeClass::Fenced`), batched `UNNEST` writes (`<= 3` SQL round trips
//! per batch), intra-batch Upsert conflict-key deduplication, schema evolution
//! via [`TableSchema`], and `SqlState` failure translation.
//!
//! Size: one concern, the PostgreSQL/Supabase transactional sink boundary
//! (connection/TLS setup, epoch fence, coalesced schema evolution, batched
//! `UNNEST` SQL planner and executor, prepared-statement cache, and error
//! translation) kept together so the steady-state planner and live executor
//! share one SQL shape and round-trip invariant.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::sync::Arc;

use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner, TaskStarter};
use goodfetch_protocol::foxhound::sink::{SchemaContract, WriteMode};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Statement, Transaction};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::contract::{
    Batch, Delivered, Failure, FailureKind, GuaranteeClass, Primitives, Probe, RunCopy, Written,
};
use crate::schema::{ColumnType, ColumnValue, PreparedRow, SchemaChange, TableSchema};

/// Default PostgreSQL target table when `target` is omitted.
pub const DEFAULT_POSTGRES_TARGET: &str = "records";

/// Errors returned by [`PostgresSink`] before translation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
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

/// Quotes a PostgreSQL identifier safely (`"..."` with doubled internal `"`).
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Built-in PostgreSQL / Supabase Sink implementing [`Primitives`].
pub struct PostgresSink {
    dsn: SecretString,
    target: String,
    mode: WriteMode,
    contract: SchemaContract,
    flatten: bool,
    client: Option<Client>,
    tables_ensured: bool,
    statements: HashMap<String, Statement>,
    owned_tasks: Option<TaskOwner>,
    starter: TaskStarter,
    schema: Option<TableSchema>,
    schema_applied_for: BTreeMap<String, bool>,
    last_batch_round_trips: u64,
    total_write_round_trips: u64,
}

impl fmt::Debug for PostgresSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresSink")
            .field("dsn", &"<redacted>")
            .field("target", &self.target)
            .field("mode", &self.mode)
            .field("contract", &self.contract)
            .field("flatten", &self.flatten)
            .finish_non_exhaustive()
    }
}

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
        Ok(Self {
            dsn,
            target: table,
            mode,
            contract,
            flatten,
            client: None,
            tables_ensured: false,
            statements: HashMap::new(),
            owned_tasks: None,
            starter,
            schema: None,
            schema_applied_for: BTreeMap::new(),
            last_batch_round_trips: 0,
            total_write_round_trips: 0,
        })
    }

    /// Number of SQL round trips executed inside the transaction of the most
    /// recent `write` call (for `F6.postgres_round_trips_per_batch`).
    #[must_use]
    pub const fn last_batch_round_trips(&self) -> u64 {
        self.last_batch_round_trips
    }

    /// Cumulative SQL round trips executed across all `write` calls on this Sink.
    #[must_use]
    pub const fn total_write_round_trips(&self) -> u64 {
        self.total_write_round_trips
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
        sink.owned_tasks = Some(owner);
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
        self.ensure_tables().await?;
        let client = self
            .client
            .as_ref()
            .expect("invariant: connected in ensure_tables");
        let row = client
            .query_opt(
                "SELECT run_epoch FROM _goodfetch_deliveries WHERE target = $1 AND run_id = $2",
                &[&self.target, &run_id],
            )
            .await?;
        Ok(row.and_then(|r| u64::try_from(r.get::<_, i64>(0)).ok()))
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

    async fn ensure_connected(&mut self) -> Result<(), PostgresError> {
        if self.client.is_some() {
            return Ok(());
        }
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[expect(
            deprecated,
            reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
        )]
        let tls_config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|err| PostgresError::Config(format!("TLS config error: {err}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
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

    async fn ensure_tables(&mut self) -> Result<(), PostgresError> {
        self.ensure_connected().await?;
        if self.tables_ensured {
            return Ok(());
        }
        let target_q = quote_ident(&self.target);
        let staging_q = quote_ident(&self.staging_table());
        let mode = self.mode;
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

        create_data_table(client, &self.target, &target_q, mode).await?;
        if mode == WriteMode::Replace {
            create_data_table(client, &self.staging_table(), &staging_q, WriteMode::Upsert).await?;
        }
        self.tables_ensured = true;
        Ok(())
    }

    async fn load_schema(&mut self) -> Result<(), PostgresError> {
        if self.schema.is_some() {
            return Ok(());
        }
        let table = self.write_table();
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
        self.schema = Some(TableSchema::from_existing(&existing));
        Ok(())
    }

    async fn probe_async(&mut self, run: &RunCopy) -> Result<Probe, PostgresError> {
        self.ensure_tables().await?;
        self.load_schema().await?;
        let target = self.target.clone();
        let write_table = self.write_table();
        let mode = self.mode;
        let client = self
            .client
            .as_mut()
            .expect("invariant: connected in ensure_tables");
        let tx = client.transaction().await?;
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);
        let mut probe_rt = 0_u64;
        let _ = check_and_bump_fence(
            &tx,
            &mut self.statements,
            &target,
            &write_table,
            mode,
            &run.run_id,
            epoch_i64,
            &mut probe_rt,
        )
        .await?;
        let delivered_rows = tx
            .query(
                "SELECT dataset, MAX(record_number)
                 FROM _goodfetch_delivery_log
                 WHERE target = $1 AND run_id = $2 AND run_epoch = $3
                 GROUP BY dataset",
                &[&target, &run.run_id, &epoch_i64],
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
        })
    }

    async fn write_async(&mut self, batch: &Batch) -> Result<Written, PostgresError> {
        self.ensure_tables().await?;
        self.load_schema().await?;

        let mut working_schema = self
            .schema
            .as_ref()
            .expect("invariant: schema loaded")
            .clone();
        let mut working_applied = self.schema_applied_for.clone();
        let (prepared_records, pending_changes) = working_schema
            .prepare_batch(
                &mut working_applied,
                batch,
                self.mode,
                self.contract,
                self.flatten,
            )
            .map_err(PostgresError::RejectedRecord)?;

        let write_table = self.write_table();
        let target_table = self.target.clone();
        let mode = self.mode;
        if !pending_changes.is_empty() {
            self.statements.clear();
        }
        let client = self
            .client
            .as_mut()
            .expect("invariant: connected in ensure_tables");
        let tx = client.transaction().await?;
        let mut round_trips = 0_u64;

        let epoch_i64 = i64::try_from(batch.run.run_epoch).unwrap_or(i64::MAX);
        if let Some(superseded) = check_and_bump_fence(
            &tx,
            &mut self.statements,
            &target_table,
            &write_table,
            mode,
            &batch.run.run_id,
            epoch_i64,
            &mut round_trips,
        )
        .await?
        {
            tx.rollback().await?;
            self.last_batch_round_trips = round_trips;
            self.total_write_round_trips = self.total_write_round_trips.saturating_add(round_trips);
            return Ok(Written::Superseded {
                run_epoch: superseded,
            });
        }

        if !pending_changes.is_empty() {
            round_trips += apply_schema_changes(&tx, &write_table, &pending_changes).await?;
            if mode == WriteMode::Replace {
                round_trips += apply_schema_changes(&tx, &target_table, &pending_changes).await?;
            }
        }

        if !prepared_records.is_empty() {
            let admitted = admit_delivery_log_batch(
                &tx,
                &mut self.statements,
                &target_table,
                &batch.run.run_id,
                epoch_i64,
                &batch.dataset,
                &prepared_records,
            )
            .await?;
            round_trips += 1;

            if !admitted.is_empty() {
                let inserted_round_trip = insert_rows_batched(
                    &tx,
                    &mut self.statements,
                    &write_table,
                    mode,
                    &batch.run,
                    &batch.dataset,
                    &working_schema,
                    &prepared_records,
                    &admitted,
                )
                .await?;
                if inserted_round_trip {
                    round_trips += 1;
                }
            }
        }

        tx.commit().await?;
        self.last_batch_round_trips = round_trips;
        self.total_write_round_trips = self.total_write_round_trips.saturating_add(round_trips);
        self.schema = Some(working_schema);
        self.schema_applied_for = working_applied;
        Ok(Written::Delivered)
    }

    async fn finish_async(&mut self, run: &RunCopy) -> Result<Written, PostgresError> {
        if self.mode != WriteMode::Replace {
            return Ok(Written::Delivered);
        }
        self.ensure_tables().await?;
        let target = self.target.clone();
        let staging = self.staging_table();
        let target_q = quote_ident(&target);
        let staging_q = quote_ident(&staging);
        let client = self
            .client
            .as_mut()
            .expect("invariant: connected in ensure_tables");
        let tx = client.transaction().await?;
        let epoch_i64 = i64::try_from(run.run_epoch).unwrap_or(i64::MAX);

        let mut finish_rt = 0_u64;
        if let Some(superseded) = check_and_bump_fence(
            &tx,
            &mut self.statements,
            &target,
            &staging,
            WriteMode::Replace,
            &run.run_id,
            epoch_i64,
            &mut finish_rt,
        )
        .await?
        {
            tx.rollback().await?;
            return Ok(Written::Superseded {
                run_epoch: superseded,
            });
        }
        let swapped = tx
            .query_opt(
                "SELECT run_epoch FROM _goodfetch_swaps WHERE target = $1 AND run_id = $2 FOR UPDATE",
                &[&target, &run.run_id],
            )
            .await?;
        if let Some(row) = swapped {
            let prev: i64 = row.get(0);
            if prev >= epoch_i64 {
                tx.commit().await?;
                return Ok(Written::Delivered);
            }
        }

        let staging_cols = tx
            .query(
                "SELECT column_name, data_type
                 FROM information_schema.columns
                 WHERE table_schema = current_schema() AND table_name = $1
                 ORDER BY ordinal_position",
                &[&staging],
            )
            .await?;
        let mut col_names = Vec::with_capacity(staging_cols.len());
        for row in &staging_cols {
            let name: String = row.get(0);
            let data_type: String = row.get(1);
            if !name.starts_with("_goodfetch_") {
                let col_q = quote_ident(&name);
                let sql_ty = ColumnType::from_postgres_type(&data_type).postgres_type();
                tx.execute(
                    &format!("ALTER TABLE {target_q} ADD COLUMN IF NOT EXISTS {col_q} {sql_ty}"),
                    &[],
                )
                .await?;
            }
            col_names.push(quote_ident(&name));
        }
        let col_list = col_names.join(", ");

        tx.execute(&format!("DELETE FROM {target_q}"), &[]).await?;
        tx.execute(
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
            &[&target, &run.run_id, &epoch_i64],
        )
        .await?;
        tx.commit().await?;
        Ok(Written::Delivered)
    }
}

impl Primitives for PostgresSink {
    type Error = PostgresError;

    fn probe(&mut self, run: &RunCopy) -> Result<Probe, Self::Error> {
        let handle = tokio::runtime::Handle::try_current().map_err(|_| PostgresError::NoRuntime)?;
        handle.block_on(self.probe_async(run))
    }

    fn write(&mut self, batch: &Batch) -> Result<Written, Self::Error> {
        let handle = tokio::runtime::Handle::try_current().map_err(|_| PostgresError::NoRuntime)?;
        handle.block_on(self.write_async(batch))
    }

    fn finish(&mut self, run: &RunCopy) -> Result<Written, Self::Error> {
        let handle = tokio::runtime::Handle::try_current().map_err(|_| PostgresError::NoRuntime)?;
        handle.block_on(self.finish_async(run))
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        map_postgres_error(error)
    }
}

async fn create_data_table(
    client: &Client,
    table_name: &str,
    table_q: &str,
    mode: WriteMode,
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
    if matches!(mode, WriteMode::Upsert | WriteMode::InsertOnly) {
        let idx = quote_ident(&format!("idx_{table_name}_gf_key"));
        let _ = write!(
            ddl,
            "CREATE UNIQUE INDEX IF NOT EXISTS {idx}
             ON {table_q} (_goodfetch_dataset, _goodfetch_key)
             WHERE _goodfetch_key IS NOT NULL;"
        );
    } else if mode == WriteMode::History {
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
        tx.execute(
            &format!(
                "DELETE FROM {write_q} WHERE _goodfetch_run_id = $1 AND _goodfetch_run_epoch < $2"
            ),
            &[&run_id, &epoch_i64],
        )
        .await?;
        tx.execute(
            "DELETE FROM _goodfetch_delivery_log WHERE target = $1 AND run_id = $2 AND run_epoch < $3",
            &[&target, &run_id, &epoch_i64],
        )
        .await?;
        *round_trips += 3;
        if mode == WriteMode::History {
            tx.execute(
                &format!(
                    "UPDATE {write_q} SET _goodfetch_valid_to = NULL
                     WHERE _goodfetch_run_id = $1 AND _goodfetch_valid_to IS NOT NULL"
                ),
                &[&run_id],
            )
            .await?;
            *round_trips += 1;
        }
    }
    Ok(None)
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

struct PendingPgRow<'a> {
    record: &'a Delivered,
    row: &'a PreparedRow,
    key_text: Option<String>,
    valid_to: Option<&'a str>,
}

fn prepare_pg_rows<'a>(
    mode: WriteMode,
    prepared_records: &'a [(&'a Delivered, Option<PreparedRow>)],
    admitted: &HashSet<String>,
) -> (Vec<PendingPgRow<'a>>, Vec<String>, Vec<String>) {
    let mut rows: Vec<PendingPgRow<'a>> = Vec::with_capacity(admitted.len());
    let mut consumed_ids = HashSet::with_capacity(admitted.len());
    for (record, row_opt) in prepared_records {
        let id = record.delivery_id.as_str();
        if !admitted.contains(id) || !consumed_ids.insert(id) {
            continue;
        }
        if let Some(row) = row_opt {
            rows.push(PendingPgRow {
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
        WriteMode::Append => (rows, Vec::new(), Vec::new()),
        WriteMode::Upsert | WriteMode::Replace => {
            // Deduplicate intra-batch duplicate conflict keys (last-write-wins)
            // so `ON CONFLICT DO UPDATE` never triggers PostgreSQL ERROR 21000.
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
            (deduped, Vec::new(), Vec::new())
        }
        WriteMode::InsertOnly => {
            let mut seen_keys = HashSet::new();
            let deduped = rows
                .into_iter()
                .filter(|pending| {
                    pending
                        .key_text
                        .as_deref()
                        .is_none_or(|key| seen_keys.insert(key.to_owned()))
                })
                .collect();
            (deduped, Vec::new(), Vec::new())
        }
        WriteMode::History => {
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
            let mut close_keys = Vec::with_capacity(first_seen.len());
            let mut close_ts = Vec::with_capacity(first_seen.len());
            for (key, ts) in first_seen {
                close_keys.push(key);
                close_ts.push(ts.to_owned());
            }
            (rows, close_keys, close_ts)
        }
    }
}

fn push_user_column_array(
    params: &mut Vec<PgParam>,
    rows: &[PendingPgRow<'_>],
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
    reason = "batched UNNEST insert carries transaction, statement cache, target table, mode, run identity, dataset, schema, prepared records and admitted delivery IDs"
)]
async fn insert_rows_batched(
    tx: &Transaction<'_>,
    statements: &mut HashMap<String, Statement>,
    table: &str,
    mode: WriteMode,
    run: &RunCopy,
    dataset: &str,
    schema: &TableSchema,
    prepared_records: &[(&Delivered, Option<PreparedRow>)],
    admitted: &HashSet<String>,
) -> Result<bool, PostgresError> {
    let (rows, close_keys, close_ts) = prepare_pg_rows(mode, prepared_records, admitted);
    if rows.is_empty() {
        return Ok(false);
    }

    let user_cols: Vec<(&str, ColumnType)> = rows
        .iter()
        .flat_map(|p| p.row.columns.keys().map(String::as_str))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|col| (col, schema.column_type(col).unwrap_or(ColumnType::Text)))
        .collect();

    let has_history_close = mode == WriteMode::History && !close_keys.is_empty();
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
        params.push(PgParam::TextArray(
            close_keys.into_iter().map(Some).collect(),
        ));
        params.push(PgParam::TextArray(close_ts.into_iter().map(Some).collect()));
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
                " ON CONFLICT (_goodfetch_dataset, _goodfetch_key) WHERE _goodfetch_key IS NOT NULL DO UPDATE SET {}",
                updates.join(", ")
            );
        }
    }
}

/// Result of planning a steady-state batched PostgreSQL write (used by
/// benchmarks and `F6.postgres_round_trips_per_batch` counted-work checks).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchSqlPlan {
    /// Total SQL round trips inside the transaction for this batch (fence +
    /// batched delivery-log `UNNEST` + batched data `UNNEST`, always `<= 3` in
    /// steady state regardless of batch size).
    pub round_trips: u64,
    /// Number of surviving rows after intra-batch deduplication.
    pub deduplicated_rows: usize,
    /// Generated batched `UNNEST` SQL statement for the surviving rows.
    pub sql: String,
}

/// Plans the steady-state SQL statements that [`PostgresSink::write_async`]
/// executes for `batch` (using the exact same schema preparation, intra-batch
/// conflict-key deduplication, and `UNNEST` SQL builder as live delivery).
///
/// # Errors
///
/// [`PostgresError::RejectedRecord`] if any Record violates `contract` or
/// lacks a required key under a keyed `mode`.
pub fn plan_steady_state_batch(
    table: &str,
    mode: WriteMode,
    contract: SchemaContract,
    flatten: bool,
    schema: &mut TableSchema,
    schema_applied_for: &mut BTreeMap<String, bool>,
    batch: &Batch,
) -> Result<BatchSqlPlan, PostgresError> {
    let (prepared_records, pending_changes) = schema
        .prepare_batch(schema_applied_for, batch, mode, contract, flatten)
        .map_err(PostgresError::RejectedRecord)?;
    let mut round_trips = 1_u64; // check_and_bump_fence
    if !pending_changes.is_empty() {
        round_trips += 1;
        if mode == WriteMode::Replace {
            round_trips += 1;
        }
    }
    if prepared_records.is_empty() {
        return Ok(BatchSqlPlan {
            round_trips,
            deduplicated_rows: 0,
            sql: String::new(),
        });
    }
    round_trips += 1; // admit_delivery_log_batch (UNNEST)
    let admitted: HashSet<String> = prepared_records
        .iter()
        .map(|(record, _)| record.delivery_id.as_str().to_owned())
        .collect();
    let (rows, close_keys, _) = prepare_pg_rows(mode, &prepared_records, &admitted);
    if rows.is_empty() {
        return Ok(BatchSqlPlan {
            round_trips,
            deduplicated_rows: 0,
            sql: String::new(),
        });
    }
    let user_cols: Vec<(&str, ColumnType)> = rows
        .iter()
        .flat_map(|p| p.row.columns.keys().map(String::as_str))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|col| (col, schema.column_type(col).unwrap_or(ColumnType::Text)))
        .collect();
    let has_history_close = mode == WriteMode::History && !close_keys.is_empty();
    let sql = build_unnest_insert_sql(&quote_ident(table), mode, &user_cols, has_history_close);
    round_trips += 1; // insert_rows_batched (UNNEST)
    Ok(BatchSqlPlan {
        round_trips,
        deduplicated_rows: rows.len(),
        sql,
    })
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
            if let Some(code) = err.code() {
                if *code == SqlState::INVALID_PASSWORD
                    || *code == SqlState::INVALID_AUTHORIZATION_SPECIFICATION
                    || *code == SqlState::INSUFFICIENT_PRIVILEGE
                {
                    return Failure::new(FailureKind::Auth, text);
                }
                if *code == SqlState::CHECK_VIOLATION
                    || *code == SqlState::NOT_NULL_VIOLATION
                    || *code == SqlState::UNIQUE_VIOLATION
                    || *code == SqlState::INVALID_TEXT_REPRESENTATION
                    || *code == SqlState::STRING_DATA_RIGHT_TRUNCATION
                {
                    return Failure::new(FailureKind::RejectedRecords, text);
                }
                if *code == SqlState::T_R_SERIALIZATION_FAILURE
                    || *code == SqlState::T_R_DEADLOCK_DETECTED
                    || *code == SqlState::TOO_MANY_CONNECTIONS
                    || *code == SqlState::ADMIN_SHUTDOWN
                    || *code == SqlState::CRASH_SHUTDOWN
                    || *code == SqlState::CANNOT_CONNECT_NOW
                    || code.code().starts_with("08")
                {
                    return Failure::new(FailureKind::Transient, text);
                }
                if *code == SqlState::UNDEFINED_TABLE
                    || *code == SqlState::SYNTAX_ERROR
                    || *code == SqlState::UNDEFINED_COLUMN
                {
                    return Failure::new(FailureKind::Permanent, text);
                }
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
}
