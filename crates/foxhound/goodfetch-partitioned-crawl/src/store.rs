//! Persistence for Partitioned crawls:
//! - Lead Daemon user store (`partitioned-crawls.sqlite`) recording each
//!   Partitioned crawl's ID, Partition map, and Partition Run IDs so any
//!   `run.report`, `run.stop`, `run.abort`, `run.pause`, `run.checkpoint`,
//!   `run.resume`, or `run.records` call survives Daemon restarts (ADR 0054).
//! - Per-Partition run-state table (`partitioned_crawl_membership`) so a
//!   resumed Partition recovers its `LimitScope { kind: "partitioned_crawl", id }`
//!   automatically through `Contribution::with_limit_scope_reader` (ADR 0041,
//!   0054 and 0087).

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_engine::run_state::RunStateTables;
use goodfetch_engine::user_store::{UserStore, UserStoreError, UserStoreKind};
use goodfetch_protocol::catalog::{ProtocolVersion, schema_of};
use goodfetch_protocol::formats::{Format, Rule, Storage};
use goodfetch_protocol::foxhound::crawl::CrawlStartParams;
use goodfetch_protocol::foxhound::dataset::DatasetRecord;
use goodfetch_protocol::foxhound::dataset_view::DatasetSummary;
use goodfetch_protocol::foxhound::usage::PARTITIONED_CRAWL;
use goodfetch_protocol::run::{LimitScope, RunId, RunReport, RunUsage};
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};

use crate::rendezvous::PartitionMap;

/// The Partitioned crawl store's format (ADR 0054 and ADR 0098).
const PARTITIONED_CRAWL_STORE: Format = Format {
    name: "partitioned-crawl-store",
    version: ProtocolVersion { major: 0, minor: 1 },
    storage: Storage::Sqlite,
    rule: Rule::SharedStore,
    hello_from: &[],
    schema: schema_of::<serde_json::Value>,
};

const STORE_TABLES: &[&str] = &["partitioned_crawls"];

/// SQLite DDL statements creating the Partitioned crawl user store tables.
pub const STORE_STATEMENTS: &[&str] = &["CREATE TABLE IF NOT EXISTS partitioned_crawls (
        crawl_id TEXT NOT NULL PRIMARY KEY,
        record_json TEXT NOT NULL,
        created_at INTEGER NOT NULL
    ) STRICT"];

/// The per-major user store holding Partitioned crawl coordination state on the
/// Lead Daemon.
pub static STORE: UserStoreKind = UserStoreKind::new(
    "partitioned-crawls.sqlite",
    &PARTITIONED_CRAWL_STORE,
    STORE_TABLES,
    STORE_STATEMENTS,
    "partitioned crawl store",
);

/// The run-state tables added to every Foxhound run file to remember which
/// Partitioned crawl a Partition Run belongs to (so resume re-attaches the
/// `partitioned_crawl` Limit scope and partition map) and any per-domain state
/// other areas attach to a domain key (ADR 0054).
pub const RUN_STATE_TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-partitioned-crawl",
    statements: &[
        "CREATE TABLE IF NOT EXISTS partitioned_crawl_membership (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            crawl_id TEXT NOT NULL,
            partition_index INTEGER NOT NULL,
            map_json TEXT NOT NULL
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS partition_domain_state (
            domain_key TEXT NOT NULL,
            area TEXT NOT NULL,
            state_json TEXT NOT NULL,
            PRIMARY KEY (domain_key, area)
        ) STRICT",
    ],
};

/// Final committed state archived from a Partition before its Group member
/// leaves the Partitioned crawl so `run.report`, `run.usage`, `run.records`,
/// `dataset.page`, and `dataset.list` preserve all committed work (ADR 0054).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedPartition {
    /// Departed Partition index.
    pub partition: u32,
    /// Departed Group member name.
    pub member: String,
    /// Departed Partition's Run ID.
    pub run_id: RunId,
    /// Final `RunReport` of the departed Partition, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<RunReport>,
    /// Final `RunUsage` of the departed Partition.
    #[serde(default)]
    pub usage: RunUsage,
    /// Final Dataset summaries declared/committed on the departed Partition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub datasets: Vec<DatasetSummary>,
    /// Committed Dataset records keyed by dataset name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub records: BTreeMap<String, Vec<DatasetRecord>>,
}

/// Structured error recorded when a Partition's link forwarder could not
/// confirm durable acceptance or deduplication by a live owner Partition
/// before its deadline or cancellation (ADR 0054, Q22, #4478).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardingIncompleteRecord {
    /// Structured error code (`"partition_forward_incomplete"`).
    pub code: String,
    /// Human-readable description of why forwarded links remained undelivered.
    pub message: String,
    /// Source Partition index whose forwarder hit the terminal outcome.
    pub source_partition: u32,
    /// Source Partition Run ID.
    pub source_run_id: RunId,
    /// Number of forwarded links left undelivered (in-flight + pending + spilled).
    pub undelivered_count: u64,
    /// Distinct domain keys whose forwarded links could not be delivered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    /// Machine-readable terminal reason (`"no_live_owner"`, `"deadline_exceeded"`,
    /// `"cancelled"`, `"handoff_unavailable"`).
    pub reason: String,
}

/// Durable record of one Partitioned crawl on the Lead Daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionedCrawlRecord {
    /// The Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Current Partition map (including `map_epoch` and each Partition's Run ID
    /// and Group member).
    pub map: PartitionMap,
    /// Unix epoch milliseconds when created.
    pub created_at: i64,
    /// Resolved `crawl.domain_keys` host-to-key overrides preserved across
    /// Daemon restarts and `run.resume` (ADR 0004 and ADR 0054).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub domain_keys: BTreeMap<String, String>,
    /// Original `crawl.start` parameters replicated to Lead so member-join
    /// rebalancing works regardless of which member received `crawl.start` or
    /// across Lead restarts (ADR 0054).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_params: Option<CrawlStartParams>,
    /// Domain keys seeded or discovered for this Partitioned crawl.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub known_domains: BTreeSet<String>,
    /// Archived final outputs of Partitions that departed via member removal
    /// so aggregation retains all committed work (ADR 0054).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub departed: Vec<ArchivedPartition>,
    /// Unrecoverable forwarding failures recorded when forwarded links could
    /// not be accepted or deduplicated by a live owner Partition (ADR 0054,
    /// Q22, #4478).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incomplete_forwards: Vec<ForwardingIncompleteRecord>,
}

/// Records `membership` inside a Partition's own run-state SQLite file.
///
/// # Errors
///
/// SQLite errors while writing the membership row.
pub fn write_partition_membership(
    connection: &Connection,
    crawl_id: &RunId,
    partition_index: u32,
    map: &PartitionMap,
) -> rusqlite::Result<()> {
    let map_json = serde_json::to_string(map).expect("invariant: PartitionMap encodes as JSON");
    connection
        .prepare_cached(
            "INSERT INTO partitioned_crawl_membership (id, crawl_id, partition_index, map_json)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET
                 crawl_id = excluded.crawl_id,
                 partition_index = excluded.partition_index,
                 map_json = excluded.map_json",
        )?
        .execute((crawl_id.as_str(), i64::from(partition_index), map_json))?;
    Ok(())
}

/// Reads the Partition membership row from a Partition's run file, if present.
///
/// # Errors
///
/// SQLite errors while querying.
pub fn read_partition_membership(
    connection: &Connection,
) -> rusqlite::Result<Option<(RunId, u32, PartitionMap)>> {
    let row: Option<(String, i64, String)> = connection
        .prepare_cached(
            "SELECT crawl_id, partition_index, map_json FROM partitioned_crawl_membership WHERE id = 1",
        )?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()?;
    let Some((crawl_id_str, idx, map_json)) = row else {
        return Ok(None);
    };
    let Ok(crawl_id) = RunId::parse(&crawl_id_str) else {
        return Ok(None);
    };
    let Ok(map) = serde_json::from_str::<PartitionMap>(&map_json) else {
        return Ok(None);
    };
    Ok(Some((
        crawl_id,
        u32::try_from(idx).unwrap_or_default(),
        map,
    )))
}

/// `LimitScopeReader` callback for `Contribution::with_limit_scope_reader`:
/// returns `LimitScope { kind: "partitioned_crawl", id }` when the opened Run
/// belongs to a Partitioned crawl.
///
/// # Errors
///
/// SQLite errors while querying.
pub fn read_partition_limit_scopes(connection: &Connection) -> rusqlite::Result<Vec<LimitScope>> {
    let crawl_id: Option<String> = connection
        .prepare_cached("SELECT crawl_id FROM partitioned_crawl_membership WHERE id = 1")?
        .query_row([], |row| row.get(0))
        .optional()?;
    Ok(crawl_id
        .map(|id| LimitScope {
            kind: PARTITIONED_CRAWL.to_owned(),
            id,
        })
        .into_iter()
        .collect())
}

/// Persists `record` into the Lead Daemon's `partitioned-crawls` user store.
///
/// # Errors
///
/// Store read/write errors.
///
/// # Cancel safety
///
/// Dropping the future stops waiting for confirmation; a write already queued
/// on the store actor may still commit.
pub async fn save_record(
    store: &UserStore,
    record: PartitionedCrawlRecord,
) -> Result<(), UserStoreError> {
    let crawl_id = record.crawl_id.as_str().to_owned();
    let record_json =
        serde_json::to_string(&record).expect("invariant: PartitionedCrawlRecord encodes as JSON");
    let created_at = record.created_at;
    store
        .write(move |connection| {
            connection
                .prepare_cached(
                    "INSERT INTO partitioned_crawls (crawl_id, record_json, created_at)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT (crawl_id) DO UPDATE SET record_json = excluded.record_json",
                )?
                .execute((crawl_id, record_json, created_at))?;
            Ok(())
        })
        .await
}

/// Loads a Partitioned crawl record by `crawl_id` from the Lead Daemon's store.
///
/// # Errors
///
/// Store read errors.
///
/// # Cancel safety
///
/// Cancel-safe: performs a read-only store query.
pub async fn load_record(
    store: &UserStore,
    crawl_id: &RunId,
) -> Result<Option<PartitionedCrawlRecord>, UserStoreError> {
    let key = crawl_id.as_str().to_owned();
    store
        .read(None, move |connection| {
            let row: Option<String> = connection
                .prepare_cached("SELECT record_json FROM partitioned_crawls WHERE crawl_id = ?1")?
                .query_row([key], |row| row.get(0))
                .optional()?;
            let Some(record_json) = row else {
                return Ok(None);
            };
            let record: PartitionedCrawlRecord =
                serde_json::from_str(&record_json).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
            Ok(Some(record))
        })
        .await
}

/// Deletes a Partitioned crawl record by `crawl_id` from the Lead Daemon's
/// store, used to reclaim failed starts that were registered before
/// `launch_partitions` failed (#4426).
///
/// # Errors
///
/// Store write errors.
///
/// # Cancel safety
///
/// Dropping the future stops waiting for confirmation; a delete already queued
/// on the store actor may still commit.
pub async fn delete_record(store: &UserStore, crawl_id: &RunId) -> Result<(), UserStoreError> {
    let key = crawl_id.as_str().to_owned();
    store
        .write(move |connection| {
            connection
                .prepare_cached("DELETE FROM partitioned_crawls WHERE crawl_id = ?1")?
                .execute([key])?;
            Ok(())
        })
        .await
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests use #[tokio::test] for async UserStore round-trips"
)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_engine::user_store::UserStore;
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::TestEnv;

    use super::{PartitionedCrawlRecord, STORE, delete_record, load_record, save_record};
    use crate::rendezvous::{PartitionMap, PartitionSlot};

    #[tokio::test]
    async fn delete_record_removes_persisted_crawl_row() {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let path = env.home().join("0.1").join(STORE.file());
        let store = UserStore::open(path, &STORE, None, Arc::clone(&owner));

        let crawl_id = RunId::parse("failed-start-crawl").unwrap();
        let record = PartitionedCrawlRecord {
            crawl_id: crawl_id.clone(),
            map: PartitionMap::new(
                1,
                vec![PartitionSlot {
                    partition: 0,
                    member: "lead".to_owned(),
                    run_id: RunId::parse("failed-start-crawl-p0").unwrap(),
                    peer_address: "lead:9671".to_owned(),
                }],
            ),
            created_at: 42,
            domain_keys: BTreeMap::new(),
            start_params: None,
            known_domains: BTreeSet::from(["alpha.test".to_owned()]),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
        };

        save_record(&store, record.clone()).await.unwrap();
        assert_eq!(load_record(&store, &crawl_id).await.unwrap(), Some(record));

        delete_record(&store, &crawl_id).await.unwrap();
        assert_eq!(load_record(&store, &crawl_id).await.unwrap(), None);

        // Idempotent second delete succeeds.
        delete_record(&store, &crawl_id).await.unwrap();
        owner.stop().await;
    }
}
