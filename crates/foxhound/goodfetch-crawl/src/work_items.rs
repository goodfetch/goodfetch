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
//! that move a work item through them; a fetched document's Provenance
//! marks (encoding, certificate exception, robots.txt) are fields its
//! commit writes, not a concern of their own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;

use goodfetch_counted_work::CountedWork;
use goodfetch_dataset::{Checked, Committing};
use goodfetch_engine::CallError;
use goodfetch_engine::admission::{Keys, Waiting};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::hostile_input;
use goodfetch_engine::mask::Masks;
use goodfetch_engine::run_state::{BatchRows, BatchWriter, RunStateTables, run_row};
use goodfetch_frontier::payload::{self, Payload};
use goodfetch_frontier::trap_links::{self, Mark};
use goodfetch_frontier::{
    Candidate, Declared, Entering, Keyed, LANE_FIRST_VISIT, LANE_SOURCE, Url, sitemap, syndication,
};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::{CrawlRequest, Seed, SitemapSeed, SyndicationSeed};
use goodfetch_protocol::foxhound::frontier::{Enqueued, HttpBody, HttpMethod, NotAddedReason};
use goodfetch_protocol::foxhound::hook::is_allowed_crawl_secret_header;
use goodfetch_protocol::foxhound::outcomes::{
    AttemptError, CrawlRequestOutcome, DatasetRecords, Ending, NotAddedAtCommit, NothingCommitted,
    OutcomeKind, OutcomeRequest, SkipReason,
};
use goodfetch_protocol::foxhound::provenance::{
    CertificateExceptionMark, EncodingProvenance, RecordProvenance, RobotsTxtMark, TierProvenance,
};
use goodfetch_protocol::foxhound::report::{SitemapReport, SourceReport};
use goodfetch_protocol::hook::{
    HEADER_FORBIDDEN, HeaderForbiddenDetails, is_forbidden_request_header,
};
use goodfetch_protocol::page::read::{TransformProvenance, UnreadField};
use goodfetch_protocol::page::request::SecretHeader;
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::{Map, Value};

use crate::invariants::Invariants;
use crate::partition::{ForwardedItem, PartitionRouter};

/// The tables of a crawl's work items, Records and outcomes.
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

/// A work item leased to one attempt.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Leased {
    /// The work item as its handler receives it.
    pub(crate) crawl_request: CrawlRequest,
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
    pub(crate) fn next(self) -> Self {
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
    pub(crate) fn released(self) -> Self {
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
            Again::Retried => Some(self.next()),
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
    /// The key of the attempt of `work_item` under `lease_epoch`, owning
    /// its work item.
    pub(crate) fn of(work_item: &str, lease_epoch: u64) -> Self {
        AttemptKey::new(work_item, lease_epoch).owned()
    }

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
    /// Pending, its attempt uncounted: the program gave its request back
    /// (ADR 0102).
    Released,
}

impl Again {
    /// Whether its work item waits in its queue again.
    pub(crate) fn waits(self) -> bool {
        !matches!(self, Self::Not)
    }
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

fn integer(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// What a work item the Frontier admits carries beside its URL.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Adding<'a> {
    /// The method it is sent with.
    pub(crate) method: &'a HttpMethod,
    /// Extra request headers sent with the request, if any.
    pub(crate) headers: Option<&'a BTreeMap<String, String>>,
    /// Extra request headers carrying Secret placeholders, if any (ADRs 0092
    /// and 0104).
    pub(crate) secret_headers: Option<&'a BTreeMap<String, SecretHeader>>,
    /// The body it is sent with, if any.
    pub(crate) body: Option<&'a HttpBody>,
    /// Its Label.
    pub(crate) label: &'a str,
    /// Its Payload.
    pub(crate) payload: Option<&'a Arc<Payload>>,
    /// Its priority within its domain.
    pub(crate) priority: i64,
    /// Whether it goes ahead of every request its domain holds pending.
    pub(crate) forefront: bool,
    /// Its depth: 0 for a seed.
    pub(crate) depth: u32,
    /// Optional initial revisit interval hint in milliseconds (e.g. from a
    /// sitemap `<changefreq>`).
    pub(crate) initial_interval_ms: Option<u64>,
}

/// Whether `byte` is an RFC 9110 / RFC 7230 HTTP header name token byte (`tchar`).
pub(crate) fn is_http_token_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

/// Checks `headers` on a seed or enqueue: refuses invalid HTTP header names,
/// ADR 0033's forbidden headers (`Host`, `Cookie`, `Authorization`, `Proxy-*`,
/// method overrides) with `header_forbidden`, and CR/LF/NUL characters with
/// `header_value_invalid`.
///
/// # Errors
///
/// `header_value_invalid`, `invalid_params`, or `header_forbidden`.
pub(crate) fn check_request_headers(headers: &BTreeMap<String, String>) -> Result<(), CallError> {
    for (name, value) in headers {
        hostile_input::check_header_value(name, name).map_err(|invalid| invalid.error())?;
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!("The header name `{name}` is not a valid HTTP header token."),
            ));
        }
        if is_forbidden_request_header(name) {
            return Err(CallError::new(
                &HEADER_FORBIDDEN,
                format!(
                    "The header `{name}` is forbidden on a crawl request: remove it and use the engine's session, proxy or method APIs instead."
                ),
                &HeaderForbiddenDetails { name: name.clone() },
            ));
        }
        hostile_input::check_header_value(name, value).map_err(|invalid| invalid.error())?;
    }
    Ok(())
}

/// Checks `secret_headers` on a seed or enqueue (ADRs 0033, 0092 and 0104):
/// refuses invalid HTTP header names, case-insensitive duplicates or overlap
/// with `plain_headers` (`invalid_params`), CR/LF/NUL characters
/// (`header_value_invalid`), and forbidden headers other than `Authorization`
/// carrying a Secret placeholder optionally after an auth scheme
/// (`header_forbidden`).
///
/// # Errors
///
/// `header_value_invalid`, `invalid_params`, or `header_forbidden`.
pub(crate) fn check_request_secret_headers(
    plain_headers: &BTreeMap<String, String>,
    secret_headers: &BTreeMap<String, SecretHeader>,
) -> Result<(), CallError> {
    let mut seen: Vec<&str> = Vec::with_capacity(secret_headers.len());
    for (name, header) in secret_headers {
        hostile_input::check_header_value(name, name).map_err(|invalid| invalid.error())?;
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!("The header name `{name}` is not a valid HTTP header token."),
            ));
        }
        if seen
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(name))
        {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!("The header `{name}` is named twice in `secret_headers`."),
            ));
        }
        if plain_headers
            .keys()
            .any(|plain| plain.eq_ignore_ascii_case(name))
        {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!(
                    "The header `{name}` cannot appear in both `headers` and `secret_headers`."
                ),
            ));
        }
        if !is_allowed_crawl_secret_header(name, header) {
            return Err(CallError::new(
                &HEADER_FORBIDDEN,
                format!(
                    "The header `{name}` is forbidden on a crawl request: only `Authorization` with a Secret placeholder value (optionally after an auth scheme such as `Bearer `) is allowed."
                ),
                &HeaderForbiddenDetails { name: name.clone() },
            ));
        }
        match header {
            SecretHeader::Value {
                prefix: Some(prefix),
                ..
            } => {
                hostile_input::check_header_value(name, prefix)
                    .map_err(|invalid| invalid.error())?;
            }
            SecretHeader::Basic { username, .. } => {
                hostile_input::check_header_value(name, username)
                    .map_err(|invalid| invalid.error())?;
            }
            SecretHeader::Value { prefix: None, .. } => {}
        }
        seen.push(name);
    }
    Ok(())
}

/// A `GET`, the method of a sitemap's fetch and of its entries.
static GET: LazyLock<HttpMethod> = LazyLock::new(HttpMethod::get);

/// How sitemap `<changefreq>` and `<priority>` hints are applied to admitted
/// entries (`revisit.site_hints.changefreq` and `revisit.site_hints.priority`).
#[derive(Clone, Debug, Default)]
pub(crate) struct SitemapHintPolicy {
    pub(crate) labels: Arc<goodfetch_fetch_tier::LabelSettings>,
    pub(crate) run_changefreq: bool,
    pub(crate) run_priority: bool,
}

impl SitemapHintPolicy {
    fn priority_for(&self, label: &str, raw: Option<f32>) -> i64 {
        if !self
            .labels
            .revisit_site_hints_priority(label, self.run_priority)
        {
            return 0;
        }
        let Some(p) = raw else {
            return 0;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "sitemap priority is validated in 0.0..=1.0, so (p - 0.5) * 100.0 fits in -50..=50"
        )]
        let scaled = ((f64::from(p) - 0.5) * 100.0).round() as i64;
        scaled
    }

    fn initial_interval_for(
        &self,
        label: &str,
        changefreq: Option<sitemap::ChangeFreq>,
    ) -> Option<u64> {
        if !self
            .labels
            .revisit_site_hints_changefreq(label, self.run_changefreq)
        {
            return None;
        }
        changefreq.map(sitemap::ChangeFreq::interval_ms)
    }
}

/// What a sitemap's read adds: its fetch, a `GET` at depth 0 of no Label,
/// which runs no handler and writes no outcome, or one of its entries, a
/// `GET` at depth 0 of its rule's Label, with no Payload (ADR 0093).
fn from_sitemap<'a>(adding: sitemap::Adding<'a>, hints: &SitemapHintPolicy) -> Adding<'a> {
    let (label, priority, initial_interval_ms) = match adding {
        sitemap::Adding::Entry {
            label,
            changefreq,
            priority,
        } => (
            label,
            hints.priority_for(label, priority),
            hints.initial_interval_for(label, changefreq),
        ),
        sitemap::Adding::Sitemap => ("", 0, None),
    };
    Adding {
        method: &GET,
        headers: None,
        secret_headers: None,
        body: None,
        label,
        payload: None,
        priority,
        forefront: false,
        depth: 0,
        initial_interval_ms,
    }
}

/// A seed checked as [`check_seed`] does, its Payload serialized once,
/// for its check and for the run file (#1896).
#[derive(Clone, Debug)]
pub(crate) struct CheckedSeed {
    /// The seed, its Payload taken out into `payload`.
    seed: Seed,
    payload: Option<Arc<Payload>>,
}

impl CheckedSeed {
    /// A sitemap seed the engine adds beside the Client's, which carries
    /// no Payload and whose rules the engine wrote.
    pub(crate) const fn sitemap(seed: SitemapSeed) -> Self {
        Self {
            seed: Seed::Sitemap(seed),
            payload: None,
        }
    }

    /// The seed, its Payload taken out.
    pub(crate) const fn seed(&self) -> &Seed {
        &self.seed
    }
}

/// Checks each of `seeds` as [`check_seed`] does, failing at the first
/// that does not hold.
pub(crate) fn check_seeds(
    invariants: &Invariants,
    seeds: impl IntoIterator<Item = Seed>,
    work: &CountedWork,
) -> Result<Vec<CheckedSeed>, CallError> {
    seeds
        .into_iter()
        .map(|seed| check_seed(invariants, seed, work))
        .collect()
}

/// Checks `seed` before it is admitted: a request's Label, one the crawl
/// declares, and its Payload, serialized once, against its Label's schema
/// and the cap the Run's `invariants` hold, and a sitemap seed's rules,
/// each pattern one the engine matches (`pattern_unsupported`), kept
/// compiled for its sitemaps' reads, and each Label one the crawl declares
/// that takes no Payload, since an entry carries none.
///
/// # Errors
///
/// `label_unknown`, `payload_invalid` or `pattern_unsupported`.
pub(crate) fn check_seed(
    invariants: &Invariants,
    mut seed: Seed,
    work: &CountedWork,
) -> Result<CheckedSeed, CallError> {
    let payloads = invariants.payloads();
    match &mut seed {
        Seed::Request(request) => {
            check_request_headers(&request.headers)?;
            check_request_secret_headers(&request.headers, &request.secret_headers)?;
            let payload = request
                .payload
                .take()
                .map(|payload| Arc::new(Payload::of(payload, work)));
            payloads.check(&request.label, payload.as_deref(), work)?;
            Ok(CheckedSeed { seed, payload })
        }
        Seed::Sitemap(sitemap) => {
            invariants
                .frontier()
                .know_sitemap_rules(&sitemap.rules)
                .map_err(CallError::from)?;
            sitemap
                .rules
                .iter()
                .try_for_each(|rule| payloads.check(&rule.label, None, work))?;
            Ok(CheckedSeed {
                seed,
                payload: None,
            })
        }
        Seed::Syndication(syndication) => {
            invariants
                .frontier()
                .know_sitemap_rules(&syndication.rules)
                .map_err(CallError::from)?;
            syndication
                .rules
                .iter()
                .try_for_each(|rule| payloads.check(&rule.label, None, work))?;
            Ok(CheckedSeed {
                seed,
                payload: None,
            })
        }
    }
}

/// Reads `document`, what the sitemap fetch `id` holding its lease under
/// `lease_epoch` gave, admitting its entries and nested sitemaps within the
/// Scope of the Run's `invariants` and under its domain policy `policy`,
/// and ends the fetch, with no outcome. Each work item it adds is keyed
/// under `keys` as it is added, as an attempt's commit keys its links, so
/// its fetch's outcome is the one write its read asks for (#2167); answers
/// them keyed, in order, as they wait for their domains' queues, or `None`
/// when its lease no longer held. What it did counts in `changed`.
pub(crate) fn read_sitemap(
    connection: &Connection,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    (id, lease_epoch): (&str, u64),
    document: &sitemap::Document,
    (options, hints): (sitemap::ReadOptions, &SitemapHintPolicy),
    (keys, work, changed): (&Keys, &CountedWork, &mut Changed),
) -> rusqlite::Result<Option<(Vec<Waiting>, sitemap::ReadOutcome)>> {
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(None);
    }
    let mut positions = Positions::keying(connection, keys.clone())?;
    let outcome = sitemap::read(
        connection,
        invariants,
        policy,
        id,
        document,
        options,
        work,
        |url, adding| add(connection, &mut positions, url, from_sitemap(adding, hints)),
    )?;
    connection
        .prepare_cached(ENDED)
        .and_then(|mut cached| cached.execute((SUCCEEDED, id)))?;
    changed.fetches_ended += 1;
    Ok(Some((changed.adds(&mut positions), outcome)))
}

/// Reads `document`, what the syndication feed fetch `id` holding its lease
/// under `lease_epoch` gave, admitting its entries in one links batch within
/// `invariants` and `policy` (ADR 0139, ADR 0140 F3), and ends the fetch with
/// no outcome.
pub(crate) fn read_syndication(
    connection: &Connection,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    (id, lease_epoch): (&str, u64),
    document: &syndication::FeedDocument,
    options: sitemap::ReadOptions,
    (keys, work, changed): (&Keys, &CountedWork, &mut Changed),
) -> rusqlite::Result<Option<(Vec<Waiting>, syndication::ReadOutcome)>> {
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(None);
    }
    let mut positions = Positions::keying(connection, keys.clone())?;
    let no_hints = SitemapHintPolicy::default();
    let outcome = syndication::read(
        connection,
        invariants,
        policy,
        id,
        (document, options),
        work,
        |url, label| {
            add(
                connection,
                &mut positions,
                url,
                from_sitemap(
                    sitemap::Adding::Entry {
                        label,
                        changefreq: None,
                        priority: None,
                    },
                    &no_hints,
                ),
            )
        },
    )?;
    connection
        .prepare_cached(ENDED)
        .and_then(|mut cached| cached.execute((SUCCEEDED, id)))?;
    changed.fetches_ended += 1;
    Ok(Some((changed.adds(&mut positions), outcome)))
}

/// Ends a standing syndication feed fetch whose conditional request answered
/// `304 Not Modified`, incrementing its read count with no new entries.
pub(crate) fn read_syndication_unchanged(
    connection: &Connection,
    (id, lease_epoch): (&str, u64),
    changed: &mut Changed,
) -> rusqlite::Result<bool> {
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(false);
    }
    syndication::record_unchanged_read(connection, id)?;
    connection
        .prepare_cached(ENDED)
        .and_then(|mut cached| cached.execute((SUCCEEDED, id)))?;
    changed.fetches_ended += 1;
    Ok(true)
}

/// Admits RSS/Atom feeds discovered via `<link rel="alternate">` on a page in
/// scope (`crawl.syndication.discover`, ADR 0139), returning the newly added
/// source work items ready to enter their domains' `LANE_SOURCE` queues.
pub(crate) fn admit_discovered_feeds(
    connection: &Connection,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    feeds: &[String],
    label: &str,
    (keys, changed): (&Keys, &mut Changed),
) -> rusqlite::Result<Vec<Leased>> {
    if feeds.is_empty() {
        return Ok(Vec::new());
    }
    let mut positions = Positions::keying(connection, keys.clone())?;
    let rules = vec![goodfetch_protocol::foxhound::crawl::SitemapRule {
        pattern: "**".to_owned(),
        label: label.to_owned(),
    }];
    let no_hints = SitemapHintPolicy::default();
    for feed_url in feeds {
        let seed = SyndicationSeed {
            syndication: feed_url.clone(),
            rules: rules.clone(),
        };
        let answer = syndication::admit_discovered(connection, invariants, policy, &seed, |url| {
            add(
                connection,
                &mut positions,
                url,
                from_sitemap(sitemap::Adding::Sitemap, &no_hints),
            )
        })?;
        if matches!(answer, Enqueued::Added { .. }) {
            positions.mark_syndication_seed();
        }
    }
    let waiting = changed.adds(&mut positions);
    let mut leased = leasable_added(connection, &waiting)?;
    for item in &mut leased {
        item.waiting.lane = LANE_SOURCE;
    }
    Ok(leased)
}

/// Admits each seed through the Frontier within the Run's `invariants` and
/// under its domain policy `policy`, as a pending work item at depth 0 when
/// added, carrying the Payload its check serialized, at its position from
/// `positions`, and answers each seed's answer, in order, its key keeping
/// its URL's fragment when its Label does.
pub(crate) fn admit_seeds(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &Invariants,
    policy: &Policy,
    seeds: &[CheckedSeed],
) -> rusqlite::Result<Vec<Enqueued>> {
    seeds
        .iter()
        .map(|checked| {
            let seed = match &checked.seed {
                Seed::Request(seed) => seed,
                Seed::Sitemap(seed) => {
                    let answer = admit_sitemap_seed(
                        connection,
                        positions,
                        invariants.frontier(),
                        policy,
                        seed,
                    )?;
                    if matches!(answer, Enqueued::Added { .. }) {
                        positions.decide(|| {
                            Decided::Sitemap(Box::new((
                                invariants.shared_frontier(),
                                policy.clone(),
                                seed.clone(),
                            )))
                        });
                    }
                    return Ok(answer);
                }
                Seed::Syndication(seed) => {
                    let answer = admit_syndication_seed(
                        connection,
                        positions,
                        invariants.frontier(),
                        policy,
                        seed,
                    )?;
                    if matches!(answer, Enqueued::Added { .. }) {
                        positions.decide(|| {
                            Decided::Syndication(Box::new((
                                invariants.shared_frontier(),
                                policy.clone(),
                                seed.clone(),
                            )))
                        });
                    }
                    return Ok(answer);
                }
            };
            let declared = Declared {
                method: &seed.method,
                body: seed.body.as_ref().map(HttpBody::bytes),
                key: seed.key.as_deref(),
                keeps_fragment: invariants.keeps_fragment(&seed.label),
            };
            let candidate = Candidate::Seed {
                url: &seed.url,
                declared,
            };
            let adding = Adding {
                method: &seed.method,
                headers: (!seed.headers.is_empty()).then_some(&seed.headers),
                secret_headers: (!seed.secret_headers.is_empty()).then_some(&seed.secret_headers),
                body: seed.body.as_ref(),
                label: &seed.label,
                payload: checked.payload.as_ref(),
                priority: seed.priority,
                forefront: seed.forefront,
                depth: 0,
                initial_interval_ms: None,
            };
            admit(connection, positions, invariants, policy, candidate, adding)
        })
        .collect()
}

/// Admits the sitemap seed `seed` through the Frontier within the Run's
/// `invariants` and under its domain policy `policy`: its sitemap's fetch,
/// added at its position from `positions`.
fn admit_sitemap_seed(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    seed: &SitemapSeed,
) -> rusqlite::Result<Enqueued> {
    let mut admitting = std::mem::take(&mut positions.admitting);
    let answer = sitemap::admit_seed_in(
        connection,
        invariants,
        policy,
        seed,
        &mut admitting,
        |url| {
            add(
                connection,
                positions,
                url,
                from_sitemap(sitemap::Adding::Sitemap, &SitemapHintPolicy::default()),
            )
        },
    );
    positions.admitting = admitting;
    if matches!(answer, Ok(Enqueued::Added { .. })) {
        positions.sitemap_seed = true;
    }
    answer
}

/// Admits the syndication seed `seed` through the Frontier within `invariants`
/// and `policy`: its feed's fetch, added at its position from `positions`.
fn admit_syndication_seed(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    seed: &SyndicationSeed,
) -> rusqlite::Result<Enqueued> {
    let mut admitting = std::mem::take(&mut positions.admitting);
    let answer = syndication::admit_seed_in(
        connection,
        invariants,
        policy,
        seed,
        &mut admitting,
        |url| {
            add(
                connection,
                positions,
                url,
                from_sitemap(sitemap::Adding::Sitemap, &SitemapHintPolicy::default()),
            )
        },
    );
    positions.admitting = admitting;
    if matches!(answer, Ok(Enqueued::Added { .. })) {
        positions.mark_syndication_seed();
    }
    answer
}

/// Admits `candidate` through the Frontier within the Run's `invariants`
/// and under its domain policy `policy`, as a pending work item carrying
/// `adding` when added, at its position from `positions`, against what
/// `positions` holds beside the run file: an attempt's earlier staged
/// admissions while it stages, what its commit does not add at the commit
/// (ADR 0093). While an attempt stages, a candidate whose judgement wrote
/// to the run file is kept in `positions` as decided, for the attempt's
/// commit to apply (#2245).
pub(crate) fn admit(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &Invariants,
    policy: &Policy,
    candidate: Candidate<'_>,
    adding: Adding<'_>,
) -> rusqlite::Result<Enqueued> {
    let (given, keyed, entering) =
        goodfetch_frontier::key_candidate(invariants.frontier(), policy, candidate);
    let coming = Coming {
        given,
        keyed: &keyed,
        entering,
        adding,
        via: Via::Request,
    };
    let (enqueued, again) = coming.admit(
        connection,
        positions,
        invariants.frontier(),
        invariants.partition_router(),
    )?;
    if again {
        positions.decide(|| Decided::Request(Box::new(coming.kept(invariants))));
    }
    Ok(enqueued)
}

/// Whether a link admitted through [`admit_keyed`] was judged by
/// `trap_links` (`crawl.trap_links.avoid` on) or left unjudged (off, so
/// nothing of `trap_links` is read or written).
#[derive(Clone, Copy, Debug)]
pub(crate) enum TrapJudgement {
    /// `crawl.trap_links.avoid` is off: neither mark nor clear trap-link
    /// state.
    Unjudged,
    /// `crawl.trap_links.avoid` is on: the link's suspected trap mark, if
    /// any (`None` for a link a person sees).
    Judged(Option<Mark>),
}

/// Admits the link given as `given` and keyed as `keyed` through the
/// Frontier as [`admit`] does, entering as `entering` says: the part of a
/// page's link's admission that needs the Run's state (#2244), its key
/// made on the task that serves its call. When `trap_judgement` is
/// [`TrapJudgement::Judged`], the request it adds is marked as `suspected`
/// says its link is suspected a trap, and a request it reaches again,
/// answered `duplicate`, is told how it was seen (ADR 0035). While an
/// attempt stages, both are kept in `positions` as decided, for the
/// attempt's commit to apply (#2245).
///
/// # Errors
///
/// The run state's.
pub(crate) fn admit_keyed(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &Invariants,
    (given, keyed): (&str, &Keyed),
    entering: Entering<'_>,
    (adding, trap_judgement): (Adding<'_>, TrapJudgement),
) -> rusqlite::Result<Enqueued> {
    let via = match trap_judgement {
        TrapJudgement::Unjudged => Via::Request,
        TrapJudgement::Judged(suspected) => Via::Link(suspected),
    };
    let coming = Coming {
        given,
        keyed,
        entering,
        adding,
        via,
    };
    let (enqueued, again) = coming.admit(
        connection,
        positions,
        invariants.frontier(),
        invariants.partition_router(),
    )?;
    if again {
        positions.decide(|| Decided::Request(Box::new(coming.kept(invariants))));
    } else if let TrapJudgement::Judged(suspected) = trap_judgement
        && let Enqueued::NotAdded {
            reason: NotAddedReason::Duplicate,
            ..
        } = &enqueued
        && let Some(revealable) = reaching_again(suspected)
    {
        let frontier = invariants.shared_frontier();
        positions.decide(|| Decided::SeenAgain(Box::new((frontier, keyed.clone(), revealable))));
    }
    Ok(enqueued)
}

/// How a link suspected a trap as `suspected` says, or one a person sees
/// (`None`), answered `duplicate`, reaches the request it names again: as
/// one a person sees (`Some(false)`), which clears its mark, as one a
/// person reveals (`Some(true)`), which leaves it followed on every tier,
/// or as a suspected trap (`None`), which leaves its mark as it is.
const fn reaching_again(suspected: Option<Mark>) -> Option<bool> {
    match suspected {
        None => Some(false),
        Some(Mark::Revealable) => Some(true),
        Some(Mark::Hidden) => None,
    }
}

/// What gives a keyed candidate to the crawl.
#[derive(Clone, Copy, Debug)]
enum Via {
    /// A call that names the request itself: a seed, a handler's enqueue.
    Request,
    /// A link of a page, suspected a trap as its mark says (ADR 0035);
    /// `None` for one a person sees.
    Link(Option<Mark>),
}

/// A keyed candidate coming to the part of its admission that needs the
/// Run's state: as it was given and keyed, what it enters the crawl with,
/// what its work item carries and what gives it.
#[derive(Clone, Copy)]
struct Coming<'a> {
    given: &'a str,
    keyed: &'a Keyed,
    entering: Entering<'a>,
    adding: Adding<'a>,
    via: Via,
}

impl Coming<'_> {
    /// Admits it through the Frontier within the Run's `invariants`, at
    /// its position from `positions`, and, for a page's link, marks the
    /// request it adds as its link is suspected, or tells the request it
    /// reaches again how it was seen (ADR 0035). Answers, beside its
    /// answer, whether its judgement wrote to the run file what an
    /// attempt's staging rolls back, so that the attempt's commit judges
    /// it again: it was added, a bound refused it, counted, or a learned
    /// rule merged or refused it, recorded.
    fn admit(
        self,
        connection: &Connection,
        positions: &mut Positions,
        invariants: &goodfetch_frontier::Invariants,
        partition_router: Option<&Arc<dyn PartitionRouter>>,
    ) -> rusqlite::Result<(Enqueued, bool)> {
        // Partitioned crawl F3 routing (ADR 0054, ADR 0140): check domain
        // ownership from the partition map built once per map epoch before
        // touching the local Frontier. Zero extra work when `None`.
        if let Some(router) = partition_router
            && let Some(resolved_url) = self.keyed.url_str()
            && let Some((domain_key, target_partition)) = router.route_url(resolved_url)
        {
            if positions.decided.is_none() {
                let payload_json = self
                    .adding
                    .payload
                    .and_then(|p| serde_json::from_str::<Value>(p.json()).ok());
                positions.forwarded.push(ForwardedItem {
                    url: resolved_url.to_owned(),
                    label: self.adding.label.to_owned(),
                    payload: payload_json,
                    method: self.adding.method.clone(),
                    body: self.adding.body.cloned(),
                    key: None,
                    priority: self.adding.priority,
                    forefront: self.adding.forefront,
                    domain_key,
                    target_partition,
                    map_epoch: router.map_epoch(),
                });
            }
            return Ok((
                Enqueued::Added {
                    id: format!("fwd:{target_partition}"),
                    url: resolved_url.to_owned(),
                },
                positions.decided.is_some(),
            ));
        }
        let left = positions.admitting.left();
        let mut admitting = std::mem::take(&mut positions.admitting);
        let answer = goodfetch_frontier::admit_keyed(
            connection,
            invariants,
            (self.given, self.keyed),
            self.entering,
            &mut admitting,
            |url| add(connection, positions, url, self.adding),
        );
        positions.admitting = admitting;
        let enqueued = answer?;
        let again =
            matches!(enqueued, Enqueued::Added { .. }) || positions.admitting.left() != left;
        let Via::Link(suspected) = self.via else {
            return Ok((enqueued, again));
        };
        match &enqueued {
            Enqueued::Added { id, .. } => {
                if let Some(mark) = suspected {
                    trap_links::suspect(connection, invariants.unwritten(), id, mark)?;
                }
            }
            Enqueued::NotAdded {
                reason: NotAddedReason::Duplicate,
                ..
            } => {
                if let Some(revealable) = reaching_again(suspected) {
                    let unwritten = invariants.unwritten();
                    trap_links::seen_again(connection, unwritten, self.keyed, revealable)?;
                }
            }
            Enqueued::NotAdded { .. } => {}
        }
        Ok((enqueued, again))
    }

    /// It, owned, as an attempt's staging keeps a candidate its commit
    /// judges again, within the Run's `invariants`.
    fn kept(self, invariants: &Invariants) -> Request {
        Request {
            invariants: invariants.shared_frontier(),
            partition_router: invariants.partition_router().cloned(),
            given: self.given.to_owned(),
            keyed: self.keyed.clone(),
            from: self.entering.from.cloned(),
            entering: self.entering.depth,
            method: self.adding.method.clone(),
            headers: self.adding.headers.cloned().unwrap_or_default(),
            secret_headers: self.adding.secret_headers.cloned().unwrap_or_default(),
            body: self.adding.body.cloned(),
            label: self.adding.label.to_owned(),
            payload: self.adding.payload.cloned(),
            priority: self.adding.priority,
            forefront: self.adding.forefront,
            depth: self.adding.depth,
            via: self.via,
        }
    }
}

/// What an attempt's staging decided, in the order it decided it, which
/// the attempt's commit applies in place of running the staged admission
/// again (#2245, closing #2069; ADR 0093): each candidate whose judgement
/// wrote to the run file, which the staging rolled back, and each request
/// a link of its page reached again. Any other candidate it answered not
/// added, a plain duplicate or one out of the scope among them, wrote
/// nothing, is decided for good, and is not judged again.
#[derive(Debug)]
pub(crate) enum Decided {
    /// A candidate whose judgement wrote to the run file: a request it
    /// answered `added`, one a bound refused, which the bound counts, or
    /// one a learned rule merged or refused, which the rule records.
    Request(Box<Request>),
    /// A sitemap seed it answered `added`, with the Frontier's invariants
    /// and the domain policy it was admitted under.
    Sitemap(Box<(Arc<goodfetch_frontier::Invariants>, Policy, SitemapSeed)>),
    /// A syndication seed it answered `added`, with the Frontier's invariants
    /// and the domain policy it was admitted under.
    Syndication(Box<(Arc<goodfetch_frontier::Invariants>, Policy, SyndicationSeed)>),
    /// A request the visited set holds that a link of the attempt's page
    /// reached again, seen as `revealable` says (ADR 0035).
    SeenAgain(Box<(Arc<goodfetch_frontier::Invariants>, Keyed, bool)>),
}

/// A candidate an attempt's commit judges again, with all it adds it
/// with: a [`Coming`], owned.
#[derive(Debug)]
pub(crate) struct Request {
    invariants: Arc<goodfetch_frontier::Invariants>,
    partition_router: Option<Arc<dyn PartitionRouter>>,
    given: String,
    keyed: Keyed,
    from: Option<Url>,
    /// The depth it enters the crawl at.
    entering: u32,
    method: HttpMethod,
    headers: BTreeMap<String, String>,
    secret_headers: BTreeMap<String, SecretHeader>,
    body: Option<HttpBody>,
    label: String,
    payload: Option<Arc<Payload>>,
    priority: i64,
    forefront: bool,
    /// Its work item's depth.
    depth: u32,
    via: Via,
}

impl Decided {
    /// The [`PartitionRouter`] carried by this decided admission, if any.
    pub(crate) fn partition_router(&self) -> Option<&Arc<dyn PartitionRouter>> {
        match self {
            Self::Request(request) => request.partition_router.as_ref(),
            Self::Sitemap(_) | Self::Syndication(_) | Self::SeenAgain(_) => None,
        }
    }

    /// Applies it in `connection`'s transaction, at its attempt's commit,
    /// at the position `positions` kept for it. A candidate is judged
    /// again by the part of its admission that needs the Run's state,
    /// which reads the run file as it stands now: a seed that reaches it,
    /// its identity in the visited set, a learned refusal and the Bounds'
    /// counts. It is added, or its refusal counted or recorded, as the
    /// run file now says; a request the staging answered `added` that is
    /// not added is noted in `positions`.
    ///
    /// # Errors
    ///
    /// The run state's.
    pub(crate) fn apply(
        &self,
        connection: &Connection,
        positions: &mut Positions,
    ) -> rusqlite::Result<()> {
        match self {
            Self::Request(request) => {
                let coming = Coming {
                    given: &request.given,
                    keyed: &request.keyed,
                    entering: Entering {
                        from: request.from.as_ref(),
                        depth: request.entering,
                    },
                    adding: Adding {
                        method: &request.method,
                        headers: (!request.headers.is_empty()).then_some(&request.headers),
                        secret_headers: (!request.secret_headers.is_empty())
                            .then_some(&request.secret_headers),
                        body: request.body.as_ref(),
                        label: &request.label,
                        payload: request.payload.as_ref(),
                        priority: request.priority,
                        forefront: request.forefront,
                        depth: request.depth,
                        initial_interval_ms: None,
                    },
                    via: request.via,
                };
                coming
                    .admit(
                        connection,
                        positions,
                        &request.invariants,
                        request.partition_router.as_ref(),
                    )
                    .map(drop)
            }
            Self::Sitemap(seed) => {
                let (invariants, policy, seed) = &**seed;
                admit_sitemap_seed(connection, positions, invariants, policy, seed).map(drop)
            }
            Self::Syndication(seed) => {
                let (invariants, policy, seed) = &**seed;
                admit_syndication_seed(connection, positions, invariants, policy, seed).map(drop)
            }
            Self::SeenAgain(seen) => {
                let (invariants, keyed, revealable) = &**seen;
                trap_links::seen_again(connection, invariants.unwritten(), keyed, *revealable)
            }
        }
    }
}

/// The positions work items are added at, each its ID: after every work
/// item the run file holds and every position reserved for one an attempt
/// staged (ADR 0093), so a staged request keeps the ID its enqueue
/// answered once its attempt commits, and a discarded one leaves a gap.
/// Beside them, what the Frontier admits against beside the run file: an
/// attempt's earlier staged admissions while it stages one more, and the
/// URLs its commit does not add.
#[derive(Debug)]
pub(crate) struct Positions {
    /// The positions the staging of the admission being applied gave each
    /// URL it added.
    kept: BTreeMap<String, u64>,
    /// The URLs of `kept` given their position again.
    used: BTreeSet<String>,
    next: u64,
    /// The positions given since the last [`Positions::taken`], by URL.
    taken: BTreeMap<String, u64>,
    admitting: goodfetch_frontier::Admitting,
    /// How each work item it adds is keyed as it is added, and those it
    /// keyed, in order: an attempt's commit keys its links so (ADR 0138);
    /// `None` leaves them for the delivery to key.
    keyed: Option<(Keys, Vec<Waiting>)>,
    /// What the admission staged now decided, in order, while an attempt
    /// stages: what its commit applies (#2245).
    decided: Option<Vec<Decided>>,
    /// How many work items it added.
    added: u64,
    /// Whether a sitemap seed is among them.
    sitemap_seed: bool,
    /// Remote-Partition items discovered during this admission batch (always
    /// empty for single-run crawls).
    forwarded: Vec<ForwardedItem>,
    /// Whether a syndication seed is among them.
    syndication_seed: bool,
}

impl Positions {
    /// Hands any remote-Partition items collected during this admission batch
    /// to `router` in one call (ADR 0140, F3).
    pub(crate) fn flush_forwarded(&mut self, router: Option<&Arc<dyn PartitionRouter>>) {
        if !self.forwarded.is_empty()
            && let Some(router) = router
        {
            router.forward(std::mem::take(&mut self.forwarded));
        }
    }

    fn mark_syndication_seed(&mut self) {
        self.syndication_seed = true;
    }

    fn apply_adds(&mut self, changed: &mut Changed) -> Vec<Waiting> {
        changed.added += std::mem::take(&mut self.added);
        changed.sitemap_seed |= std::mem::take(&mut self.sitemap_seed);
        changed.syndication_seed |= std::mem::take(&mut self.syndication_seed);
        self.keyed()
    }

    /// The positions after everything the run file `connection` holds,
    /// admitting against the run file alone.
    pub(crate) fn of(connection: &Connection) -> rusqlite::Result<Self> {
        let next: i64 = connection
            .prepare_cached(
                "SELECT max(
                 (SELECT coalesce(max(position), 0) FROM work_items),
                 (SELECT coalesce(max(reserved), 0) FROM work_item_positions)
             ) + 1",
            )
            .and_then(|mut cached| cached.query_row([], |row| row.get(0)))?;
        Ok(Self {
            kept: BTreeMap::new(),
            used: BTreeSet::new(),
            next: u64::try_from(next).unwrap_or(1),
            taken: BTreeMap::new(),
            admitting: goodfetch_frontier::Admitting::RunFile,
            keyed: None,
            decided: None,
            added: 0,
            sitemap_seed: false,
            forwarded: Vec::new(),
            syndication_seed: false,
        })
    }

    /// The same, keying each work item it adds under `keys` as it adds
    /// it: an admission with no attempt, which nothing keys later.
    pub(crate) fn keying(connection: &Connection, keys: Keys) -> rusqlite::Result<Self> {
        Ok(Self {
            keyed: Some((keys, Vec::new())),
            ..Self::of(connection)?
        })
    }

    /// The same, admitting while an attempt stages, against what its
    /// earlier staged admissions did, `earlier`.
    pub(crate) fn staging(
        connection: &Connection,
        earlier: std::sync::Arc<goodfetch_frontier::Staged>,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            admitting: goodfetch_frontier::Admitting::Staging {
                earlier,
                now: goodfetch_frontier::Staged::default(),
            },
            decided: Some(Vec::new()),
            ..Self::of(connection)?
        })
    }

    /// Keeps what `decided` answers, while an attempt stages.
    fn decide(&mut self, decided: impl FnOnce() -> Decided) {
        if let Some(kept) = &mut self.decided {
            kept.push(decided());
        }
    }

    /// What the admission staged now decided, in order, for its attempt's
    /// commit to apply; nothing outside a staging.
    pub(crate) fn decided(&mut self) -> Vec<Decided> {
        self.decided.take().unwrap_or_default()
    }

    /// The same, admitting at an attempt's commit, which notes each URL it
    /// does not add, and keys each work item it adds under `keys`, when
    /// given, as it adds it.
    pub(crate) fn committing(
        connection: &Connection,
        keys: Option<Keys>,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            admitting: goodfetch_frontier::Admitting::Commit {
                refused: Vec::new(),
            },
            keyed: keys.map(|keys| (keys, Vec::new())),
            ..Self::of(connection)?
        })
    }

    /// Each work item it added keyed, in order, as it waits for its
    /// domain's queue.
    pub(crate) fn keyed(&mut self) -> Vec<Waiting> {
        self.keyed
            .as_mut()
            .map(|(_, keyed)| std::mem::take(keyed))
            .unwrap_or_default()
    }

    /// Gives each URL in `kept` the position it holds there from now on,
    /// as what an admission staged before decided is applied.
    pub(crate) fn keeping(&mut self, kept: BTreeMap<String, u64>) {
        self.kept = kept;
        self.used.clear();
        self.taken.clear();
        if let goodfetch_frontier::Admitting::Commit { refused } = &mut self.admitting {
            refused.clear();
        }
    }

    /// The position of the work item added at `url`.
    fn take(&mut self, url: &str) -> u64 {
        if let Some(kept) = self.kept.get(url) {
            self.used.insert(url.to_owned());
            return *kept;
        }
        let position = self.next;
        self.next += 1;
        self.taken.insert(url.to_owned(), position);
        position
    }

    /// The positions given since the last call, by URL.
    pub(crate) fn taken(&mut self) -> BTreeMap<String, u64> {
        std::mem::take(&mut self.taken)
    }

    /// What the staged admission did beside the run file, once it ran, as
    /// the attempt's later admissions read it.
    pub(crate) fn staged(self) -> goodfetch_frontier::Staged {
        match self.admitting {
            goodfetch_frontier::Admitting::Staging { now, .. } => now,
            goodfetch_frontier::Admitting::RunFile
            | goodfetch_frontier::Admitting::Commit { .. } => goodfetch_frontier::Staged::default(),
        }
    }

    /// Each request the admission applied at the commit kept a position
    /// for and did not add, since [`Positions::keeping`]: the ID its
    /// staging answered, its URL and why the commit did not add it.
    pub(crate) fn not_added(&self) -> Vec<NotAddedAtCommit> {
        let goodfetch_frontier::Admitting::Commit { refused } = &self.admitting else {
            return Vec::new();
        };
        refused
            .iter()
            .filter(|refused| !self.used.contains(&refused.url))
            .filter_map(|refused| {
                let id = self.kept.get(&refused.url)?;
                Some(NotAddedAtCommit {
                    id: id.to_string(),
                    url: refused.url.clone(),
                    reason: refused.reason.clone(),
                    duplicate_of: refused.duplicate_of.clone(),
                })
            })
            .collect()
    }

    /// Reserves in the run file every position given so far, so that no
    /// later work item takes one, though none of it is written yet.
    pub(crate) fn reserve(&self, connection: &Connection) -> rusqlite::Result<()> {
        connection
            .prepare_cached(
                "INSERT INTO work_item_positions (id, reserved) VALUES (1, ?1)
             ON CONFLICT (id) DO UPDATE SET reserved = max(reserved, excluded.reserved)",
            )
            .and_then(|mut cached| cached.execute([integer(self.next.saturating_sub(1))]))?;
        Ok(())
    }
}

/// Adds a request to `url`, the URL it is fetched at, as a pending work
/// item at its position from `positions`, its Payload kept apart in the
/// Frontier's own table, and answers its ID, its position.
pub(crate) fn add(
    connection: &Connection,
    positions: &mut Positions,
    url: &Url,
    adding: Adding<'_>,
) -> rusqlite::Result<String> {
    let position = integer(positions.take(url.as_str()));
    let key = positions
        .keyed
        .as_ref()
        .map(|(keys, _)| keys.key(url.as_str()));
    let headers = adding
        .headers
        .filter(|headers| !headers.is_empty())
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let secret_headers = adding
        .secret_headers
        .filter(|headers| !headers.is_empty())
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let initial_interval_ms = adding
        .initial_interval_ms
        .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX));
    let id: String = connection.prepare_cached("INSERT INTO work_items
             (id, position, url, method, headers, secret_headers, body, label, depth, status, attempts, retried_from, lease_epoch, priority, forefront, domain_key, initial_interval_ms)
         VALUES (CAST(?1 AS TEXT), ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', 0, 0, 0, ?9, CASE WHEN ?10 THEN ?1 END, ?11, ?12)
         RETURNING id").and_then(|mut cached| cached.query_row((
            position,
            url.as_str(),
            adding.method.as_str(),
            headers.as_deref(),
            secret_headers.as_deref(),
            adding.body.map(HttpBody::bytes),
            adding.label,
            adding.depth,
            adding.priority,
            adding.forefront,
            key.as_deref(),
            initial_interval_ms,
        ), |row| row.get(0)))?;
    payload::store(connection, &id, adding.payload.map(|payload| &**payload))?;
    positions.added += 1;
    if let (Some(key), Some((_, keyed))) = (key, positions.keyed.as_mut()) {
        keyed.push(Waiting {
            id: id.clone(),
            key,
            priority: adding.priority,
            order: position,
            forefront: adding.forefront,
            lane: if adding.label.is_empty() {
                LANE_SOURCE
            } else {
                LANE_FIRST_VISIT
            },
        });
    }
    Ok(id)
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
        .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
            let is_source: bool = row.get(5)?;
            Ok((
                row.get(0)?,
                Waiting {
                    id: row.get(1)?,
                    key: String::new(),
                    priority: row.get(2)?,
                    order: row.get(3)?,
                    forefront: row.get(4)?,
                    lane: if is_source {
                        LANE_SOURCE
                    } else {
                        LANE_FIRST_VISIT
                    },
                },
            ))
        })?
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
    let row = |row: &rusqlite::Row<'_>| {
        let is_source: bool = row.get(5)?;
        Ok(Waiting {
            id: row.get(0)?,
            key: row.get(1)?,
            priority: row.get(2)?,
            order: row.get(3)?,
            forefront: row.get(4)?,
            lane: if is_source {
                LANE_SOURCE
            } else {
                LANE_FIRST_VISIT
            },
        })
    };
    match key {
        Some(key) => connection
            .prepare_cached(
                "SELECT id, domain_key, priority, position, forefront IS NOT NULL, label = '' FROM work_items
                 WHERE status = 'pending' AND domain_key = ?1
                 ORDER BY forefront DESC, priority DESC, position LIMIT ?2",
            )?
            .query_map((key, bound), row)?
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
            .query_map([bound], row)?
            .collect(),
    }
}

/// Leases each pending work item of `ids`, in that order: each one's
/// attempts and lease epoch go up by one.
pub(crate) fn lease(connection: &Connection, ids: &[String]) -> rusqlite::Result<Vec<Leased>> {
    let mut statement = connection.prepare_cached("UPDATE work_items SET status = 'leased', attempts = attempts + 1, lease_epoch = lease_epoch + 1
         WHERE id = ?1 AND status = 'pending'
         RETURNING id, url, label, attempts, lease_epoch, domain_key, priority, position,
             forefront IS NOT NULL, method, body, attempts - retried_from, headers, initial_interval_ms, secret_headers")?;
    leased_rows(connection, &mut statement, ids)
}

/// Each pending work item of `ids`, in that order, as its next lease takes
/// it: its attempts and lease epoch one up, which [`claim`] then writes.
/// It changes nothing, so it reads on one of the run file's readers.
pub(crate) fn leasable(connection: &Connection, ids: &[String]) -> rusqlite::Result<Vec<Leased>> {
    let mut statement = connection.prepare_cached(
        "SELECT id, url, label, attempts + 1, lease_epoch + 1, domain_key, priority, position,
             forefront IS NOT NULL, method, body, attempts + 1 - retried_from, headers, initial_interval_ms, secret_headers
         FROM work_items WHERE id = ?1 AND status = 'pending'",
    )?;
    leased_rows(connection, &mut statement, ids)
}

/// Each of `added`, the work items a write just added, keyed, in order, as
/// its first lease takes it, read in that write's transaction.
pub(crate) fn leasable_added(
    connection: &Connection,
    added: &[Waiting],
) -> rusqlite::Result<Vec<Leased>> {
    let ids: Vec<String> = added.iter().map(|waiting| waiting.id.clone()).collect();
    let mut rows = leasable(connection, &ids)?;
    // Each waits as it was keyed, which the row holds once its batch does.
    for (leased, waiting) in rows.iter_mut().zip(added) {
        if leased.waiting.id == waiting.id {
            leased.waiting = waiting.clone();
        }
    }
    Ok(rows)
}

/// Each revisit work item of `ids` whose status is ended (`succeeded`,
/// `failed`, `unchanged`), in that order, as its next revisit lease takes it:
/// attempts and lease epoch one up, `tries = 1`, `is_revisit = true`, with its
/// prior revisit schedule state loaded in the same query.
/// Reads on one of the run file's readers without mutating anything.
pub(crate) fn leasable_revisits(
    connection: &Connection,
    ids: &[String],
) -> rusqlite::Result<Vec<Leased>> {
    let mut statement = connection.prepare_cached(
        "SELECT w.id, w.url, w.label, w.attempts + 1, w.lease_epoch + 1, w.domain_key,
                w.priority, w.position, w.forefront IS NOT NULL, w.method, w.body, 1, w.headers,
                w.initial_interval_ms, w.secret_headers
         FROM work_items w
         WHERE w.id = ?1 AND w.status IN ('succeeded', 'failed', 'unchanged')",
    )?;
    let mut prev_stmt = connection.prepare_cached(
        "SELECT interval_ms, last_fetched_at, last_changed_at, signature, etag, last_modified,
                visits, changes, consecutive_gone, last_tier, at_min_floor, floor_at_ms
         FROM revisits WHERE work_item = ?1",
    )?;
    let mut rows = leased_rows(connection, &mut statement, ids)?;
    for row in &mut rows {
        row.is_revisit = true;
        row.revisit_previous_outcome =
            latest_outcome(connection, &row.crawl_request.id)?.map(|o| counted_as(&o.ending));
        if let Some(prev_row) = prev_stmt
            .query_row([&row.crawl_request.id], |r| {
                let opt_u64 = |idx| -> rusqlite::Result<Option<u64>> {
                    Ok(r.get::<_, Option<i64>>(idx)?
                        .map(|v| u64::try_from(v).unwrap_or(0)))
                };
                Ok(goodfetch_frontier::revisit::RevisitRow {
                    work_item: row.crawl_request.id.clone(),
                    identity: row.crawl_request.url.clone(),
                    domain_key: row.waiting.key.clone(),
                    next_visit_at: None,
                    interval_ms: opt_u64(0)?,
                    last_fetched_at: opt_u64(1)?,
                    last_changed_at: opt_u64(2)?,
                    signature: r.get(3)?,
                    etag: r.get(4)?,
                    last_modified: r.get(5)?,
                    visits: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
                    changes: u64::try_from(r.get::<_, i64>(7)?).unwrap_or(0),
                    consecutive_gone: u32::try_from(r.get::<_, i64>(8)?).unwrap_or(0),
                    last_tier: r.get(9)?,
                    at_min_floor: r.get::<_, i64>(10)? != 0,
                    floor_at_ms: opt_u64(11)?,
                })
            })
            .optional()?
        {
            row.revisit_previous = goodfetch_frontier::revisit::PreviousState {
                interval_ms: prev_row.interval_ms,
                visits: prev_row.visits,
                changes: prev_row.changes,
            };
            row.revisit_row = Some(prev_row);
        }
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
        if *revisit {
            let mut revisit_stmt = connection.prepare_cached(
                "UPDATE work_items
                 SET status = 'leased', error_code = NULL, retried_from = attempts,
                     attempts = attempts + 1, lease_epoch = lease_epoch + 1
                 WHERE id = ?1 AND status IN ('succeeded', 'failed', 'unchanged')
                   AND lease_epoch + 1 = ?2",
            )?;
            if revisit_stmt.execute((id, integer(*lease_epoch)))? == 0 {
                unclaimed.push(id.clone());
            } else if let Some(outcome) = latest_outcome(connection, id)? {
                count(connection, &outcome.ending, -1)?;
            }
        } else if pending_stmt.execute((id, integer(*lease_epoch)))? == 0 {
            unclaimed.push(id.clone());
        }
    }
    Ok(unclaimed)
}

/// Each row `statement` answers for each of `ids`, in that order, as a
/// lease of it: its ID, URL, Label, attempts, lease epoch, domain key,
/// priority, position, whether it goes to the forefront, method, body and
/// tries since its latest admission.
fn leased_rows(
    connection: &Connection,
    statement: &mut rusqlite::CachedStatement<'_>,
    ids: &[String],
) -> rusqlite::Result<Vec<Leased>> {
    let mut leased = Vec::with_capacity(ids.len());
    for id in ids {
        let row = statement
            .query_row([id], |row| {
                Ok(Leased {
                    crawl_request: CrawlRequest {
                        id: row.get(0)?,
                        url: row.get(1)?,
                        label: row.get(2)?,
                        payload: None,
                        method: HttpMethod::parse(&row.get::<_, String>(9)?).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                9,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?,
                        headers: row
                            .get::<_, Option<String>>(12)?
                            .map(|json| serde_json::from_str(&json))
                            .transpose()
                            .map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    12,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })?
                            .unwrap_or_default(),
                        body: row.get::<_, Option<Vec<u8>>>(10)?.map(HttpBody::new),
                    },
                    attempt: row.get(3)?,
                    tries: row.get(11)?,
                    lease_epoch: u64::try_from(row.get::<_, i64>(4)?).unwrap_or_default(),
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
                    secret_headers: row
                        .get::<_, Option<String>>(14)?
                        .map(|json| serde_json::from_str(&json))
                        .transpose()
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                14,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?
                        .unwrap_or_default(),
                })
            })
            .optional()?;
        if let Some(mut row) = row {
            row.crawl_request.payload = payload::of_request(connection, &row.crawl_request.id)?;
            row.source = if sitemap::is_fetch(connection, &row.crawl_request.id)? {
                Some(SourceKind::Sitemap)
            } else if syndication::is_fetch(connection, &row.crawl_request.id)? {
                Some(SourceKind::Syndication)
            } else {
                None
            };
            if row.is_source() {
                row.waiting.lane = LANE_SOURCE;
            }
            row.trap_link_suspected = trap_links::suspected(connection, &row.crawl_request.id)?
                == Some(trap_links::Mark::Hidden);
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

/// What an attempt commits: its Records, how its run fetched its
/// document, what it read of its page's fields, the masks that hold the
/// values its Run resolved, and when it ended.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Committed<'a> {
    pub(crate) records: &'a Checked,
    pub(crate) fetched: &'a Fetched,
    pub(crate) fields: &'a FieldsRead,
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

/// Commits an attempt's Records, once, each numbered in its Dataset and
/// naming its Provenance: its request, how its document was fetched and
/// the Clean-up rules the Run holds to; marks its work item succeeded and
/// writes its outcome, ended at `ended_at`, when its lease is the one the
/// run file holds; answers whether it did. Its ending counts in `changed`.
pub(crate) fn commit(
    connection: &Connection,
    id: &str,
    lease_epoch: u64,
    committed: Committed<'_>,
    changed: &mut Changed,
) -> rusqlite::Result<bool> {
    let Committed {
        records,
        fetched,
        fields,
        masks,
        ended_at,
        not_added,
        work,
        keeps_records,
        indexes_records,
        clean_up_rules,
    } = committed;
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(false);
    }
    let counted = if keeps_records {
        commit_records(
            connection,
            id,
            (records, fetched, fields),
            (masks, work, indexes_records),
            clean_up_rules,
            ended_at,
        )?
    } else {
        Vec::new()
    };
    connection
        .prepare_cached(ENDED)
        .and_then(|mut cached| cached.execute((SUCCEEDED, id)))?;
    let nothing_committed = if !keeps_records {
        Some(NothingCommitted::RecordsOff)
    } else if counted.is_empty() {
        Some(NothingCommitted::NonePushed)
    } else if counted.iter().all(|dataset| dataset.committed == 0) {
        Some(NothingCommitted::NoneKept)
    } else {
        None
    };
    write_outcome(
        &mut EndWrite {
            connection,
            ended_at,
            changed,
        },
        id,
        Ending::Succeeded {
            records: counted,
            nothing_committed,
            not_added: not_added.to_vec(),
        },
    )?;
    Ok(true)
}

/// Commits the attempt `id`'s Records, each numbered in its Dataset and
/// naming its Provenance: its request, how its document was fetched and
/// the Clean-up rules the Run holds to, under the Run's masks, counted in
/// `work` and indexed for search when `index`; answers what each Dataset
/// counted.
fn commit_records(
    connection: &Connection,
    id: &str,
    (records, fetched, fields): (&Checked, &Fetched, &FieldsRead),
    (masks, work, index): (&Masks, &CountedWork, bool),
    clean_up_rules: &CleanUpRules,
    ended_at: SystemTime,
) -> rusqlite::Result<Vec<DatasetRecords>> {
    let url = url_of(connection, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let clean_up_rules = clean_up_rules.digest(connection)?;
    let provenance = RecordProvenance {
        request_id: id.to_owned(),
        tier: fetched.tier.clone(),
        encoding: fetched.encoding.clone(),
        origin: fetched.origin.clone(),
        clean_up_rules,
        wall: None,
        payment: None,
        certificate_exception: fetched.certificate_exception.clone(),
        robots_txt: fetched.robots_txt,
        value_transforms: fields.value_transforms.clone(),
        unread_fields: fields.unread.clone(),
    };
    let committing = Committing {
        request_id: id,
        url: &url,
        at: &ended_at,
        provenance: &provenance,
        masks,
        work,
        index,
    };
    goodfetch_dataset::commit(connection, committing, records)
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
    let set = |status: &str, error_code: Option<&str>| {
        connection
            .prepare_cached("UPDATE work_items SET status = ?1, error_code = ?2 WHERE id = ?3")
            .and_then(|mut cached| cached.execute((status, error_code, id)))
    };
    let ending = match unsuccessful {
        Unsuccessful::Retried(failure) => {
            set(PENDING, Some(&failure.code))?;
            keep_error(connection, id, &failure)?;
            return Ok(true);
        }
        Unsuccessful::Failed(failure) => {
            set(FAILED, Some(&failure.code))?;
            Ending::Failed {
                error: keep_error(connection, id, &failure)?,
            }
        }
        Unsuccessful::Skipped { reason, message } => {
            set(SKIPPED, None)?;
            Ending::Skipped { reason, message }
        }
        Unsuccessful::Blocked(cause) => {
            set(BLOCKED, None)?;
            Ending::Blocked { cause }
        }
        Unsuccessful::Unchanged => {
            set(UNCHANGED, None)?;
            Ending::Unchanged
        }
        Unsuccessful::Gone => {
            set(GONE, None)?;
            Ending::Gone
        }
        Unsuccessful::Released => {
            connection
                .prepare_cached(
                    "UPDATE work_items SET status = ?1, attempts = attempts - 1 WHERE id = ?2",
                )
                .and_then(|mut cached| cached.execute((PENDING, id)))?;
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
        let member = connection
            .prepare_cached(
                "SELECT position, status, url, domain_key, coalesce((
                     SELECT kind = ?2 AND json_extract(outcome, '$.reason') = 'duplicate'
                     FROM outcomes WHERE work_item = ?1 ORDER BY position DESC LIMIT 1), 0)
                 FROM work_items WHERE id = ?1",
            )
            .and_then(|mut cached| {
                cached.query_row((id, SKIPPED), |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                })
            })
            .optional()?;
        members.extend(member.map(|member| (id.clone(), member)));
    }
    members.sort_by_key(|(_, (position, ..))| *position);
    let kept = members
        .iter()
        .any(|(_, (_, status, _, _, merged))| status != PENDING && !merged);
    let mut pending = members
        .into_iter()
        .filter(|(_, (_, status, ..))| status == PENDING);
    if !kept {
        pending.next();
    }
    let mut ended = Vec::new();
    for (id, (_, _, url, key, _)) in pending {
        connection
            .prepare_cached(ENDED)
            .and_then(|mut cached| cached.execute((SKIPPED, &id)))?;
        write_outcome(
            write,
            &id,
            Ending::Skipped {
                reason: SkipReason::Duplicate,
                message: None,
            },
        )?;
        ended.push((id, url, key));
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

/// Writes the outcome of the work item `id`, next in commit order, as
/// `write` says, with the errors of its attempts since its previous
/// outcome. Attempts count on across a re-admission, so the attempts of
/// each outcome are the work item's attempts so far.
fn write_outcome(write: &mut EndWrite<'_>, id: &str, ending: Ending) -> rusqlite::Result<()> {
    let (connection, ended_at, changed) = (write.connection, write.ended_at, &mut *write.changed);
    // A sitemap's fetch is no crawl request: its sitemap's counts, or why
    // it could not be read, are its ending (ADR 0102).
    if sitemap::is_fetch(connection, id)? {
        changed.fetches_ended += 1;
        return sitemap::ended(connection, id, &ending);
    }
    if syndication::is_fetch(connection, id)? {
        changed.fetches_ended += 1;
        return syndication::ended(connection, id, &ending);
    }
    let (url, label, depth, attempts): (String, String, u32, u32) = connection
        .prepare_cached("SELECT url, label, depth, attempts FROM work_items WHERE id = ?1")
        .and_then(|mut cached| {
            cached.query_row([id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
        })?;
    let errors = connection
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
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let position: u64 = connection
        .prepare_cached("SELECT coalesce(max(position), 0) + 1 FROM outcomes")
        .and_then(|mut cached| {
            cached.query_row([], |row| {
                Ok(u64::try_from(row.get::<_, i64>(0)?).unwrap_or_default())
            })
        })?;
    let kind = ending.kind();
    // The work item had no counted outcome: it was leased or pending, a
    // re-admission having taken its last one out of the counts.
    count(connection, &ending, 1)?;
    changed.ended.push(counted_as(&ending));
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
    /// Counts the work items `positions` added, and answers them keyed,
    /// in order, as [`Positions::keyed`] does.
    pub(crate) fn adds(&mut self, positions: &mut Positions) -> Vec<Waiting> {
        positions.apply_adds(self)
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
        }
    }
    Ok(())
}

/// How many ended requests one kind of latest outcome and one skip reason,
/// Error code or Block cause (empty for a success) count:
/// `(kind, name, count)`.
pub(crate) type KindCount = (String, String, u64);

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
    let requests = connection
        .prepare_cached(
            "SELECT kind, name, count FROM request_counts WHERE count > 0 ORDER BY kind, name",
        )?
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                u64::try_from(row.get::<_, i64>(2)?).unwrap_or_default(),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let records = connection
        .prepare_cached(
            "SELECT dataset, committed, dropped, rejected FROM record_counts ORDER BY dataset",
        )?
        .query_map([], |row| {
            let count = |at: usize| {
                row.get::<_, i64>(at)
                    .map(|count| u64::try_from(count).unwrap_or_default())
            };
            Ok(DatasetRecords {
                dataset: row.get(0)?,
                committed: count(1)?,
                dropped: count(2)?,
                rejected: count(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((requests, records))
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
        if !matches!(
            outcome.ending,
            Ending::Skipped {
                reason: SkipReason::Duplicate,
                ..
            }
        ) {
            continue;
        }
        connection
            .prepare_cached("UPDATE work_items SET status = ?1 WHERE id = ?2")
            .and_then(|mut cached| cached.execute((PENDING, id)))?;
        count(connection, &outcome.ending, -1)?;
        changed.reopened.push(counted_as(&outcome.ending));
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
        .map(|outcome| {
            serde_json::from_str(&outcome).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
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

/// The Labels of the work items [`readmit`] would re-admit with `blocked`
/// now, each once, in order. A sitemap's fetch, whose Label is the
/// engine's empty one, is none of them.
pub(crate) fn readmitted_labels(
    connection: &Connection,
    blocked: bool,
) -> rusqlite::Result<Vec<String>> {
    let statuses = serde_json::to_string(readmitted(blocked)).expect("invariant: names encode");
    connection
        .prepare_cached(
            "SELECT DISTINCT label FROM work_items
             WHERE status IN (SELECT value FROM json_each(?1)) AND label <> '' ORDER BY label",
        )?
        .query_map([statuses], |row| row.get(0))?
        .collect()
}

/// How many work items [`readmit`] would re-admit with `blocked` now: none
/// in a run file no crawl wrote.
pub(crate) fn readmittable(connection: &Connection, blocked: bool) -> rusqlite::Result<u64> {
    let crawled = connection
        .prepare_cached("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'work_items'")
        .and_then(|mut cached| cached.query_row([], |_| Ok(())))
        .optional()?
        .is_some();
    if !crawled {
        return Ok(0);
    }
    let statuses = serde_json::to_string(readmitted(blocked)).expect("invariant: names encode");
    connection
        .prepare_cached(
            "SELECT COUNT(*) FROM work_items WHERE status IN (SELECT value FROM json_each(?1))",
        )
        .and_then(|mut cached| {
            cached.query_row([statuses], |row| {
                Ok(u64::try_from(row.get::<_, i64>(0)?).unwrap_or_default())
            })
        })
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
    let statuses = serde_json::to_string(readmitted(blocked)).expect("invariant: names encode");
    let mut ids = connection
        .prepare_cached(
            "UPDATE work_items SET status = 'pending', error_code = NULL, retried_from = attempts
             WHERE status IN (SELECT value FROM json_each(?1))
             RETURNING id, position",
        )?
        .query_map([statuses], |row| Ok((row.get::<_, i64>(1)?, row.get(0)?)))?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    ids.sort();
    for (_, id) in &ids {
        // A sitemap's fetch that failed left no outcome and no count.
        match latest_outcome(connection, id)? {
            Some(outcome) => {
                count(connection, &outcome.ending, -1)?;
                changed.reopened.push(counted_as(&outcome.ending));
            }
            None => changed.fetches_reopened += 1,
        }
    }
    Ok(ids.into_iter().map(|(_, id)| id).collect())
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
        .and_then(|mut cached| cached.query_row([PENDING], |row| row.get::<_, i64>(0)))
        .map(|pending| u64::try_from(pending).unwrap_or(0))?;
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
        .and_then(|mut cached| cached.query_row([PENDING, LEASED], |row| row.get::<_, i64>(0)))
        .map(|left| u64::try_from(left).unwrap_or(0))
}

/// Settles every work item still leased when its engine stopped without
/// settling it, on a resume, as [`end`] settles a live attempt that failed
/// with `failure`, ended at `ended_at`: its attempt counted and its error
/// kept, it returns to pending while it has retries left of `retry_max`
/// since its latest admission, and fails otherwise, with its outcome
/// (ADR 0102). Each ending counts in `changed`.
pub(crate) fn recover_leases(
    connection: &Connection,
    failure: &Failure,
    retry_max: u32,
    ended_at: SystemTime,
    changed: &mut Changed,
) -> rusqlite::Result<u64> {
    let lost = connection
        .prepare_cached(
            "SELECT id, lease_epoch, attempts - retried_from <= ?1 FROM work_items
             WHERE status = ?2 ORDER BY position",
        )?
        .query_map((i64::from(retry_max), LEASED), |row| {
            Ok((
                row.get::<_, String>(0)?,
                u64::try_from(row.get::<_, i64>(1)?).unwrap_or_default(),
                row.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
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

/// Checks whether the `partition_domain_state` table exists in `connection`
/// (added by `goodfetch-partitioned-crawl` for per-domain state attachments).
fn has_partition_domain_state_table(connection: &Connection) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'partition_domain_state'",
        )?
        .query_row([], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Exports and removes every pending work item, seen fingerprint (for already
/// handled URLs), and attached per-domain state for each domain key in
/// `domains`, and excludes handed-off domains' non-succeeded outcomes from
/// `request_counts` so this Partition's Completeness counts only the domains it
/// still owned at its end (ADR 0054).
///
/// Must run after the crawl's open Run-state batch has been sealed (ADR 0142).
pub(crate) fn export_and_remove_domains(
    connection: &Connection,
    invariants: &Invariants,
    domains: &[String],
) -> rusqlite::Result<Vec<crate::partition::DomainHandoffSnapshot>> {
    let has_state_table = has_partition_domain_state_table(connection)?;
    let mut snapshots = Vec::with_capacity(domains.len());
    for domain_key in domains {
        let (snapshot, deleted_pending_visits) =
            export_and_remove_one_domain(connection, domain_key, has_state_table)?;
        invariants
            .frontier()
            .forget_visited(&deleted_pending_visits);
        snapshots.push(snapshot);
    }
    Ok(snapshots)
}

/// Lists every distinct domain key currently stored in `work_items` or
/// `partition_domain_state` (after the open Run-state batch has been sealed,
/// ADR 0054 and ADR 0142).
pub(crate) fn distinct_domains(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut domains: BTreeSet<String> = connection
        .prepare_cached(
            "SELECT DISTINCT domain_key FROM work_items
             WHERE domain_key IS NOT NULL AND domain_key <> ''",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    if has_partition_domain_state_table(connection)? {
        let state_domains = connection
            .prepare_cached("SELECT DISTINCT domain_key FROM partition_domain_state")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        domains.extend(state_domains);
    }
    Ok(domains.into_iter().collect())
}

struct PendingHandoffRow {
    id: String,
    url: String,
    method: String,
    body: Option<Vec<u8>>,
    label: String,
    depth: i64,
    priority: i64,
    forefront: Option<i64>,
    visited_identity: Option<String>,
}

fn export_and_remove_one_domain(
    connection: &Connection,
    domain_key: &str,
    has_state_table: bool,
) -> rusqlite::Result<(crate::partition::DomainHandoffSnapshot, Vec<String>)> {
    let pending_rows: Vec<PendingHandoffRow> = connection
        .prepare_cached(
            "SELECT w.id, w.url, w.method, w.body, w.label, w.depth, w.priority, w.forefront,
                    (SELECT v.identity FROM visited AS v WHERE v.crawl_request = w.id LIMIT 1)
             FROM work_items AS w
             WHERE w.domain_key = ?1 AND w.status = 'pending'
             ORDER BY w.position",
        )?
        .query_map([domain_key], |row| {
            Ok(PendingHandoffRow {
                id: row.get(0)?,
                url: row.get(1)?,
                method: row.get(2)?,
                body: row.get(3)?,
                label: row.get(4)?,
                depth: row.get(5)?,
                priority: row.get(6)?,
                forefront: row.get(7)?,
                visited_identity: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut pending = Vec::with_capacity(pending_rows.len());
    for row in pending_rows {
        let payload_val = payload::of_request(connection, &row.id)?;
        let method = HttpMethod::parse(&row.method).unwrap_or_else(|_| HttpMethod::get());
        let body = row.body.map(HttpBody::new);
        let key = row
            .visited_identity
            .as_deref()
            .and_then(goodfetch_frontier::declared_key_of)
            .map(str::to_owned);
        pending.push(crate::partition::DomainHandoffItem {
            url: row.url,
            label: row.label,
            payload: payload_val,
            method,
            body,
            key,
            priority: row.priority,
            forefront: row.forefront.is_some(),
            depth: u32::try_from(row.depth).unwrap_or(0),
            domain_key: domain_key.to_owned(),
        });
    }

    let seen = collect_domain_seen_fingerprints(connection, domain_key)?;
    let domain_state = take_domain_attached_state(connection, domain_key, has_state_table)?;
    let deleted_pending_visits = remove_domain_pending_and_counts(connection, domain_key)?;

    Ok((
        crate::partition::DomainHandoffSnapshot {
            domain_key: domain_key.to_owned(),
            pending,
            seen_fingerprints: seen.into_iter().collect(),
            domain_state,
        },
        deleted_pending_visits,
    ))
}

fn collect_domain_seen_fingerprints(
    connection: &Connection,
    domain_key: &str,
) -> rusqlite::Result<BTreeSet<String>> {
    let mut seen: BTreeSet<String> = connection
        .prepare_cached(
            "SELECT v.identity
             FROM visited AS v
             INNER JOIN work_items AS w ON w.id = v.crawl_request
             WHERE w.domain_key = ?1 AND w.status <> 'pending'",
        )?
        .query_map([domain_key], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let handoff_visits: Vec<String> = connection
        .prepare_cached("SELECT identity FROM visited WHERE crawl_request = 'handoff'")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for identity in handoff_visits {
        if identity.contains(domain_key) {
            seen.insert(identity);
        }
    }
    Ok(seen)
}

fn take_domain_attached_state(
    connection: &Connection,
    domain_key: &str,
    has_state_table: bool,
) -> rusqlite::Result<BTreeMap<String, Value>> {
    let mut domain_state = BTreeMap::new();
    if !has_state_table {
        return Ok(domain_state);
    }
    let rows: Vec<(String, String)> = connection
        .prepare_cached(
            "SELECT area, state_json FROM partition_domain_state WHERE domain_key = ?1",
        )?
        .query_map([domain_key], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (area, json_str) in rows {
        if let Ok(value) = serde_json::from_str::<Value>(&json_str) {
            domain_state.insert(area, value);
        }
    }
    connection
        .prepare_cached("DELETE FROM partition_domain_state WHERE domain_key = ?1")?
        .execute([domain_key])?;
    Ok(domain_state)
}

fn remove_domain_pending_and_counts(
    connection: &Connection,
    domain_key: &str,
) -> rusqlite::Result<Vec<String>> {
    let deleted_pending_visits: Vec<String> = connection
        .prepare_cached(
            "SELECT identity FROM visited WHERE crawl_request IN (
                SELECT id FROM work_items WHERE domain_key = ?1 AND status = 'pending'
             )",
        )?
        .query_map([domain_key], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    connection
        .prepare_cached(
            "DELETE FROM visited WHERE crawl_request IN (
                SELECT id FROM work_items WHERE domain_key = ?1 AND status = 'pending'
             )",
        )?
        .execute([domain_key])?;
    connection
        .prepare_cached(
            "DELETE FROM payloads WHERE request IN (
                SELECT id FROM work_items WHERE domain_key = ?1 AND status = 'pending'
             )",
        )?
        .execute([domain_key])?;
    connection
        .prepare_cached("DELETE FROM work_items WHERE domain_key = ?1 AND status = 'pending'")?
        .execute([domain_key])?;

    let outcome_rows: Vec<String> = connection
        .prepare_cached(
            "SELECT o.outcome
             FROM work_items AS w
             INNER JOIN outcomes AS o ON o.work_item = w.id
             WHERE w.domain_key = ?1
               AND w.status IN ('failed', 'skipped', 'blocked')
               AND o.position = (
                   SELECT MAX(o2.position) FROM outcomes AS o2 WHERE o2.work_item = w.id
               )",
        )?
        .query_map([domain_key], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut decrements: BTreeMap<(String, String), i64> = BTreeMap::new();
    for raw in outcome_rows {
        if let Ok(outcome) = serde_json::from_str::<CrawlRequestOutcome>(&raw) {
            let (kind, name) = counted_as(&outcome.ending);
            *decrements
                .entry((kind.as_str().to_owned(), name))
                .or_insert(0) += 1;
        }
    }
    for ((kind, name), count) in decrements {
        connection
            .prepare_cached(
                "UPDATE request_counts
                 SET count = MAX(0, count - ?1)
                 WHERE kind = ?2 AND name = ?3",
            )?
            .execute((count, kind.as_str(), name.as_str()))?;
    }
    connection
        .prepare_cached("DELETE FROM request_counts WHERE count <= 0")?
        .execute([])?;
    Ok(deleted_pending_visits)
}

/// Installs one handed-off domain's seen fingerprints, pending work items, and
/// per-domain state into the receiving Partition's run file (ADR 0054).
pub(crate) fn install_domain_handoff(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &Invariants,
    snapshot: &crate::partition::DomainHandoffSnapshot,
) -> rusqlite::Result<(Vec<Leased>, Changed)> {
    invariants
        .frontier()
        .install_transferred_visits(connection, &snapshot.seen_fingerprints)?;

    if !snapshot.domain_state.is_empty() && has_partition_domain_state_table(connection)? {
        let mut stmt = connection.prepare_cached(
            "INSERT INTO partition_domain_state (domain_key, area, state_json)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (domain_key, area) DO UPDATE SET state_json = excluded.state_json",
        )?;
        for (area, val) in &snapshot.domain_state {
            let encoded =
                serde_json::to_string(val).expect("invariant: domain state value encodes as JSON");
            stmt.execute((snapshot.domain_key.as_str(), area.as_str(), encoded))?;
        }
    }

    let mut visited_ids = Vec::new();
    for item in &snapshot.pending {
        let Ok(parsed_url) = Url::parse(&item.url) else {
            continue;
        };
        let identity_key = goodfetch_frontier::canonical_identity(
            &parsed_url,
            goodfetch_frontier::Declared {
                method: &item.method,
                body: item.body.as_ref().map(HttpBody::bytes),
                key: item.key.as_deref(),
                keeps_fragment: invariants.keeps_fragment(&item.label),
            },
        );
        let already_visited: bool = connection
            .prepare_cached("SELECT 1 FROM visited WHERE identity = ?1 LIMIT 1")?
            .query_row([identity_key.as_str()], |_| Ok(()))
            .optional()?
            .is_some();
        if already_visited {
            continue;
        }
        let payload_checked = item
            .payload
            .as_ref()
            .map(|v| Arc::new(Payload::of(v.clone(), &CountedWork::default())));
        let adding = Adding {
            method: &item.method,
            headers: None,
            secret_headers: None,
            body: item.body.as_ref(),
            label: &item.label,
            payload: payload_checked.as_ref(),
            priority: item.priority,
            forefront: item.forefront,
            depth: item.depth,
            initial_interval_ms: None,
        };
        let id = add(connection, positions, &parsed_url, adding)?;
        connection
            .prepare_cached(
                "INSERT OR IGNORE INTO visited (identity, crawl_request) VALUES (?1, ?2)",
            )?
            .execute((identity_key.as_str(), id.as_str()))?;
        visited_ids.push(identity_key);
    }
    if !visited_ids.is_empty()
        && let Some(unwritten) = invariants.frontier().unwritten()
    {
        unwritten.note_transferred_visits(&visited_ids);
    }
    let mut changed = Changed::default();
    let added = leasable_added(connection, &changed.adds(positions))?;
    Ok((added, changed.with_sitemaps(connection)?))
}

#[cfg(test)]
mod tests;
