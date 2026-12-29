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

use goodfetch_engine::CallContext;
use goodfetch_engine::sqlite_store::has_table;
use goodfetch_frontier::ScopeSeed;
use goodfetch_protocol::foxhound::frontier::{HttpBody, HttpMethod};
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::run::{LimitScope, RunId};
use rusqlite::Connection;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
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

fn has_work_items_fallback_columns(connection: &Connection) -> rusqlite::Result<bool> {
    let count: i64 = connection
        .prepare_cached(
            "SELECT COUNT(*) FROM pragma_table_info('work_items')
             WHERE name IN ('url', 'method', 'body', 'label')",
        )?
        .query_row([], |row| row.get(0))?;
    Ok(count == 4)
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
    mark_domain_fences(connection, [domain_key], DRAINING_OUT_DOMAIN_STATE_AREA)
}

/// Persist the receiver fence both at map publication and at snapshot install.
pub(crate) fn mark_held_incoming_domains<'a>(
    connection: &Connection,
    domains: impl IntoIterator<Item = &'a str>,
) -> rusqlite::Result<()> {
    mark_domain_fences(connection, domains, HELD_INCOMING_DOMAIN_STATE_AREA)
}

fn mark_domain_fences<'a>(
    connection: &Connection,
    domains: impl IntoIterator<Item = &'a str>,
    area: &str,
) -> rusqlite::Result<()> {
    let mut statement = connection.prepare_cached(
        "INSERT INTO partition_domain_state (domain_key, area, state_json)
         VALUES (?1, ?2, 'true')
         ON CONFLICT (domain_key, area) DO UPDATE SET state_json = excluded.state_json",
    )?;
    for domain in domains {
        statement.execute((domain, area))?;
    }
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
    clear_domain_fences(connection, domains, DRAINING_OUT_DOMAIN_STATE_AREA)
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
    clear_domain_fences(connection, domains, HELD_INCOMING_DOMAIN_STATE_AREA)
}

fn clear_domain_fences(
    connection: &Connection,
    domains: &[String],
    area: &str,
) -> rusqlite::Result<()> {
    if domains.is_empty() {
        return Ok(());
    }
    let mut stmt = connection
        .prepare_cached("DELETE FROM partition_domain_state WHERE domain_key = ?1 AND area = ?2")?;
    for domain in domains {
        stmt.execute((domain.as_str(), area))?;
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

fn read_http_method(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<HttpMethod> {
    HttpMethod::parse(&row.get::<_, String>(column)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn decode_optional_sql_json<T: DeserializeOwned + Default>(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<T> {
    let Some(raw) = row.get::<_, Option<String>>(column)? else {
        return Ok(T::default());
    };
    serde_json::from_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

struct PendingWorkItemFallback {
    id: String,
    url: String,
    method: HttpMethod,
    body: Option<Vec<u8>>,
    label: String,
}

#[derive(Default)]
struct OfflineFragments {
    run: bool,
    labels: BTreeMap<String, bool>,
}

impl OfflineFragments {
    fn read(connection: &Connection) -> rusqlite::Result<Self> {
        let mut fragments = Self::default();
        if !has_table(connection, "url_fragments")? {
            return Ok(fragments);
        }
        let rows: Vec<(String, bool)> = connection
            .prepare_cached("SELECT scope, keeps FROM url_fragments")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (scope, keeps) in rows {
            if scope == "run" {
                fragments.run = keeps;
            } else if let Some(label) = scope.strip_prefix("label:") {
                fragments.labels.insert(label.to_owned(), keeps);
            }
        }
        Ok(fragments)
    }

    fn keeps(&self, label: &str) -> bool {
        self.labels.get(label).copied().unwrap_or(self.run)
    }
}

fn resolve_keeps_fragment(
    connection: &Connection,
    keeps_fragment: Option<&dyn Fn(&str) -> bool>,
    loaded_fragments: &mut Option<OfflineFragments>,
    label: &str,
) -> rusqlite::Result<bool> {
    if let Some(f) = keeps_fragment {
        return Ok(f(label));
    }
    let frags = if let Some(frags) = loaded_fragments.as_ref() {
        frags
    } else {
        loaded_fragments.insert(OfflineFragments::read(connection)?)
    };
    Ok(frags.keeps(label))
}

fn find_seen_pending_ids(
    connection: &Connection,
    domain_key: &str,
    seen: &BTreeSet<&str>,
    keeps_fragment: Option<&dyn Fn(&str) -> bool>,
) -> rusqlite::Result<Vec<String>> {
    let mut purged_ids = BTreeSet::new();
    if keeps_fragment.is_none() && !has_work_items_fallback_columns(connection)? {
        let mut stmt = connection.prepare_cached(
            "SELECT w.id, v.identity
             FROM work_items AS w
             INNER JOIN visited AS v ON v.crawl_request = w.id
             WHERE w.domain_key = ?1 AND w.status = 'pending'",
        )?;
        let mut rows = stmt.query([domain_key])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let identity: String = row.get(1)?;
            if seen.contains(identity.as_str()) {
                purged_ids.insert(id);
            }
        }
        return Ok(purged_ids.into_iter().collect());
    }

    let mut fallback_rows = Vec::new();
    {
        let mut stmt = connection.prepare_cached(
            "SELECT w.id, w.url, w.method, w.body, w.label, v.identity
             FROM work_items AS w
             LEFT JOIN visited AS v ON v.crawl_request = w.id
             WHERE w.domain_key = ?1 AND w.status = 'pending'",
        )?;
        let mut rows = stmt.query([domain_key])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let visited_identity: Option<String> = row.get(5)?;
            if let Some(identity) = visited_identity {
                if seen.contains(identity.as_str()) {
                    purged_ids.insert(id);
                }
            } else {
                fallback_rows.push(PendingWorkItemFallback {
                    id,
                    url: row.get(1)?,
                    method: read_http_method(row, 2)?,
                    body: row.get(3)?,
                    label: row.get(4)?,
                });
            }
        }
    }

    let mut loaded_fragments: Option<OfflineFragments> = None;
    for row in fallback_rows {
        let Ok(parsed_url) = goodfetch_frontier::Url::parse(&row.url) else {
            continue;
        };
        let keep_frag = resolve_keeps_fragment(
            connection,
            keeps_fragment,
            &mut loaded_fragments,
            &row.label,
        )?;
        let computed = goodfetch_frontier::canonical_identity(
            &parsed_url,
            goodfetch_frontier::Declared {
                method: &row.method,
                body: row.body.as_deref(),
                key: None,
                keeps_fragment: keep_frag,
            },
        );
        if seen.contains(computed.as_str()) {
            purged_ids.insert(row.id);
        }
    }
    Ok(purged_ids.into_iter().collect())
}

/// Purges any pre-existing `pending` rows in `work_items` (along with their
/// `visited` and `payloads` rows) for `domain_key` whose Frontier identity
/// appears in `seen_fingerprints`, returning the deleted work-item IDs
/// (#4512).
///
/// Must run BEFORE inserting `seen_fingerprints` into `visited` under
/// `handoff:<domain_key>` so any stale pending `(identity, work_item_id)` row
/// is replaced cleanly by `(identity, 'handoff:<domain_key>')` and preserved
/// across 2nd-hop handoffs.
///
/// A live install supplies `keeps_fragment` and uses the tables opened for
/// this Run. When it is `None` (offline ended-Partition install), reads
/// `url_fragments` lazily if a pending row lacks a `visited` entry and the
/// table exists. Tolerates minimal offline schemas where `work_items`,
/// `payloads`, or fallback columns (`url`/`method`/`body`/`label`) are absent.
///
/// # Errors
///
/// SQLite errors while querying or deleting rows, including invalid methods
/// when reconstructing a missing identity.
pub fn purge_seen_pending_work_items(
    connection: &Connection,
    domain_key: &str,
    seen_fingerprints: &[String],
    keeps_fragment: Option<&dyn Fn(&str) -> bool>,
) -> rusqlite::Result<Vec<String>> {
    if seen_fingerprints.is_empty()
        || (keeps_fragment.is_none() && !has_table(connection, "work_items")?)
    {
        return Ok(Vec::new());
    }
    let seen: BTreeSet<&str> = seen_fingerprints.iter().map(String::as_str).collect();
    let purged_ids = find_seen_pending_ids(connection, domain_key, &seen, keeps_fragment)?;
    if purged_ids.is_empty() {
        return Ok(purged_ids);
    }

    let mut del_visited =
        connection.prepare_cached("DELETE FROM visited WHERE crawl_request = ?1")?;
    for id in &purged_ids {
        del_visited.execute([id.as_str()])?;
    }
    if keeps_fragment.is_some() || has_table(connection, "payloads")? {
        let mut del_payload =
            connection.prepare_cached("DELETE FROM payloads WHERE request = ?1")?;
        for id in &purged_ids {
            del_payload.execute([id.as_str()])?;
        }
    }
    let mut del_work_item = connection.prepare_cached("DELETE FROM work_items WHERE id = ?1")?;
    for id in &purged_ids {
        del_work_item.execute([id.as_str()])?;
    }
    Ok(purged_ids)
}

/// Complete transferred Crawl request carried across Partition forwarding,
/// outbox spill and reload, epoch rerouting, local reclassification, and
/// domain handoff (ADRs 0054 and 0093).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferredCrawlRequest {
    /// Absolute URL to fetch.
    pub url: String,
    /// Target Label declared by the crawl.
    pub label: String,
    /// Optional Payload JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    /// HTTP method (`GET` by default).
    #[serde(default = "HttpMethod::get")]
    pub method: HttpMethod,
    /// Extra plain HTTP request headers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Extra HTTP request headers carrying Secret placeholders (never resolved
    /// Secret values; ADRs 0092 and 0104).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_headers: BTreeMap<String, SecretHeader>,
    /// Optional HTTP request body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<HttpBody>,
    /// Optional user-declared Frontier key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Queue priority within the domain.
    #[serde(default)]
    pub priority: i64,
    /// Whether queued at the forefront of the domain queue.
    #[serde(default)]
    pub forefront: bool,
    /// Crawl depth of this request (`0` for a seed).
    #[serde(default)]
    pub depth: u32,
    /// Whether this request entered as an explicit seed (widens Scope on its
    /// owning Partition) rather than a discovered non-seed request.
    #[serde(default)]
    pub is_seed: bool,
    /// Attempts already made before transfer (preserved across domain handoff).
    #[serde(default)]
    pub attempts: u32,
    /// Attempt count from prior retry cycles (`work_items.retried_from`).
    #[serde(default)]
    pub retried_from: u32,
}

/// Complete fenced state of one moving domain exported from a Partition's
/// Run state (after sealing the open Run-state batch, ADR 0054 and ADR 0142).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainHandoffSnapshot {
    /// Moving domain key.
    pub domain_key: String,
    /// Pending work items still to be fetched for this domain.
    pub pending: Vec<TransferredCrawlRequest>,
    /// Frontier visited fingerprints of URLs already seen for this domain.
    pub seen_fingerprints: Vec<String>,
    /// Arbitrary per-domain state attached by other areas (`area -> JSON`),
    /// persisted in `partition_domain_state`.
    #[serde(default)]
    pub domain_state: BTreeMap<String, Value>,
    /// Minimal hashed identities of qualifying documents committed so far when
    /// `crawl.yield.min_documents` is enabled (spec #4752, #4847). Empty when
    /// yield tracking is disabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub useful_identities: Vec<String>,
    /// Scope seed rows (`scope_seeds`) belonging to this moving domain so
    /// Scope enforcement holds identically after handoff (ADRs 0054 and 0093).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_seeds: Vec<ScopeSeed>,
}

/// Reads every `scope_seeds` row belonging to `domain_key` if the table exists
/// (returns empty on minimal offline schemas without `scope_seeds`). Also
/// inspects `work_items` rows assigned to `domain_key` so custom opaque
/// `crawl.domain_keys` mappings export their hosts' and registrable domains'
/// `scope_seeds` rows alongside direct `domain`/`host` matches.
///
/// # Errors
///
/// Returns a database error if SQLite cannot query `scope_seeds` or
/// `work_items`.
pub fn read_domain_scope_seeds(
    connection: &Connection,
    domain_key: &str,
) -> rusqlite::Result<Vec<ScopeSeed>> {
    if !has_table(connection, "scope_seeds")? {
        return Ok(Vec::new());
    }
    let mut lookup_keys = BTreeSet::from([domain_key.to_owned()]);
    if has_table(connection, "work_items")? {
        let mut stmt = connection
            .prepare_cached("SELECT DISTINCT url FROM work_items WHERE domain_key = ?1")?;
        let urls = stmt.query_map([domain_key], |row| row.get::<_, String>(0))?;
        for url in urls {
            let url = url?;
            if let Ok(parsed) = goodfetch_frontier::Url::parse(&url)
                && let Some(seed) = ScopeSeed::of_url(&parsed)
            {
                lookup_keys.insert(seed.host);
                lookup_keys.insert(seed.domain);
            }
        }
    }
    let mut seeds = BTreeSet::new();
    for key in &lookup_keys {
        seeds.extend(goodfetch_frontier::Scope::read_domain_seeds(
            connection, key,
        )?);
    }
    Ok(seeds.into_iter().collect())
}

/// Reads recorded minimal qualifying-document identity digests scoped to
/// `domain_key` from `useful_documents` if the table exists (returns empty
/// when disabled).
///
/// # Errors
///
/// Returns a database error if SQLite cannot query `useful_documents`.
pub fn read_useful_identities_for_domain(
    connection: &Connection,
    domain_key: &str,
) -> rusqlite::Result<Vec<String>> {
    crate::yield_check::read_domain_identities(connection, domain_key)
}

struct PendingHandoffRow {
    id: String,
    url: String,
    method: HttpMethod,
    headers: BTreeMap<String, String>,
    secret_headers: BTreeMap<String, SecretHeader>,
    body: Option<Vec<u8>>,
    label: String,
    depth: u32,
    priority: i64,
    forefront: Option<i64>,
    attempts: u32,
    retried_from: u32,
    visited_identity: Option<String>,
}

/// Which work and tables are available when exporting a domain.
#[derive(Clone, Copy, Debug)]
pub enum HandoffSource {
    /// A live Partition drains leases before export and opens all crawl tables.
    Live,
    /// A departed Partition cannot return leases. Adopt them as pending work.
    Kept { has_payloads: bool },
}

/// Reads pending requests, seen fingerprints, attached state, and scope seeds
/// in one domain. The caller holds the snapshot transaction. A redirected
/// request may have several visited identities. Only the declared key belongs
/// on its retry.
///
/// # Errors
///
/// Returns a database error for unreadable rows, invalid HTTP methods,
/// out-of-range depths or invalid attached JSON.
pub fn read_domain_handoff_snapshot(
    connection: &Connection,
    domain_key: &str,
    source: HandoffSource,
) -> rusqlite::Result<DomainHandoffSnapshot> {
    let (include_leased, has_payloads) = match source {
        HandoffSource::Live => (false, true),
        HandoffSource::Kept { has_payloads } => (true, has_payloads),
    };
    let pending_rows: Vec<PendingHandoffRow> = connection
        .prepare_cached(
            "SELECT w.id, w.url, w.method, w.headers, w.secret_headers, w.body, w.label,
                    w.depth, w.priority, w.forefront, w.attempts, w.retried_from,
                    (SELECT v.identity FROM visited AS v
                     WHERE v.crawl_request = w.id
                       AND v.identity >= 'key:' AND v.identity < 'key;'
                     LIMIT 1)
             FROM work_items AS w
             WHERE w.domain_key = ?1 AND (w.status = 'pending' OR (?2 AND w.status = 'leased'))
             ORDER BY w.position",
        )?
        .query_map((domain_key, include_leased), |row| {
            Ok(PendingHandoffRow {
                id: row.get(0)?,
                url: row.get(1)?,
                method: read_http_method(row, 2)?,
                headers: decode_optional_sql_json(row, 3)?,
                secret_headers: decode_optional_sql_json(row, 4)?,
                body: row.get(5)?,
                label: row.get(6)?,
                depth: row.get(7)?,
                priority: row.get(8)?,
                forefront: row.get(9)?,
                attempts: row.get(10)?,
                retried_from: row.get(11)?,
                visited_identity: row.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut pending = Vec::with_capacity(pending_rows.len());
    for row in pending_rows {
        let payload = if has_payloads {
            goodfetch_frontier::payload::of_request(connection, &row.id)?
        } else {
            None
        };
        let body = row.body.map(HttpBody::new);
        let key = row
            .visited_identity
            .as_deref()
            .and_then(goodfetch_frontier::declared_key_of)
            .map(str::to_owned);
        pending.push(TransferredCrawlRequest {
            url: row.url,
            label: row.label,
            payload,
            method: row.method,
            headers: row.headers,
            secret_headers: row.secret_headers,
            body,
            key,
            priority: row.priority,
            forefront: row.forefront.is_some(),
            depth: row.depth,
            is_seed: false,
            attempts: row.attempts,
            retried_from: row.retried_from,
        });
    }

    let seen = collect_domain_seen_fingerprints(connection, domain_key)?;
    let domain_state = read_domain_attached_state(connection, domain_key)?;
    let useful_identities = read_useful_identities_for_domain(connection, domain_key)?;
    let scope_seeds = read_domain_scope_seeds(connection, domain_key)?;

    Ok(DomainHandoffSnapshot {
        domain_key: domain_key.to_owned(),
        pending,
        seen_fingerprints: seen.into_iter().collect(),
        domain_state,
        useful_identities,
        scope_seeds,
    })
}

fn read_domain_attached_state(
    connection: &Connection,
    domain_key: &str,
) -> rusqlite::Result<BTreeMap<String, Value>> {
    let mut domain_state = BTreeMap::new();
    let rows: Vec<(String, String)> = connection
        .prepare_cached(
            "SELECT area, state_json FROM partition_domain_state
             WHERE domain_key = ?1 AND substr(area, 1, 12) <> '__goodfetch_'",
        )?
        .query_map([domain_key], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (area, json_str) in rows {
        let value = serde_json::from_str(&json_str).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                format!("invalid partition_domain_state.state_json for domain `{domain_key}` area `{area}`: {error}").into(),
            )
        })?;
        domain_state.insert(area, value);
    }
    Ok(domain_state)
}

/// One transferred Crawl request routed to a remote Partition during Run-state
/// admission (ADR 0054).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutedCrawlRequest {
    /// Complete Crawl request to admit on the target Partition.
    pub request: TransferredCrawlRequest,
    /// Computed domain key (ADR 0004).
    pub domain_key: String,
    /// Owning remote Partition index.
    pub target_partition: u32,
    /// Partition-map epoch under which this request was routed.
    pub map_epoch: u64,
}

/// Callback implemented by `goodfetch-partitioned-crawl` and attached to a
/// Partition's Run-state [`Invariants`] once per partition-map epoch.
pub trait PartitionRouter: Send + Sync + fmt::Debug {
    /// Waits for the other Partitions to start before the driver can spend a
    /// shared Limit. A stop while waiting ends the Run without fetching.
    ///
    /// # Cancel safety
    ///
    /// The driver owns this wait. Dropping it never grants permission to fetch.
    fn wait_for_start<'a>(
        &'a self,
        run: &'a goodfetch_engine::run_identity::RunIdentity,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Option<goodfetch_protocol::run::StopReason>> + Send + 'a>,
    >;

    /// Current `partition_map_epoch`.
    fn map_epoch(&self) -> u64;

    /// Classifies `url`: returns `None` when this Partition owns `url`'s domain
    /// key (admit locally), or `Some((domain_key, target_partition))` when
    /// another Partition owns it (forward instead of admitting locally).
    fn route_url(&self, url: &str) -> Option<(String, u32)>;

    /// Hands a batch of remote items discovered in one admission step to the
    /// Partition's credit-based peer-link forwarder.
    fn forward(&self, items: Vec<RoutedCrawlRequest>);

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

/// Optional hook invoked synchronously by the resumed crawl driver before
/// delivery begins when a Partition `crawl.start` resumes an interrupted Run
/// or starts from a Checkpoint (ADR 0054).
pub type StartResumeAttach = Box<dyn FnOnce(&RunId, &CallContext) + Send>;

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
    /// Optional start-scoped attachment invoked when this Partition start
    /// resumes an interrupted Run or starts from a Checkpoint, carrying start
    /// ticket, domain-key rules, durability policy, and run folder explicitly.
    pub start_resume_attach: Option<StartResumeAttach>,
}
