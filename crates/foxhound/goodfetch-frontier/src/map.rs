//! Read-only discovery mapping for `crawl.map` (spec #4753, #4822):
//! evaluates candidates and redirect hops against live Frontier Scope seeds,
//! domain policy, learned rules, visited identities (including unwritten
//! memory), and exact Bounds without writing any row to `work_items`,
//! `visited`, `learned_merges`, or `bounds_*`.
//!
//! Also provides [`MapCollector`] for enforcing sitemap depth, request, byte,
//! and candidate limits independently, distinguishing valid empty sources,
//! failed nested sources, malformed sitemaps, and policy exclusions,
//! preserving every source occurrence and duplicate origin, applying optional
//! zero-cost-when-absent presentation priority, and paginating results under
//! both count and byte bounds.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use goodfetch_engine::egress::{Judgment, Policy, Request, RequestKind, judge};
use goodfetch_engine::response_limits::Limits as ResponseLimits;
use goodfetch_engine::url_pattern::{UnsupportedPattern, UrlPattern};
use goodfetch_protocol::foxhound::frontier::{HttpMethod, NotAddedReason};
use goodfetch_protocol::foxhound::map::{
    AdmissionDecision, CandidateSourceOccurrence, CrawlMapResult, MapCandidate, MapLimits,
    MapOmission, MapOmissionKind, MapPriority, MapSourceKind, MapSourceOutcome, MapSourceStatus,
    MapStatus,
};
use rusqlite::Connection;
use url::Url;

use crate::bounds::Bounds;
use crate::identity::{Declared, Fixed, Seen, seen};
use crate::invariants::{BoundsCheck, Invariants};
use crate::scope::Narrowing;
use crate::sitemap::{self, Document, Refusal};
use crate::unwritten::UnwrittenVisits;
use crate::url::parse;

/// Default maximum sitemap nesting depth when neither request nor `crawl.max_sitemap_nesting` sets one.
pub const DEFAULT_MAX_SITEMAP_DEPTH: u32 = 5;

/// Default maximum sitemap HTTP requests for one map call.
pub const DEFAULT_MAX_SITEMAP_REQUESTS: u64 = 64;

/// Default maximum total uncompressed sitemap bytes read across one map call (10 MiB).
pub const DEFAULT_MAX_SITEMAP_BYTES: u64 = 10 * 1024 * 1024;

/// Default maximum distinct candidates kept in one map call.
pub const DEFAULT_MAX_CANDIDATES: u64 = 10_000;

/// Maximum sample URLs retained per omission kind so omissions stay strictly bounded.
pub const MAX_OMISSION_SAMPLES: usize = 5;

static GET_METHOD: LazyLock<HttpMethod> = LazyLock::new(HttpMethod::get);

/// Concrete, resolved bounds applied to one discovery map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveMapLimits {
    /// Maximum sitemap nesting depth (0 = root sitemaps only).
    pub max_sitemap_depth: u32,
    /// Maximum sitemap HTTP fetches.
    pub max_sitemap_requests: u64,
    /// Maximum cumulative uncompressed sitemap bytes.
    pub max_sitemap_bytes: u64,
    /// Maximum distinct candidates kept.
    pub max_candidates: u64,
}

impl EffectiveMapLimits {
    /// Resolves request overrides against `bounds` and built-in map defaults.
    #[must_use]
    pub fn resolve(requested: MapLimits, bounds: &Bounds) -> Self {
        let default_depth = bounds
            .max_sitemap_nesting
            .and_then(|depth| u32::try_from(depth).ok())
            .unwrap_or(DEFAULT_MAX_SITEMAP_DEPTH);
        Self {
            max_sitemap_depth: requested.max_sitemap_depth.unwrap_or(default_depth),
            max_sitemap_requests: requested
                .max_sitemap_requests
                .unwrap_or(DEFAULT_MAX_SITEMAP_REQUESTS),
            max_sitemap_bytes: requested
                .max_sitemap_bytes
                .unwrap_or(DEFAULT_MAX_SITEMAP_BYTES),
            max_candidates: requested.max_candidates.unwrap_or(DEFAULT_MAX_CANDIDATES),
        }
    }

    /// Converts these effective limits back into the wire [`MapLimits`] representation.
    #[must_use]
    pub const fn to_wire(self) -> MapLimits {
        MapLimits {
            max_sitemap_depth: Some(self.max_sitemap_depth),
            max_sitemap_requests: Some(self.max_sitemap_requests),
            max_sitemap_bytes: Some(self.max_sitemap_bytes),
            max_candidates: Some(self.max_candidates),
        }
    }
}

/// Input to read-only candidate evaluation.
#[derive(Clone, Copy, Debug)]
pub struct MapCandidateInput<'a> {
    /// Raw URL as discovered or submitted.
    pub raw_url: &'a str,
    /// Base URL for resolving relative links; `None` for the seed itself.
    pub base: Option<&'a Url>,
    /// Whether this candidate is the submitted seed (which is not measured against Scope patterns).
    pub is_seed: bool,
    /// Logical crawl depth for Bounds checks (`0` for seed and sitemap entries, `1` for seed HTML links).
    pub depth: u32,
}

/// Outcome of read-only Frontier admission evaluation for one candidate occurrence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvaluatedCandidate {
    /// Resolved URL (or raw URL if parsing failed).
    pub url: String,
    /// Canonical Frontier URL key when parsed.
    pub canonical_url: Option<String>,
    /// Read-only admission verdict.
    pub decision: AdmissionDecision,
    /// Frontier refusal reason when denied.
    pub reason: Option<NotAddedReason>,
    /// Optional extra detail (e.g. `robots_txt` or `robots_txt_unreachable`).
    pub detail: Option<String>,
}

fn denied_candidate(
    url: String,
    canonical_url: Option<String>,
    reason: NotAddedReason,
) -> EvaluatedCandidate {
    EvaluatedCandidate {
        url,
        canonical_url,
        decision: AdmissionDecision::Denied,
        reason: Some(reason),
        detail: None,
    }
}

/// Evaluates `input` against live `connection`, `invariants` (including any
/// attached [`UnwrittenVisits`]), and egress `policy` **without writing any
/// state** to SQLite or unwritten memory.
///
/// Every call observes current Scope seeds, current learned rules in
/// `connection`, current visited identities, and exact live Bounds counts, so
/// rule mutations occurring while a shared lookup is pending take effect on the
/// very next evaluation.
///
/// # Errors
///
/// Returns a SQLite error if the live run state cannot be read.
pub fn evaluate_candidate(
    connection: &Connection,
    invariants: &Invariants,
    policy: &Policy,
    input: MapCandidateInput<'_>,
) -> rusqlite::Result<EvaluatedCandidate> {
    let url = match parse(input.raw_url, input.base) {
        Ok(url) => url,
        Err(reason) => return Ok(denied_candidate(input.raw_url.to_owned(), None, reason)),
    };
    let declared = Declared {
        method: &GET_METHOD,
        body: None,
        key: None,
        keeps_fragment: false,
    };
    let fixed = Fixed::of(&url, declared);
    let url_str = url.as_str().to_owned();
    let canonical_url = Some(fixed.admitted_url_refs(None).0.as_str().to_owned());

    let asked = if input.is_seed {
        None
    } else {
        match invariants.ask_scope(&url, Narrowing::none()) {
            Some(asked) => Some(asked),
            None => {
                return Ok(denied_candidate(
                    url_str,
                    canonical_url,
                    NotAddedReason::OutOfScope,
                ));
            }
        }
    };

    let request = Request {
        url: url.as_str(),
        kind: RequestKind::Fetch,
    };
    if let Judgment::Refused(_) = judge(&request, policy) {
        let reason = match &asked {
            Some(asked) if !invariants.reached(connection, &url, asked, None)? => {
                NotAddedReason::OutOfScope
            }
            _ => NotAddedReason::DomainPolicy,
        };
        return Ok(denied_candidate(url_str, canonical_url, reason));
    }

    if let Some(asked) = &asked
        && !invariants.reached(connection, &url, asked, None)?
    {
        return Ok(denied_candidate(
            url_str,
            canonical_url,
            NotAddedReason::OutOfScope,
        ));
    }

    let mut holding = invariants.unwritten().map(UnwrittenVisits::lock);
    // Pass `None` for held rules so live mutations in `learned_rules` are
    // always observed immediately, even while a shared lookup is pending.
    let identities = fixed.identities(connection, invariants.bounds().learning, None)?;
    if !matches!(
        seen(connection, &identities, None, holding.as_ref())?,
        Seen::New
    ) {
        return Ok(denied_candidate(
            url_str,
            canonical_url,
            NotAddedReason::Duplicate,
        ));
    }

    if let Some(reason) = invariants.rule_refuses_readonly(connection, &fixed)? {
        return Ok(denied_candidate(url_str, canonical_url, reason));
    }

    let (budget_at, shape) = invariants.measure_bounds(&url);
    if let Some(reason) = invariants.check_bounds_readonly(
        connection,
        BoundsCheck {
            depth: u64::from(input.depth),
            budget_at,
            shape: shape.as_ref(),
        },
        holding.as_mut(),
    )? {
        return Ok(denied_candidate(url_str, canonical_url, reason));
    }

    Ok(EvaluatedCandidate {
        url: url_str,
        canonical_url,
        decision: AdmissionDecision::Eligible,
        reason: None,
        detail: None,
    })
}

/// Evaluates one redirect hop read-only against live Scope seeds (when
/// `check_scope` is true), egress `policy`, live learned rules, visited
/// identities, and exact Bounds.
///
/// Writes nothing to `visited` or any other Frontier table, so a redirect chain
/// that fails or is denied at an intermediate hop leaves its final destination
/// completely untouched and `Eligible` for later discovery.
///
/// # Errors
///
/// Returns a SQLite error if the live run state cannot be read.
pub fn evaluate_redirect_hop(
    connection: &Connection,
    invariants: &Invariants,
    policy: &Policy,
    hop_url: &Url,
    check_scope: bool,
) -> rusqlite::Result<EvaluatedCandidate> {
    evaluate_candidate(
        connection,
        invariants,
        policy,
        MapCandidateInput {
            raw_url: hop_url.as_str(),
            base: None,
            is_seed: !check_scope,
            depth: 0,
        },
    )
}

/// Compiled optional presentation-priority rules (zero-cost when absent).
#[derive(Clone, Debug)]
pub struct CompiledPriority {
    rules: Vec<(UrlPattern, i64)>,
}

impl CompiledPriority {
    /// Compiles `priority` when present; returns `Ok(None)` with zero
    /// allocations when absent or empty.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedPattern`] if any rule glob is unsupported.
    pub fn compile(priority: Option<&MapPriority>) -> Result<Option<Self>, UnsupportedPattern> {
        let Some(priority) = priority else {
            return Ok(None);
        };
        let mut rules = Vec::with_capacity(priority.rules.len());
        for rule in &priority.rules {
            rules.push((UrlPattern::glob(&rule.pattern)?, rule.priority));
        }
        Ok(Some(Self { rules }))
    }

    /// Computes the deterministic priority score for `url` by summing matching
    /// rule scores (saturating on overflow).
    #[must_use]
    pub fn score(&self, url: &str) -> i64 {
        let mut total: i64 = 0;
        for (pattern, delta) in &self.rules {
            if pattern.matches(url) {
                total = total.saturating_add(*delta);
            }
        }
        total
    }
}

/// Result of attempting to queue a sitemap URL for fetching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SitemapQueueDecision {
    /// Sitemap is within all limits and has not been queued yet.
    Queue,
    /// Sitemap URL was already queued or processed.
    AlreadySeen,
    /// Sitemap was omitted because a map limit was exhausted.
    Omitted(MapOmissionKind),
}

/// Parsed sitemap outcome under [`MapCollector`]'s independent byte and parse limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SitemapReadOutcome {
    /// Parsed a URL set (possibly empty).
    Entries(Vec<String>),
    /// Parsed a sitemap index (possibly empty).
    Sitemaps(Vec<String>),
    /// Sitemap body was malformed or exceeded sitemaps.org / response limits.
    Malformed(String),
    /// Reading this sitemap would exceed `max_sitemap_bytes`.
    BytesExceeded,
}

#[derive(Debug, Default)]
struct OmissionEntry {
    count: u64,
    limit: Option<u64>,
    sample_urls: Vec<String>,
}

/// Stateful, bounded discovery-map collector enforcing depth, request, byte,
/// and candidate limits independently while preserving duplicate origins and
/// source statuses.
#[derive(Debug)]
pub struct MapCollector {
    limits: EffectiveMapLimits,
    sitemap_requests: u64,
    sitemap_bytes: u64,
    seen_sitemaps: BTreeSet<String>,
    candidates: Vec<MapCandidate>,
    candidate_index: BTreeMap<String, usize>,
    sources_read: Vec<MapSourceStatus>,
    omissions: BTreeMap<MapOmissionKind, OmissionEntry>,
}

impl MapCollector {
    /// Creates a new collector enforcing `limits`.
    #[must_use]
    pub fn new(limits: EffectiveMapLimits) -> Self {
        Self {
            limits,
            sitemap_requests: 0,
            sitemap_bytes: 0,
            seen_sitemaps: BTreeSet::new(),
            candidates: Vec::new(),
            candidate_index: BTreeMap::new(),
            sources_read: Vec::new(),
            omissions: BTreeMap::new(),
        }
    }

    /// Returns the effective limits applied by this collector.
    #[must_use]
    pub const fn limits(&self) -> EffectiveMapLimits {
        self.limits
    }

    /// Returns whether `url` has already been seen as a sitemap source.
    #[must_use]
    pub fn has_seen_sitemap(&self, url: &str) -> bool {
        self.seen_sitemaps.contains(url)
    }

    /// Marks `url` as a seen sitemap source without charging
    /// `max_sitemap_requests`, returning `true` when it was not seen before.
    pub fn mark_sitemap_seen(&mut self, url: &str) -> bool {
        self.seen_sitemaps.insert(url.to_owned())
    }

    /// Checks whether a sitemap at `url` and nesting `depth` can be fetched
    /// under `max_sitemap_depth`, `max_sitemap_requests`, and `max_sitemap_bytes`.
    ///
    /// When omitted by a limit, records both a `LimitOmitted` source status and
    /// a bounded omission entry.
    pub fn try_queue_sitemap(&mut self, url: &str, depth: u32) -> SitemapQueueDecision {
        if !self.seen_sitemaps.insert(url.to_owned()) {
            return SitemapQueueDecision::AlreadySeen;
        }
        if depth > self.limits.max_sitemap_depth {
            self.record_limit_omission(
                MapSourceKind::Sitemap,
                url,
                depth,
                MapOmissionKind::MaxSitemapDepth,
                Some(u64::from(self.limits.max_sitemap_depth)),
                format!(
                    "depth {depth} exceeds max_sitemap_depth {}",
                    self.limits.max_sitemap_depth
                ),
            );
            return SitemapQueueDecision::Omitted(MapOmissionKind::MaxSitemapDepth);
        }
        if self.sitemap_requests >= self.limits.max_sitemap_requests {
            self.record_limit_omission(
                MapSourceKind::Sitemap,
                url,
                depth,
                MapOmissionKind::MaxSitemapRequests,
                Some(self.limits.max_sitemap_requests),
                format!(
                    "sitemap requests reached max_sitemap_requests {}",
                    self.limits.max_sitemap_requests
                ),
            );
            return SitemapQueueDecision::Omitted(MapOmissionKind::MaxSitemapRequests);
        }
        if self.sitemap_bytes >= self.limits.max_sitemap_bytes {
            self.record_limit_omission(
                MapSourceKind::Sitemap,
                url,
                depth,
                MapOmissionKind::MaxSitemapBytes,
                Some(self.limits.max_sitemap_bytes),
                format!(
                    "sitemap bytes reached max_sitemap_bytes {}",
                    self.limits.max_sitemap_bytes
                ),
            );
            return SitemapQueueDecision::Omitted(MapOmissionKind::MaxSitemapBytes);
        }
        self.sitemap_requests = self.sitemap_requests.saturating_add(1);
        SitemapQueueDecision::Queue
    }

    /// Decodes and parses one fetched sitemap body using `sitemap::decode_body`
    /// and `sitemap::parse`, enforcing `max_sitemap_bytes` independently and
    /// recording the exact source status (`Read`, `ValidEmpty`, `Malformed`, or
    /// `LimitOmitted`).
    pub fn read_sitemap_body(
        &mut self,
        url: &str,
        depth: u32,
        body: &[u8],
        response_limits: ResponseLimits,
    ) -> SitemapReadOutcome {
        let plain = match sitemap::decode_body(url, body, response_limits) {
            Ok(plain) => plain,
            Err(Refusal::Unreadable(why)) => {
                self.record_source_malformed(MapSourceKind::Sitemap, url, depth, 0, why.0.clone());
                return SitemapReadOutcome::Malformed(why.0);
            }
            Err(Refusal::Limit(exceeded)) => {
                let message = exceeded.error().message().to_owned();
                self.record_source_malformed(
                    MapSourceKind::Sitemap,
                    url,
                    depth,
                    0,
                    message.clone(),
                );
                return SitemapReadOutcome::Malformed(message);
            }
        };
        let bytes_len = u64::try_from(plain.len()).unwrap_or(u64::MAX);
        if self.sitemap_bytes.saturating_add(bytes_len) > self.limits.max_sitemap_bytes {
            self.record_limit_omission(
                MapSourceKind::Sitemap,
                url,
                depth,
                MapOmissionKind::MaxSitemapBytes,
                Some(self.limits.max_sitemap_bytes),
                format!(
                    "reading {bytes_len} bytes exceeds max_sitemap_bytes {}",
                    self.limits.max_sitemap_bytes
                ),
            );
            return SitemapReadOutcome::BytesExceeded;
        }
        self.sitemap_bytes = self.sitemap_bytes.saturating_add(bytes_len);

        match sitemap::parse(&plain) {
            Ok(Document::Entries { entries, .. }) => {
                let urls: Vec<String> = entries.into_iter().map(|entry| entry.loc).collect();
                let count = u64::try_from(urls.len()).unwrap_or(u64::MAX);
                let outcome = if count == 0 {
                    MapSourceOutcome::ValidEmpty
                } else {
                    MapSourceOutcome::Read
                };
                self.sources_read.push(MapSourceStatus {
                    kind: MapSourceKind::Sitemap,
                    url: url.to_owned(),
                    depth,
                    outcome,
                    candidates_found: count,
                    bytes_read: bytes_len,
                    detail: None,
                });
                SitemapReadOutcome::Entries(urls)
            }
            Ok(Document::Sitemaps(sitemaps)) => {
                let urls: Vec<String> = sitemaps.into_iter().map(|entry| entry.loc).collect();
                let outcome = if urls.is_empty() {
                    MapSourceOutcome::ValidEmpty
                } else {
                    MapSourceOutcome::Read
                };
                self.sources_read.push(MapSourceStatus {
                    kind: MapSourceKind::Sitemap,
                    url: url.to_owned(),
                    depth,
                    outcome,
                    candidates_found: 0,
                    bytes_read: bytes_len,
                    detail: None,
                });
                SitemapReadOutcome::Sitemaps(urls)
            }
            Err(why) => {
                self.record_source_malformed(
                    MapSourceKind::Sitemap,
                    url,
                    depth,
                    bytes_len,
                    why.0.clone(),
                );
                SitemapReadOutcome::Malformed(why.0)
            }
        }
    }

    /// Records a readable non-sitemap source (`RobotsTxt`, `Seed`, `SeedHtml`).
    pub fn record_source_read(
        &mut self,
        kind: MapSourceKind,
        url: &str,
        depth: u32,
        candidates_found: u64,
        bytes_read: u64,
    ) {
        let outcome = if candidates_found == 0 {
            MapSourceOutcome::ValidEmpty
        } else {
            MapSourceOutcome::Read
        };
        self.sources_read.push(MapSourceStatus {
            kind,
            url: url.to_owned(),
            depth,
            outcome,
            candidates_found,
            bytes_read,
            detail: None,
        });
    }

    /// Records a source whose fetch failed.
    pub fn record_source_failed(
        &mut self,
        kind: MapSourceKind,
        url: &str,
        depth: u32,
        detail: String,
    ) {
        self.sources_read.push(MapSourceStatus {
            kind,
            url: url.to_owned(),
            depth,
            outcome: MapSourceOutcome::Failed,
            candidates_found: 0,
            bytes_read: 0,
            detail: Some(detail),
        });
        self.push_omission(MapOmissionKind::SourceFailed, None, url);
    }

    /// Records a source excluded by Scope, domain policy, or robots.txt.
    pub fn record_source_policy_excluded(
        &mut self,
        kind: MapSourceKind,
        url: &str,
        depth: u32,
        detail: String,
    ) {
        self.sources_read.push(MapSourceStatus {
            kind,
            url: url.to_owned(),
            depth,
            outcome: MapSourceOutcome::PolicyExcluded,
            candidates_found: 0,
            bytes_read: 0,
            detail: Some(detail),
        });
        self.push_omission(MapOmissionKind::PolicyExcluded, None, url);
    }

    /// Records a malformed source body.
    pub fn record_source_malformed(
        &mut self,
        kind: MapSourceKind,
        url: &str,
        depth: u32,
        bytes_read: u64,
        detail: String,
    ) {
        self.sources_read.push(MapSourceStatus {
            kind,
            url: url.to_owned(),
            depth,
            outcome: MapSourceOutcome::Malformed,
            candidates_found: 0,
            bytes_read,
            detail: Some(detail),
        });
        self.push_omission(MapOmissionKind::SourceMalformed, None, url);
    }

    /// Records one evaluated candidate occurrence, deduplicating by canonical
    /// URL key while preserving every source occurrence (duplicate origins) and
    /// enforcing `max_candidates` independently.
    ///
    /// Duplicate verdicts merge by precedence `Eligible > Unknown > Denied`, so
    /// a later denied occurrence (such as a homepage self-link at `depth: 1`
    /// under `crawl.max_depth = 0`) never downgrades an already-eligible seed
    /// or sitemap entry, while upgrades (`Denied -> Unknown/Eligible`) apply.
    pub fn record_candidate(
        &mut self,
        evaluated: EvaluatedCandidate,
        occurrence: CandidateSourceOccurrence,
    ) {
        let dedup_key = evaluated
            .canonical_url
            .clone()
            .unwrap_or_else(|| evaluated.url.clone());
        if let Some(&index) = self.candidate_index.get(&dedup_key) {
            let existing = &mut self.candidates[index];
            if decision_rank(evaluated.decision) > decision_rank(existing.decision) {
                existing.decision = evaluated.decision;
                existing.reason = evaluated.reason;
                existing.detail = evaluated.detail;
            }
            existing.sources.push(occurrence);
            return;
        }
        let current = u64::try_from(self.candidates.len()).unwrap_or(u64::MAX);
        if current >= self.limits.max_candidates {
            self.push_omission(
                MapOmissionKind::MaxCandidates,
                Some(self.limits.max_candidates),
                &evaluated.url,
            );
            return;
        }
        let index = self.candidates.len();
        self.candidate_index.insert(dedup_key, index);
        self.candidates.push(MapCandidate {
            url: evaluated.url,
            canonical_url: evaluated.canonical_url,
            decision: evaluated.decision,
            reason: evaluated.reason,
            detail: evaluated.detail,
            sources: vec![occurrence],
            order: current,
            priority_score: None,
        });
    }

    /// Finalizes candidates (applying optional presentation-only priority with
    /// zero work when `None`), computes the exact [`MapStatus`], and builds the
    /// complete [`CrawlMapResult`] ready for optional pagination.
    #[must_use]
    pub fn finish(
        mut self,
        seed_url: String,
        final_seed_url: Option<String>,
        priority: Option<&CompiledPriority>,
    ) -> CrawlMapResult {
        if let Some(priority) = priority {
            let mut scored: Vec<(i64, usize, MapCandidate)> = self
                .candidates
                .into_iter()
                .enumerate()
                .map(|(discovery_order, mut candidate)| {
                    let score = priority.score(&candidate.url);
                    candidate.priority_score = Some(score);
                    (score, discovery_order, candidate)
                })
                .collect();
            scored.sort_by_key(|(score, discovery_order, _)| (Reverse(*score), *discovery_order));
            self.candidates = scored
                .into_iter()
                .enumerate()
                .map(|(idx, (_, _, mut candidate))| {
                    candidate.order = u64::try_from(idx).unwrap_or(u64::MAX);
                    candidate
                })
                .collect();
        }

        let omissions: Vec<MapOmission> = self
            .omissions
            .into_iter()
            .map(|(kind, entry)| MapOmission {
                kind,
                count: entry.count,
                limit: entry.limit,
                sample_urls: entry.sample_urls,
            })
            .collect();

        let status = classify_status(&self.candidates, &self.sources_read, &omissions);

        CrawlMapResult {
            status,
            seed_url,
            final_seed_url,
            candidates: self.candidates,
            sources_read: self.sources_read,
            omissions,
            limits_applied: self.limits.to_wire(),
            next: None,
        }
    }

    fn record_limit_omission(
        &mut self,
        kind: MapSourceKind,
        url: &str,
        depth: u32,
        omission: MapOmissionKind,
        limit: Option<u64>,
        detail: String,
    ) {
        self.sources_read.push(MapSourceStatus {
            kind,
            url: url.to_owned(),
            depth,
            outcome: MapSourceOutcome::LimitOmitted,
            candidates_found: 0,
            bytes_read: 0,
            detail: Some(detail),
        });
        self.push_omission(omission, limit, url);
    }

    fn push_omission(&mut self, kind: MapOmissionKind, limit: Option<u64>, url: &str) {
        let entry = self.omissions.entry(kind).or_default();
        entry.count = entry.count.saturating_add(1);
        if entry.limit.is_none() {
            entry.limit = limit;
        }
        if entry.sample_urls.len() < MAX_OMISSION_SAMPLES
            && !entry.sample_urls.iter().any(|existing| existing == url)
        {
            entry.sample_urls.push(url.to_owned());
        }
    }
}

fn classify_status(
    candidates: &[MapCandidate],
    sources_read: &[MapSourceStatus],
    omissions: &[MapOmission],
) -> MapStatus {
    let truncated = omissions.iter().any(|omission| {
        matches!(
            omission.kind,
            MapOmissionKind::MaxSitemapDepth
                | MapOmissionKind::MaxSitemapRequests
                | MapOmissionKind::MaxSitemapBytes
                | MapOmissionKind::MaxCandidates
        )
    });
    if truncated {
        return MapStatus::Truncated;
    }

    let any_succeeded = sources_read.iter().any(|source| {
        matches!(
            source.outcome,
            MapSourceOutcome::Read | MapSourceOutcome::ValidEmpty
        )
    });
    let any_problem = sources_read.iter().any(|source| {
        matches!(
            source.outcome,
            MapSourceOutcome::Failed
                | MapSourceOutcome::Malformed
                | MapSourceOutcome::PolicyExcluded
        )
    });

    if !any_succeeded && any_problem {
        return MapStatus::Unavailable;
    }
    if any_problem {
        return MapStatus::Partial;
    }
    if candidates.is_empty() {
        return MapStatus::Empty;
    }
    MapStatus::Complete
}

/// Slices one page out of a complete [`CrawlMapResult`] starting at
/// `start_index`, honoring both `limit` (candidate count) and `max_bytes`
/// (serialized candidate byte cap), while preserving `status`, `seed_url`,
/// `final_seed_url`, `sources_read`, `omissions`, `limits_applied`, and each
/// candidate's exact `order`, `sources`, `decision`, `reason`, `detail`, and
/// `priority_score`.
///
/// Returns `(page, next_index)` where `next_index` is `Some(offset)` when more
/// candidates remain.
#[must_use]
pub fn paginate_result(
    full: &CrawlMapResult,
    start_index: usize,
    limit: Option<u32>,
    max_bytes: Option<u64>,
) -> (CrawlMapResult, Option<usize>) {
    let total = full.candidates.len();
    let start = start_index.min(total);
    let max_count = limit
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(total.saturating_sub(start));

    let mut page_candidates = Vec::new();
    let mut used_bytes: u64 = 0;

    for candidate in full.candidates.iter().skip(start).take(max_count) {
        if let Some(byte_cap) = max_bytes {
            let item_bytes = serde_json::to_vec(candidate).map_or(0, |encoded| {
                u64::try_from(encoded.len()).unwrap_or(u64::MAX)
            });
            if !page_candidates.is_empty() && used_bytes.saturating_add(item_bytes) > byte_cap {
                break;
            }
            used_bytes = used_bytes.saturating_add(item_bytes);
        }
        page_candidates.push(candidate.clone());
    }

    let next_index = start.saturating_add(page_candidates.len());
    let next = (next_index < total).then_some(next_index);

    let page = CrawlMapResult {
        status: full.status,
        seed_url: full.seed_url.clone(),
        final_seed_url: full.final_seed_url.clone(),
        candidates: page_candidates,
        sources_read: full.sources_read.clone(),
        omissions: full.omissions.clone(),
        limits_applied: full.limits_applied,
        next: None,
    };
    (page, next)
}

const fn decision_rank(decision: AdmissionDecision) -> u8 {
    match decision {
        AdmissionDecision::Denied => 0,
        AdmissionDecision::Unknown => 1,
        AdmissionDecision::Eligible => 2,
    }
}

#[cfg(test)]
mod tests;
