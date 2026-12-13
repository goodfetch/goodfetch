//! Partitioned-crawl F3 admission seam (ADR 0054, ADR 0140, 2026-11-07
//! Foxhound refactor amendment):
//!
//! When a crawl Run is a Partition of a Partitioned crawl, its [`Invariants`]
//! carry an `Option<Arc<dyn PartitionRouter>>` built once per
//! `partition_map_epoch`. Inside Run-state admission, any URL whose domain key
//! belongs to another Partition is skipped from the local Frontier and batched
//! to [`PartitionRouter::forward`] in one call per admission batch. Incoming
//! forwarded links enter the receiving Partition through the same Run-state
//! admission (`admit_forwarded`), never a second enqueue path.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use goodfetch_protocol::foxhound::frontier::{HttpBody, HttpMethod};
use goodfetch_protocol::run::LimitScope;
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Prefix written to `visited.crawl_request` for fingerprints transferred into
/// a Partition during domain handoff or `runs adopt` (`handoff:<domain_key>`,
/// ADR 0054, #4500).
pub const HANDOFF_VISIT_PREFIX: &str = "handoff:";

/// Exclusive upper bound (`':' + 1 == ';'`) for range scans over
/// `handoff:<domain_key>` rows in `visited`.
pub const HANDOFF_VISIT_PREFIX_END: &str = "handoff;";

/// Reserved prefix for internal `partition_domain_state.area` sentinel rows
/// (excluded from user-attached domain state exports and domain listings).
pub const INTERNAL_DOMAIN_STATE_PREFIX: &str = "__goodfetch_";

/// Sentinel `partition_domain_state.area` recording that `domain_key` was
/// already adopted from a kept Partition volume so repeated `runs adopt` stays
/// idempotent for visited-only domains (#4500).
pub const ADOPTED_DOMAIN_STATE_AREA: &str = "__goodfetch_adopted";

/// Sentinel `partition_domain_state.area` recording that `domain_key` was
/// durably installed via Partition handoff and remains fenced until
/// `partition.activate_domain` / `CrawlRuntime::unfence_domains` clears it
/// (#4502).
pub const HELD_INCOMING_DOMAIN_STATE_AREA: &str = "__goodfetch_held_incoming";

/// Sentinel `partition_domain_state.area` recording that `domain_key` was
/// acknowledged by its receiving Partition and is draining out of this source
/// Partition (written before `partition.activate_domain` and deleted atomically
/// with source rows in `remove_drained_domain`) so a source crash + `run.resume`
/// never concurrently fetches a domain already activated on the receiver
/// (#4475, #4502).
pub const DRAINING_OUT_DOMAIN_STATE_AREA: &str = "__goodfetch_draining_out";

/// Sentinel `partition_domain_state.area` recording that a kept Partition's
/// committed outputs (report, usage, datasets, records) were archived on the
/// Lead Daemon during `runs adopt` (#4501).
pub const ARCHIVED_DOMAIN_STATE_AREA: &str = "__goodfetch_archived";

/// Sentinel `partition_domain_state.domain_key` used for Partition-wide
/// sentinel rows such as [`ARCHIVED_DOMAIN_STATE_AREA`].
pub const PARTITION_SENTINEL_DOMAIN_KEY: &str = "__goodfetch_partition";

/// Checks whether the `partition_domain_state` table exists in `connection`
/// (added by `goodfetch-partitioned-crawl` for per-domain state attachments).
///
/// # Errors
///
/// SQLite errors while querying `sqlite_master`.
pub(crate) fn has_partition_domain_state_table(connection: &Connection) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'partition_domain_state'",
        )?
        .query_row([], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Reads every domain key durably fenced as `held_incoming` or `draining_out`
/// in `partition_domain_state` in a single query on `run.resume` (#4475, #4502).
///
/// # Errors
///
/// SQLite errors while querying `partition_domain_state`.
pub(crate) fn read_fenced_domains(
    connection: &Connection,
) -> rusqlite::Result<(Vec<String>, Vec<String>)> {
    if !has_partition_domain_state_table(connection)? {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut held = Vec::new();
    let mut draining = Vec::new();
    let mut stmt = connection.prepare_cached(
        "SELECT domain_key, area FROM partition_domain_state
         WHERE area IN (?1, ?2)
         ORDER BY domain_key",
    )?;
    let rows = stmt.query_map(
        (
            HELD_INCOMING_DOMAIN_STATE_AREA,
            DRAINING_OUT_DOMAIN_STATE_AREA,
        ),
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    for row in rows {
        let (domain, area) = row?;
        if area == HELD_INCOMING_DOMAIN_STATE_AREA {
            held.push(domain);
        } else if area == DRAINING_OUT_DOMAIN_STATE_AREA {
            draining.push(domain);
        }
    }
    Ok((held, draining))
}

/// Persists the durable `draining_out` sentinel row for `domain_key` in
/// `partition_domain_state` before activating the receiving Partition (#4475,
/// #4502).
///
/// # Errors
///
/// SQLite errors while writing to `partition_domain_state`.
pub(crate) fn mark_draining_out_domain(
    connection: &Connection,
    domain_key: &str,
) -> rusqlite::Result<()> {
    if !has_partition_domain_state_table(connection)? {
        return Ok(());
    }
    connection
        .prepare_cached(
            "INSERT INTO partition_domain_state (domain_key, area, state_json)
             VALUES (?1, ?2, 'true')
             ON CONFLICT (domain_key, area) DO UPDATE SET state_json = excluded.state_json",
        )?
        .execute((domain_key, DRAINING_OUT_DOMAIN_STATE_AREA))?;
    Ok(())
}

/// Deletes the durable `draining_out` sentinel rows for `domains` from
/// `partition_domain_state` when a live handoff rolls back on a surviving
/// source (#4475).
///
/// # Errors
///
/// SQLite errors while deleting from `partition_domain_state`.
pub(crate) fn clear_draining_out_domains(
    connection: &Connection,
    domains: &[String],
) -> rusqlite::Result<()> {
    if domains.is_empty() || !has_partition_domain_state_table(connection)? {
        return Ok(());
    }
    let mut stmt = connection
        .prepare_cached("DELETE FROM partition_domain_state WHERE domain_key = ?1 AND area = ?2")?;
    for domain in domains {
        stmt.execute((domain.as_str(), DRAINING_OUT_DOMAIN_STATE_AREA))?;
    }
    Ok(())
}

/// Deletes the durable `held_incoming` sentinel rows for `domains` from
/// `partition_domain_state` once activation unfences them (#4502).
///
/// # Errors
///
/// SQLite errors while deleting from `partition_domain_state`.
pub(crate) fn clear_held_incoming_domains(
    connection: &Connection,
    domains: &[String],
) -> rusqlite::Result<()> {
    if domains.is_empty() || !has_partition_domain_state_table(connection)? {
        return Ok(());
    }
    let mut stmt = connection
        .prepare_cached("DELETE FROM partition_domain_state WHERE domain_key = ?1 AND area = ?2")?;
    for domain in domains {
        stmt.execute((domain.as_str(), HELD_INCOMING_DOMAIN_STATE_AREA))?;
    }
    Ok(())
}

/// Formats the `visited.crawl_request` tag for transferred fingerprints of
/// `domain_key`.
#[must_use]
pub fn handoff_visit_tag(domain_key: &str) -> String {
    format!("{HANDOFF_VISIT_PREFIX}{domain_key}")
}

/// Ensures the partial index on `visited(crawl_request)` for
/// `handoff:<domain_key>` rows exists (created lazily on handoff install so
/// single-node B1 crawls pay zero cost, #4500).
///
/// # Errors
///
/// SQLite errors while creating the index.
pub fn ensure_handoff_visit_index(connection: &Connection) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "CREATE INDEX IF NOT EXISTS visited_by_handoff_domain
             ON visited (crawl_request)
             WHERE crawl_request >= 'handoff:' AND crawl_request < 'handoff;'",
        )?
        .execute([])?;
    Ok(())
}

/// Collects every already-seen Frontier fingerprint for `domain_key`: visits
/// linked to settled `work_items` (`status NOT IN ('pending', 'leased')`) plus
/// fingerprints previously transferred in under `crawl_request =
/// 'handoff:<domain_key>'` (ADR 0054, #4500).
///
/// # Errors
///
/// SQLite errors while querying `visited` or `work_items`.
pub fn collect_domain_seen_fingerprints(
    connection: &Connection,
    domain_key: &str,
) -> rusqlite::Result<BTreeSet<String>> {
    let mut seen: BTreeSet<String> = connection
        .prepare_cached(
            "SELECT v.identity
             FROM visited AS v
             INNER JOIN work_items AS w ON w.id = v.crawl_request
             WHERE w.domain_key = ?1 AND w.status NOT IN ('pending', 'leased')",
        )?
        .query_map([domain_key], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let tag = handoff_visit_tag(domain_key);
    let transferred = connection
        .prepare_cached(
            "SELECT identity FROM visited
             WHERE crawl_request >= 'handoff:' AND crawl_request < 'handoff;'
               AND crawl_request = ?1",
        )?
        .query_map([tag.as_str()], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    seen.extend(transferred);
    Ok(seen)
}

/// Lists every distinct domain key present only as transferred `visited` rows
/// (`crawl_request = 'handoff:<domain_key>'`), using the partial index range
/// predicate (`>= 'handoff:' AND < 'handoff;'`, #4500).
///
/// # Errors
///
/// SQLite errors while querying `visited`.
pub fn distinct_handoff_visited_domains(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare_cached(
            "SELECT DISTINCT substr(crawl_request, 9)
             FROM visited
             WHERE crawl_request >= 'handoff:' AND crawl_request < 'handoff;'
               AND length(crawl_request) > 8",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect()
}

/// One pending crawl work item exported from a Partition during a fenced
/// domain handoff or `runs adopt` (ADR 0054).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainHandoffItem {
    /// Absolute URL to fetch.
    pub url: String,
    /// Target Label.
    pub label: String,
    /// Optional Payload JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    /// HTTP method (`GET` by default).
    #[serde(default = "HttpMethod::get")]
    pub method: HttpMethod,
    /// Optional HTTP request body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<HttpBody>,
    /// Optional Frontier key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Queue priority within the domain.
    #[serde(default)]
    pub priority: i64,
    /// Whether queued at the forefront of the domain queue.
    #[serde(default)]
    pub forefront: bool,
    /// Crawl depth of this work item.
    #[serde(default)]
    pub depth: u32,
    /// Pre-computed domain key (ADR 0004).
    pub domain_key: String,
}

/// Complete fenced state of one moving domain exported from a Partition's
/// Run state (after sealing the open Run-state batch, ADR 0054 and ADR 0142).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainHandoffSnapshot {
    /// Moving domain key.
    pub domain_key: String,
    /// Pending work items still to be fetched for this domain.
    pub pending: Vec<DomainHandoffItem>,
    /// Frontier visited fingerprints of URLs already seen for this domain.
    pub seen_fingerprints: Vec<String>,
    /// Arbitrary per-domain state attached by other areas (`area -> JSON`),
    /// persisted in `partition_domain_state`.
    #[serde(default)]
    pub domain_state: BTreeMap<String, Value>,
}

/// One discovered URL routed to a remote Partition during Run-state admission.
#[derive(Clone, Debug)]
pub struct ForwardedItem {
    /// Absolute URL.
    pub url: String,
    /// Target Label.
    pub label: String,
    /// Optional Payload JSON.
    pub payload: Option<Value>,
    /// HTTP method.
    pub method: HttpMethod,
    /// Optional HTTP body.
    pub body: Option<HttpBody>,
    /// Optional Frontier key.
    pub key: Option<String>,
    /// Domain queue priority.
    pub priority: i64,
    /// Whether forefront.
    pub forefront: bool,
    /// Computed domain key (ADR 0004).
    pub domain_key: String,
    /// Owning remote Partition index.
    pub target_partition: u32,
    /// Partition-map epoch under which this item was routed.
    pub map_epoch: u64,
}

/// Callback implemented by `goodfetch-partitioned-crawl` and attached to a
/// Partition's Run-state [`Invariants`] once per partition-map epoch.
pub trait PartitionRouter: Send + Sync + fmt::Debug {
    /// Current `partition_map_epoch`.
    fn map_epoch(&self) -> u64;

    /// Classifies `url`: returns `None` when this Partition owns `url`'s domain
    /// key (admit locally), or `Some((domain_key, target_partition))` when
    /// another Partition owns it (forward instead of admitting locally).
    fn route_url(&self, url: &str) -> Option<(String, u32)>;

    /// Hands a batch of remote items discovered in one admission step to the
    /// Partition's credit-based peer-link forwarder.
    fn forward(&self, items: Vec<ForwardedItem>);

    /// Notifies the coordinator that this Partition started a live fetch on
    /// `domain_key` (used to emit `goodfetch::partition` `start_fetch` traces).
    fn on_start_fetch(&self, domain_key: &str) {
        let _ = domain_key;
    }

    /// Notifies the coordinator that this Partition finished a live fetch on
    /// `domain_key` (used to emit `goodfetch::partition` `finish_fetch` traces).
    fn on_finish_fetch(&self, domain_key: &str) {
        let _ = domain_key;
    }
}

/// Optional hook run inside a Partition Run's initial SQLite transaction to
/// persist Partition membership metadata in the run file.
pub type MembershipWriter = Box<dyn FnOnce(&rusqlite::Connection) -> rusqlite::Result<()> + Send>;

/// Extra options passed when starting a Partition Run of a Partitioned crawl.
pub struct PartitionStartOptions {
    /// Additional Usage ledger Limit scopes (e.g. `partitioned_crawl`).
    pub extra_limit_scopes: Vec<LimitScope>,
    /// Partition router built once for the initial `partition_map_epoch`.
    pub router: Arc<dyn PartitionRouter>,
    /// Optional hook run inside the Run's initial SQLite transaction to persist
    /// Partition membership in the run file.
    pub membership_writer: Option<MembershipWriter>,
    /// Whether an empty initial seed list is allowed (when all initial seeds
    /// hashed to other Partitions).
    pub allow_empty_seeds: bool,
    /// Domains held fenced on start until their incoming Partition handoff is
    /// acknowledged (for a Partition started when a Group member is added,
    /// ADR 0054).
    pub initial_held_domains: Vec<String>,
}
