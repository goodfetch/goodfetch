//! A crawl's work items, Records and outcomes in its run state (ADRs 0003,
//! 0079, 0087, 0102 and 0103): the tables Foxhound's contribution adds to
//! every run file, and the statements that move a work item from pending to
//! leased (committed before its handler request is sent, so no handler runs
//! on a lease the run file does not hold), to succeeded with its Records
//! under its lease, back to pending for a retry, or to failed, skipped or
//! blocked. A work item's every ending writes its outcome in the same
//! commit, in commit order, with the errors of the attempts that failed
//! since its previous ending, each kept as it failed. Each statement runs
//! inside one of the run-state writer's commits. Each pending work item
//! also waits under its domain key, priority and `forefront`, from which
//! its per-domain queue fills again in the same order, after a drain or a
//! resume (ADRs 0004 and 0005): a `forefront` work item keeps its own
//! position in `forefront`, so the later of two goes first and both ahead
//! of the rest. A work item is added once per identity, as the Frontier's
//! visited set, in the same run file, decides; it keeps the method and body
//! it is sent with.
//!
//! Size: one concern, the run state's work item tables and the statements
//! that lease, commit, end, count and recover work items (header/seed
//! validation lives in `validation`, Frontier-backed admission in
//! `admission`, and Partition domain handoff in `handoff`); a fetched
//! document's Provenance marks (encoding, certificate exception,
//! robots.txt) are fields its commit writes, not a concern of their own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_counted_work::CountedWork;
use goodfetch_dataset::{Checked, Committing, StagedRecords};
use goodfetch_engine::admission::Waiting;
use goodfetch_engine::mask::Masks;
use goodfetch_engine::run_state::{BatchRows, BatchWriter, RunStateTables, run_row};
use goodfetch_frontier::payload;
use goodfetch_frontier::trap_links;
use goodfetch_frontier::{LANE_FIRST_VISIT, LANE_SOURCE, ParsedUrl, sitemap, syndication};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::CrawlRequest;
use goodfetch_protocol::foxhound::frontier::{HttpBody, HttpMethod};
use goodfetch_protocol::foxhound::outcomes::{
    AttemptError, CrawlRequestOutcome, DatasetRecords, Ending, NotAddedAtCommit, NothingCommitted,
    OutcomeKind, OutcomeRequest, SkipReason,
};
use goodfetch_protocol::foxhound::provenance::{
    CertificateExceptionMark, EncodingProvenance, RecordProvenance, RobotsTxtMark, TierProvenance,
    pointer_matches_any_field,
};
use goodfetch_protocol::foxhound::report::{SitemapReport, SourceReport};
use goodfetch_protocol::page::read::{TransformProvenance, UnreadField};
use goodfetch_protocol::page::request::SecretHeader;
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::{Map, Value};

mod admission;
mod handoff;
mod validation;

#[cfg(test)]
use admission::add;
#[cfg(test)]
use admission::admit_sitemap_seed;
pub(crate) use admission::{
    Adding, Decided, KeyedLink, Positions, SitemapHintPolicy, SourceReadContext, TrapJudgement,
    admit, admit_discovered_feeds, admit_keyed, admit_seeds, admit_with_proof, read_sitemap,
    read_syndication, read_syndication_unchanged,
};
pub(crate) use handoff::{
    InstalledHandoff, distinct_domains, export_domains, install_domain_handoff,
    remove_drained_domain, remove_drained_domain_preserving_held,
};
pub(crate) use validation::{CheckedSeed, check_headers, check_seeds};

/// The tables of a crawl's work items, Records, outcomes and domain handoffs.
pub(crate) const TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-crawl",
    statements: &[
        "CREATE TABLE IF NOT EXISTS work_items (
            id TEXT NOT NULL PRIMARY KEY,
            position INTEGER NOT NULL UNIQUE,
            url TEXT NOT NULL,
            method TEXT NOT NULL,
            headers TEXT,
            secret_headers TEXT,
            body BLOB,
            label TEXT NOT NULL,
            depth INTEGER NOT NULL,
            status TEXT NOT NULL,
            attempts INTEGER NOT NULL,
            retried_from INTEGER NOT NULL,
            lease_epoch INTEGER NOT NULL,
            error_code TEXT,
            domain_key TEXT,
            priority INTEGER NOT NULL,
            forefront INTEGER,
            initial_interval_ms INTEGER
        ) STRICT",
        "CREATE INDEX IF NOT EXISTS work_items_by_status ON work_items (status, position)",
        "CREATE INDEX IF NOT EXISTS work_items_unkeyed ON work_items (position)
            WHERE domain_key IS NULL",
        "CREATE INDEX IF NOT EXISTS work_items_by_domain
            ON work_items (status, domain_key, forefront DESC, priority DESC, position)",
        "CREATE TABLE IF NOT EXISTS attempt_errors (
            work_item TEXT NOT NULL,
            attempt INTEGER NOT NULL,
            code TEXT NOT NULL,
            message TEXT NOT NULL,
            details TEXT,
            PRIMARY KEY (work_item, attempt)
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS outcomes (
            position INTEGER NOT NULL PRIMARY KEY,
            work_item TEXT NOT NULL,
            kind TEXT NOT NULL,
            label TEXT NOT NULL,
            attempts INTEGER NOT NULL,
            outcome TEXT NOT NULL
        ) STRICT",
        "CREATE INDEX IF NOT EXISTS outcomes_by_work_item ON outcomes (work_item, position)",
        "CREATE TABLE IF NOT EXISTS work_item_positions (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            reserved INTEGER NOT NULL
        ) STRICT",
        // How many ended requests each latest outcome counts, by kind and
        // by skip reason, Error code or Block cause (`name`, empty for
        // `succeeded`), kept in the commit of each outcome and of each
        // re-admission, so a progress read decodes no outcome (#1547).
        "CREATE TABLE IF NOT EXISTS request_counts (
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (kind, name)
        ) STRICT",
        // The Records each Dataset's succeeded requests committed, dropped
        // and rejected, kept as `request_counts` is.
        "CREATE TABLE IF NOT EXISTS record_counts (
            dataset TEXT NOT NULL PRIMARY KEY,
            committed INTEGER NOT NULL,
            dropped INTEGER NOT NULL,
            rejected INTEGER NOT NULL
        ) STRICT",
        // Dropped Record counts per Dataset and reason (ADRs 0103 and 0104),
        // updated alongside `record_counts` when a Hook drops a Record.
        "CREATE TABLE IF NOT EXISTS record_drop_counts (
            dataset TEXT NOT NULL,
            reason TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (dataset, reason)
        ) STRICT",
        // Per-domain handoff fences and area-attached state (ADR 0054). Every
        // live crawl opens this table alongside its work items, including on
        // resume; an offline reader can instead encounter a partial run file.
        "CREATE TABLE IF NOT EXISTS partition_domain_state (
            domain_key TEXT NOT NULL,
            area TEXT NOT NULL,
            state_json TEXT NOT NULL,
            PRIMARY KEY (domain_key, area)
        ) STRICT",
        // Minimal hashed identities of distinct qualifying documents committed
        // when `crawl.yield.min_documents` is declared (spec #4752, #4846, #4847).
        // Never written or read when yield checking is disabled.
        "CREATE TABLE IF NOT EXISTS useful_documents (
            identity TEXT NOT NULL PRIMARY KEY,
            recorded_at INTEGER NOT NULL,
            domain_key TEXT NOT NULL DEFAULT ''
        ) STRICT",
        "CREATE INDEX IF NOT EXISTS useful_documents_domain_key
            ON useful_documents (domain_key)",
        // Preserved ending snapshots for yield evaluation across stop/resume
        // cycles (spec #4752, #4846). Never written or read when disabled.
        "CREATE TABLE IF NOT EXISTS yield_endings (
            position INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
            ended_at INTEGER NOT NULL,
            lifecycle TEXT NOT NULL,
            verdict TEXT NOT NULL,
            yield_json TEXT NOT NULL
        ) STRICT",
        // Consumed one-time `crawl.retry.rate_limit` allowances (ADR 0118;
        // #4851). Never written or read when `crawl.retry.rate_limit` is off.
        "CREATE TABLE IF NOT EXISTS rate_limit_retries (
            work_item TEXT NOT NULL PRIMARY KEY,
            retried_from INTEGER NOT NULL,
            recovery_attempt INTEGER NOT NULL
        ) STRICT",
    ],
};

const PENDING: &str = "pending";
const LEASED: &str = "leased";
const SUCCEEDED: &str = "succeeded";
const FAILED: &str = "failed";
const SKIPPED: &str = "skipped";
const BLOCKED: &str = "blocked";
const UNCHANGED: &str = "unchanged";
const GONE: &str = "gone";

/// Whether a work item is still leased to an attempt, which every end of an
/// attempt checks first.
const STILL_LEASED: &str =
    "SELECT 1 FROM work_items WHERE id = ?1 AND status = 'leased' AND lease_epoch = ?2";

/// A work item's end with no error code: a page's, a sitemap's read and a
/// skip's.
const ENDED: &str = "UPDATE work_items SET status = ?1, error_code = NULL WHERE id = ?2";

/// The statements a sitemap's read runs beside the Frontier's, which a
/// page's end runs too: the Run prepares them as it starts or resumes, so
/// that the sitemap read never prepares one, whether or not a page ended
/// before it (ADR 0140, `F3.prepares.sitemap`).
pub(crate) const SITEMAP_READ: [&str; 2] = [STILL_LEASED, ENDED];

/// Which source kind a non-handler work item fetches (ADRs 0093 and 0139).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceKind {
    /// A sitemap or robots.txt fetch.
    Sitemap,
    /// An RSS or Atom syndication feed fetch.
    Syndication,
}

/// A newly added work item paired with its already-parsed URL so
/// [`leasable_added`] populates [`Leased::url`] without re-parsing (#5017).
#[derive(Clone, Debug)]
pub(crate) struct KeyedAdd {
    pub(crate) waiting: Waiting,
    pub(crate) url: ParsedUrl,
}

/// A work item leased to one attempt.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Leased {
    /// The work item as its handler receives it.
    pub(crate) crawl_request: CrawlRequest,
    /// The validated, parsed form of `crawl_request.url`, carried across
    /// internal crawl and fetch-tier boundaries without re-parsing (#5017).
    pub(crate) url: Option<ParsedUrl>,
    /// Which attempt this is, from 1: attempts count on across a
    /// re-admission.
    pub(crate) attempt: u32,
    /// Which attempt this is since its latest admission, from 1, which
    /// `crawl.retry.max` bounds: a re-admission gives a fresh budget
    /// (ADR 0102).
    pub(crate) tries: u32,
    /// The lease's epoch.
    pub(crate) lease_epoch: u64,
    /// Its domain key and priority, under which it waits again on a retry.
    pub(crate) waiting: Waiting,
    /// Which source kind this work item fetches when it runs no handler
    /// (ADRs 0093 and 0139).
    pub(crate) source: Option<SourceKind>,
    /// Whether it was added through a link its served document's markup
    /// hides, a suspected trap, which a browser tier never follows (ADR
    /// 0035); a link a person reveals in a menu, a tab or a disclosure
    /// leaves it unmarked here.
    pub(crate) trap_link_suspected: bool,
    /// Whether this lease is a Continuous crawl revisit of a previously
    /// visited work item (ADR 0139).
    pub(crate) is_revisit: bool,
    /// Previous revisit schedule state for this URL when known (loaded on
    /// spilled revisit lease or resume with 0 extra queries).
    pub(crate) revisit_previous: goodfetch_frontier::revisit::PreviousState,
    /// Previous persisted [`RevisitRow`] for this URL when known (loaded on
    /// revisit lease for conditional GET validators, signature, and `last_tier`).
    pub(crate) revisit_row: Option<goodfetch_frontier::revisit::RevisitRow>,
    /// Prior outcome counted in `request_counts` for this revisit, loaded from
    /// SQLite when `RevisitTracker` spilled or after resume so in-memory `Tally`
    /// decrements the exact same bucket SQLite decrements (ADR 0139).
    pub(crate) revisit_previous_outcome: Option<CountedAs>,
    /// Optional initial revisit interval hint in milliseconds (e.g. from a
    /// sitemap `<changefreq>` when `revisit.site_hints.changefreq` is enabled).
    pub(crate) initial_interval_ms: Option<u64>,
    /// Extra request headers carrying Secret placeholders from the seed or
    /// enqueue (ADRs 0092 and 0104): placeholders only, never resolved values.
    pub(crate) secret_headers: BTreeMap<String, SecretHeader>,
}

impl Leased {
    /// Whether this work item is a non-handler source fetch (sitemap or
    /// syndication feed).
    pub(crate) const fn is_source(&self) -> bool {
        self.source.is_some()
    }

    /// The same work item as its next lease takes it, once this attempt
    /// left it pending for a retry: one attempt and one try further, under
    /// the next lease epoch.
    fn next(self) -> Self {
        Self {
            attempt: self.attempt.saturating_add(1),
            tries: self.tries.saturating_add(1),
            lease_epoch: self.lease_epoch.saturating_add(1),
            is_revisit: false,
            ..self
        }
    }

    /// Whether this attempt is a Continuous crawl revisit (including retries
    /// of a revisit attempt after `Leased::next` cleared `is_revisit` for SQL
    /// pending-claim semantics, ADR 0139).
    pub(crate) fn is_revisit_attempt(&self) -> bool {
        self.is_revisit || self.revisit_row.is_some()
    }

    /// The same work item prepared for a Continuous crawl revisit (ADR 0139):
    /// keeps its ID, Label, Payload and depth, counts attempts on, resets
    /// `tries` to 1 for a fresh `crawl.retry.max`, advances `lease_epoch`,
    /// and marks `is_revisit = true`.
    pub(crate) fn for_revisit(self) -> Self {
        Self {
            attempt: self.attempt.saturating_add(1),
            tries: 1,
            lease_epoch: self.lease_epoch.saturating_add(1),
            is_revisit: true,
            ..self
        }
    }

    /// The same work item as its next lease takes it, once this attempt
    /// left it pending uncounted, released: the same attempt and try,
    /// under the next lease epoch.
    fn released(self) -> Self {
        Self {
            lease_epoch: self.lease_epoch.saturating_add(1),
            is_revisit: false,
            ..self
        }
    }

    /// The same work item as its next lease takes it, once this attempt
    /// left it as `again` says, if pending.
    pub(crate) fn after(self, again: Again) -> Option<Self> {
        match again {
            Again::Not => None,
            Again::Retried | Again::RateLimitRetried => Some(self.next()),
            Again::Released => Some(self.released()),
        }
    }

    /// This attempt, by its work item and lease epoch.
    pub(crate) fn attempt_key(&self) -> AttemptKey<&str> {
        AttemptKey::new(&self.crawl_request.id, self.lease_epoch)
    }
}

/// An attempt of a crawl, by what holds its lease: its work item `W`,
/// borrowed where an attempt is passed and owned where it is kept, and the
/// lease epoch it holds it under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AttemptKey<W> {
    pub(crate) work_item: W,
    pub(crate) lease_epoch: u64,
}

impl<W> AttemptKey<W> {
    pub(crate) const fn new(work_item: W, lease_epoch: u64) -> Self {
        Self {
            work_item,
            lease_epoch,
        }
    }
}

impl AttemptKey<&str> {
    /// The same key, owning its work item.
    pub(crate) fn owned(self) -> AttemptKey<String> {
        AttemptKey::new(self.work_item.to_owned(), self.lease_epoch)
    }
}

impl AttemptKey<String> {
    /// The same key, borrowing its work item.
    pub(crate) fn borrowed(&self) -> AttemptKey<&str> {
        AttemptKey::new(&self.work_item, self.lease_epoch)
    }
}

/// Where and when an ending is written: in the run file's `connection`,
/// inside one of its writer's transactions, ended at `ended_at`, counted in
/// `changed` among the crawl's requests by state.
pub(crate) struct EndWrite<'a> {
    pub(crate) connection: &'a Connection,
    pub(crate) ended_at: SystemTime,
    pub(crate) changed: &'a mut Changed,
}

/// Whether an attempt that committed nothing left its work item pending
/// for another lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Again {
    /// It ended, or a later lease holds it.
    Not,
    /// Pending for a retry, its attempt counted.
    Retried,
    /// Pending for the one optional `crawl.retry.rate_limit` recovery, held
    /// out of admission until durable batch proof arrives (ADR 0118; #4851).
    RateLimitRetried,
    /// Pending, its attempt uncounted: the program gave its request back
    /// (ADR 0102).
    Released,
}

/// What an attempt that committed no Record failed with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    /// Its Error code.
    pub(crate) code: String,
    /// What it said.
    pub(crate) message: String,
    /// The error's own details, such as the time a site's `Retry-After`
    /// asked for.
    pub(crate) details: Map<String, Value>,
}

impl Failure {
    /// A failure with the Error code `code` that says `message`, with no
    /// details.
    pub(crate) fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.to_owned(),
            message: message.to_owned(),
            details: Map::new(),
        }
    }

    /// The same failure, its details naming `fix`.
    #[must_use]
    pub(crate) fn with_fix(mut self, fix: &str) -> Self {
        self.details
            .insert("fix".to_owned(), Value::String(fix.to_owned()));
        self
    }
}

/// How an attempt that committed no Record ends its work item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unsuccessful {
    /// Back to pending, its error kept for the work item's outcome.
    Retried(Failure),
    /// Staged one-time `crawl.retry.rate_limit` recovery, falling back to
    /// `Blocked(RateLimit)` if already consumed for this admission or if an
    /// Effect exists for this work item (ADR 0118; #4851).
    RateLimitRetry(Failure),
    /// Failed, with no retry left.
    Failed(Failure),
    /// Skipped: by its handler with its message, by the site's
    /// preferences before its handler ran, or at a hop of its document's
    /// redirect chain.
    Skipped {
        reason: SkipReason,
        message: Option<String>,
    },
    /// Blocked by its site.
    Blocked(BlockCause),
    /// A Continuous crawl revisit found the page unchanged and skipped its
    /// handler (ADR 0139).
    Unchanged,
    /// A Continuous crawl URL answered 404 or 410 on `revisit.gone_after`
    /// revisits in a row and will not be revisited (ADR 0139).
    Gone,
    /// Back to pending with its attempt uncounted, its error as it was:
    /// the program gave its request back (ADR 0102).
    Released,
}

pub(super) fn integer(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The IDs of the work items of `label` not ended, pending or leased, in
/// order: those a resume would deliver.
pub(crate) fn pending_of(connection: &Connection, label: &str) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare_cached(
            "SELECT id FROM work_items WHERE label = ?1 AND status IN ('pending', 'leased')
             ORDER BY position",
        )?
        .query_map([label], |row| row.get(0))?
        .collect()
}

/// The Labels of the work items not ended, pending or leased, each once, in
/// order: those a resume would deliver. A sitemap's fetch, whose Label is
/// the engine's empty one, is none of them.
pub(crate) fn pending_labels(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare_cached(
            "SELECT DISTINCT label FROM work_items
             WHERE status IN ('pending', 'leased') AND label <> '' ORDER BY label",
        )?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// The URL of the crawl request `id`, as its work item holds it; `None`
/// for an ID no work item has. The reader other crates read the
/// `work_items` table through, such as a Dataset's rejection table for each
/// entry's URL.
///
/// # Errors
///
/// When the run file cannot be read.
pub fn url_of(connection: &Connection, id: &str) -> rusqlite::Result<Option<String>> {
    connection
        .prepare_cached("SELECT url FROM work_items WHERE id = ?1")
        .and_then(|mut cached| cached.query_row([id], |row| row.get(0)))
        .optional()
}

/// The URL and `domain_key` of work item `id`, read together for yield tracking.
fn url_and_domain_of(
    connection: &Connection,
    id: &str,
) -> rusqlite::Result<(Option<String>, Option<String>)> {
    let row = connection
        .prepare_cached("SELECT url, domain_key FROM work_items WHERE id = ?1")
        .and_then(|mut cached| {
            cached.query_row([id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
        })
        .optional()?;
    Ok(match row {
        Some((url, domain_key)) => (Some(url), domain_key),
        None => (None, None),
    })
}

/// The URL and depth of `attempt`'s work item while that attempt holds its
/// lease; `None` once it ended.
pub(crate) fn attempt(
    connection: &Connection,
    attempt: AttemptKey<&str>,
) -> rusqlite::Result<Option<(String, u32)>> {
    let AttemptKey {
        work_item: id,
        lease_epoch,
    } = attempt;
    connection
        .prepare_cached("SELECT url, depth FROM work_items WHERE id = ?1 AND status = 'leased' AND lease_epoch = ?2").and_then(|mut cached| cached.query_row((id, integer(lease_epoch)), |row| Ok((row.get(0)?, row.get(1)?))))
        .optional()
}

/// Maps a work item's `label = ''` source flag to its scheduler lane.
const fn lane_of(is_source: bool) -> u8 {
    if is_source {
        LANE_SOURCE
    } else {
        LANE_FIRST_VISIT
    }
}

/// Parses an unkeyed work-item row `(url, id, priority, position, forefront, is_source)`.
fn unkeyed_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, Waiting)> {
    let is_source: bool = row.get(5)?;
    Ok((
        row.get(0)?,
        Waiting {
            id: row.get(1)?,
            key: String::new(),
            priority: row.get(2)?,
            order: row.get(3)?,
            forefront: row.get(4)?,
            lane: lane_of(is_source),
        },
    ))
}

/// Parses a keyed pending work-item row `(id, domain_key, priority, position, forefront, is_source)`.
fn waiting_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Waiting> {
    let is_source: bool = row.get(5)?;
    Ok(Waiting {
        id: row.get(0)?,
        key: row.get(1)?,
        priority: row.get(2)?,
        order: row.get(3)?,
        forefront: row.get(4)?,
        lane: lane_of(is_source),
    })
}

/// The first `limit` work items not keyed yet, in order: each one's URL,
/// and how it waits once keyed, its key still empty.
pub(crate) fn unkeyed(
    connection: &Connection,
    limit: usize,
) -> rusqlite::Result<Vec<(String, Waiting)>> {
    connection
        .prepare_cached(
            "SELECT url, id, priority, position, forefront IS NOT NULL, label = '' FROM work_items
             WHERE domain_key IS NULL ORDER BY position LIMIT ?1",
        )?
        .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], unkeyed_from_row)?
        .collect()
}

/// Work items' domain keys, each with its item's ID, as the delivery loop
/// keyed them: a Run-state batch's rows (ADR 0142).
pub(crate) struct DomainKeys(pub(crate) Vec<(String, String)>);

impl BatchRows for DomainKeys {
    fn write(self, writer: &BatchWriter<'_>) -> rusqlite::Result<()> {
        let mut update = writer.statement("UPDATE work_items SET domain_key = ?2 WHERE id = ?1")?;
        for (id, key) in &self.0 {
            update.write((id, key))?;
        }
        Ok(())
    }
}

/// The pending work items of `key`, or of every key when `None`, at most
/// `bound` of each key, in the order its per-domain queue admits them
/// (`forefront` ones latest first, then highest priority first, then in
/// order): what fills that queue.
pub(crate) fn waiting(
    connection: &Connection,
    key: Option<&str>,
    bound: usize,
) -> rusqlite::Result<Vec<Waiting>> {
    let bound = i64::try_from(bound).unwrap_or(i64::MAX);
    match key {
        Some(key) => connection
            .prepare_cached(
                "SELECT id, domain_key, priority, position, forefront IS NOT NULL, label = '' FROM work_items
                 WHERE status = 'pending' AND domain_key = ?1
                 ORDER BY forefront DESC, priority DESC, position LIMIT ?2",
            )?
            .query_map((key, bound), waiting_from_row)?
            .collect(),
        None => connection
            .prepare_cached(
                "SELECT id, domain_key, priority, position, forefront IS NOT NULL, label = '' FROM (
                     SELECT id, domain_key, priority, position, forefront, label, row_number() OVER (
                         PARTITION BY domain_key ORDER BY forefront DESC, priority DESC, position
                     ) AS rank
                     FROM work_items WHERE status = 'pending' AND domain_key IS NOT NULL
                 ) WHERE rank <= ?1 ORDER BY position",
            )?
            .query_map([bound], waiting_from_row)?
            .collect(),
    }
}

/// Shared 16-column pending-item projection for [`leasable`] and
/// [`leasable_added`].
const LEASABLE_SQL: &str =
    "SELECT id, url, label, attempts + 1, lease_epoch + 1, domain_key, priority, position,
         forefront IS NOT NULL, method, body, attempts + 1 - retried_from, headers, initial_interval_ms, secret_headers, depth
     FROM work_items WHERE id = ?1 AND status = 'pending'";

/// Leases each pending work item of `ids`, in that order: each one's
/// attempts and lease epoch go up by one.
pub(crate) fn lease(connection: &Connection, ids: &[String]) -> rusqlite::Result<Vec<Leased>> {
    let mut statement = connection.prepare_cached("UPDATE work_items SET status = 'leased', attempts = attempts + 1, lease_epoch = lease_epoch + 1
         WHERE id = ?1 AND status = 'pending'
         RETURNING id, url, label, attempts, lease_epoch, domain_key, priority, position,
             forefront IS NOT NULL, method, body, attempts - retried_from, headers, initial_interval_ms, secret_headers, depth")?;
    leased_rows(connection, &mut statement, ids, None)
}

/// Each pending work item of `ids`, in that order, as its next lease takes
/// it: its attempts and lease epoch one up, which [`claim`] then writes.
/// It changes nothing, so it reads on one of the run file's readers.
///
/// Cold SQLite reads hydrate `Leased::url` via [`ParsedUrl::parse_counted`]
/// on `work` so SQLite-lease fallback parses are counted in `F1.url_parses`
/// and downstream stages reuse the parsed URL without re-parsing (#5017).
pub(crate) fn leasable(
    connection: &Connection,
    ids: &[String],
    work: &CountedWork,
) -> rusqlite::Result<Vec<Leased>> {
    let mut statement = connection.prepare_cached(LEASABLE_SQL)?;
    leased_rows(connection, &mut statement, ids, Some(work))
}

/// Each of `added`, the work items a write just added, keyed, in order, as
/// its first lease takes it, read in that write's transaction.
pub(crate) fn leasable_added(
    connection: &Connection,
    added: &[KeyedAdd],
) -> rusqlite::Result<Vec<Leased>> {
    let mut statement = connection.prepare_cached(LEASABLE_SQL)?;
    let mut rows = Vec::with_capacity(added.len());
    for keyed in added {
        if let Some(mut row) = statement
            .query_row([&keyed.waiting.id], |row| {
                parse_leased_row_with(row, Some(keyed.url.clone()), None)
            })
            .optional()?
        {
            enrich_leased(connection, &mut row)?;
            // Each waits as it was keyed, which the row holds once its batch does.
            row.waiting = keyed.waiting.clone();
            rows.push(row);
        }
    }
    Ok(rows)
}

/// Reads a non-negative `INTEGER` column as `u64`, saturating negative values to `0`.
fn parse_u64(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    Ok(u64::try_from(row.get::<_, i64>(column)?).unwrap_or(0))
}

/// Reads a nullable non-negative `INTEGER` column as `Option<u64>`.
fn parse_opt_u64(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Option<u64>> {
    Ok(row
        .get::<_, Option<i64>>(column)?
        .map(|value| u64::try_from(value).unwrap_or(0)))
}

/// Decodes a JSON `TEXT` column into `T`, reporting decode errors as SQL conversion failures.
fn decode_sql_json<T: serde::de::DeserializeOwned>(
    column: usize,
    json: &str,
) -> rusqlite::Result<T> {
    serde_json::from_str(json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// Decodes a nullable JSON `TEXT` column into `T`, defaulting when `NULL`.
fn decode_optional_sql_json<T: serde::de::DeserializeOwned + Default>(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<T> {
    row.get::<_, Option<String>>(column)?
        .map(|json| decode_sql_json(column, &json))
        .transpose()
        .map(Option::unwrap_or_default)
}

/// Parses an HTTP method column, reporting invalid methods as SQL conversion failures.
fn parse_http_method(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<HttpMethod> {
    HttpMethod::parse(&row.get::<_, String>(column)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// Parses a persisted `revisits` row for `leased`.
fn parse_revisit_row(
    row: &rusqlite::Row<'_>,
    leased: &Leased,
) -> rusqlite::Result<goodfetch_frontier::revisit::RevisitRow> {
    Ok(goodfetch_frontier::revisit::RevisitRow {
        work_item: leased.crawl_request.id.clone(),
        identity: leased.crawl_request.url.clone(),
        domain_key: leased.waiting.key.clone(),
        next_visit_at: None,
        interval_ms: parse_opt_u64(row, 0)?,
        last_fetched_at: parse_opt_u64(row, 1)?,
        last_changed_at: parse_opt_u64(row, 2)?,
        signature: row.get(3)?,
        etag: row.get(4)?,
        last_modified: row.get(5)?,
        visits: parse_u64(row, 6)?,
        changes: parse_u64(row, 7)?,
        consecutive_gone: u32::try_from(row.get::<_, i64>(8)?).unwrap_or(0),
        last_tier: row.get(9)?,
        at_min_floor: row.get::<_, i64>(10)? != 0,
        floor_at_ms: parse_opt_u64(row, 11)?,
    })
}

/// Loads the prior outcome bucket and `revisits` schedule row onto `leased`.
fn load_revisit_state(
    connection: &Connection,
    prev_stmt: &mut rusqlite::CachedStatement<'_>,
    leased: &mut Leased,
) -> rusqlite::Result<()> {
    leased.is_revisit = true;
    leased.revisit_previous_outcome =
        latest_outcome(connection, &leased.crawl_request.id)?.map(|o| counted_as(&o.ending));
    if let Some(prev_row) = prev_stmt
        .query_row([&leased.crawl_request.id], |r| parse_revisit_row(r, leased))
        .optional()?
    {
        leased.revisit_previous = goodfetch_frontier::revisit::PreviousState {
            interval_ms: prev_row.interval_ms,
            visits: prev_row.visits,
            changes: prev_row.changes,
        };
        leased.revisit_row = Some(prev_row);
    }
    Ok(())
}

/// Each revisit work item of `ids` whose status is ended (`succeeded`,
/// `failed`, `unchanged`), in that order, as its next revisit lease takes it:
/// attempts and lease epoch one up, `tries = 1`, `is_revisit = true`, with its
/// prior revisit schedule state loaded in the same query.
/// Reads on one of the run file's readers without mutating anything.
pub(crate) fn leasable_revisits(
    connection: &Connection,
    ids: &[String],
    work: &CountedWork,
) -> rusqlite::Result<Vec<Leased>> {
    let mut statement = connection.prepare_cached(
        "SELECT w.id, w.url, w.label, w.attempts + 1, w.lease_epoch + 1, w.domain_key,
                w.priority, w.position, w.forefront IS NOT NULL, w.method, w.body, 1, w.headers,
                w.initial_interval_ms, w.secret_headers, w.depth
         FROM work_items w
         WHERE w.id = ?1 AND w.status IN ('succeeded', 'failed', 'unchanged')",
    )?;
    let mut prev_stmt = connection.prepare_cached(
        "SELECT interval_ms, last_fetched_at, last_changed_at, signature, etag, last_modified,
                visits, changes, consecutive_gone, last_tier, at_min_floor, floor_at_ms
         FROM revisits WHERE work_item = ?1",
    )?;
    let mut rows = leased_rows(connection, &mut statement, ids, Some(work))?;
    for row in &mut rows {
        load_revisit_state(connection, &mut prev_stmt, row)?;
    }
    Ok(rows)
}

/// One work item being claimed in [`claim`]: either a normal pending work
/// item or a due Continuous crawl revisit re-admitted and claimed in the same
/// transaction (ADR 0139, ADR 0140).
#[derive(Clone, Debug)]
pub(crate) struct Claiming {
    pub(crate) key: AttemptKey<String>,
    pub(crate) revisit: bool,
}

/// Claims a normal pending work item at `lease_epoch`, returning whether it was claimed.
fn claim_pending(
    stmt: &mut rusqlite::CachedStatement<'_>,
    id: &str,
    lease_epoch: u64,
) -> rusqlite::Result<bool> {
    Ok(stmt.execute((id, integer(lease_epoch)))? > 0)
}

/// Claims an ended work item for a Continuous crawl revisit and uncounts its prior outcome.
fn claim_revisit(connection: &Connection, id: &str, lease_epoch: u64) -> rusqlite::Result<bool> {
    let mut revisit_stmt = connection.prepare_cached(
        "UPDATE work_items
         SET status = 'leased', error_code = NULL, retried_from = attempts,
             attempts = attempts + 1, lease_epoch = lease_epoch + 1
         WHERE id = ?1 AND status IN ('succeeded', 'failed', 'unchanged')
           AND lease_epoch + 1 = ?2",
    )?;
    if revisit_stmt.execute((id, integer(lease_epoch)))? == 0 {
        return Ok(false);
    }
    if let Some(outcome) = latest_outcome(connection, id)? {
        count(connection, &outcome.ending, -1)?;
    }
    Ok(true)
}

/// Leases the work item of each attempt of `claims` that is still pending (or
/// ended and due for revisit when `revisit` is set) as it was when its row was
/// read: its lease epoch one below the attempt's. Answers the IDs it did not
/// lease, whose attempts then end with their lease lost.
pub(crate) fn claim(connection: &Connection, claims: &[Claiming]) -> rusqlite::Result<Vec<String>> {
    let mut pending_stmt = connection.prepare_cached(
        "UPDATE work_items SET status = 'leased', attempts = attempts + 1, lease_epoch = lease_epoch + 1
         WHERE id = ?1 AND status = 'pending' AND lease_epoch + 1 = ?2",
    )?;
    let mut unclaimed = Vec::new();
    for Claiming {
        key: AttemptKey {
            work_item: id,
            lease_epoch,
        },
        revisit,
    } in claims
    {
        let claimed = if *revisit {
            claim_revisit(connection, id, *lease_epoch)?
        } else {
            claim_pending(&mut pending_stmt, id, *lease_epoch)?
        };
        if !claimed {
            unclaimed.push(id.clone());
        }
    }
    Ok(unclaimed)
}

/// Parses a leased work-item row from the standard 16-column projection,
/// reusing `known_url` when it matches the stored URL, or falling back to a
/// counted parse on `work` when a SQLite-lease caller needs `Leased::url`
/// (#5017).
fn parse_leased_row_with(
    row: &rusqlite::Row<'_>,
    known_url: Option<ParsedUrl>,
    work: Option<&CountedWork>,
) -> rusqlite::Result<Leased> {
    let url_str: String = row.get(1)?;
    let url = known_url
        .filter(|parsed| parsed.as_str() == url_str)
        .or_else(|| work.and_then(|work| ParsedUrl::parse_counted(work, &url_str).ok()));
    Ok(Leased {
        crawl_request: CrawlRequest {
            id: row.get(0)?,
            url: url_str,
            label: row.get(2)?,
            payload: None,
            depth: row.get(15)?,
            method: parse_http_method(row, 9)?,
            headers: decode_optional_sql_json(row, 12)?,
            body: row.get::<_, Option<Vec<u8>>>(10)?.map(HttpBody::new),
        },
        url,
        attempt: row.get(3)?,
        tries: row.get(11)?,
        lease_epoch: parse_u64(row, 4)?,
        waiting: Waiting {
            id: row.get(0)?,
            key: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            priority: row.get(6)?,
            order: row.get(7)?,
            forefront: row.get(8)?,
            lane: LANE_FIRST_VISIT,
        },
        source: None,
        trap_link_suspected: false,
        is_revisit: false,
        revisit_previous: goodfetch_frontier::revisit::PreviousState::default(),
        revisit_row: None,
        revisit_previous_outcome: None,
        initial_interval_ms: row
            .get::<_, Option<i64>>(13)?
            .and_then(|v| u64::try_from(v).ok()),
        secret_headers: decode_optional_sql_json(row, 14)?,
    })
}

/// Populates a leased row's Payload, source kind, scheduler lane, and trap-link mark.
fn enrich_leased(connection: &Connection, leased: &mut Leased) -> rusqlite::Result<()> {
    leased.crawl_request.payload = payload::of_request(connection, &leased.crawl_request.id)?;
    leased.source = if sitemap::is_fetch(connection, &leased.crawl_request.id)? {
        Some(SourceKind::Sitemap)
    } else if syndication::is_fetch(connection, &leased.crawl_request.id)? {
        Some(SourceKind::Syndication)
    } else {
        None
    };
    if leased.is_source() {
        leased.waiting.lane = LANE_SOURCE;
    }
    leased.trap_link_suspected = trap_links::suspected(connection, &leased.crawl_request.id)?
        == Some(trap_links::Mark::Hidden);
    Ok(())
}

/// Each row `statement` answers for each of `ids`, in that order, as a
/// lease of it: its ID, URL, Label, attempts, lease epoch, domain key,
/// priority, position, whether it goes to the forefront, method, body and
/// tries since its latest admission.
fn leased_rows(
    connection: &Connection,
    statement: &mut rusqlite::CachedStatement<'_>,
    ids: &[String],
    work: Option<&CountedWork>,
) -> rusqlite::Result<Vec<Leased>> {
    let mut leased = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(mut row) = statement
            .query_row([id], |row| parse_leased_row_with(row, None, work))
            .optional()?
        {
            enrich_leased(connection, &mut row)?;
            leased.push(row);
        }
    }
    Ok(leased)
}

/// Whether `attempt` still holds its work item's lease.
fn still_leased(connection: &Connection, attempt: AttemptKey<&str>) -> rusqlite::Result<bool> {
    let AttemptKey {
        work_item: id,
        lease_epoch,
    } = attempt;
    Ok(connection
        .prepare_cached(STILL_LEASED)
        .and_then(|mut cached| cached.query_row((id, integer(lease_epoch)), |_| Ok(())))
        .optional()?
        .is_some())
}

/// How an attempt's run fetched its document, as its Records' Provenance
/// names it: nothing until a run fetched one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Fetched {
    /// The tier, and how it was chosen.
    pub(crate) tier: Option<TierProvenance>,
    /// The encoding its document was read in, and where it came from.
    pub(crate) encoding: Option<EncodingProvenance>,
    /// The invalid-certificate exception its document's host was reached
    /// through (ADR 0042).
    pub(crate) certificate_exception: Option<CertificateExceptionMark>,
    /// The Response recording or Response cache that answered in place of
    /// the network (ADRs 0046 and 0105, issue 802).
    pub(crate) origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    /// `ignored` when its request's URL is one its origin's robots.txt
    /// disallows, fetched while `site_preferences.respect_robots_txt` was
    /// off (ADR 0086).
    pub(crate) robots_txt: Option<RobotsTxtMark>,
    /// Final URL after redirects/navigation for yield deduplication (spec #4752).
    pub(crate) final_url: Option<String>,
}

/// What a code-free crawl's attempt read of its page's fields, as its
/// Record's Provenance names it (ADR 0123): each Value transform that gave
/// a field, and each field the page did not give; nothing for a crawl
/// whose program handles its requests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FieldsRead {
    pub(crate) value_transforms: Vec<TransformProvenance>,
    pub(crate) unread: Vec<UnreadField>,
}

impl FieldsRead {
    /// Returns the subset of field-level evidence whose JSON Pointer addresses
    /// one of the top-level field names in `declared`, preserving order
    /// (ADR 0123, #4898).
    #[must_use]
    pub(crate) fn scoped_to(&self, declared: &[String]) -> Self {
        Self {
            value_transforms: self
                .value_transforms
                .iter()
                .filter(|entry| pointer_matches_any_field(&entry.field, declared))
                .cloned()
                .collect(),
            unread: self
                .unread
                .iter()
                .filter(|entry| pointer_matches_any_field(&entry.field, declared))
                .cloned()
                .collect(),
        }
    }
}

/// What an attempt commits: its Records, how its run fetched its
/// document, per-Record scoped field evidence (1:1 with `records.records()`),
/// the masks that hold the values its Run resolved, and when it ended.
#[derive(Debug)]
pub(crate) struct Committed<'a> {
    pub(crate) records: &'a mut Checked,
    pub(crate) fetched: &'a Fetched,
    pub(crate) record_fields: &'a [Option<FieldsRead>],
    pub(crate) masks: &'a Masks,
    pub(crate) ended_at: SystemTime,
    /// Each request the attempt staged that the commit did not add.
    pub(crate) not_added: &'a [NotAddedAtCommit],
    /// Where its Records' work is counted (F4, ADR 0140).
    pub(crate) work: &'a CountedWork,
    /// Whether the crawl keeps Records, its `dataset.records`: off, the
    /// commit writes none and reads nothing for one (ADR 0138).
    pub(crate) keeps_records: bool,
    /// Whether the Records it keeps enter the full-text index, its
    /// `dataset.search.index` (ADR 0138).
    pub(crate) indexes_records: bool,
    /// The Clean-up rules its Run holds to, which its Records' Provenance
    /// names.
    pub(crate) clean_up_rules: &'a CleanUpRules,
    /// Optional fixed-for-run useful-document yield policy; `None` when disabled.
    pub(crate) yield_policy: Option<&'a crate::yield_check::YieldPolicy>,
}

/// Cached state of a Run's Clean-up rules digest: unread until the first
/// commit that keeps Records or the first Safe-point switch.
#[derive(Clone, Debug, Default)]
enum CachedDigest {
    #[default]
    Unread,
    Read(Option<String>),
}

/// The digest of the Clean-up rules a Run holds to, which the Provenance of
/// each of its Records names. A crawl reads it from its run file once, in
/// its first commit that keeps Records, and for no Record after (ADR 0140's
/// F4); a Continuous crawl under `clean_up.follow_latest` updates it in
/// memory at each Safe point where the Run adopts a new version (ADR 0139).
/// A clone shares what was read.
#[derive(Clone, Debug, Default)]
pub(crate) struct CleanUpRules(Arc<crate::sync::Mutex<CachedDigest>>);

impl CleanUpRules {
    /// The digest, read from the run file `connection` holds unless a
    /// commit read it before or a Safe-point switch updated it.
    fn digest(&self, connection: &Connection) -> rusqlite::Result<Option<String>> {
        if let CachedDigest::Read(read) = &*self.0.lock() {
            return Ok(read.clone());
        }
        let digest = run_row::clean_up_digest(connection)?;
        let mut guard = self.0.lock();
        match &*guard {
            CachedDigest::Read(read) => Ok(read.clone()),
            CachedDigest::Unread => {
                *guard = CachedDigest::Read(digest.clone());
                Ok(digest)
            }
        }
    }

    /// Updates the cached digest after a Safe-point Clean-up rules switch
    /// (ADR 0139), so subsequent Records carry the new version in Provenance.
    pub(crate) fn set(&self, digest: Option<String>) {
        *self.0.lock() = CachedDigest::Read(digest);
    }
}

/// Marks work item `id` ended with `status` and clears its `error_code`.
fn mark_work_item_ended(connection: &Connection, status: &str, id: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached(ENDED)
        .and_then(|mut cached| cached.execute((status, id)))?;
    Ok(())
}

/// Explains why a succeeded attempt committed no Record, if it committed none.
fn nothing_committed_reason(
    keeps_records: bool,
    counted: &[DatasetRecords],
) -> Option<NothingCommitted> {
    if !keeps_records {
        Some(NothingCommitted::RecordsOff)
    } else if counted.is_empty() {
        Some(NothingCommitted::NonePushed)
    } else if counted.iter().all(|dataset| dataset.committed == 0) {
        Some(NothingCommitted::NoneKept)
    } else {
        None
    }
}

/// Commits an attempt's Records, once, each numbered in its Dataset and
/// naming its Provenance: its request, how its document was fetched and
/// the Clean-up rules the Run holds to; marks its work item succeeded and
/// writes its outcome, ended at `ended_at`, when its lease is the one the
/// run file holds. Answers `Some(bytes)` with the accepted Record row bytes
/// written when the lease still held, or `None` when the lease was lost. Its
/// ending counts in `changed`.
pub(crate) fn commit_counting(
    connection: &Connection,
    id: &str,
    lease_epoch: u64,
    mut committed: Committed<'_>,
    changed: &mut Changed,
) -> rusqlite::Result<Option<u64>> {
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(None);
    }
    let (counted, record_bytes) = if committed.keeps_records {
        commit_records(connection, id, &mut committed)?
    } else {
        (Vec::new(), 0)
    };
    mark_work_item_ended(connection, SUCCEEDED, id)?;
    if let Some(policy) = committed.yield_policy {
        let label = if matches!(
            policy.eligibility,
            crate::yield_check::YieldEligibility::Labels(_)
        ) {
            label_of(connection, id)?.unwrap_or_default()
        } else {
            String::new()
        };
        if policy.qualifies(&label, &counted, committed.records) {
            let (fallback_url, domain_key) = url_and_domain_of(connection, id)?;
            let final_url = committed
                .fetched
                .final_url
                .as_deref()
                .or(fallback_url.as_deref());
            if let Some(url) = final_url {
                crate::yield_check::record_useful_document(
                    connection,
                    policy,
                    domain_key.as_deref().unwrap_or(""),
                    url,
                    committed.ended_at,
                )?;
            }
        }
    }
    let nothing_committed = nothing_committed_reason(committed.keeps_records, &counted);
    write_outcome(
        &mut EndWrite {
            connection,
            ended_at: committed.ended_at,
            changed,
        },
        id,
        Ending::Succeeded {
            records: counted,
            nothing_committed,
            not_added: committed.not_added.to_vec(),
        },
    )?;
    Ok(Some(record_bytes))
}

/// Merges per-Dataset commit/drop/rejection counts from `incoming` into
/// `target`, preserving first-seen Dataset order.
fn merge_dataset_records(target: &mut Vec<DatasetRecords>, incoming: Vec<DatasetRecords>) {
    for part in incoming {
        match target
            .iter_mut()
            .find(|existing| existing.dataset == part.dataset)
        {
            Some(existing) => {
                existing.committed += part.committed;
                existing.dropped += part.dropped;
                existing.rejected += part.rejected;
                for (reason, count) in part.dropped_by_reason {
                    *existing.dropped_by_reason.entry(reason).or_insert(0) += count;
                }
            }
            None => target.push(part),
        }
    }
}

/// Builds a [`RecordProvenance`] from shared request facts and optional
/// per-Record scoped field evidence.
fn build_provenance(
    id: &str,
    fetched: &Fetched,
    clean_up_rules: Option<String>,
    fields: Option<&FieldsRead>,
) -> RecordProvenance {
    RecordProvenance {
        request_id: id.to_owned(),
        tier: fetched.tier.clone(),
        encoding: fetched.encoding.clone(),
        origin: fetched.origin.clone(),
        clean_up_rules,
        wall: None,
        payment: None,
        certificate_exception: fetched.certificate_exception.clone(),
        robots_txt: fetched.robots_txt,
        value_transforms: fields
            .map(|read| read.value_transforms.clone())
            .unwrap_or_default(),
        unread_fields: fields.map(|read| read.unread.clone()).unwrap_or_default(),
    }
}

/// Commits the attempt `id`'s Records, each numbered in its Dataset and
/// naming its Provenance: its request, how its document was fetched, the
/// Clean-up rules the Run holds to, and only the field evidence of its own
/// extract, under the Run's masks, counted in `work` and indexed for search
/// when `indexes_records`; answers what each Dataset counted and the accepted
/// Record row bytes written.
fn commit_records(
    connection: &Connection,
    id: &str,
    committed: &mut Committed<'_>,
) -> rusqlite::Result<(Vec<DatasetRecords>, u64)> {
    let url = url_of(connection, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let clean_up_rules = committed.clean_up_rules.digest(connection)?;
    let record_count = committed.records.records().len();
    let has_scoped = committed.record_fields.iter().any(Option::is_some);
    if record_count <= 1 || !has_scoped {
        let fields = committed.record_fields.first().and_then(Option::as_ref);
        let provenance = build_provenance(id, committed.fetched, clean_up_rules, fields);
        let committing = Committing {
            request_id: id,
            url: &url,
            at: &committed.ended_at,
            provenance: &provenance,
            masks: committed.masks,
            work: committed.work,
            index: committed.indexes_records,
        };
        return committing.commit_counting(connection, committed.records);
    }

    let staged = committed.records.take_staged();
    let total = staged.len();
    let mut restored = StagedRecords::with_capacity(total);
    let mut counted = Vec::new();
    let mut total_bytes = 0_u64;
    let mut one_checked = Checked::default();
    let mut fields_iter = committed.record_fields.iter();
    for (idx, staged_record) in staged.into_iter().enumerate() {
        let fields = fields_iter.next().and_then(Option::as_ref);
        let provenance = build_provenance(id, committed.fetched, clean_up_rules.clone(), fields);
        let committing = Committing {
            request_id: id,
            url: &url,
            at: &committed.ended_at,
            provenance: &provenance,
            masks: committed.masks,
            work: committed.work,
            index: committed.indexes_records,
        };
        let mut single = StagedRecords::with_capacity(1);
        single.push(staged_record);
        if idx + 1 < total {
            one_checked.restore_staged(single);
            let (part_counted, part_bytes) =
                committing.commit_counting(connection, &one_checked)?;
            merge_dataset_records(&mut counted, part_counted);
            total_bytes = total_bytes.saturating_add(part_bytes);
            for back in one_checked.take_staged() {
                restored.push(back);
            }
        } else {
            committed.records.restore_staged(single);
            let (part_counted, part_bytes) =
                committing.commit_counting(connection, committed.records)?;
            merge_dataset_records(&mut counted, part_counted);
            total_bytes = total_bytes.saturating_add(part_bytes);
            for back in committed.records.take_staged() {
                restored.push(back);
            }
        }
    }
    committed.records.restore_staged(restored);
    Ok((counted, total_bytes))
}

/// Updates a work item's `status` and optional `error_code`.
fn update_work_item_status(
    connection: &Connection,
    id: &str,
    status: &str,
    error_code: Option<&str>,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached("UPDATE work_items SET status = ?1, error_code = ?2 WHERE id = ?3")
        .and_then(|mut cached| cached.execute((status, error_code, id)))?;
    Ok(())
}

/// Returns one leased work item to `pending` without counting its attempt.
fn release_single_lease(connection: &Connection, id: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached("UPDATE work_items SET status = ?1, attempts = attempts - 1 WHERE id = ?2")
        .and_then(|mut cached| cached.execute((PENDING, id)))?;
    Ok(())
}

/// Ends an attempt that committed nothing as `unsuccessful` says, ended at
/// `ended_at`, when its lease is the one the run file holds; answers
/// whether it did. Its ending counts in `changed`; a retry leaves it
/// pending and counts nothing, and a release leaves it pending as it was
/// before its lease, as [`release_leases`] does.
pub(crate) fn end(
    connection: &Connection,
    id: &str,
    lease_epoch: u64,
    unsuccessful: Unsuccessful,
    ended_at: SystemTime,
    changed: &mut Changed,
) -> rusqlite::Result<bool> {
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(false);
    }
    let ending = match unsuccessful {
        Unsuccessful::Retried(failure) => {
            update_work_item_status(connection, id, PENDING, Some(&failure.code))?;
            keep_error(connection, id, &failure)?;
            return Ok(true);
        }
        Unsuccessful::RateLimitRetry(failure) => {
            return end_rate_limit_retry_checked(connection, id, &failure, ended_at, changed)
                .map(|_| true);
        }
        Unsuccessful::Failed(failure) => {
            update_work_item_status(connection, id, FAILED, Some(&failure.code))?;
            Ending::Failed {
                error: keep_error(connection, id, &failure)?,
            }
        }
        Unsuccessful::Skipped { reason, message } => {
            update_work_item_status(connection, id, SKIPPED, None)?;
            Ending::Skipped { reason, message }
        }
        Unsuccessful::Blocked(cause) => {
            update_work_item_status(connection, id, BLOCKED, None)?;
            Ending::Blocked { cause }
        }
        Unsuccessful::Unchanged => {
            update_work_item_status(connection, id, UNCHANGED, None)?;
            Ending::Unchanged
        }
        Unsuccessful::Gone => {
            update_work_item_status(connection, id, GONE, None)?;
            Ending::Gone
        }
        Unsuccessful::Released => {
            release_single_lease(connection, id)?;
            return Ok(true);
        }
    };
    write_outcome(
        &mut EndWrite {
            connection,
            ended_at,
            changed,
        },
        id,
        ending,
    )?;
    Ok(true)
}

/// Checks whether `effect_journal` holds any declared or uncertain Effect for
/// `work_item`.
fn has_declared_or_uncertain_effect(connection: &Connection, id: &str) -> rusqlite::Result<bool> {
    let mut statement =
        connection.prepare_cached("SELECT 1 FROM effect_journal WHERE namespace = ?1 LIMIT 1")?;
    Ok(statement.query_row([id], |_| Ok(())).optional()?.is_some())
}

/// Records one-time consumption of `crawl.retry.rate_limit` in the existing
/// attempt batch when not yet consumed for the current `retried_from` and no
/// declared/uncertain Effect exists; otherwise ends terminally as
/// `Blocked(RateLimit)`. Returns `Ok(true)` when staged as a retry and
/// `Ok(false)` when ended terminally as `Blocked(RateLimit)`.
fn end_rate_limit_retry_checked(
    connection: &Connection,
    id: &str,
    failure: &Failure,
    ended_at: SystemTime,
    changed: &mut Changed,
) -> rusqlite::Result<bool> {
    let has_effect = has_declared_or_uncertain_effect(connection, id)?;
    let (attempts, retried_from, consumed_from): (i64, i64, Option<i64>) = connection
        .prepare_cached(
            "SELECT w.attempts, w.retried_from, r.retried_from
             FROM work_items w
             LEFT JOIN rate_limit_retries r ON r.work_item = w.id
             WHERE w.id = ?1",
        )?
        .query_row([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    if has_effect || consumed_from == Some(retried_from) {
        update_work_item_status(connection, id, BLOCKED, None)?;
        write_outcome(
            &mut EndWrite {
                connection,
                ended_at,
                changed,
            },
            id,
            Ending::Blocked {
                cause: BlockCause::RateLimit,
            },
        )?;
        return Ok(false);
    }
    let recovery_attempt = attempts.saturating_add(1);
    connection
        .prepare_cached(
            "INSERT OR REPLACE INTO rate_limit_retries (work_item, retried_from, recovery_attempt)
             VALUES (?1, ?2, ?3)",
        )?
        .execute((id, retried_from, recovery_attempt))?;
    update_work_item_status(connection, id, PENDING, Some(&failure.code))?;
    keep_error(connection, id, failure)?;
    Ok(true)
}

/// Ends a leased attempt under `Unsuccessful::RateLimitRetry`, answering
/// `None` when the lease was lost, `Some(true)` when the one-time recovery was
/// staged in `rate_limit_retries`, or `Some(false)` when it fell back to a
/// terminal `Blocked(RateLimit)` outcome.
pub(crate) fn end_rate_limit_retry(
    connection: &Connection,
    id: &str,
    lease_epoch: u64,
    failure: &Failure,
    ended_at: SystemTime,
    changed: &mut Changed,
) -> rusqlite::Result<Option<bool>> {
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(None);
    }
    end_rate_limit_retry_checked(connection, id, failure, ended_at, changed).map(Some)
}

/// Finalizes a staged `crawl.retry.rate_limit` retry back to terminal
/// `Blocked(RateLimit)` when timely durable batch proof did not arrive before
/// dispatch (ADR 0118; #4851).
pub(crate) fn finalize_unproved_rate_limit_block(
    connection: &Connection,
    id: &str,
    ended_at: SystemTime,
    changed: &mut Changed,
) -> rusqlite::Result<bool> {
    let pending: Option<()> = connection
        .prepare_cached("SELECT 1 FROM work_items WHERE id = ?1 AND status = ?2")?
        .query_row((id, PENDING), |_| Ok(()))
        .optional()?;
    if pending.is_none() {
        return Ok(false);
    }
    connection
        .prepare_cached("DELETE FROM rate_limit_retries WHERE work_item = ?1")?
        .execute([id])?;
    update_work_item_status(connection, id, BLOCKED, None)?;
    write_outcome(
        &mut EndWrite {
            connection,
            ended_at,
            changed,
        },
        id,
        Ending::Blocked {
            cause: BlockCause::RateLimit,
        },
    )?;
    Ok(true)
}

/// State of one work item in an equivalence class merged by a learned Frontier rule.
struct MergedMember {
    id: String,
    position: i64,
    status: String,
    url: String,
    domain_key: Option<String>,
    merged: bool,
}

/// Loads one candidate member for [`end_merged`], including whether its latest
/// outcome was already a duplicate skip.
fn load_merged_member(connection: &Connection, id: &str) -> rusqlite::Result<Option<MergedMember>> {
    connection
        .prepare_cached(
            "SELECT position, status, url, domain_key, coalesce((
                 SELECT kind = ?2 AND json_extract(outcome, '$.reason') = 'duplicate'
                 FROM outcomes WHERE work_item = ?1 ORDER BY position DESC LIMIT 1), 0)
             FROM work_items WHERE id = ?1",
        )
        .and_then(|mut cached| {
            cached.query_row((id, SKIPPED), |row| {
                Ok(MergedMember {
                    id: id.to_owned(),
                    position: row.get(0)?,
                    status: row.get(1)?,
                    url: row.get(2)?,
                    domain_key: row.get(3)?,
                    merged: row.get(4)?,
                })
            })
        })
        .optional()
}

/// Ends the pending work items a rule the Frontier learned later merged
/// (ADR 0093), as `write` says: given the crawl requests it showed to be
/// one page, each still pending ends `skipped` with `duplicate`, its
/// handler never run, unless none of them was leased or ended otherwise
/// than so, when the first pending one stays; one ended so and given back
/// since ([`give_back`]) counts by its latest outcome. Answers each one it
/// ended, with its URL and the domain key it waits under, if keyed.
pub(crate) fn end_merged(
    write: &mut EndWrite<'_>,
    ids: &BTreeSet<String>,
) -> rusqlite::Result<Vec<(String, String, Option<String>)>> {
    let connection = write.connection;
    let mut members = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(member) = load_merged_member(connection, id)? {
            members.push(member);
        }
    }
    members.sort_by_key(|member| member.position);
    let kept = members
        .iter()
        .any(|member| member.status != PENDING && !member.merged);
    let mut pending = members
        .into_iter()
        .filter(|member| member.status == PENDING);
    if !kept {
        pending.next();
    }
    let mut ended = Vec::new();
    for member in pending {
        mark_work_item_ended(connection, SKIPPED, &member.id)?;
        write_outcome(
            write,
            &member.id,
            Ending::Skipped {
                reason: SkipReason::Duplicate,
                message: None,
            },
        )?;
        ended.push((member.id, member.url, member.domain_key));
    }
    Ok(ended)
}

/// Keeps the error of the work item `id`'s current attempt for its next
/// outcome.
fn keep_error(
    connection: &Connection,
    id: &str,
    failure: &Failure,
) -> rusqlite::Result<AttemptError> {
    let attempt: u32 = connection
        .prepare_cached("SELECT attempts FROM work_items WHERE id = ?1")
        .and_then(|mut cached| cached.query_row([id], |row| row.get(0)))?;
    connection
        .prepare_cached(
            "INSERT INTO attempt_errors (work_item, attempt, code, message, details)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .and_then(|mut cached| {
            cached.execute((
                id,
                attempt,
                &failure.code,
                &failure.message,
                (!failure.details.is_empty())
                    .then(|| Value::Object(failure.details.clone()).to_string()),
            ))
        })?;
    Ok(AttemptError {
        attempt,
        code: failure.code.clone(),
        message: failure.message.clone(),
        details: failure.details.clone(),
    })
}

/// Loads the `(url, label, depth, attempts)` fields of `id` for its outcome row.
fn load_outcome_request(
    connection: &Connection,
    id: &str,
) -> rusqlite::Result<(String, String, u32, u32)> {
    connection
        .prepare_cached("SELECT url, label, depth, attempts FROM work_items WHERE id = ?1")
        .and_then(|mut cached| {
            cached.query_row([id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
        })
}

/// Loads the failed attempt errors of `id` recorded since its previous outcome.
fn load_attempt_errors(connection: &Connection, id: &str) -> rusqlite::Result<Vec<AttemptError>> {
    connection
        .prepare_cached(
            "SELECT attempt, code, message, details FROM attempt_errors
             WHERE work_item = ?1
               AND attempt > (SELECT coalesce(max(attempts), 0) FROM outcomes WHERE work_item = ?1)
             ORDER BY attempt",
        )?
        .query_map([id], |row| {
            Ok(AttemptError {
                attempt: row.get(0)?,
                code: row.get(1)?,
                message: row.get(2)?,
                details: row
                    .get::<_, Option<String>>(3)?
                    .and_then(|details| serde_json::from_str(&details).ok())
                    .unwrap_or_default(),
            })
        })?
        .collect()
}

/// Computes the next commit-order position for the `outcomes` table.
fn next_outcome_position(connection: &Connection) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("SELECT coalesce(max(position), 0) + 1 FROM outcomes")
        .and_then(|mut cached| cached.query_row([], |row| parse_u64(row, 0)))
}

/// Writes the outcome of the work item `id`, next in commit order, as
/// `write` says, with the errors of its attempts since its previous
/// outcome. Attempts count on across a re-admission, so the attempts of
/// each outcome are the work item's attempts so far.
fn write_outcome(write: &mut EndWrite<'_>, id: &str, ending: Ending) -> rusqlite::Result<()> {
    let (connection, ended_at, changed) = (write.connection, write.ended_at, &mut *write.changed);
    // A sitemap's fetch is no crawl request: its sitemap's counts, or why
    // it could not be read, are its ending (ADR 0102).
    if sitemap::is_fetch(connection, id)? {
        changed.record_fetch_ended();
        return sitemap::ended(connection, id, &ending);
    }
    if syndication::is_fetch(connection, id)? {
        changed.record_fetch_ended();
        return syndication::ended(connection, id, &ending);
    }
    let (url, label, depth, attempts) = load_outcome_request(connection, id)?;
    let errors = load_attempt_errors(connection, id)?;
    let position = next_outcome_position(connection)?;
    let kind = ending.kind();
    // The work item had no counted outcome: it was leased or pending, a
    // re-admission having taken its last one out of the counts.
    count(connection, &ending, 1)?;
    changed.record_ended(&ending);
    let outcome = CrawlRequestOutcome {
        position,
        request: OutcomeRequest {
            id: id.to_owned(),
            url,
            label: label.clone(),
            depth,
        },
        attempts,
        errors,
        ended_at,
        ending,
    };
    connection
        .prepare_cached(
            "INSERT INTO outcomes (position, work_item, kind, label, attempts, outcome)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .and_then(|mut cached| {
            cached.execute((
                integer(position),
                id,
                kind.as_str(),
                label,
                attempts,
                serde_json::to_string(&outcome).expect("invariant: an outcome encodes as JSON"),
            ))
        })?;
    Ok(())
}

/// Reads the Label name of work item `id`, if present.
pub(crate) fn label_of(connection: &Connection, id: &str) -> rusqlite::Result<Option<String>> {
    connection
        .prepare_cached("SELECT label FROM work_items WHERE id = ?1")?
        .query_row([id], |row| row.get(0))
        .optional()
}

/// The most recent attempt error recorded for `work_item`, if any (used to
/// populate `previous_error` on `before_request` Hooks on retry attempts,
/// ADR 0104).
pub(crate) fn last_attempt_error(
    connection: &Connection,
    work_item: &str,
) -> rusqlite::Result<Option<AttemptError>> {
    connection
        .prepare_cached(
            "SELECT attempt, code, message, details FROM attempt_errors
             WHERE work_item = ?1
             ORDER BY attempt DESC LIMIT 1",
        )?
        .query_row([work_item], |row| {
            Ok(AttemptError {
                attempt: row.get(0)?,
                code: row.get(1)?,
                message: row.get(2)?,
                details: row
                    .get::<_, Option<String>>(3)?
                    .and_then(|details| serde_json::from_str(&details).ok())
                    .unwrap_or_default(),
            })
        })
        .optional()
}

/// Removes earlier outcome rows for `id`, keeping only the latest outcome row
/// while `request_counts` and `revisits` keep the counters (ADR 0139).
pub(crate) fn prune_old_outcomes(connection: &Connection, id: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "DELETE FROM outcomes
             WHERE work_item = ?1
               AND position < (SELECT max(position) FROM outcomes WHERE work_item = ?1)",
        )?
        .execute([id])?;
    Ok(())
}

/// What an ended request counts under among its Run's ended requests: its
/// kind, and its skip reason, Error code or Block cause, none for
/// `succeeded`.
pub(crate) type CountedAs = (OutcomeKind, String);

/// What one job of the run file changed of the crawl's requests by state,
/// as the statements that changed them counted it, for the crawl's Run
/// state to count in memory (#2167): the job answers it, and no count is
/// read from the run file for it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Changed {
    /// How many work items it added, each pending.
    pub(crate) added: u64,
    /// Each request it ended, as it counts.
    pub(crate) ended: Vec<CountedAs>,
    /// How many sitemaps' fetches it ended, which count under nothing.
    pub(crate) fetches_ended: u64,
    /// Each ended request it made pending again, as it counted.
    pub(crate) reopened: Vec<CountedAs>,
    /// How many sitemaps' fetches that had failed it made pending again.
    pub(crate) fetches_reopened: u64,
    /// Whether it added a sitemap seed.
    pub(crate) sitemap_seed: bool,
    /// Whether it added a syndication seed.
    pub(crate) syndication_seed: bool,
    /// Each sitemap seed's report after it, when it changed them
    /// ([`Changed::with_sitemaps`]).
    pub(crate) sitemaps: Option<Vec<SitemapReport>>,
    /// Each syndication source's report after it, when it changed them
    /// ([`Changed::with_sitemaps`]).
    pub(crate) sources: Option<Vec<SourceReport>>,
}

impl Changed {
    /// Records `added` newly admitted work items and whether a sitemap or
    /// syndication seed was among them.
    pub(super) fn record_adds(&mut self, added: u64, sitemap_seed: bool, syndication_seed: bool) {
        self.added += added;
        self.sitemap_seed |= sitemap_seed;
        self.syndication_seed |= syndication_seed;
    }

    /// Records one completed sitemap or syndication source fetch.
    pub(super) fn record_fetch_ended(&mut self) {
        self.fetches_ended += 1;
    }

    /// Records one ended crawl request under its outcome count key.
    fn record_ended(&mut self, ending: &Ending) {
        self.ended.push(counted_as(ending));
    }

    /// Records one previously ended crawl request moved back to pending.
    fn record_reopened(&mut self, ending: &Ending) {
        self.reopened.push(counted_as(ending));
    }

    /// Records one failed sitemap or syndication fetch moved back to pending.
    fn record_fetch_reopened(&mut self) {
        self.fetches_reopened += 1;
    }

    /// Applies every outcome count delta in this change through `on_outcome`
    /// and returns the net delta to remaining work items plus any updated
    /// sitemap and syndication reports.
    pub(crate) fn apply_outcomes(
        self,
        mut on_outcome: impl FnMut(&CountedAs, i64),
    ) -> (i64, Option<Vec<SitemapReport>>, Option<Vec<SourceReport>>) {
        let signed = |count: u64| i64::try_from(count).unwrap_or(i64::MAX);
        let ended_count = u64::try_from(self.ended.len()).unwrap_or(u64::MAX);
        let reopened_count = u64::try_from(self.reopened.len()).unwrap_or(u64::MAX);
        let left_delta =
            signed(self.added) + signed(self.fetches_reopened) + signed(reopened_count)
                - signed(self.fetches_ended)
                - signed(ended_count);
        for ended in &self.ended {
            on_outcome(ended, 1);
        }
        for reopened in &self.reopened {
            on_outcome(reopened, -1);
        }
        (left_delta, self.sitemaps, self.sources)
    }

    /// Counts what another job, or another part of the same one, `other`,
    /// changed beside it.
    pub(crate) fn and(&mut self, other: Self) {
        self.added += other.added;
        self.ended.extend(other.ended);
        self.fetches_ended += other.fetches_ended;
        self.reopened.extend(other.reopened);
        self.fetches_reopened += other.fetches_reopened;
        self.sitemap_seed |= other.sitemap_seed;
        self.syndication_seed |= other.syndication_seed;
        if other.sitemaps.is_some() {
            self.sitemaps = other.sitemaps;
        }
        if other.sources.is_some() {
            self.sources = other.sources;
        }
    }

    /// Whether it changed nothing.
    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The same, with each sitemap seed's and syndication source's report as
    /// `connection`'s transaction holds them once the job is done, when the
    /// job changed them.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) fn with_sitemaps(mut self, connection: &Connection) -> rusqlite::Result<Self> {
        if self.sitemap_seed || self.fetches_ended > 0 {
            self.sitemaps = Some(sitemap::reports(connection)?);
        }
        if self.syndication_seed || self.fetches_ended > 0 {
            self.sources = Some(syndication::reports(connection)?);
        }
        Ok(self)
    }
}

/// What `ending` is counted under in `request_counts`: its kind, and its
/// skip reason, Error code or Block cause, none for `succeeded` or an
/// ending a newer engine wrote.
fn counted_as(ending: &Ending) -> CountedAs {
    let name = match ending {
        Ending::Failed { error } => error.code.clone(),
        Ending::Skipped { reason, .. } => match serde_json::to_value(reason) {
            Ok(Value::String(name)) => name,
            _ => String::new(),
        },
        Ending::Blocked { cause } => cause.as_str().to_owned(),
        // `succeeded`, or an ending a newer engine wrote.
        _ => String::new(),
    };
    (ending.kind(), name)
}

/// Applies a `+1` or `-1` delta to per-Dataset committed/dropped/rejected totals
/// and per-reason dropped Record counts.
fn count_record_totals(
    connection: &Connection,
    records: &[DatasetRecords],
    by: i64,
) -> rusqlite::Result<()> {
    let mut counted = connection.prepare_cached(
        "INSERT INTO record_counts (dataset, committed, dropped, rejected)
         VALUES (?1, ?2 * ?5, ?3 * ?5, ?4 * ?5)
         ON CONFLICT (dataset) DO UPDATE SET
             committed = committed + excluded.committed,
             dropped = dropped + excluded.dropped,
             rejected = rejected + excluded.rejected",
    )?;
    for dataset in records {
        counted.execute((
            &dataset.dataset,
            integer(dataset.committed),
            integer(dataset.dropped),
            integer(dataset.rejected),
            by,
        ))?;
        if !dataset.dropped_by_reason.is_empty() {
            let mut drop_counted = connection.prepare_cached(
                "INSERT INTO record_drop_counts (dataset, reason, count)
                 VALUES (?1, ?2, ?3 * ?4)
                 ON CONFLICT (dataset, reason) DO UPDATE SET
                     count = count + excluded.count",
            )?;
            for (reason, count) in &dataset.dropped_by_reason {
                drop_counted.execute((&dataset.dataset, reason, integer(*count), by))?;
            }
        }
    }
    Ok(())
}

/// Counts `ending` once more, `by` 1, or once less, `by` -1, among the
/// ended requests and, for a request that succeeded, its Records.
pub(crate) fn count(connection: &Connection, ending: &Ending, by: i64) -> rusqlite::Result<()> {
    let (kind, name) = counted_as(ending);
    let kind = kind.as_str();
    connection
        .prepare_cached(
            "INSERT INTO request_counts (kind, name, count) VALUES (?1, ?2, ?3)
         ON CONFLICT (kind, name) DO UPDATE SET count = count + excluded.count",
        )
        .and_then(|mut cached| cached.execute((kind, name, by)))?;
    if let Ending::Succeeded { records, .. } = ending {
        count_record_totals(connection, records, by)?;
    }
    Ok(())
}

/// How many ended requests one kind of latest outcome and one skip reason,
/// Error code or Block cause (empty for a success) count:
/// `(kind, name, count)`.
pub(crate) type KindCount = (String, String, u64);

/// Reads positive request counts grouped by `(kind, name)`.
fn read_request_counts(connection: &Connection) -> rusqlite::Result<Vec<KindCount>> {
    connection
        .prepare_cached(
            "SELECT kind, name, count FROM request_counts WHERE count > 0 ORDER BY kind, name",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, parse_u64(row, 2)?)))?
        .collect()
}

/// Reads per-Dataset committed, dropped and rejected Record totals, with
/// per-reason drop counts when any exist.
fn read_record_counts(connection: &Connection) -> rusqlite::Result<Vec<DatasetRecords>> {
    let mut drop_by_dataset: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut drops = connection.prepare_cached(
        "SELECT dataset, reason, count FROM record_drop_counts WHERE count > 0 ORDER BY dataset, reason",
    )?;
    for row in drops.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            parse_u64(row, 2)?,
        ))
    })? {
        let (dataset, reason, count) = row?;
        drop_by_dataset
            .entry(dataset)
            .or_default()
            .insert(reason, count);
    }
    connection
        .prepare_cached(
            "SELECT dataset, committed, dropped, rejected FROM record_counts ORDER BY dataset",
        )?
        .query_map([], |row| {
            let dataset: String = row.get(0)?;
            let dropped_by_reason = drop_by_dataset.remove(&dataset).unwrap_or_default();
            Ok(DatasetRecords {
                dataset,
                committed: parse_u64(row, 1)?,
                dropped: parse_u64(row, 2)?,
                rejected: parse_u64(row, 3)?,
                dropped_by_reason,
            })
        })?
        .collect()
}

/// The ended requests, by the kind of each one's latest outcome and its
/// skip reason, Error code or Block cause, and the Records their
/// successes committed, dropped and rejected per Dataset, as their
/// commits counted them; a request pending again counts in none.
///
/// # Errors
///
/// The run file's, when the counts cannot be read.
pub(crate) fn ended_counts(
    connection: &Connection,
) -> rusqlite::Result<(Vec<KindCount>, Vec<DatasetRecords>)> {
    Ok((
        read_request_counts(connection)?,
        read_record_counts(connection)?,
    ))
}

/// Whether `ending` is a duplicate skip eligible to be given back when a
/// learned Frontier rule is contradicted.
const fn is_duplicate_skipped(ending: &Ending) -> bool {
    matches!(
        ending,
        Ending::Skipped {
            reason: SkipReason::Duplicate,
            ..
        }
    )
}

/// Subtracts a reopened work item's prior ending from SQLite counts and `changed`.
fn uncount_reopened(
    connection: &Connection,
    ending: &Ending,
    changed: &mut Changed,
) -> rusqlite::Result<()> {
    count(connection, ending, -1)?;
    changed.record_reopened(ending);
    Ok(())
}

/// Makes pending again each work item of `ids` that a rule the Frontier
/// had learned ended `skipped` with `duplicate` before any fetch, once a
/// contradicting pair stopped that rule (ADR 0005), and answers the IDs of
/// those it gave back: each one still `skipped` whose latest outcome is
/// that ending. Each keeps its ID,
/// position and domain key, and its outcome leaves the ended requests'
/// counts until it ends again, as a re-admitted one's does ([`readmit`]),
/// which `changed` counts.
pub(crate) fn give_back(
    connection: &Connection,
    ids: &[String],
    changed: &mut Changed,
) -> rusqlite::Result<Vec<String>> {
    let mut given = Vec::new();
    for id in ids {
        let skipped: Option<Option<String>> = connection
            .prepare_cached("SELECT domain_key FROM work_items WHERE id = ?1 AND status = ?2")
            .and_then(|mut cached| cached.query_row((id, SKIPPED), |row| row.get(0)).optional())?;
        if skipped.is_none() {
            continue;
        }
        let Some(outcome) = latest_outcome(connection, id)? else {
            continue;
        };
        if !is_duplicate_skipped(&outcome.ending) {
            continue;
        }
        connection
            .prepare_cached("UPDATE work_items SET status = ?1 WHERE id = ?2")
            .and_then(|mut cached| cached.execute((PENDING, id)))?;
        uncount_reopened(connection, &outcome.ending, changed)?;
        given.push(id.clone());
    }
    Ok(given)
}

/// The latest outcome of the work item `id`, if it ended at least once.
fn latest_outcome(
    connection: &Connection,
    id: &str,
) -> rusqlite::Result<Option<CrawlRequestOutcome>> {
    let outcome: Option<String> = connection
        .prepare_cached(
            "SELECT outcome FROM outcomes WHERE work_item = ?1 ORDER BY position DESC LIMIT 1",
        )
        .and_then(|mut cached| cached.query_row([id], |row| row.get(0)).optional())?;
    outcome
        .map(|outcome| decode_sql_json(0, &outcome))
        .transpose()
}

/// The statuses of the work items `run.retry_failed` re-admits, which
/// `run.failed_requests` lists: `failed`, and with `blocked`, `blocked`.
pub(crate) fn readmitted(blocked: bool) -> &'static [&'static str] {
    if blocked {
        &[FAILED, BLOCKED]
    } else {
        &[FAILED]
    }
}

/// Encodes [`readmitted`] statuses as a JSON array for SQLite `json_each`.
fn statuses_json(blocked: bool) -> String {
    serde_json::to_string(readmitted(blocked)).expect("invariant: names encode")
}

/// Whether `connection` has the crawl's `work_items` table.
fn work_items_table_exists(connection: &Connection) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'work_items'")
        .and_then(|mut cached| cached.query_row([], |_| Ok(())))
        .optional()?
        .is_some())
}

/// The Labels of the work items [`readmit`] would re-admit with `blocked`
/// now, each once, in order. A sitemap's fetch, whose Label is the
/// engine's empty one, is none of them.
pub(crate) fn readmitted_labels(
    connection: &Connection,
    blocked: bool,
) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare_cached(
            "SELECT DISTINCT label FROM work_items
             WHERE status IN (SELECT value FROM json_each(?1))
               AND label <> ''
               AND EXISTS (SELECT 1 FROM outcomes WHERE outcomes.work_item = work_items.id)
             ORDER BY label",
        )?
        .query_map([statuses_json(blocked)], |row| row.get(0))?
        .collect()
}

/// How many work items [`readmit`] would re-admit with `blocked` now: none
/// in a run file no crawl wrote. Matches `run.failed_requests` by excluding
/// source-only fetches that have no visible page outcome (spec #4752, #4846).
pub(crate) fn readmittable(connection: &Connection, blocked: bool) -> rusqlite::Result<u64> {
    if !work_items_table_exists(connection)? {
        return Ok(0);
    }
    connection
        .prepare_cached(
            "SELECT COUNT(*) FROM work_items
             WHERE status IN (SELECT value FROM json_each(?1))
               AND EXISTS (SELECT 1 FROM outcomes WHERE outcomes.work_item = work_items.id)",
        )
        .and_then(|mut cached| cached.query_row([statuses_json(blocked)], |row| parse_u64(row, 0)))
}

/// Uncounts a re-admitted item's latest outcome, or marks a failed source fetch reopened.
fn reopen_item_outcome(
    connection: &Connection,
    id: &str,
    changed: &mut Changed,
) -> rusqlite::Result<()> {
    // A sitemap's fetch that failed left no outcome and no count.
    if let Some(outcome) = latest_outcome(connection, id)? {
        uncount_reopened(connection, &outcome.ending, changed)
    } else {
        changed.record_fetch_reopened();
        Ok(())
    }
}

/// Re-admits every work item [`readmitted`] names, which ends again with a
/// new outcome, and answers their IDs, in order: `run.retry_failed`'s
/// re-admission. Each keeps its ID, Label, Payload and depth, and its
/// attempts count on from where they are, with a fresh `crawl.retry.max`
/// from there (ADR 0102). Each counts as pending from then on, its latest
/// outcome taken out of the ended requests' counts until it ends again,
/// which `changed` counts.
pub(crate) fn readmit(
    connection: &Connection,
    blocked: bool,
    changed: &mut Changed,
) -> rusqlite::Result<Vec<String>> {
    let mut ids = connection
        .prepare_cached(
            "UPDATE work_items SET status = 'pending', error_code = NULL, retried_from = attempts
             WHERE status IN (SELECT value FROM json_each(?1))
               AND EXISTS (SELECT 1 FROM outcomes WHERE outcomes.work_item = work_items.id)
             RETURNING id, position",
        )?
        .query_map([statuses_json(blocked)], |row| {
            Ok((row.get::<_, i64>(1)?, row.get(0)?))
        })?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    ids.sort();
    for (_, id) in &ids {
        reopen_item_outcome(connection, id, changed)?;
    }
    Ok(ids.into_iter().map(|(_, id)| id).collect())
}

/// Returns the subset of `ids` whose current status is re-admittable under
/// `blocked`, ordered by `position ASC`.
pub(crate) fn filter_readmittable_ids(
    connection: &Connection,
    ids: &[String],
    blocked: bool,
) -> rusqlite::Result<Vec<String>> {
    if ids.is_empty() || !work_items_table_exists(connection)? {
        return Ok(Vec::new());
    }
    let ids_json = serde_json::to_string(ids).expect("invariant: IDs encode");
    connection
        .prepare_cached(
            "SELECT id FROM work_items
             WHERE id IN (SELECT value FROM json_each(?1))
               AND status IN (SELECT value FROM json_each(?2))
               AND EXISTS (SELECT 1 FROM outcomes WHERE outcomes.work_item = work_items.id)
             ORDER BY position ASC",
        )?
        .query_map((ids_json, statuses_json(blocked)), |row| row.get(0))?
        .collect()
}

/// The distinct non-empty Labels of the work items in `ids` that [`readmit_ids`]
/// would re-admit under `blocked`, in order.
pub(crate) fn readmitted_labels_for_ids(
    connection: &Connection,
    ids: &[String],
    blocked: bool,
) -> rusqlite::Result<Vec<String>> {
    if ids.is_empty() || !work_items_table_exists(connection)? {
        return Ok(Vec::new());
    }
    let ids_json = serde_json::to_string(ids).expect("invariant: IDs encode");
    connection
        .prepare_cached(
            "SELECT DISTINCT label FROM work_items
             WHERE id IN (SELECT value FROM json_each(?1))
               AND status IN (SELECT value FROM json_each(?2))
               AND label <> ''
             ORDER BY label",
        )?
        .query_map((ids_json, statuses_json(blocked)), |row| row.get(0))?
        .collect()
}

/// Re-admits the work items in `ids` whose status [`readmitted`] names,
/// answering the re-admitted IDs in `position` order (used by `batch.retry`).
pub(crate) fn readmit_ids(
    connection: &Connection,
    ids: &[String],
    blocked: bool,
    changed: &mut Changed,
) -> rusqlite::Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids_json = serde_json::to_string(ids).expect("invariant: IDs encode");
    let mut reopened = connection
        .prepare_cached(
            "UPDATE work_items SET status = 'pending', error_code = NULL, retried_from = attempts
             WHERE id IN (SELECT value FROM json_each(?1))
               AND status IN (SELECT value FROM json_each(?2))
             RETURNING id, position",
        )?
        .query_map((ids_json, statuses_json(blocked)), |row| {
            Ok((row.get::<_, i64>(1)?, row.get(0)?))
        })?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    reopened.sort();
    for (_, id) in &reopened {
        reopen_item_outcome(connection, id, changed)?;
    }
    Ok(reopened.into_iter().map(|(_, id)| id).collect())
}

/// Returns every leased work item to pending without counting its attempt:
/// the program's own stop counts nothing (ADR 0093).
pub(crate) fn release_leases(connection: &Connection) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "UPDATE work_items SET status = ?1, attempts = attempts - 1 WHERE status = ?2",
        )
        .and_then(|mut cached| cached.execute((PENDING, LEASED)))?;
    Ok(())
}

/// How many work items are pending, and each leased one, in flight, by its
/// ID with its attempt.
pub(crate) fn pending_and_leased(
    connection: &Connection,
) -> rusqlite::Result<(u64, BTreeSet<(String, u32)>)> {
    let pending = connection
        .prepare_cached("SELECT COUNT(*) FROM work_items WHERE status = ?1")
        .and_then(|mut cached| cached.query_row([PENDING], |row| parse_u64(row, 0)))?;
    let mut statement =
        connection.prepare_cached("SELECT id, attempts FROM work_items WHERE status = ?1")?;
    let leased = statement
        .query_map([LEASED], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok((pending, leased))
}

/// How many work items are left to deliver: pending, or leased to an
/// attempt.
pub(crate) fn left(connection: &Connection) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("SELECT COUNT(*) FROM work_items WHERE status IN (?1, ?2)")
        .and_then(|mut cached| cached.query_row([PENDING, LEASED], |row| parse_u64(row, 0)))
}

/// Loads all work items left `leased` from a prior engine run along with
/// whether each still has retries remaining under `retry_max` (and is not a
/// consumed/uncertain `crawl.retry.rate_limit` recovery attempt).
fn load_lost_leases(
    connection: &Connection,
    retry_max: u32,
) -> rusqlite::Result<Vec<(String, u64, bool)>> {
    connection
        .prepare_cached(
            "SELECT w.id, w.lease_epoch,
                    w.attempts - w.retried_from <= ?1
                    AND NOT EXISTS (
                        SELECT 1 FROM rate_limit_retries r
                        WHERE r.work_item = w.id
                          AND r.retried_from = w.retried_from
                          AND w.attempts <= r.recovery_attempt
                    )
             FROM work_items w
             WHERE w.status = ?2 ORDER BY w.position",
        )?
        .query_map((i64::from(retry_max), LEASED), |row| {
            Ok((row.get(0)?, parse_u64(row, 1)?, row.get(2)?))
        })?
        .collect()
}

/// Settles only `leased` work items when draining at crawl finish (zero extra
/// SQL prepares when `crawl.retry.rate_limit` is off, preserving `F2.prepares`).
pub(crate) fn recover_drained_leases(
    connection: &Connection,
    failure: &Failure,
    retry_max: u32,
    ended_at: SystemTime,
    changed: &mut Changed,
) -> rusqlite::Result<u64> {
    let lost = load_lost_leases(connection, retry_max)?;
    let recovered = u64::try_from(lost.len()).unwrap_or(u64::MAX);
    for (id, lease_epoch, retried) in lost {
        let unsuccessful = if retried {
            Unsuccessful::Retried(failure.clone())
        } else {
            Unsuccessful::Failed(failure.clone())
        };
        end(
            connection,
            &id,
            lease_epoch,
            unsuccessful,
            ended_at,
            changed,
        )?;
    }
    Ok(recovered)
}

/// Settles every work item still leased when its engine stopped without
/// settling it, on a resume, and terminally closes any `pending` work item
/// whose `crawl.retry.rate_limit` allowance was durably consumed before crash
/// so restart grants no replacement (ADR 0102; ADR 0118; #4851). Each ending
/// counts in `changed`.
pub(crate) fn recover_leases(
    connection: &Connection,
    failure: &Failure,
    retry_max: u32,
    ended_at: SystemTime,
    changed: &mut Changed,
) -> rusqlite::Result<u64> {
    let mut recovered = recover_drained_leases(connection, failure, retry_max, ended_at, changed)?;
    let pending_consumed: Vec<String> = connection
        .prepare_cached(
            "SELECT w.id
             FROM work_items w
             JOIN rate_limit_retries r
               ON r.work_item = w.id AND r.retried_from = w.retried_from
             WHERE w.status = ?1 AND w.attempts < r.recovery_attempt
             ORDER BY w.position",
        )?
        .query_map([PENDING], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in pending_consumed {
        update_work_item_status(connection, &id, BLOCKED, None)?;
        write_outcome(
            &mut EndWrite {
                connection,
                ended_at,
                changed,
            },
            &id,
            Ending::Blocked {
                cause: BlockCause::RateLimit,
            },
        )?;
        recovered = recovered.saturating_add(1);
    }
    Ok(recovered)
}

/// Whether any work item is still pending or leased: what a crawl's
/// finish waits for.
pub(crate) fn any_unsettled(connection: &Connection) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached("SELECT 1 FROM work_items WHERE status IN (?1, ?2) LIMIT 1")
        .and_then(|mut cached| cached.query_row([PENDING, LEASED], |_| Ok(())))
        .optional()?
        .is_some())
}

/// The IDs of at most `limit` pending work items.
pub(crate) fn pending(connection: &Connection, limit: usize) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare_cached("SELECT id FROM work_items WHERE status = ?1 LIMIT ?2")?
        .query_map((PENDING, i64::try_from(limit).unwrap_or(i64::MAX)), |row| {
            row.get(0)
        })?
        .collect()
}

#[cfg(test)]
mod tests;
