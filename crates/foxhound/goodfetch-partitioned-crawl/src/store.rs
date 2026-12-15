//! Persistence for Partitioned crawls:
//! - Lead Daemon user store (`partitioned-crawls.sqlite`) recording each
//!   Partitioned crawl's ID, Partition map, and Partition Run IDs so any
//!   `run.report`, `run.stop`, `run.abort`, `run.pause`, `run.checkpoint`,
//!   `run.resume`, or `run.records` call survives Daemon restarts (ADR 0054).
//! - Per-Partition run-state table (`partitioned_crawl_membership`) so a
//!   resumed Partition recovers its `LimitScope { kind: "partitioned_crawl", id }`
//!   automatically through `Contribution::with_limit_scope_reader` (ADR 0041,
//!   0054 and 0087).
//!
//! Size: one persistence boundary — the Lead Daemon user store schema,
//! persisted crawl/attempt/forwarding record types, transactional store
//! mutations/removals, and per-Partition membership run-state table share one
//! SQLite layout and serialization format.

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

use crate::rendezvous::{DomainMove, PartitionMap};

/// The Partitioned crawl store's format (ADR 0054 and ADR 0098).
const PARTITIONED_CRAWL_STORE: Format = Format {
    name: "partitioned-crawl-store",
    version: ProtocolVersion { major: 0, minor: 1 },
    storage: Storage::Sqlite,
    rule: Rule::SharedStore,
    hello_from: &[],
    schema: schema_of::<serde_json::Value>,
};

const STORE_TABLES: &[&str] = &["partitioned_crawls", "partition_activations"];

/// SQLite DDL statements creating the Partitioned crawl user store tables.
pub const STORE_STATEMENTS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS partitioned_crawls (
        crawl_id TEXT NOT NULL PRIMARY KEY,
        record_json TEXT NOT NULL,
        created_at INTEGER NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS partition_activations (
        crawl_id TEXT NOT NULL,
        target_run_id TEXT NOT NULL,
        domain_key TEXT NOT NULL,
        from_member TEXT NOT NULL,
        from_partition INTEGER NOT NULL,
        map_epoch BLOB NOT NULL CHECK(length(map_epoch) = 8),
        PRIMARY KEY (crawl_id, target_run_id, domain_key, from_member, from_partition)
    ) STRICT, WITHOUT ROWID",
];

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

/// Machine-readable terminal reason recorded in [`ForwardingIncompleteRecord`]
/// when forwarded links cannot be durably accepted by a live owner Partition
/// (ADR 0054, Q22, #4478).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardingIncompleteReason {
    /// No live Partition remains in the crawl to accept forwarded links.
    NoLiveOwner,
    /// The forwarder's delivery deadline expired while a target remained stalled.
    DeadlineExceeded,
    /// The forwarder was cancelled while unacknowledged links remained.
    Cancelled,
    /// The forwarder task had already exited before links could be queued or sent.
    ForwarderClosed,
    /// The bounded overflow inbox exceeded its capacity while the channel was full.
    OverflowInboxFull,
    /// Persisting or recovering spilled links in `forward-outbox.sqlite`
    /// failed, or deleting accepted ones failed while other links were pending.
    OutboxSpillFailed,
}

impl ForwardingIncompleteReason {
    /// Snake-case wire/detail representation of this terminal reason.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoLiveOwner => "no_live_owner",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::Cancelled => "cancelled",
            Self::ForwarderClosed => "forwarder_closed",
            Self::OverflowInboxFull => "overflow_inbox_full",
            Self::OutboxSpillFailed => "outbox_spill_failed",
        }
    }
}

impl std::fmt::Display for ForwardingIncompleteReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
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
    /// Distinct domain keys retained within the report budget.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    /// Some keys were omitted. Earlier peer minors always sent the whole list.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub domains_truncated: bool,
    /// Machine-readable terminal reason.
    pub reason: ForwardingIncompleteReason,
}

/// One source's latest settlement, including a successful recovery. The
/// revision survives a zero balance so a delayed failure cannot revive it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardingSettlement {
    /// Partition index on this crawl.
    pub source_partition: u32,
    /// Run that owned this Partition when forwarding stopped.
    pub source_run_id: RunId,
    /// Increasing outcome number within this source, starting at one.
    pub revision: u64,
    /// Only an explicit recovery supersedes a failure without replacing it.
    pub recovered: bool,
    /// Irrecoverable counts by cause. The remainder of the reported total
    /// is still held by the outbox and can change on the next attempt.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lost: BTreeMap<ForwardingIncompleteReason, u64>,
    /// One flag per retained domain avoids keeping any name twice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost_domains: Vec<bool>,
    /// At least one key for irrecoverable work exceeded the budget.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lost_domains_truncated: bool,
    /// The total is a lower bound when even COUNT(*) was unavailable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub count_unknown: bool,
    /// An older peer may have reported this source without saying which
    /// links were durable. Keep one such total beside a typed failure.
    /// On a typed drain it becomes the sole remaining failure again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unclassified: Option<Box<ForwardingIncompleteRecord>>,
    /// Lead-only. The latest source outcome when the reported balance must
    /// still include earlier pending work. Permanent totals are in `lost`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deferred: Option<ForwardingOutcome>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ForwardingOutcome {
    Recovered,
    Incomplete {
        pending: u64,
        count_unknown: bool,
        reason: ForwardingIncompleteReason,
    },
}

impl ForwardingSettlement {
    pub(crate) fn outcome(
        &self,
        failure: Option<&ForwardingIncompleteRecord>,
    ) -> ForwardingOutcome {
        if let Some(deferred) = self.deferred {
            return deferred;
        }
        match failure {
            None => ForwardingOutcome::Recovered,
            Some(entry) => ForwardingOutcome::Incomplete {
                pending: self.pending(entry),
                count_unknown: self.count_unknown,
                reason: entry.reason,
            },
        }
    }

    pub(crate) fn confirms(
        &self,
        previous: &Self,
        failure: Option<&ForwardingIncompleteRecord>,
    ) -> bool {
        self.revision == previous.revision
            && self.deferred.is_none()
            && self.lost == previous.lost
            && previous.deferred == Some(self.outcome(failure))
    }

    pub(crate) fn lost_count(&self) -> u64 {
        self.lost.values().copied().fold(0, u64::saturating_add)
    }

    pub(crate) fn pending(&self, failure: &ForwardingIncompleteRecord) -> u64 {
        failure.undelivered_count.saturating_sub(self.lost_count())
    }

    pub(crate) fn same_worker(&self, entry: &ForwardingIncompleteRecord) -> bool {
        entry.source_run_id == self.source_run_id
            && entry.source_partition == self.source_partition
            && entry.reason != ForwardingIncompleteReason::ForwarderClosed
    }

    pub(crate) fn same_source(&self, other: &Self) -> bool {
        self.source_run_id == other.source_run_id && self.source_partition == other.source_partition
    }

    pub(crate) fn advances(&self, previous: &Self) -> bool {
        self.revision > previous.revision && self.preserves_losses(previous)
    }

    pub(crate) fn preserves_losses(&self, previous: &Self) -> bool {
        previous
            .lost
            .iter()
            .all(|(reason, count)| self.lost.get(reason) >= Some(count))
    }

    pub(crate) fn belongs_to(&self, record: &PartitionedCrawlRecord) -> bool {
        record.has_source(&self.source_run_id, self.source_partition)
    }

    /// Validate the two halves of the worker snapshot before allowing it to
    /// replace anything. In particular only an explicit recovery can erase
    /// the previous terminal outcome.
    pub(crate) fn matches(&self, failure: Option<&ForwardingIncompleteRecord>) -> bool {
        if self.revision == 0
            || self
                .lost
                .contains_key(&ForwardingIncompleteReason::ForwarderClosed)
        {
            return false;
        }
        let Some(entry) = failure else {
            return self.recovered
                && self.lost.is_empty()
                && self.lost_domains.is_empty()
                && self.unclassified.is_none()
                && !self.count_unknown;
        };
        !self.recovered
            && self.same_worker(entry)
            && self
                .unclassified
                .as_ref()
                .is_none_or(|legacy| self.same_worker(legacy))
            && self.lost_domains.len() == entry.domains.len()
            && self
                .lost
                .values()
                .copied()
                .try_fold(0u64, u64::checked_add)
                .is_some_and(|lost| lost <= entry.undelivered_count)
    }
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
    /// Unique per-start-attempt token preventing failed-start cleanup from
    /// matching another `crawl.start` attempt created within the same
    /// wall-clock millisecond (ADR 0055, #4426).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_token: Option<String>,
    /// Resolved `crawl.domain_keys` host-to-key overrides preserved across
    /// Daemon restarts and `run.resume` (ADR 0004 and ADR 0054).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub domain_keys: BTreeMap<String, String>,
    /// Effective forwarding diagnostic budget. A map can arrive before full
    /// registration, and earlier peer minors send only the original settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_domain_bytes: Option<u64>,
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
    /// At most one per current or departed source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwarding_settlements: Vec<ForwardingSettlement>,
    /// Changes independently of the partition map when a resume succeeds.
    #[serde(default)]
    pub report_budget_revision: u64,
}

/// Sentinel `start_token` recorded when two distinct `map_epoch == 1` start
/// attempts register on the same crawl ID so a direct `matches_failed_start`
/// check refuses failed-start deletion while `StoredRecord.attempts` retains
/// individual attempt identities.
pub(crate) const SUPERSEDED_START_TOKEN: &str = "superseded";

/// Hard bound on distinct `map_epoch == 1` attempts tracked in
/// [`RegistrationAttempts::Multiple`] before promoting to
/// [`RegistrationAttempts::Committed`].
pub(crate) const MAX_START_ATTEMPTS: usize = 16;

/// Identity of one `map_epoch == 1` registration attempt tracked locally in
/// `StoredRecord` so individual failed starts can retire cleanly without
/// leaking a ghost record when multiple failed starts overlap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StartAttempt {
    pub(crate) created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) start_token: Option<String>,
}

impl StartAttempt {
    pub(crate) fn of(record: &PartitionedCrawlRecord) -> Self {
        Self {
            created_at: record.created_at,
            start_token: record.start_token.clone(),
        }
    }

    pub(crate) fn matches(&self, guard: &FailedStartGuard) -> bool {
        if self.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN)
            || guard.expected_start_token() == Some(SUPERSEDED_START_TOKEN)
        {
            return false;
        }
        if let Some(expected_ts) = guard.expected_created_at()
            && self.created_at != expected_ts
        {
            return false;
        }
        self.start_token.as_deref() == guard.expected_start_token()
    }
}

/// Local-only durable lifecycle of `map_epoch == 1` registration attempts.
/// Kept on `StoredRecord` (not on wire `PartitionedCrawlRecord`) so wire
/// compatibility (ADR 0055) is unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RegistrationAttempts {
    /// Sole un-unregistered attempt is `(record.created_at, record.start_token)`.
    /// Default for all existing SQLite rows that omit this field.
    #[default]
    Single,
    /// Distinct `map_epoch == 1` attempts registered on this `crawl_id` before
    /// all prior attempts unregistered (bounded by [`MAX_START_ATTEMPTS`]).
    Multiple(Vec<StartAttempt>),
    /// Permanently protected from failed-start removal (`map_epoch > 1`,
    /// `prepare_resume` / forwarding commit, explicit superseded wire record,
    /// or [`MAX_START_ATTEMPTS`] cap exceeded).
    Committed,
}

impl RegistrationAttempts {
    pub(crate) fn is_single(&self) -> bool {
        matches!(self, Self::Single)
    }
}

/// Guard criteria scoping failed-start cleanup (`partition.unregister` and
/// local rollback) to the exact unmodified `map_epoch == 1` start attempt that
/// failed, preventing rollback from deleting a pre-existing, same-millisecond
/// racing, or already-rebalanced (`map_epoch > 1`) crawl (#4426).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedStartGuard {
    expected_created_at: Option<i64>,
    expected_start_token: Option<String>,
}

impl FailedStartGuard {
    pub(crate) fn expected_created_at(&self) -> Option<i64> {
        self.expected_created_at
    }

    pub(crate) fn expected_start_token(&self) -> Option<&str> {
        self.expected_start_token.as_deref()
    }
    /// Builds a guard matching `record`'s `created_at` and `start_token` at
    /// `map_epoch == 1`.
    #[must_use]
    pub fn for_record(record: &PartitionedCrawlRecord) -> Self {
        Self {
            expected_created_at: Some(record.created_at),
            expected_start_token: record.start_token.clone(),
        }
    }

    /// Builds a guard from an explicit `created_at` timestamp and optional
    /// `start_token` (`None` only for legacy older-minor callers, ADR 0055).
    #[must_use]
    pub fn new(expected_created_at: i64, expected_start_token: Option<String>) -> Self {
        Self {
            expected_created_at: Some(expected_created_at),
            expected_start_token,
        }
    }

    /// Builds a guard from optional wire fields (`partition.unregister`),
    /// returning `None` only when neither guard field was supplied.
    #[must_use]
    pub fn from_wire(
        expected_created_at: Option<i64>,
        expected_start_token: Option<String>,
    ) -> Option<Self> {
        if expected_created_at.is_none() && expected_start_token.is_none() {
            None
        } else {
            Some(Self {
                expected_created_at,
                expected_start_token,
            })
        }
    }
}

impl PartitionedCrawlRecord {
    pub(crate) fn has_source(&self, run_id: &RunId, partition: u32) -> bool {
        self.map
            .slots
            .iter()
            .any(|slot| slot.run_id == *run_id && slot.partition == partition)
            || self
                .departed
                .iter()
                .any(|slot| slot.run_id == *run_id && slot.partition == partition)
    }

    /// A map can reach a member before the full crawl registration.
    pub(crate) fn from_map(crawl_id: RunId, map: PartitionMap, created_at: i64) -> Self {
        Self {
            crawl_id,
            map,
            created_at,
            start_token: None,
            domain_keys: BTreeMap::new(),
            report_domain_bytes: None,
            start_params: None,
            known_domains: BTreeSet::new(),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        }
    }

    /// Canonical predicate checking whether this record still represents the
    /// exact unmodified `map_epoch == 1` start attempt described by `guard`
    /// (#4426).
    #[must_use]
    pub fn matches_failed_start(&self, guard: &FailedStartGuard) -> bool {
        if self.map.map_epoch != 1 {
            return false;
        }
        if self.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN)
            || guard.expected_start_token() == Some(SUPERSEDED_START_TOKEN)
        {
            return false;
        }
        if let Some(expected_ts) = guard.expected_created_at
            && self.created_at != expected_ts
        {
            return false;
        }
        self.start_token == guard.expected_start_token
    }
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

/// Identity of one source-to-target domain handoff activation on a receiver,
/// scoped by `(target_run_id, from_member, from_partition, domain_key, map_epoch)`
/// so same-epoch multi-departure `runs adopt` from two different departing
/// Partitions never short-circuits the second source's pending work (#4505).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ActivatedHandoffKey {
    pub(crate) target_run_id: RunId,
    pub(crate) from_member: String,
    pub(crate) domain_key: String,
    pub(crate) map_epoch: u64,
    // Last so map publication can query the range of source Partitions.
    pub(crate) from_partition: u32,
}

impl ActivatedHandoffKey {
    // Big-endian bytes preserve the ordering of the full unsigned map epoch.
    fn parameters<'a>(&'a self, crawl_id: &'a RunId) -> impl rusqlite::Params + 'a {
        (
            crawl_id.as_str(),
            self.target_run_id.as_str(),
            self.domain_key.as_str(),
            self.from_member.as_str(),
            self.from_partition,
            self.map_epoch.to_be_bytes(),
        )
    }

    /// The caller records completion on the kept volume after the reply.
    /// Keep a receipt before replying so a restarted receiver can confirm it.
    pub(crate) async fn save<T: Send + 'static>(
        self,
        store: &UserStore,
        crawl_id: RunId,
        committed: impl FnOnce(Self) -> T + Send + 'static,
    ) -> Result<T, UserStoreError> {
        store
            .write_then(
                move |connection| {
                    connection
                        .prepare_cached(
                            "INSERT INTO partition_activations
                             (crawl_id, target_run_id, domain_key, from_member, from_partition, map_epoch)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                             ON CONFLICT DO UPDATE SET map_epoch = max(map_epoch, excluded.map_epoch)",
                        )?
                        .execute(self.parameters(&crawl_id))?;
                    Ok(self)
                },
                committed,
            )
            .await
    }

    pub(crate) async fn confirmed_epoch(
        self,
        store: &UserStore,
        crawl_id: RunId,
    ) -> Result<Option<u64>, UserStoreError> {
        store
            .read(None, move |connection| {
                connection
                    .prepare_cached(
                        "SELECT map_epoch FROM partition_activations
                         WHERE crawl_id = ?1 AND target_run_id = ?2 AND domain_key = ?3
                         AND from_member = ?4 AND from_partition = ?5 AND map_epoch >= ?6",
                    )?
                    .query_row(self.parameters(&crawl_id), |row| {
                        row.get(0).map(u64::from_be_bytes)
                    })
                    .optional()
            })
            .await
    }
}

/// Only a member addition starts a new drain after publication. Other
/// changes have their own adoption or departure workflow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PublicationSource {
    pub(crate) member: String,
    /// Original Partition and Run, even when the source leaves before
    /// publication. The receiver must still confirm activation in that case.
    pub(crate) drain: Option<(u32, RunId)>,
}

/// The latest map still owed to peers, even if it moves no known domain.
/// Keep the original sources until every acknowledgement. Recipients are
/// derived from the current map, since a provisional target can leave too.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingPublication {
    pub(crate) epoch: u64,
    pub(crate) sources: BTreeMap<String, PublicationSource>,
}

/// A map update and its subsequent drains have independent lifetimes.
/// A new map may supersede a publication while older drains are still owed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingRebalance {
    pub(crate) publication: Option<PendingPublication>,
    /// Keep both original Runs until confirmed. A lost reply can follow activation.
    pub(crate) domains: Vec<DomainMove>,
    /// Joining members whose slots would move an unconfirmed domain.
    /// Resolve their current route on the Lead before retrying.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) deferred: BTreeSet<String>,
}

impl PendingRebalance {
    pub(crate) fn is_empty(&self) -> bool {
        self.publication.is_none() && self.domains.is_empty() && self.deferred.is_empty()
    }

    /// A prepared receiver cannot hand a domain to a third member until
    /// the first source confirms. Other domains can move independently.
    pub(crate) fn conflicts(&self, current: &PartitionMap, next: &PartitionMap) -> bool {
        self.publication
            .iter()
            .flat_map(|item| item.sources.keys())
            .chain(self.domains.iter().map(|item| &item.domain_key))
            .any(|domain| current.owner_of(domain).member != next.owner_of(domain).member)
    }

    /// The map acknowledgement and the obligation to drain must commit
    /// together. A duplicate or superseded acknowledgement starts no work.
    pub(crate) fn acknowledge(
        &mut self,
        publication: &PendingPublication,
        map: &PartitionMap,
    ) -> bool {
        if map.map_epoch != publication.epoch {
            return false;
        }
        if self.publication.as_ref() == Some(publication) {
            self.domains
                .extend(publication.sources.iter().filter_map(|(domain, source)| {
                    let (partition, run) = source.drain.as_ref()?;
                    DomainMove::from_source(domain, &source.member, *partition, run, map)
                }));
            self.publication = None;
        }
        self.publication.is_none()
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredRecord {
    #[serde(flatten)]
    pub(crate) record: PartitionedCrawlRecord,
    #[serde(default, skip_serializing_if = "PendingRebalance::is_empty")]
    pub(crate) pending: PendingRebalance,
    #[serde(default, skip_serializing_if = "RegistrationAttempts::is_single")]
    pub(crate) attempts: RegistrationAttempts,
}

fn decode_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRecord> {
    let json: String = row.get(0)?;
    serde_json::from_str(&json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn read_record(connection: &Connection, key: &str) -> rusqlite::Result<Option<StoredRecord>> {
    connection
        .prepare_cached("SELECT record_json FROM partitioned_crawls WHERE crawl_id = ?1")?
        .query_row([key], decode_record)
        .optional()
}

/// Stage the newest entries for the ownership guards, bounded like the
/// registry. Decode every row, including older ones, before changing memory.
pub(crate) async fn load_for_guard(
    store: &UserStore,
    limit: usize,
) -> Result<Vec<StoredRecord>, UserStoreError> {
    store
        .read(Vec::new(), move |connection| {
            let mut newest = BTreeMap::new();
            let mut rows =
                connection.prepare_cached("SELECT record_json FROM partitioned_crawls")?;
            for record in rows.query_map([], decode_record)? {
                let stored = record?;
                newest.insert(
                    (stored.record.created_at, stored.record.crawl_id.clone()),
                    stored,
                );
                if newest.len() > limit {
                    newest.pop_first();
                }
            }
            Ok(newest.into_values().collect())
        })
        .await
}

/// Persists `record` unless the store already has a newer Partition map.
/// The writer checks the epoch in the same immediate transaction as the save.
/// Updates within one epoch may add domains and archived outputs.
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
    save_current(store, move || Some(record)).await
}

/// Select the latest same-epoch fields on the writer, after any earlier
/// delete has also removed the record from memory.
pub(crate) async fn save_current(
    store: &UserStore,
    current: impl FnOnce() -> Option<PartitionedCrawlRecord> + Send + 'static,
) -> Result<(), UserStoreError> {
    store
        .write(move |connection| {
            let record = current().ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let existing = read_record(connection, record.crawl_id.as_str())?;
            if existing
                .as_ref()
                .is_some_and(|old| old.record.map.map_epoch > record.map.map_epoch)
            {
                return Ok(());
            }
            let pending = existing
                .as_ref()
                .map(|row| row.pending.clone())
                .unwrap_or_default();
            let attempts = if record.map.map_epoch > 1 {
                RegistrationAttempts::Committed
            } else if let Some(row) = existing.as_ref() {
                row.attempts.clone()
            } else if record.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN) {
                RegistrationAttempts::Committed
            } else {
                RegistrationAttempts::Single
            };
            write_record(connection, existing.as_ref(), record, pending, attempts).map(drop)
        })
        .await
}

fn write_record(
    connection: &Connection,
    existing: Option<&StoredRecord>,
    record: PartitionedCrawlRecord,
    mut pending: PendingRebalance,
    attempts: RegistrationAttempts,
) -> rusqlite::Result<StoredRecord> {
    if let Some(item) = &mut pending.publication {
        item.epoch = record.map.map_epoch;
    }
    let attempts = if record.map.map_epoch > 1 {
        RegistrationAttempts::Committed
    } else {
        attempts
    };
    let stored = StoredRecord {
        record,
        pending,
        attempts,
    };
    if existing == Some(&stored) {
        return Ok(stored);
    }
    let record_json =
        serde_json::to_string(&stored).expect("invariant: PartitionedCrawlRecord encodes as JSON");
    connection
        .prepare_cached(
            "INSERT INTO partitioned_crawls (crawl_id, record_json, created_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (crawl_id) DO UPDATE SET record_json = excluded.record_json",
        )?
        .execute((
            stored.record.crawl_id.as_str(),
            record_json,
            stored.record.created_at,
        ))?;
    Ok(stored)
}

/// Consult the receiver's committed receipts in the same transaction as
/// the map update, even after restart or cache eviction.
pub(crate) struct ActivationReceipts<'a>(&'a Connection);

impl ActivationReceipts<'_> {
    /// A publication names a source member, but no source Partition.
    pub(crate) fn retain_unconfirmed(
        &self,
        crawl: &RunId,
        target: &RunId,
        epoch: u64,
        domains: &mut BTreeMap<String, Option<String>>,
    ) -> rusqlite::Result<()> {
        if domains.is_empty() {
            return Ok(());
        }
        let mut query = self.0.prepare_cached(
            "SELECT domain_key, from_member FROM partition_activations
             WHERE crawl_id = ?1 AND target_run_id = ?2 AND map_epoch = ?3",
        )?;
        let mut rows = query.query((crawl.as_str(), target.as_str(), epoch.to_be_bytes()))?;
        while let Some(row) = rows.next()? {
            let domain = row.get::<_, String>(0)?;
            let source = row.get::<_, String>(1)?;
            if domains.get(&domain).and_then(Option::as_deref) == Some(source.as_str()) {
                domains.remove(&domain);
            }
        }
        Ok(())
    }
}

/// Evaluate the change on the writer and publish it only after commit, even
/// when the caller stops waiting. A domain refusal leaves the row alone.
pub(crate) async fn change_record<R: Send + 'static, E: Send + 'static, T: Send + 'static>(
    store: &UserStore,
    crawl_id: RunId,
    change: impl FnOnce(
        Option<&PartitionedCrawlRecord>,
        &mut PendingRebalance,
        &mut RegistrationAttempts,
        ActivationReceipts<'_>,
    ) -> Result<(R, PartitionedCrawlRecord), E>
    + Send
    + 'static,
    publish: impl FnOnce(R, PartitionedCrawlRecord, PendingRebalance) -> T + Send + 'static,
) -> Result<Result<T, E>, UserStoreError> {
    store
        .write_then(
            move |connection| {
                let previous = read_record(connection, crawl_id.as_str())?;
                let mut pending = previous
                    .as_ref()
                    .map(|row| row.pending.clone())
                    .unwrap_or_default();
                let mut attempts = previous
                    .as_ref()
                    .map(|row| row.attempts.clone())
                    .unwrap_or_default();
                let current = previous.as_ref().map(|row| &row.record);
                match change(
                    current,
                    &mut pending,
                    &mut attempts,
                    ActivationReceipts(connection),
                ) {
                    Ok((outcome, record)) => {
                        let stored =
                            write_record(connection, previous.as_ref(), record, pending, attempts)?;
                        Ok(Ok((outcome, stored.record, stored.pending)))
                    }
                    Err(error) => Ok(Err(error)),
                }
            },
            move |changed| {
                changed.map(|(outcome, record, pending)| publish(outcome, record, pending))
            },
        )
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
            Ok(read_record(connection, &key)?.map(|row| row.record))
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
    remove_record(store, crawl_id, None, |_| Some(()), |_, _| ()).await
}

/// Deletes a Partitioned crawl record by `crawl_id` from the Lead Daemon's
/// store only when the persisted row still satisfies
/// [`PartitionedCrawlRecord::matches_failed_start`], executed atomically inside
/// one `IMMEDIATE` transaction via [`UserStore::write`] (#4426).
///
/// Returns `Ok(true)` when a matching row was deleted, or `Ok(false)` when the
/// row was absent or no longer matched `guard`.
///
/// # Errors
///
/// Store read/write errors.
///
/// # Cancel safety
///
/// Dropping the future stops waiting for confirmation; a delete already queued
/// on the store actor may still commit.
pub async fn delete_record_if_unmodified(
    store: &UserStore,
    crawl_id: &RunId,
    guard: &FailedStartGuard,
) -> Result<bool, UserStoreError> {
    remove_record(
        store,
        crawl_id,
        Some(guard),
        |_| Some(()),
        |result, _| matches!(result, Removal::Deleted),
    )
    .await
}

pub(crate) enum Removal {
    Missing,
    Changed,
    RetiredAttempt,
    Deleted,
}

/// Evaluates failed-start attempt eligibility and live-state authorization
/// (`acquire_delete`) atomically inside the `IMMEDIATE` transaction before
/// executing SQLite `DELETE`, keeping any returned lease alive across `COMMIT`
/// until `committed` reconciles in-memory state on the writer.
pub(crate) async fn remove_record<L: Send + 'static, T: Send + 'static>(
    store: &UserStore,
    crawl_id: &RunId,
    guard: Option<&FailedStartGuard>,
    acquire_delete: impl FnOnce(Option<&PartitionedCrawlRecord>) -> Option<L> + Send + 'static,
    committed: impl FnOnce(Removal, Option<L>) -> T + Send + 'static,
) -> Result<T, UserStoreError> {
    let key = crawl_id.as_str().to_owned();
    let guard = guard.cloned();
    store
        .write_then(
            move |connection| {
                let lease = if let Some(guard) = guard {
                    let Some(mut existing) = read_record(connection, &key)? else {
                        return Ok((Removal::Missing, None));
                    };
                    if existing.record.map.map_epoch != 1 {
                        return Ok((Removal::Changed, None));
                    }
                    match &mut existing.attempts {
                        RegistrationAttempts::Committed => {
                            return Ok((Removal::Changed, None));
                        }
                        RegistrationAttempts::Single => {
                            if !existing.record.matches_failed_start(&guard) {
                                return Ok((Removal::Changed, None));
                            }
                        }
                        RegistrationAttempts::Multiple(list) => {
                            let Some(pos) = list.iter().position(|attempt| attempt.matches(&guard))
                            else {
                                return Ok((Removal::Changed, None));
                            };
                            if list.len() > 1 {
                                list.remove(pos);
                                let StoredRecord {
                                    record,
                                    pending,
                                    attempts,
                                } = existing;
                                write_record(connection, None, record, pending, attempts)?;
                                return Ok((Removal::RetiredAttempt, None));
                            }
                        }
                    }
                    let Some(lease) = acquire_delete(Some(&existing.record)) else {
                        return Ok((Removal::Changed, None));
                    };
                    lease
                } else {
                    let Some(lease) = acquire_delete(None) else {
                        return Ok((Removal::Changed, None));
                    };
                    lease
                };
                connection
                    .prepare_cached("DELETE FROM partition_activations WHERE crawl_id = ?1")?
                    .execute([&key])?;
                let deleted = connection
                    .prepare_cached("DELETE FROM partitioned_crawls WHERE crawl_id = ?1")?
                    .execute([key])?;
                Ok((
                    if deleted > 0 {
                        Removal::Deleted
                    } else {
                        Removal::Missing
                    },
                    Some(lease),
                ))
            },
            move |(removal, lease)| committed(removal, lease),
        )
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

    use super::{
        FailedStartGuard, PartitionedCrawlRecord, STORE, delete_record,
        delete_record_if_unmodified, load_record, save_record,
    };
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
            start_token: None,
            domain_keys: BTreeMap::new(),
            report_domain_bytes: None,
            start_params: None,
            known_domains: BTreeSet::from(["alpha.test".to_owned()]),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        };

        save_record(&store, record.clone()).await.unwrap();
        assert_eq!(load_record(&store, &crawl_id).await.unwrap(), Some(record));

        delete_record(&store, &crawl_id).await.unwrap();
        assert_eq!(load_record(&store, &crawl_id).await.unwrap(), None);

        // Idempotent second delete succeeds.
        delete_record(&store, &crawl_id).await.unwrap();
        owner.stop().await;
    }

    #[tokio::test]
    async fn delete_record_if_unmodified_guards_epoch_timestamp_and_start_token() {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let path = env.home().join("0.1").join(STORE.file());
        let store = UserStore::open(path, &STORE, None, Arc::clone(&owner));

        let crawl_id = RunId::parse("guarded-delete-crawl").unwrap();
        let slot = PartitionSlot {
            partition: 0,
            member: "lead".to_owned(),
            run_id: RunId::parse("guarded-delete-crawl-p0").unwrap(),
            peer_address: "lead:9671".to_owned(),
        };
        let record = PartitionedCrawlRecord {
            crawl_id: crawl_id.clone(),
            map: PartitionMap::new(1, vec![slot.clone()]),
            created_at: 1000,
            start_token: Some("tok-a".to_owned()),
            domain_keys: BTreeMap::new(),
            report_domain_bytes: None,
            start_params: None,
            known_domains: BTreeSet::new(),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        };
        save_record(&store, record.clone()).await.unwrap();

        // Different created_at, same-ms different start_token, and legacy None token must NOT delete.
        assert!(
            !delete_record_if_unmodified(
                &store,
                &crawl_id,
                &FailedStartGuard::new(999, Some("tok-a".to_owned())),
            )
            .await
            .unwrap()
        );
        assert!(
            !delete_record_if_unmodified(
                &store,
                &crawl_id,
                &FailedStartGuard::new(1000, Some("tok-b".to_owned())),
            )
            .await
            .unwrap()
        );
        assert!(
            !delete_record_if_unmodified(&store, &crawl_id, &FailedStartGuard::new(1000, None))
                .await
                .unwrap()
        );
        assert_eq!(
            load_record(&store, &crawl_id).await.unwrap(),
            Some(record.clone())
        );

        // Concurrent scale-up bumping map_epoch to 2 must NOT delete even with identical ts + token.
        let epoch2 = PartitionedCrawlRecord {
            map: PartitionMap::new(2, vec![slot]),
            ..record.clone()
        };
        save_record(&store, epoch2.clone()).await.unwrap();
        assert!(
            !delete_record_if_unmodified(&store, &crawl_id, &FailedStartGuard::for_record(&record))
                .await
                .unwrap()
        );
        // A delayed save from before the rebalance cannot make this crawl
        // eligible for failed-start cleanup again.
        save_record(&store, record.clone()).await.unwrap();
        assert_eq!(load_record(&store, &crawl_id).await.unwrap(), Some(epoch2));

        // Exact unmodified epoch-1 match deletes the row and returns true; repeat returns false.
        delete_record(&store, &crawl_id).await.unwrap();
        save_record(&store, record.clone()).await.unwrap();
        assert!(
            delete_record_if_unmodified(&store, &crawl_id, &FailedStartGuard::for_record(&record))
                .await
                .unwrap()
        );
        assert_eq!(load_record(&store, &crawl_id).await.unwrap(), None);
        assert!(
            !delete_record_if_unmodified(&store, &crawl_id, &FailedStartGuard::for_record(&record))
                .await
                .unwrap()
        );

        // Legacy row (`start_token: None`) matches legacy guard (`None`), rejects `Some`.
        let legacy = PartitionedCrawlRecord {
            start_token: None,
            ..record
        };
        save_record(&store, legacy.clone()).await.unwrap();
        assert!(
            !delete_record_if_unmodified(
                &store,
                &crawl_id,
                &FailedStartGuard::new(1000, Some("tok-a".to_owned())),
            )
            .await
            .unwrap()
        );
        assert!(
            delete_record_if_unmodified(&store, &crawl_id, &FailedStartGuard::for_record(&legacy))
                .await
                .unwrap()
        );
        assert_eq!(load_record(&store, &crawl_id).await.unwrap(), None);

        owner.stop().await;
    }

    #[test]
    fn matches_failed_start_rejects_superseded_sentinel() {
        let crawl_id = RunId::parse("superseded-guard-crawl").unwrap();
        let slot = PartitionSlot {
            partition: 0,
            member: "lead".to_owned(),
            run_id: RunId::parse("superseded-guard-crawl-p0").unwrap(),
            peer_address: "lead:9671".to_owned(),
        };
        let mut record =
            PartitionedCrawlRecord::from_map(crawl_id, PartitionMap::new(1, vec![slot]), 1000);
        record.start_token = Some("superseded".to_owned());
        let forged_guard = FailedStartGuard::new(1000, Some("superseded".to_owned()));
        assert!(
            !record.matches_failed_start(&forged_guard),
            "matches_failed_start must unconditionally reject the superseded sentinel token"
        );
        assert!(
            !record.matches_failed_start(&FailedStartGuard::for_record(&record)),
            "for_record on a superseded record must never match failed-start removal"
        );
    }

    #[tokio::test]
    async fn remove_record_retires_individual_attempts_before_deleting_last() {
        use super::{
            RegistrationAttempts, Removal, SUPERSEDED_START_TOKEN, StartAttempt, change_record,
            remove_record,
        };

        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let path = env.home().join("0.1").join(STORE.file());
        let store = UserStore::open(path, &STORE, None, Arc::clone(&owner));

        let crawl_id = RunId::parse("multi-attempt-crawl").unwrap();
        let slot = PartitionSlot {
            partition: 0,
            member: "worker-b".to_owned(),
            run_id: RunId::parse("multi-attempt-crawl-p0").unwrap(),
            peer_address: "worker-b:9671".to_owned(),
        };
        let mut record = PartitionedCrawlRecord::from_map(
            crawl_id.clone(),
            PartitionMap::new(1, vec![slot]),
            100,
        );
        record.start_token = Some(SUPERSEDED_START_TOKEN.to_owned());

        let record_for_write = record.clone();
        change_record(
            &store,
            crawl_id.clone(),
            move |_, _, attempts, _| {
                *attempts = RegistrationAttempts::Multiple(vec![
                    StartAttempt {
                        created_at: 100,
                        start_token: Some("t1".to_owned()),
                    },
                    StartAttempt {
                        created_at: 101,
                        start_token: Some("t2".to_owned()),
                    },
                ]);
                Ok::<_, ()>(((), record_for_write))
            },
            |(), _, _| (),
        )
        .await
        .unwrap()
        .unwrap();

        // Forged superseded guard is rejected.
        let forged = FailedStartGuard::new(100, Some(SUPERSEDED_START_TOKEN.to_owned()));
        let forged_res = remove_record(
            &store,
            &crawl_id,
            Some(&forged),
            |_| Some(()),
            |r, _| matches!(r, Removal::Changed),
        )
        .await
        .unwrap();
        assert!(forged_res);

        // Retiring t2 from Multiple([t1, t2]) shrinks to Multiple([t1]) without deleting.
        let g2 = FailedStartGuard::new(101, Some("t2".to_owned()));
        let retired = remove_record(
            &store,
            &crawl_id,
            Some(&g2),
            |_| Some(()),
            |r, _| matches!(r, Removal::RetiredAttempt),
        )
        .await
        .unwrap();
        assert!(retired);
        assert!(load_record(&store, &crawl_id).await.unwrap().is_some());

        // Refusing acquire_delete aborts deletion before SQLite DELETE runs.
        let g1 = FailedStartGuard::new(100, Some("t1".to_owned()));
        let blocked = remove_record(
            &store,
            &crawl_id,
            Some(&g1),
            |_| None::<()>,
            |r, _| matches!(r, Removal::Changed),
        )
        .await
        .unwrap();
        assert!(blocked);
        assert!(load_record(&store, &crawl_id).await.unwrap().is_some());

        // Retiring the last remaining attempt (t1) with authorized lease deletes SQLite row.
        let deleted = remove_record(
            &store,
            &crawl_id,
            Some(&g1),
            |_| Some(()),
            |r, _| matches!(r, Removal::Deleted),
        )
        .await
        .unwrap();
        assert!(deleted);
        assert!(load_record(&store, &crawl_id).await.unwrap().is_none());

        owner.stop().await;
    }
}
