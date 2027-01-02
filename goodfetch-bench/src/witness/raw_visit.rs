//! Independent raw-visit witness evaluator for both sides of the aggregation
//! boundary (`#4776`).
//!
//! Verifies normalized identities, HTTP status, and exact multiplicity against
//! a deterministic server-side Proving ground graph under the declared policy
//! at both `< 1,000` pages (full `ReceivedRequests` log, e.g. 999 pages) and
//! `>= 1,000` pages (`--benchmark-observations` aggregated counters +
//! independent commutative 256-bit digests for documents and redirect sources).
//!
//! Also provides [`RawOutcomesDrainState`] to paginate Foxhound's `run.outcomes`
//! RPC without requiring article Records, and reports unsupported witnesses as
//! [`WitnessEligibility::Ineligible`].
//!
//! Size: one concern, the independent raw-visit witness (expected server graph,
//! client/server verification across the aggregation boundary, `run.outcomes`
//! pagination, and unit tests).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use goodfetch_test_support::{OWN_TARGETS, ReceivedRequests};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use url::Url;

use crate::adapter::AdapterItem;
use crate::types::{DeliveryTiming, WitnessEligibility, is_lower_hex_256};

/// Wire mode tag emitted by `goodfetch-proving-ground --benchmark-observations`.
const OBSERVATIONS_MODE_BENCHMARK_COUNTERS: &str = "benchmark_counters";

/// Domain separator mirrored from `proving-ground/src/observation/benchmark.rs`
/// for the client-independent commutative 256-bit `200` case-visit digest.
pub const CASE_200_VISIT_DIGEST_DOMAIN: &[u8] = b"goodfetch.proving_ground.case_200_visit.v1\0";
const CASE_301_VISIT_DIGEST_DOMAIN: &[u8] = b"goodfetch.proving_ground.case_301_visit.v1\0";

/// Number of domains in the Proving ground `polite` multi-domain site
/// (`proving-ground/src/crawl/comparison.rs::DOMAINS`).
pub(crate) const POLITE_DOMAINS: u64 = 1_000;

/// Error returned when an independent server-side graph cannot be constructed
/// for the requested scenario / seed URL, marking the witness ineligible.
#[non_exhaustive]
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum UnsupportedWitnessError {
    /// Seed URL could not be parsed or had no host.
    #[error("unsupported raw-visit witness: invalid seed URL `{seed_url}` ({detail})")]
    InvalidSeedUrl {
        /// Original seed URL from the trial spec.
        seed_url: String,
        /// Parse failure detail.
        detail: String,
    },
    /// Seed URL does not name a supported deterministic Proving ground graph.
    #[error("unsupported raw-visit witness: {detail}")]
    UnsupportedGraph {
        /// Why the graph cannot be verified independently.
        detail: String,
    },
}

/// Normalized `(host, target)` visit identity independent of ephemeral loopback
/// ports, host casing, trailing DNS dots, and client-only URL fragments.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NormalizedIdentity {
    /// Lowercase hostname without port or trailing dot.
    pub host: String,
    /// Path (and optional query), never including `#fragment`.
    pub target: String,
}

impl NormalizedIdentity {
    /// Constructs a normalized identity from explicit `(host, target)` strings.
    #[must_use]
    pub fn from_parts(host: &str, target: &str) -> Self {
        Self {
            host: normalize_host(host),
            target: normalize_target(target),
        }
    }

    /// Parses and normalizes a full HTTP(S) URL string.
    ///
    /// # Errors
    ///
    /// Returns a descriptive error string if `raw_url` is not a valid HTTP(S) URL
    /// with a hostname.
    pub fn parse_url(raw_url: &str) -> Result<Self, String> {
        let parsed =
            Url::parse(raw_url).map_err(|err| format!("invalid visit URL `{raw_url}`: {err}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!(
                "unsupported visit URL scheme `{}` in `{raw_url}`",
                parsed.scheme()
            ));
        }
        Self::from_url(&parsed)
    }

    fn from_url(parsed: &Url) -> Result<Self, String> {
        let Some(host) = parsed.host_str() else {
            return Err(format!("visit URL `{parsed}` missing hostname"));
        };
        let mut target = if parsed.path().is_empty() {
            "/".to_owned()
        } else {
            parsed.path().to_owned()
        };
        if let Some(query) = parsed.query() {
            target.push('?');
            target.push_str(query);
        }
        Ok(Self {
            host: normalize_host(host),
            target,
        })
    }

    /// Formats the identity as `{host}{target}` for diagnostics.
    #[must_use]
    pub fn display_key(&self) -> String {
        format!("{}{}", self.host, self.target)
    }
}

/// Validate the trial transport before deriving a port-independent visit key.
pub(super) fn trial_http_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|err| format!("invalid trial URL: {err}"))?;
    if url.scheme() != "http" || !url.username().is_empty() || url.password().is_some() {
        return Err("trial URL must use HTTP without credentials".to_owned());
    }
    Ok(url)
}

/// Normalizes an HTTP `Host` header or `:authority` into lowercase without
/// port or trailing dot.
#[must_use]
pub fn normalize_host(authority: &str) -> String {
    let trimmed = authority.trim();
    let without_port = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        trimmed.rsplit_once(':').map_or(trimmed, |(name, _)| name)
    };
    without_port.trim_end_matches('.').to_ascii_lowercase()
}

/// Normalizes a request target path/query by stripping fragments and ensuring a
/// leading `/`.
#[must_use]
pub fn normalize_target(raw_target: &str) -> String {
    let no_frag = raw_target
        .split_once('#')
        .map_or(raw_target, |(before, _)| before);
    if no_frag.is_empty() {
        "/".to_owned()
    } else if no_frag.starts_with('/') {
        no_frag.to_owned()
    } else {
        format!("/{no_frag}")
    }
}

/// Deterministic server-side graph and policy contract for a raw crawl trial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedRawGraph {
    /// Scenario name (`raw`, `polite`, `realistic`, etc.).
    pub scenario: String,
    /// Declared robots.txt policy for this trial.
    pub respect_robots: bool,
    /// Expected number of distinct `200` page visits.
    pub expected_pages: u64,
    /// Exact expected `200` visits (each with multiplicity 1).
    pub expected_200: BTreeSet<NormalizedIdentity>,
    /// Declared server-side `301` redirect aliases (`source -> destination`).
    pub redirect_aliases: BTreeMap<NormalizedIdentity, NormalizedIdentity>,
    /// Expected `200` count per normalized host.
    pub expected_host_200_counts: BTreeMap<String, u64>,
    /// Expected commutative 256-bit `case_200_visit_digest` per host.
    pub expected_host_200_digests: BTreeMap<String, String>,
    /// Expected aggregate commutative 256-bit `case_200_visit_digest`.
    pub expected_total_200_digest: String,
    /// Ephemeral trial port, deliberately excluded from visit digests.
    trial_port: Option<u16>,
    /// Only the runner can carry site answers over from the same warm session.
    cached_policies: BTreeSet<String>,
}

impl ExpectedRawGraph {
    /// Constructs the independent server-side graph from `(scenario, seed_url,
    /// expected_pages, respect_robots)`.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedWitnessError`] when the seed URL does not match a
    /// supported deterministic Proving ground graph or `expected_pages == 0`.
    pub fn from_spec(
        scenario: &str,
        seed_url: &str,
        expected_pages: u64,
        respect_robots: bool,
    ) -> Result<Self, UnsupportedWitnessError> {
        Self::with_article_samples(scenario, seed_url, expected_pages, respect_robots, &[])
    }

    pub(super) fn with_article_samples(
        scenario: &str,
        seed_url: &str,
        expected_pages: u64,
        respect_robots: bool,
        samples: &[u64],
    ) -> Result<Self, UnsupportedWitnessError> {
        if expected_pages == 0 {
            return Err(UnsupportedWitnessError::UnsupportedGraph {
                detail: "expected_pages must be >= 1".to_owned(),
            });
        }
        let invalid_seed = |detail| UnsupportedWitnessError::InvalidSeedUrl {
            seed_url: seed_url.to_owned(),
            detail,
        };
        let seed = trial_http_url(seed_url).map_err(invalid_seed)?;
        let seed_id = NormalizedIdentity::from_url(&seed).map_err(invalid_seed)?;
        let (site_size, seed_page) = parse_site_path(&seed_id.target).ok_or_else(|| {
            UnsupportedWitnessError::UnsupportedGraph {
                detail: format!(
                    "seed target `{}` on host `{}` is not a deterministic `/sites/<size>/<page>` Proving ground graph",
                    seed_id.target, seed_id.host
                ),
            }
        })?;
        if seed_page != 1 {
            return Err(UnsupportedWitnessError::UnsupportedGraph {
                detail: format!(
                    "seed target `{}` must start at page 1 of `/sites/{site_size}/1`",
                    seed_id.target
                ),
            });
        }
        if site_size != expected_pages {
            return Err(UnsupportedWitnessError::UnsupportedGraph {
                detail: format!(
                    "seed graph size `{site_size}` does not match declared expected_pages `{expected_pages}`"
                ),
            });
        }

        let mut builder = GraphBuilder::default();
        populate_graph_for_host(&seed_id.host, expected_pages, &mut builder)?;
        // A sample contributes another GET to the digest, never another
        // distinct page or client record.
        for page in samples {
            let id = NormalizedIdentity::from_parts(
                "article.localhost",
                &format!("/sites/{expected_pages}/{page}"),
            );
            if !builder.expected_200.contains(&id) {
                return Err(UnsupportedWitnessError::UnsupportedGraph {
                    detail: format!("auto-tier sample outside article site: {page}"),
                });
            }
            builder.record_200(id);
        }

        Ok(builder.finish(scenario, respect_robots, seed.port_or_known_default()))
    }

    pub(super) fn client_identity(&self, raw_url: &str) -> Result<NormalizedIdentity, String> {
        let url = trial_http_url(raw_url)?;
        let id = NormalizedIdentity::from_url(&url)?;
        if url.port_or_known_default() != self.trial_port
            || !self.expected_host_200_counts.contains_key(&id.host)
        {
            return Err(format!("visit URL `{url}` is outside the trial origins"));
        }
        Ok(id)
    }

    /// The page-load contract includes the document and all 150 same-origin
    /// resources. The workload still delivers exactly one document.
    pub(crate) fn page_load() -> Self {
        let mut builder = GraphBuilder::default();
        builder.record_200(NormalizedIdentity::from_parts("page-load.test", "/plain"));
        for (prefix, extension, count) in [
            ("script", "js", 40),
            ("image", "gif", 60),
            ("font", "woff2", 10),
            ("style", "css", 40),
        ] {
            for index in 1..=count {
                builder.record_200(NormalizedIdentity {
                    host: "page-load.test".to_owned(),
                    target: format!("/assets/{prefix}-{index}.{extension}"),
                });
            }
        }
        builder.finish("browser", false, None)
    }

    /// Resolves a client-reported `200` identity through declared server-side
    /// redirects so both admitted-URL reporters (e.g. Foxhound `run.outcomes`)
    /// and final-URL reporters (e.g. Spider, Scrapy, Crawlee) normalize to the
    /// same canonical identity.
    #[must_use]
    pub fn canonicalize_client_200(&self, id: &NormalizedIdentity) -> NormalizedIdentity {
        self.redirect_aliases
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.clone())
    }

    /// Returns whether `target` is forbidden under the declared policy.
    #[must_use]
    pub fn is_forbidden_target(&self, target: &str) -> bool {
        let path_only = target.split_once('?').map_or(target, |(p, _)| p);
        if path_only == "/robots.txt" {
            return !self.respect_robots;
        }
        if path_only.ends_with("/private") || path_only.contains("/restricted-") {
            return true;
        }
        false
    }

    /// Number of declared `301` redirect hops in this graph.
    #[must_use]
    pub fn expected_301_count(&self) -> u64 {
        self.redirect_aliases.len() as u64
    }
}

#[derive(Default)]
struct GraphBuilder {
    expected_200: BTreeSet<NormalizedIdentity>,
    redirect_aliases: BTreeMap<NormalizedIdentity, NormalizedIdentity>,
    host_counts: BTreeMap<String, u64>,
    host_lanes: BTreeMap<String, [u64; 4]>,
    total_lanes: [u64; 4],
}

impl GraphBuilder {
    fn finish(
        self,
        scenario: &str,
        respect_robots: bool,
        trial_port: Option<u16>,
    ) -> ExpectedRawGraph {
        ExpectedRawGraph {
            scenario: scenario.to_owned(),
            respect_robots,
            expected_pages: self.expected_200.len() as u64,
            expected_200: self.expected_200,
            redirect_aliases: self.redirect_aliases,
            expected_host_200_counts: self.host_counts,
            expected_host_200_digests: self
                .host_lanes
                .into_iter()
                .map(|(host, lanes)| (host, format_digest_lanes(lanes)))
                .collect(),
            expected_total_200_digest: format_digest_lanes(self.total_lanes),
            trial_port,
            cached_policies: BTreeSet::new(),
        }
    }

    fn record_200(&mut self, id: NormalizedIdentity) {
        let lanes = case_200_visit_digest_lanes(&id.host, &id.target);
        *self.host_counts.entry(id.host.clone()).or_default() += 1;
        let host_entry = self.host_lanes.entry(id.host.clone()).or_insert([0; 4]);
        for (acc, delta) in host_entry.iter_mut().zip(lanes) {
            *acc = acc.wrapping_add(delta);
        }
        for (acc, delta) in self.total_lanes.iter_mut().zip(lanes) {
            *acc = acc.wrapping_add(delta);
        }
        self.expected_200.insert(id);
    }
}

fn populate_graph_for_host(
    host: &str,
    expected_pages: u64,
    builder: &mut GraphBuilder,
) -> Result<(), UnsupportedWitnessError> {
    match host {
        "realistic.localhost" => {
            for page in 1..=expected_pages {
                let id = NormalizedIdentity {
                    host: "realistic.localhost".to_owned(),
                    target: format!("/sites/{expected_pages}/{page}"),
                };
                if page % 10 == 7 {
                    let source = NormalizedIdentity {
                        host: "realistic.localhost".to_owned(),
                        target: format!("/sites/{expected_pages}/moved/{page}"),
                    };
                    builder.redirect_aliases.insert(source, id.clone());
                }
                builder.record_200(id);
            }
        }
        "polite-1.localhost" => {
            for page in 1..=expected_pages {
                let domain = (page - 1) % POLITE_DOMAINS + 1;
                builder.record_200(NormalizedIdentity {
                    host: format!("polite-{domain}.localhost"),
                    target: format!("/sites/{expected_pages}/{page}"),
                });
            }
        }
        known @ ("rendered.localhost" | "article.localhost" | "scale.test") => {
            for page in 1..=expected_pages {
                builder.record_200(NormalizedIdentity {
                    host: known.to_owned(),
                    target: format!("/sites/{expected_pages}/{page}"),
                });
            }
        }
        other => {
            return Err(UnsupportedWitnessError::UnsupportedGraph {
                detail: format!(
                    "host `{other}` has no independent server-side raw-visit graph definition"
                ),
            });
        }
    }
    Ok(())
}

fn parse_site_path(target: &str) -> Option<(u64, u64)> {
    let path_only = target.split_once('?').map_or(target, |(p, _)| p);
    let rest = path_only.strip_prefix("/sites/")?;
    let (size_raw, page_raw) = rest.split_once('/')?;
    if page_raw.contains('/') {
        return None;
    }
    let size = size_raw.parse::<u64>().ok()?;
    let page = page_raw.parse::<u64>().ok()?;
    (size > 0 && page >= 1 && page <= size).then_some((size, page))
}

/// Computes the four 64-bit SHA-256 lanes for one `200` case-visit `(host,
/// target)`, matching `proving-ground/src/observation/benchmark.rs` bit-for-bit.
#[must_use]
pub fn case_200_visit_digest_lanes(host: &str, target: &str) -> [u64; 4] {
    case_visit_digest_lanes(host, target, 200)
}

fn case_visit_digest_lanes(host: &str, target: &str, status: u16) -> [u64; 4] {
    let mut hasher = Sha256::new();
    hasher.update(if status == 301 {
        CASE_301_VISIT_DIGEST_DOMAIN
    } else {
        CASE_200_VISIT_DIGEST_DOMAIN
    });
    hasher.update((host.len() as u64).to_be_bytes());
    hasher.update(host.as_bytes());
    hasher.update((target.len() as u64).to_be_bytes());
    hasher.update(target.as_bytes());
    hasher.update(status.to_be_bytes());
    let digest = hasher.finalize();
    [
        u64::from_be_bytes(digest[0..8].try_into().expect("invariant: 8 bytes")),
        u64::from_be_bytes(digest[8..16].try_into().expect("invariant: 8 bytes")),
        u64::from_be_bytes(digest[16..24].try_into().expect("invariant: 8 bytes")),
        u64::from_be_bytes(digest[24..32].try_into().expect("invariant: 8 bytes")),
    ]
}

/// Formats four 64-bit rolling digest lanes as lowercase 64-char hex.
#[must_use]
pub fn format_digest_lanes(lanes: [u64; 4]) -> String {
    let mut hex = String::with_capacity(64);
    for lane in lanes {
        let _ = write!(hex, "{lane:016x}");
    }
    hex
}

/// Independent verification verdict for client-materialized raw visits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawClientVerdict {
    /// Whether client-side materialized visits exactly match the graph & policy.
    pub ok: bool,
    /// Distinct expected `200` identities delivered at least once.
    pub verified_distinct_pages: u64,
    /// Extra duplicate `200` deliveries beyond multiplicity 1.
    pub duplicate_visits: u64,
    /// Expected identities missing from client delivery.
    pub missing_identities: u64,
    /// Unexpected identities not belonging to the declared graph.
    pub unexpected_identities: u64,
    /// Forbidden requests observed in client items.
    pub forbidden_requests: u64,
    /// Client items carrying non-200 error statuses or invalid URLs.
    pub error_items: u64,
    /// Diagnostic explanation when `ok == false`.
    pub failure_reason: Option<String>,
}

fn count_only_client_verdict(expected_pages: u64, reported_pages: u64) -> RawClientVerdict {
    RawClientVerdict {
        ok: false,
        verified_distinct_pages: 0,
        duplicate_visits: 0,
        missing_identities: expected_pages,
        unexpected_identities: 0,
        forbidden_requests: 0,
        error_items: 0,
        failure_reason: Some(format!(
            "client raw-visit witness rejected count-only adapter: reported {reported_pages} page(s) with 0 materialized items"
        )),
    }
}

/// Verifies client-materialized raw visit items against `graph` without
/// requiring article Records (`title`, `main_text`, and `format` are optional).
#[must_use]
pub fn verify_raw_client_items(
    graph: &ExpectedRawGraph,
    items: &[AdapterItem],
    reported_pages: u64,
    site_confirmed: bool,
) -> RawClientVerdict {
    if items.is_empty() && reported_pages > 0 {
        return count_only_client_verdict(graph.expected_pages, reported_pages);
    }

    let mut counts: BTreeMap<NormalizedIdentity, u64> = BTreeMap::new();
    let mut unexpected_identities = 0_u64;
    let mut forbidden_requests = 0_u64;
    let mut error_items = 0_u64;
    let mut sample_issues: Vec<String> = Vec::new();

    for item in items {
        let id = match graph.client_identity(&item.url) {
            Ok(id) => id,
            Err(err) => {
                error_items += 1;
                push_sample(&mut sample_issues, err);
                continue;
            }
        };
        if graph.is_forbidden_target(&id.target) {
            forbidden_requests += 1;
            push_sample(
                &mut sample_issues,
                format!(
                    "forbidden visit `{}` (status {})",
                    id.display_key(),
                    item.status
                ),
            );
            continue;
        }
        if OWN_TARGETS.contains(&id.target.as_str()) {
            continue;
        }
        if item.status == 301 {
            if !graph.redirect_aliases.contains_key(&id) {
                unexpected_identities += 1;
                push_sample(
                    &mut sample_issues,
                    format!("unexpected 301 redirect `{}`", id.display_key()),
                );
            }
            continue;
        }
        if item.status != 200 && !(site_confirmed && item.status == 0) {
            error_items += 1;
            push_sample(
                &mut sample_issues,
                format!(
                    "unexpected status {} for `{}`",
                    item.status,
                    id.display_key()
                ),
            );
            continue;
        }
        let canonical = graph.canonicalize_client_200(&id);
        if !graph.expected_200.contains(&canonical) {
            unexpected_identities += 1;
            push_sample(
                &mut sample_issues,
                format!("unexpected 200 visit `{}`", canonical.display_key()),
            );
            continue;
        }
        *counts.entry(canonical).or_default() += 1;
    }

    let tally = tally_expected_multiplicity(&graph.expected_200, &counts, &mut sample_issues);
    let ok = reported_pages == graph.expected_pages
        && tally.missing == 0
        && tally.duplicates == 0
        && unexpected_identities == 0
        && forbidden_requests == 0
        && error_items == 0;
    let failure_reason = if ok {
        None
    } else {
        let detail = format_sample_issues(&sample_issues);
        Some(format!(
            "client raw-visit witness failed: verified={}/{}, reported={reported_pages}, missing={}, duplicates={}, unexpected={unexpected_identities}, forbidden={forbidden_requests}, errors={error_items}{detail}",
            tally.verified_distinct, graph.expected_pages, tally.missing, tally.duplicates
        ))
    };

    RawClientVerdict {
        ok,
        verified_distinct_pages: tally.verified_distinct,
        duplicate_visits: tally.duplicates,
        missing_identities: tally.missing,
        unexpected_identities,
        forbidden_requests,
        error_items,
        failure_reason,
    }
}

struct MultiplicityTally {
    verified_distinct: u64,
    duplicates: u64,
    missing: u64,
}

fn tally_expected_multiplicity(
    expected_200: &BTreeSet<NormalizedIdentity>,
    observed_counts: &BTreeMap<NormalizedIdentity, u64>,
    sample_issues: &mut Vec<String>,
) -> MultiplicityTally {
    let mut verified_distinct = 0_u64;
    let mut duplicates = 0_u64;
    let mut missing = 0_u64;
    for expected in expected_200 {
        match observed_counts.get(expected).copied().unwrap_or(0) {
            0 => {
                missing += 1;
                push_sample(
                    sample_issues,
                    format!("missing `{}`", expected.display_key()),
                );
            }
            1 => {
                verified_distinct += 1;
            }
            multiplicity => {
                verified_distinct += 1;
                duplicates += multiplicity - 1;
                push_sample(
                    sample_issues,
                    format!("duplicate `{}` (x{multiplicity})", expected.display_key()),
                );
            }
        }
    }
    MultiplicityTally {
        verified_distinct,
        duplicates,
        missing,
    }
}

fn format_sample_issues(sample_issues: &[String]) -> String {
    if sample_issues.is_empty() {
        String::new()
    } else {
        format!(" ({})", sample_issues.join("; "))
    }
}

/// Observation mode consumed on the server side of the aggregation boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerObservationKind {
    /// Full per-request log (`< 1,000` pages).
    FullRequestLog,
    /// Aggregated lock-free counters and case visit digests (`>= 1,000` pages).
    AggregatedCounters,
    /// Unsupported or missing server observation payload.
    Unsupported,
}

/// Independent verification verdict for server-side Proving ground observations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawServerVerdict {
    /// Whether the server observation witness is eligible.
    pub eligibility: WitnessEligibility,
    /// Which side of the aggregation boundary was evaluated.
    pub observation_kind: ServerObservationKind,
    /// Whether server-side requests exactly match the graph & policy.
    pub ok: bool,
    /// Verified `200` page count on the server side.
    pub verified_pages: u64,
    /// Forbidden requests observed on the server side.
    pub forbidden_requests: u64,
    /// Diagnostic explanation when `ok == false` or ineligible.
    pub failure_reason: Option<String>,
}

impl RawServerVerdict {
    fn ineligible(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            eligibility: WitnessEligibility::Ineligible {
                reason: reason.clone(),
            },
            observation_kind: ServerObservationKind::Unsupported,
            ok: false,
            verified_pages: 0,
            forbidden_requests: 0,
            failure_reason: Some(reason),
        }
    }
}

/// Reject a correct-looking article delivered after extra, missing or substituted requests.
/// A missing site witness is distinct from a measured adapter failure.
pub(crate) fn verify_extraction_requests(
    spec: &crate::adapter::AdapterTrialSpec,
    observations: Option<&Value>,
) -> RawServerVerdict {
    match ExpectedRawGraph::from_spec(
        &spec.scenario,
        &spec.seed_url,
        spec.expected_pages,
        spec.respect_robots,
    ) {
        Ok(graph)
            if graph
                .expected_200
                .iter()
                .all(|id| id.host == "article.localhost") =>
        {
            verify_raw_server_observations(&graph, observations)
        }
        Ok(_) => RawServerVerdict::ineligible("extraction must use the article graph"),
        Err(err) => RawServerVerdict::ineligible(err.to_string()),
    }
}

/// Verifies server-side Proving ground observations against `graph` on both
/// sides of the aggregation boundary (`< 1,000` full request log and `>= 1,000`
/// `benchmark_counters` with document and redirect visit digests).
#[must_use]
pub fn verify_raw_server_observations(
    graph: &ExpectedRawGraph,
    observations: Option<&Value>,
) -> RawServerVerdict {
    let Some(obs) = observations else {
        return RawServerVerdict::ineligible(
            "raw-visit server witness ineligible: missing Proving ground observations",
        );
    };
    if obs
        .get("unrecorded_requests")
        .is_some_and(|count| count.as_u64() != Some(0))
    {
        return RawServerVerdict::ineligible("incomplete Proving ground request log");
    }
    if let Ok(received) = ReceivedRequests::read(obs) {
        return verify_full_server_requests(graph, &received);
    }
    if obs.get("mode").and_then(Value::as_str) == Some(OBSERVATIONS_MODE_BENCHMARK_COUNTERS) {
        return verify_aggregated_server_counters(graph, obs);
    }
    RawServerVerdict::ineligible(
        "raw-visit server witness ineligible: unrecognized Proving ground observation payload",
    )
}

fn verify_full_server_requests(
    graph: &ExpectedRawGraph,
    received: &ReceivedRequests,
) -> RawServerVerdict {
    let mut tally = FullRequestCounts::default();
    let mut robots = BTreeMap::<String, u64>::new();
    let mut first_visits = BTreeMap::<String, u64>::new();
    for req in received.every() {
        let id = NormalizedIdentity::from_parts(&req.host, &req.target);
        if graph.scenario == "polite" && id.target == "/robots.txt" {
            if let Some(answered) = req.timing.answered_microseconds
                && req.method == "GET"
                && req.status == Some(200)
                && graph.expected_host_200_counts.contains_key(&id.host)
                && robots.insert(id.host.clone(), answered).is_none()
            {
                continue;
            }
            tally.forbidden_requests += 1;
            push_sample(
                &mut tally.sample_issues,
                format!("invalid or repeated robots.txt on {}", id.host),
            );
            continue;
        }
        if graph.is_forbidden_target(&id.target)
            || (id.target == "/robots.txt"
                && !graph.expected_host_200_counts.contains_key(&id.host))
        {
            tally.forbidden_requests += 1;
            push_sample(
                &mut tally.sample_issues,
                format!(
                    "forbidden server request `{}` (status {:?})",
                    id.display_key(),
                    req.status
                ),
            );
            continue;
        }
        if OWN_TARGETS.contains(&id.target.as_str()) {
            continue;
        }
        if graph.scenario == "polite" {
            first_visits
                .entry(id.host.clone())
                .and_modify(|time| {
                    *time = (*time).min(req.timing.arrived_microseconds);
                })
                .or_insert(req.timing.arrived_microseconds);
        }
        if req.method != "GET" {
            tally.unexpected_requests += 1;
            push_sample(
                &mut tally.sample_issues,
                format!("expected GET for {}", id.display_key()),
            );
            continue;
        }
        match req.status {
            Some(200) => {
                if graph.expected_200.contains(&id) {
                    *tally.counts_200.entry(id).or_default() += 1;
                } else {
                    tally.unexpected_requests += 1;
                    push_sample(
                        &mut tally.sample_issues,
                        format!("unexpected 200 `{}`", id.display_key()),
                    );
                }
            }
            Some(301) => {
                if !graph.redirect_aliases.contains_key(&id)
                    || !tally.observed_301_sources.insert(id.clone())
                {
                    tally.unexpected_requests += 1;
                    push_sample(
                        &mut tally.sample_issues,
                        format!("unexpected 301 `{}`", id.display_key()),
                    );
                }
            }
            other => {
                tally.error_requests += 1;
                push_sample(
                    &mut tally.sample_issues,
                    format!("unexpected status {other:?} for `{}`", id.display_key()),
                );
            }
        }
    }

    for (host, arrival) in first_visits {
        if !graph.cached_policies.contains(&host)
            && robots.get(&host).is_none_or(|&time| time > arrival)
        {
            tally.forbidden_requests += 1;
            push_sample(
                &mut tally.sample_issues,
                format!("no successful robots.txt before visiting {host}"),
            );
        }
    }
    tally.verdict(graph)
}

#[derive(Default)]
struct FullRequestCounts {
    counts_200: BTreeMap<NormalizedIdentity, u64>,
    observed_301_sources: BTreeSet<NormalizedIdentity>,
    forbidden_requests: u64,
    unexpected_requests: u64,
    error_requests: u64,
    sample_issues: Vec<String>,
}

impl FullRequestCounts {
    fn verdict(self, graph: &ExpectedRawGraph) -> RawServerVerdict {
        let Self {
            counts_200,
            observed_301_sources,
            forbidden_requests,
            unexpected_requests,
            error_requests,
            mut sample_issues,
        } = self;
        let tally =
            tally_expected_multiplicity(&graph.expected_200, &counts_200, &mut sample_issues);
        let missing_301 = graph
            .redirect_aliases
            .keys()
            .filter(|src| !observed_301_sources.contains(*src))
            .count() as u64;
        if missing_301 > 0 {
            push_sample(
                &mut sample_issues,
                format!("missing {missing_301} expected 301 redirect(s)"),
            );
        }

        let ok = tally.missing == 0
            && tally.duplicates == 0
            && missing_301 == 0
            && unexpected_requests == 0
            && forbidden_requests == 0
            && error_requests == 0;
        let failure_reason = if ok {
            None
        } else {
            let detail = format_sample_issues(&sample_issues);
            Some(format!(
                "server raw-visit witness (full log) failed: verified={}/{}, missing={}, duplicates={}, missing_301={missing_301}, unexpected={unexpected_requests}, forbidden={forbidden_requests}, errors={error_requests}{detail}",
                tally.verified_distinct, graph.expected_pages, tally.missing, tally.duplicates
            ))
        };

        RawServerVerdict {
            eligibility: WitnessEligibility::Eligible,
            observation_kind: ServerObservationKind::FullRequestLog,
            ok,
            verified_pages: if ok { tally.verified_distinct } else { 0 },
            forbidden_requests,
            failure_reason,
        }
    }
}

// Decode before checking counts or selecting expected hosts. An unusable
// digest cannot establish a client failure, even on an unrelated host.
fn visit_digest<'de, D: serde::Deserializer<'de>>(input: D) -> Result<&'de str, D::Error> {
    let value = <&str>::deserialize(input)?;
    if is_lower_hex_256(value) {
        Ok(value)
    } else {
        Err(serde::de::Error::custom(
            "expected 64 lowercase hexadecimal digits for a visit digest",
        ))
    }
}

#[derive(Deserialize)]
struct CompactObservations<'a> {
    #[serde(deserialize_with = "visit_digest")]
    case_200_visit_digest: &'a str,
    case_requests: u64,
    case_200_requests: u64,
    case_error_requests: u64,
    robots_requests: u64,
    private_requests: u64,
    #[serde(borrow)]
    hosts: BTreeMap<&'a str, CompactHost<'a>>,
}

#[derive(Deserialize)]
struct CompactHost<'a> {
    case_requests: u64,
    case_non_get_requests: u64,
    case_200_requests: u64,
    case_301_requests: u64,
    #[serde(deserialize_with = "visit_digest")]
    case_200_visit_digest: &'a str,
    #[serde(deserialize_with = "visit_digest")]
    case_301_visit_digest: &'a str,
    robots_requests: u64,
    robots_200_gets: Option<u64>,
    cases_before_robots: Option<u64>,
}

#[derive(Default)]
struct RedirectVisits {
    count: u64,
    lanes: [u64; 4],
}

impl RedirectVisits {
    fn record(&mut self, host: &str, target: &str) {
        self.count += 1;
        let delta = case_visit_digest_lanes(host, target, 301);
        for (acc, d) in self.lanes.iter_mut().zip(delta) {
            *acc = acc.wrapping_add(d);
        }
    }
}

fn check_unexpected_host(host: &str, snap: &CompactHost<'_>, issues: &mut Vec<String>) {
    if snap.case_requests != 0 || snap.robots_requests != 0 {
        push_sample(
            issues,
            format!("unexpected-host case or policy traffic on `{host}`"),
        );
        return;
    }

    // A connection can transfer bytes without visiting a page. In that case
    // both visit digests must still have their initial zero value.
    for (status, digest) in [
        (200, snap.case_200_visit_digest),
        (301, snap.case_301_visit_digest),
    ] {
        if digest.bytes().any(|digit| digit != b'0') {
            push_sample(
                issues,
                format!("host `{host}` case_{status}_visit_digest mismatch (expected no visits)"),
            );
        }
    }
}

fn check_aggregated_hosts(
    graph: &ExpectedRawGraph,
    observed: &CompactObservations<'_>,
    issues: &mut Vec<String>,
) -> Result<(), String> {
    let mut redirects = BTreeMap::<&str, RedirectVisits>::new();
    for source in graph.redirect_aliases.keys() {
        redirects
            .entry(&source.host)
            .or_default()
            .record(&source.host, &source.target);
    }
    let mut robots = 0_u64;
    let mut cases = 0_u64;
    for (&host, snap) in &observed.hosts {
        robots = robots.saturating_add(snap.robots_requests);
        cases = cases.saturating_add(snap.case_requests);
        if snap.case_non_get_requests != 0 {
            push_sample(issues, format!("host `{host}` saw non-GET case requests"));
        }
        if snap.case_200_requests.checked_add(snap.case_301_requests) != Some(snap.case_requests) {
            push_sample(
                issues,
                format!("host `{host}` has unexpected case responses"),
            );
        }
        let Some(&expected_count) = graph.expected_host_200_counts.get(host) else {
            check_unexpected_host(host, snap, issues);
            continue;
        };
        if graph.scenario == "polite" {
            let answers = snap
                .robots_200_gets
                .ok_or_else(|| format!("{host}: missing robots response status"))?;
            let premature = snap
                .cases_before_robots
                .ok_or_else(|| format!("{host}: missing robots ordering evidence"))?;
            if snap.robots_requests > 1
                || answers != snap.robots_requests
                || (!graph.cached_policies.contains(host) && (answers != 1 || premature > 0))
            {
                push_sample(
                    issues,
                    format!("{host}: expected one successful robots.txt before visits"),
                );
            }
        }
        if snap.case_200_requests != expected_count
            || snap.case_200_visit_digest != graph.expected_host_200_digests[host]
        {
            push_sample(
                issues,
                format!("host `{host}` case_200_visit_digest mismatch (identity or multiplicity)"),
            );
        }
        let sources = redirects.remove(host).unwrap_or_default();
        if snap.case_301_requests != sources.count
            || snap.case_301_visit_digest != format_digest_lanes(sources.lanes)
        {
            push_sample(
                issues,
                format!("host `{host}` case_301_visit_digest mismatch (identity or multiplicity)"),
            );
        }
    }
    for host in graph.expected_host_200_counts.keys() {
        if !observed.hosts.contains_key(host.as_str()) {
            push_sample(issues, format!("missing expected host `{host}`"));
        }
    }
    if robots != observed.robots_requests || cases != observed.case_requests {
        push_sample(
            issues,
            "case or policy totals disagree with per-host observations".to_owned(),
        );
    }
    Ok(())
}

fn verify_aggregated_server_counters(graph: &ExpectedRawGraph, obs: &Value) -> RawServerVerdict {
    let observed = match CompactObservations::deserialize(obs) {
        Ok(obs) => obs,
        Err(err) => {
            return RawServerVerdict::ineligible(format!(
                "invalid benchmark_counters evidence: {err}"
            ));
        }
    };
    let mut issues = Vec::new();
    let mut forbidden_requests = observed.private_requests;
    if !graph.respect_robots && observed.robots_requests > 0 {
        forbidden_requests = forbidden_requests.saturating_add(observed.robots_requests);
        push_sample(
            &mut issues,
            format!(
                "observed {} forbidden `/robots.txt` request(s) while respect_robots=false",
                observed.robots_requests
            ),
        );
    }
    if observed.private_requests > 0 {
        push_sample(
            &mut issues,
            format!(
                "observed {} forbidden `/private` request(s)",
                observed.private_requests
            ),
        );
    }
    if observed.case_error_requests > 0 {
        push_sample(
            &mut issues,
            format!(
                "observed {} 4xx/5xx case response(s)",
                observed.case_error_requests
            ),
        );
    }
    if let Err(reason) = check_aggregated_hosts(graph, &observed, &mut issues) {
        return RawServerVerdict::ineligible(reason);
    }
    let expected_visits: u64 = graph.expected_host_200_counts.values().sum();
    if observed.case_requests != expected_visits.saturating_add(graph.expected_301_count()) {
        push_sample(&mut issues, "aggregate case_requests mismatch".to_owned());
    }
    if observed.case_200_requests != expected_visits
        || observed.case_200_visit_digest != graph.expected_total_200_digest
    {
        push_sample(
            &mut issues,
            "aggregate case_200_visit_digest mismatch (identity or multiplicity)".to_owned(),
        );
    }
    let ok = issues.is_empty();
    RawServerVerdict {
        eligibility: WitnessEligibility::Eligible,
        observation_kind: ServerObservationKind::AggregatedCounters,
        ok,
        verified_pages: if ok { graph.expected_pages } else { 0 },
        forbidden_requests,
        failure_reason: (!ok).then(|| {
            format!(
                "server raw-visit witness (aggregated counters) failed ({})",
                issues.join("; ")
            )
        }),
    }
}

/// Combined two-sided raw-visit trial verdict reconciling client materialization
/// and server observations independently against the expected graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawVisitTrialVerdict {
    /// Whether the witness itself is supported/eligible.
    pub eligibility: WitnessEligibility,
    /// Whether BOTH client and server witnesses independently passed.
    pub ok: bool,
    /// Whole-job delivery credit. Distinct visits remain in the client verdict.
    pub verified_pages: u64,
    /// Unconfirmed reported pages, at least one for a contradicted success.
    pub false_success_count: u64,
    /// Optional client-side verdict (present when the graph was supported).
    pub client: Option<RawClientVerdict>,
    /// Optional server-side verdict (present when the graph was supported).
    pub server: Option<RawServerVerdict>,
    /// Combined diagnostic reason when ineligible or failed.
    pub failure_reason: Option<String>,
}

/// Input bundle for evaluating one raw-visit trial on both sides (`#4776`).
#[derive(Clone, Copy, Debug)]
pub struct RawVisitTrialInput<'a> {
    /// Scenario name (`raw`, `polite`, `realistic`).
    pub scenario: &'a str,
    /// Declared seed URL for the server-side graph.
    pub seed_url: &'a str,
    /// Declared expected page count.
    pub expected_pages: u64,
    /// Declared `/robots.txt` policy.
    pub respect_robots: bool,
    /// Whether the adapter reported `ok = true`.
    pub adapter_ok: bool,
    /// Total pages claimed by the adapter.
    pub reported_pages: u64,
    /// Client-materialized visit items.
    pub items: &'a [AdapterItem],
    /// Independent Proving ground `/observations` payload.
    pub observations: Option<&'a Value>,
}

/// Evaluates a raw-visit trial independently on both client and server sides.
#[must_use]
pub fn evaluate_raw_visit_trial(input: &RawVisitTrialInput<'_>) -> RawVisitTrialVerdict {
    evaluate_raw_visit_with_cache(input, None)
}

/// One policy history per warm process and origin on the immutable test site.
/// Expiry starts at the beginning of the attempt which fetched the policy.
#[derive(Default)]
pub(crate) struct PoliteSession {
    observed: BTreeMap<String, PolicyLookup>,
}

struct PolicyLookup {
    began: Instant,
    received: bool,
}

impl PoliteSession {
    pub(crate) fn learn(&mut self, observations: &Value, began: Instant) {
        if let Ok(received) = ReceivedRequests::read(observations) {
            for req in received.every().filter(|req| req.target == "/robots.txt") {
                let received = req.method == "GET"
                    && req.status == Some(200)
                    && req.timing.answered_microseconds.is_some();
                self.observed
                    .insert(normalize_host(&req.host), PolicyLookup { began, received });
            }
        } else if observations["mode"] == OBSERVATIONS_MODE_BENCHMARK_COUNTERS
            && let Some(hosts) = observations["hosts"].as_object()
        {
            for (host, snap) in hosts {
                if snap["robots_requests"].as_u64().is_some_and(|n| n > 0) {
                    let received = snap["robots_200_gets"] == 1 && snap["robots_requests"] == 1;
                    self.observed
                        .insert(host.clone(), PolicyLookup { began, received });
                }
            }
        }
    }

    pub(crate) fn fresh_lookups(&self, began: Instant) -> impl Iterator<Item = (&String, bool)> {
        self.observed
            .iter()
            .filter(move |(_, lookup)| {
                began
                    .checked_duration_since(lookup.began)
                    .is_some_and(|age| age < Duration::from_hours(24))
            })
            .map(|(host, lookup)| (host, lookup.received))
    }

    pub(crate) fn fresh_origins(&self, began: Instant) -> BTreeSet<String> {
        self.fresh_lookups(began)
            .filter(|(_, received)| *received)
            .map(|(host, _)| host.clone())
            .collect()
    }
}

pub(crate) fn evaluate_raw_visit_with_cache(
    input: &RawVisitTrialInput<'_>,
    previous: Option<(&PoliteSession, Instant)>,
) -> RawVisitTrialVerdict {
    let mut graph = match ExpectedRawGraph::from_spec(
        input.scenario,
        input.seed_url,
        input.expected_pages,
        input.respect_robots,
    ) {
        Ok(graph) => graph,
        Err(err) => {
            let reason = err.to_string();
            return RawVisitTrialVerdict {
                eligibility: WitnessEligibility::Ineligible {
                    reason: reason.clone(),
                },
                ok: false,
                verified_pages: 0,
                false_success_count: 0,
                client: None,
                server: None,
                failure_reason: Some(reason),
            };
        }
    };

    if graph.scenario == "polite"
        && let Some((cache, began)) = previous
    {
        graph.cached_policies = cache.fresh_origins(began);
    }
    let server = verify_raw_server_observations(&graph, input.observations);
    if !server.eligibility.is_eligible() {
        let reason = server
            .eligibility
            .reason()
            .unwrap_or("unsupported raw-visit server witness")
            .to_owned();
        return RawVisitTrialVerdict {
            eligibility: server.eligibility.clone(),
            ok: false,
            verified_pages: 0,
            false_success_count: 0,
            client: None,
            server: Some(server),
            failure_reason: Some(reason),
        };
    }

    let client = verify_raw_client_items(&graph, input.items, input.reported_pages, server.ok);
    let ok = input.adapter_ok && client.ok && server.ok;
    let false_success_count = if input.adapter_ok && !ok {
        // An extra result contradicts the job even when every expected
        // identity was delivered and the adapter reported the distinct count.
        let distinct = client.verified_distinct_pages.min(server.verified_pages);
        input.reported_pages.saturating_sub(distinct).max(1)
    } else {
        0
    };
    let failure_reason = match (&client.failure_reason, &server.failure_reason) {
        (None, None) => None,
        (Some(c), None) => Some(c.clone()),
        (None, Some(s)) => Some(s.clone()),
        (Some(c), Some(s)) => Some(format!("{c}; {s}")),
    };

    RawVisitTrialVerdict {
        eligibility: WitnessEligibility::Eligible,
        ok,
        verified_pages: if ok { graph.expected_pages } else { 0 },
        false_success_count,
        client: Some(client),
        server: Some(server),
        failure_reason,
    }
}

/// Typed failure modes detected while draining Foxhound's `run.outcomes` log.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum RawOutcomesDrainError {
    /// A failed outcome without a wire status cannot become a successful visit.
    #[error("request `{url}` ended with `{kind}` without a usable HTTP status")]
    UnverifiedOutcome {
        /// Logical request URL.
        url: String,
        /// Reported request outcome.
        kind: String,
    },
    /// Reply omitted a required protocol field.
    #[error("run.outcomes reply missing required field `{field}`")]
    MissingField {
        /// Missing field path.
        field: &'static str,
    },
    /// Outcome positions did not strictly advance.
    #[error("run.outcomes position {observed} did not advance past {previous}")]
    NonMonotonicPosition {
        /// Previous accepted commit position.
        previous: u64,
        /// Regressed or repeated position.
        observed: u64,
    },
    /// Non-ended reply failed to advance the `next` cursor.
    #[error("run.outcomes cursor `{next}` did not advance past `{previous}`")]
    NonAdvancingCursor {
        /// Previous cursor value.
        previous: u64,
        /// Returned `next` cursor.
        next: u64,
    },
}

/// Result of draining Foxhound's `run.outcomes` stream for a raw crawl.
#[derive(Clone, Debug, PartialEq)]
pub struct RawOutcomesDrainOutcome {
    /// Consumed visit items (non-skipped crawl outcomes).
    pub items: Vec<AdapterItem>,
    /// Number of `run.outcomes` pages read.
    pub pages_read: u64,
    /// Elapsed ms from trial start to first consumed outcome.
    pub first_result_ms: Option<f64>,
    /// Elapsed ms from trial start to last consumed outcome.
    pub last_consumed_ms: Option<f64>,
}

impl RawOutcomesDrainOutcome {
    /// Builds [`DeliveryTiming`] once mandatory close completes.
    #[must_use]
    pub fn into_delivery_timing(&self, close_completed_ms: f64) -> DeliveryTiming {
        DeliveryTiming::from_milestones(
            self.first_result_ms,
            self.last_consumed_ms,
            close_completed_ms,
            self.items.len() as u64,
        )
    }
}

/// Pure pagination state machine driving Foxhound's `run.outcomes` RPC for raw
/// crawls without requiring article Records (`#4776`).
#[derive(Debug)]
pub struct RawOutcomesDrainState {
    started: Instant,
    after: Option<u64>,
    seen_cursors: BTreeSet<u64>,
    last_position: Option<u64>,
    pages_read: u64,
    first_result_ms: Option<f64>,
    last_consumed_ms: Option<f64>,
    items: Vec<AdapterItem>,
}

// A successful outcome need not expose a wire status. Zero can only be
// confirmed by an independent complete site witness.
fn outcome_status(entry: &Value, url: &str, kind: &str) -> Result<u16, RawOutcomesDrainError> {
    let invalid = || RawOutcomesDrainError::UnverifiedOutcome {
        url: url.into(),
        kind: kind.into(),
    };
    let wire = entry
        .get("status")
        .filter(|value| !value.is_null())
        .or_else(|| entry.pointer("/error/details/status"));
    let Some(status) = wire else {
        return if kind == "succeeded" {
            Ok(0)
        } else {
            Err(invalid())
        };
    };
    let code = status
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(invalid)?;
    match kind {
        "succeeded" if (100..600).contains(&code) => Ok(code),
        "failed" | "blocked" if (400..600).contains(&code) => Ok(code),
        _ => Err(invalid()),
    }
}

impl RawOutcomesDrainState {
    /// Creates a fresh drain state anchored at trial start `started`.
    #[must_use]
    pub fn new(started: Instant) -> Self {
        Self {
            started,
            after: None,
            seen_cursors: BTreeSet::new(),
            last_position: None,
            pages_read: 0,
            first_result_ms: None,
            last_consumed_ms: None,
            items: Vec::new(),
        }
    }

    /// Returns the `after` position cursor to pass on the next `run.outcomes` call.
    #[must_use]
    pub const fn next_after(&self) -> Option<u64> {
        self.after
    }

    /// Consumes one `run.outcomes` JSON-RPC reply envelope (`{ "result": ... }`).
    ///
    /// Returns `Ok(Some(outcome))` when `ended == true`, `Ok(None)` when another
    /// page must be requested, or `Err` on malformed/non-advancing replies.
    ///
    /// # Errors
    ///
    /// Returns [`RawOutcomesDrainError`] if required fields are missing or
    /// positions/cursors fail to advance.
    pub fn accept_page(
        &mut self,
        reply: &Value,
    ) -> Result<Option<RawOutcomesDrainOutcome>, RawOutcomesDrainError> {
        let result = reply
            .get("result")
            .ok_or(RawOutcomesDrainError::MissingField { field: "result" })?;
        let outcomes = result.get("outcomes").and_then(Value::as_array).ok_or(
            RawOutcomesDrainError::MissingField {
                field: "result.outcomes",
            },
        )?;
        let next = result.get("next").and_then(Value::as_u64).ok_or(
            RawOutcomesDrainError::MissingField {
                field: "result.next",
            },
        )?;
        let ended = result.get("ended").and_then(Value::as_bool).ok_or(
            RawOutcomesDrainError::MissingField {
                field: "result.ended",
            },
        )?;

        self.pages_read = self.pages_read.saturating_add(1);
        for entry in outcomes {
            let position = entry.get("position").and_then(Value::as_u64).ok_or(
                RawOutcomesDrainError::MissingField {
                    field: "result.outcomes[].position",
                },
            )?;
            if let Some(prev) = self.last_position
                && position <= prev
            {
                return Err(RawOutcomesDrainError::NonMonotonicPosition {
                    previous: prev,
                    observed: position,
                });
            }
            self.last_position = Some(position);

            let url = entry
                .get("request")
                .and_then(|req| req.get("url"))
                .and_then(Value::as_str)
                .ok_or(RawOutcomesDrainError::MissingField {
                    field: "result.outcomes[].request.url",
                })?;
            let kind = entry.get("kind").and_then(Value::as_str).ok_or(
                RawOutcomesDrainError::MissingField {
                    field: "result.outcomes[].kind",
                },
            )?;

            if matches!(kind, "skipped" | "unchanged" | "gone") {
                continue;
            }
            let status = outcome_status(entry, url, kind)?;

            let now_ms = self.started.elapsed().as_secs_f64() * 1_000.0;
            if self.first_result_ms.is_none() {
                self.first_result_ms = Some(now_ms);
            }
            self.last_consumed_ms = Some(now_ms);

            self.items.push(AdapterItem {
                url: url.to_owned(),
                status,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 0,
            });
        }

        if ended {
            return Ok(Some(RawOutcomesDrainOutcome {
                items: std::mem::take(&mut self.items),
                pages_read: self.pages_read,
                first_result_ms: self.first_result_ms,
                last_consumed_ms: self.last_consumed_ms,
            }));
        }

        let prev_cursor = self.after.unwrap_or(0);
        if next <= prev_cursor || !self.seen_cursors.insert(next) {
            return Err(RawOutcomesDrainError::NonAdvancingCursor {
                previous: prev_cursor,
                next,
            });
        }
        self.after = Some(next);
        Ok(None)
    }
}

fn push_sample(samples: &mut Vec<String>, msg: String) {
    if samples.len() < 4 {
        samples.push(msg);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;

    fn raw_item(url: impl Into<String>, status: u16) -> AdapterItem {
        AdapterItem {
            url: url.into(),
            status,
            title: None,
            main_text: None,
            format: None,
            fields: None,
            script_marker: None,
            rendered_page: None,
            bytes: 0,
        }
    }

    pub(crate) fn test_obs_req(seq: u64, host: &str, target: &str, status: u16) -> Value {
        obs_req(seq, host, target, status)
    }

    fn obs_req(seq: u64, host: &str, target: &str, status: u16) -> Value {
        json!({
            "sequence": seq,
            "connection": 0,
            "task": null,
            "host": host,
            "protocol": "http/1.1",
            "kind": "request",
            "method": "GET",
            "target": target,
            "pseudo_header_order": null,
            "headers": [],
            "cookies": [],
            "message_signature": null,
            "tls": null,
            "http2": null,
            "status": status,
            "timing": {
                "arrived_microseconds": seq * 100,
                "answered_microseconds": seq * 100 + 10
            },
            "bytes": {},
            "body": {}
        })
    }

    #[rstest::rstest]
    #[case::observed("succeeded", Some(204), Some(204))]
    #[case::unknown("succeeded", None, Some(0))]
    #[case::real_error("failed", Some(429), Some(429))]
    #[case::transport("failed", None, None)]
    #[case::blocked("blocked", None, None)]
    #[case::unrecognized("another-kind", None, None)]
    fn outcomes_never_invent_response_status(
        #[case] kind: &str,
        #[case] status: Option<u16>,
        #[case] expected: Option<u16>,
    ) {
        let reply = json!({"result": {
            "outcomes": [{"position":1, "request":{"url":"http://realistic.localhost/sites/1/1"},
                "kind":kind, "status":status}],
            "next":1, "ended":true,
        }});
        let mut drain =
            RawOutcomesDrainState::new(goodfetch_engine::clock::Clock::system().now().into_std());
        let result = drain.accept_page(&reply);
        if let Some(expected) = expected {
            assert_eq!(
                result.expect("outcome").expect("end").items[0].status,
                expected
            );
        } else {
            assert!(matches!(
                result,
                Err(RawOutcomesDrainError::UnverifiedOutcome { .. })
            ));
        }
    }

    #[rstest::rstest]
    #[case::confirmed(0, 1, 200, true)]
    #[case::contradicted(0, 1, 404, false)]
    #[case::underreported(200, 0, 200, false)]
    #[case::overreported(200, 2, 200, false)]
    #[case::refuted(404, 1, 200, false)]
    fn client_and_site_must_agree_on_complete_visits(
        #[case] client: u16,
        #[case] reported: u64,
        #[case] site: u16,
        #[case] success: bool,
    ) {
        let url = "http://realistic.localhost:8000/sites/1/1";
        let observations =
            json!({"requests":[obs_req(1, "realistic.localhost", "/sites/1/1", site)]});
        let verdict = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: url,
            expected_pages: 1,
            respect_robots: false,
            adapter_ok: true,
            reported_pages: reported,
            items: &[raw_item(url, client)],
            observations: Some(&observations),
        });
        assert_eq!(verdict.ok, success, "{verdict:?}");
    }

    #[rstest::rstest]
    #[case::same("http://polite-2.localhost:8000/sites/2/2", true)]
    #[case::scheme("https://polite-2.localhost:8000/sites/2/2", false)]
    #[case::port("http://polite-2.localhost:8001/sites/2/2", false)]
    #[case::absent("http://polite-2.localhost/sites/2/2", false)]
    #[case::credentials("http://user@polite-2.localhost:8000/sites/2/2", false)]
    fn raw_delivery_is_bound_to_trial_transport_across_origins(
        #[case] second: &str,
        #[case] ok: bool,
    ) {
        let seed = "http://polite-1.localhost:8000/sites/2/1";
        let graph = ExpectedRawGraph::from_spec("polite", seed, 2, true).expect("polite graph");
        let items = [raw_item(seed, 200), raw_item(second, 200)];
        assert_eq!(verify_raw_client_items(&graph, &items, 2, true).ok, ok);
    }

    #[rstest::rstest]
    #[case::before(3, 200, true)]
    #[case::late(6, 200, false)]
    #[case::unavailable(3, 503, false)]
    #[case::missing(0, 0, false)]
    fn polite_requires_an_answer_before_the_first_visit_on_each_origin(
        #[case] sequence: u64,
        #[case] status: u16,
        #[case] allowed: bool,
    ) {
        let graph = ExpectedRawGraph::from_spec(
            "polite",
            "http://polite-1.localhost:8000/sites/2/1",
            2,
            true,
        )
        .expect("polite graph");
        let mut requests = vec![
            obs_req(1, "polite-1.localhost", "/robots.txt", 200),
            obs_req(2, "polite-1.localhost", "/sites/2/1", 200),
            obs_req(5, "polite-2.localhost", "/sites/2/2", 200),
        ];
        if sequence > 0 {
            requests.push(obs_req(
                sequence,
                "polite-2.localhost",
                "/robots.txt",
                status,
            ));
        }
        let result = verify_raw_server_observations(&graph, Some(&json!({"requests": requests})));
        assert_eq!(result.ok, allowed, "{:?}", result.failure_reason);
    }

    #[rstest::rstest]
    #[case::fresh("polite-1.localhost", 0, true)]
    #[case::before_expiry("polite-1.localhost", 23, true)]
    #[case::expired("polite-1.localhost", 24, false)]
    #[case::different_origin("polite-2.localhost", 0, false)]
    fn warm_policy_proof_is_bound_to_the_origin_and_expires(
        #[case] origin: &str,
        #[case] age_hours: u64,
        #[case] valid: bool,
    ) {
        let url = "http://polite-1.localhost:8000/sites/1/1";
        let mut history = PoliteSession::default();
        let fetched = goodfetch_engine::clock::Clock::system().now().into_std();
        history.learn(
            &json!({"requests": [obs_req(1, origin, "/robots.txt", 200)]}),
            fetched,
        );
        let verdict = evaluate_raw_visit_with_cache(
            &RawVisitTrialInput {
                scenario: "polite",
                seed_url: url,
                expected_pages: 1,
                respect_robots: true,
                adapter_ok: true,
                reported_pages: 1,
                items: &[raw_item(url, 200)],
                observations: Some(
                    &json!({"requests": [obs_req(3, "polite-1.localhost", "/sites/1/1", 200)]}),
                ),
            },
            Some((&history, fetched + Duration::from_hours(age_hours))),
        );
        assert_eq!(verdict.ok, valid, "{:?}", verdict.failure_reason);
    }

    #[test]
    fn policies_observed_after_an_attempt_began_cannot_authorize_that_attempt() {
        let began = goodfetch_engine::clock::Clock::system().now().into_std();
        let mut history = PoliteSession::default();
        history.learn(
            &json!({"requests": [obs_req(1, "polite-1.localhost", "/robots.txt", 200)]}),
            began + Duration::from_secs(1),
        );
        assert_eq!(history.fresh_origins(began), BTreeSet::new());
    }

    #[rstest::rstest]
    #[case::before_visits(Some(0), false, true, true)]
    #[case::stray_origin(Some(0), true, false, true)]
    #[case::after_visits(Some(1), false, false, true)]
    #[case::missing_order(None, false, false, false)]
    fn aggregate_counts_cannot_replace_the_order_of_robots_checks(
        #[case] cases_before_robots: Option<u64>,
        #[case] stray_origin: bool,
        #[case] ok: bool,
        #[case] eligible: bool,
    ) {
        let host = "polite-1.localhost";
        let graph = ExpectedRawGraph::from_spec(
            "polite",
            "http://polite-1.localhost:8000/sites/1/1",
            1,
            true,
        )
        .expect("polite graph");
        // Local Proving ground receipt for GET /robots.txt then GET /sites/1/1.
        let digest = "e0fb88bf40583ea2749f11b57a3edc31dc558fbd8935178a58bf54f4c5f2e773";
        let mut obs = json!({
            "mode": "benchmark_counters", "case_200_requests": 1, "case_error_requests": 0,
            "case_requests": 1, "case_200_visit_digest": digest,
            "robots_requests": 1, "private_requests": 0,
            "hosts": { (host): {
                "case_requests": 1, "case_non_get_requests": 0, "case_301_requests": 0,
                "case_301_visit_digest": format_digest_lanes([0; 4]),
                "case_200_requests": 1, "case_200_visit_digest": digest,
                "robots_requests": 1, "robots_200_gets": 1, "cases_before_robots": cases_before_robots
            } }
        });
        if stray_origin {
            obs["robots_requests"] = json!(2);
            obs["hosts"]["polite-2.localhost"] = json!({
                "requests": 1, "case_requests": 0, "case_non_get_requests": 0, "case_301_requests": 0,
                "case_301_visit_digest": format_digest_lanes([0; 4]),
                "case_200_visit_digest": format_digest_lanes([0; 4]),
                "case_200_requests": 0, "robots_requests": 1, "robots_200_gets": 1,
            });
        }

        let verdict = verify_raw_server_observations(&graph, Some(&obs));

        assert_eq!(verdict.ok, ok, "{verdict:?}");
        assert_eq!(verdict.eligibility.is_eligible(), eligible, "{verdict:?}");
    }

    fn full_realistic_observations(pages: u64, replace_42_with_1: bool) -> Value {
        let mut reqs = Vec::new();
        let mut seq = 0_u64;
        for page in 1..=pages {
            if page % 10 == 7 {
                reqs.push(obs_req(
                    seq,
                    "realistic.localhost",
                    &format!("/sites/{pages}/moved/{page}"),
                    301,
                ));
                seq += 1;
            }
            let target = if replace_42_with_1 && page == 42 {
                format!("/sites/{pages}/1")
            } else {
                format!("/sites/{pages}/{page}")
            };
            reqs.push(obs_req(seq, "realistic.localhost", &target, 200));
            seq += 1;
        }
        json!({ "requests": reqs, "unrecorded_requests": 0 })
    }

    pub(crate) fn aggregated_realistic_observations(
        pages: u64,
        replace_42_with_1: bool,
        robots_requests: u64,
        private_requests: u64,
    ) -> Value {
        // Recorded from local Proving ground (seed 4776) with benchmark observations:
        // GET every page and each /moved/{page} for pages ending in 7.
        let (redirects, digest, redirect_digest) = match (pages, replace_42_with_1) {
            (17, false) => (
                2_u64,
                "a2476f34e153130b9d4297c921851c0c2486588cc391d675079848842c3cdfd6",
                "a6815caf88403ab5404b0f202c60635ec5f4e11b6dc66cd4bf8db711b19aabf8",
            ),
            (1_000, false) => (
                100,
                "0416688730d412fb968b4a667e165a8349b162894b1103ef91313e23e4b6afd3",
                "fa4808babce435b4591e75c3c28e3f39ac184fce86028657bbf77de3a842e161",
            ),
            (1_001, false) => (
                100,
                "262d3bd5404e57e17d713cbf5370523be937a20f93587af64cc6309de1a1f848",
                "2547f3aabdb6614664279f300e0c40838b2530375f581ae93abc1f8c3c2e7f72",
            ),
            (1_001, true) => (
                100,
                "9542d16c5b2da961aed791f5be57dc38abf21c6df61fab6ce963f5b029b4da16",
                "2547f3aabdb6614664279f300e0c40838b2530375f581ae93abc1f8c3c2e7f72",
            ),
            _ => panic!(
                "missing Proving ground receipt for {pages} pages, duplicate={replace_42_with_1}"
            ),
        };
        json!({
            "mode": "benchmark_counters",
            "total_requests": pages + redirects + robots_requests + private_requests,
            "case_requests": pages + redirects + private_requests,
            "case_200_requests": pages + private_requests,
            "case_error_requests": 0,
            "robots_requests": robots_requests,
            "private_requests": private_requests,
            "case_200_visit_digest": digest,
            "hosts": {
                "realistic.localhost": {
                    "requests": pages + redirects + robots_requests + private_requests,
                    "case_requests": pages + redirects + private_requests,
                    "case_301_visit_digest": redirect_digest,
                    "case_301_requests": redirects,
                    "case_non_get_requests": 0,
                    "case_200_requests": pages + private_requests,
                    "case_error_requests": 0,
                    "robots_requests": robots_requests,
                    "private_requests": private_requests,
                    "statuses": { "200": pages + private_requests, "301": redirects },
                    "case_200_visit_digest": digest,
                }
            }
        })
    }

    fn realistic_client_items(
        pages: u64,
        use_moved_for_7s: bool,
        replace_42_with_1: bool,
    ) -> Vec<AdapterItem> {
        (1..=pages)
            .map(|page| {
                let effective = if replace_42_with_1 && page == 42 {
                    1
                } else {
                    page
                };
                let url = if use_moved_for_7s && effective % 10 == 7 {
                    format!("http://REALISTIC.LOCALHOST:8080/sites/{pages}/moved/{effective}#frag")
                } else {
                    format!("http://realistic.localhost:8080/sites/{pages}/{effective}")
                };
                raw_item(url, 200)
            })
            .collect()
    }

    fn realistic_site(compact: bool) -> crate::proving_ground::ProvingGroundHandle {
        use crate::proving_ground::{ProvingGroundHandle, ProvingGroundLaunchOptions};

        ProvingGroundHandle::start_with_options(
            4776,
            None,
            &ProvingGroundLaunchOptions {
                benchmark_observations: compact,
                ..ProvingGroundLaunchOptions::default()
            },
        )
        .expect("start local fixture")
    }

    #[rstest::rstest]
    #[case::full_favicon(false, "/favicon.ico", true)]
    #[case::compact_favicon(true, "/favicon.ico", true)]
    #[case::full_robots(false, "/robots.txt", true)]
    #[case::compact_robots(true, "/robots.txt", true)]
    #[case::full_touch_icon(false, "/.well-known/apple-touch-icon.png", false)]
    #[case::compact_touch_icon(true, "/.well-known/apple-touch-icon.png", false)]
    #[case::full_traffic_advice(false, "/.well-known/traffic-advice", false)]
    #[case::compact_traffic_advice(true, "/.well-known/traffic-advice", false)]
    fn full_and_compact_modes_exclude_only_the_same_auxiliary_targets(
        #[case] compact: bool,
        #[case] extra: &str,
        #[case] ok: bool,
    ) {
        let host = "realistic.localhost";
        let pg = realistic_site(compact);
        let seed = pg.url(host, "/sites/1/1");
        assert_eq!(pg.http_get(Some(host), "/sites/1/1").expect("page").0, 200);
        pg.http_get(Some(host), extra).expect("extra request");
        let obs = pg.observations().expect("server observations");
        let items = [raw_item(&seed, 200), raw_item(pg.url(host, extra), 200)];

        let verdict = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: &seed,
            expected_pages: 1,
            respect_robots: true,
            adapter_ok: true,
            reported_pages: 1,
            items: &items,
            observations: Some(&obs),
        });

        assert_eq!(verdict.ok, ok, "{verdict:?}");
        assert_eq!(verdict.server.expect("site evidence").ok, ok);
        assert_eq!(verdict.client.expect("client evidence").ok, ok);
    }

    proptest::proptest! {
        #![proptest_config(goodfetch_test_support::proptest_config())]

        #[test]
        fn a_single_invalid_digit_makes_compact_visit_evidence_ineligible(
            path in proptest::sample::select(vec![
                "/case_200_visit_digest",
                "/hosts/realistic.localhost/case_200_visit_digest",
                "/hosts/realistic.localhost/case_301_visit_digest",
            ]),
            position in 0_usize..64,
            invalid in "[A-Zg-z! ]",
        ) {
            let graph = ExpectedRawGraph::from_spec(
                "raw",
                "http://realistic.localhost:8000/sites/17/1",
                17,
                false,
            )
            .expect("realistic graph");
            let mut receipt = aggregated_realistic_observations(17, false, 0, 0);
            let field = receipt.pointer_mut(path).expect("recorded digest");
            let mut digest = field.as_str().expect("hex string").to_owned();
            digest.replace_range(position..=position, &invalid);
            *field = Value::String(digest);

            let verdict = verify_raw_server_observations(&graph, Some(&receipt));

            proptest::prop_assert!(!verdict.eligibility.is_eligible());
            proptest::prop_assert_eq!(verdict.observation_kind, ServerObservationKind::Unsupported);
            proptest::prop_assert!(!verdict.ok);
            proptest::prop_assert_eq!(verdict.verified_pages, 0);
        }
    }

    #[rstest::rstest]
    #[case::request_count("case_requests")]
    #[case::method_count("case_non_get_requests")]
    #[case::redirect_count("case_301_requests")]
    #[case::redirect_sources("case_301_visit_digest")]
    fn missing_method_or_redirect_evidence_is_ineligible(#[case] field: &str) {
        let graph = ExpectedRawGraph::from_spec(
            "raw",
            "http://realistic.localhost:8000/sites/17/1",
            17,
            false,
        )
        .expect("realistic graph");
        let mut obs = aggregated_realistic_observations(17, false, 0, 0);
        obs["hosts"]["realistic.localhost"]
            .as_object_mut()
            .expect("host")
            .remove(field)
            .expect("field present in complete observation");

        let verdict = verify_raw_server_observations(&graph, Some(&obs));

        assert!(!verdict.ok);
        assert!(!verdict.eligibility.is_eligible(), "{verdict:?}");
        assert_eq!(verdict.observation_kind, ServerObservationKind::Unsupported);
        assert_eq!(verdict.verified_pages, 0);
    }

    #[rstest::rstest]
    #[case::full_get(false, http::Method::GET, 17, true)]
    #[case::compact_get(true, http::Method::GET, 17, true)]
    #[case::full_head(false, http::Method::HEAD, 17, false)]
    #[case::compact_head(true, http::Method::HEAD, 17, false)]
    #[case::full_substitution(false, http::Method::GET, 7, false)]
    #[case::compact_substitution(true, http::Method::GET, 7, false)]
    fn live_proving_ground_verifies_methods_and_redirect_sources_in_both_modes(
        #[case] compact: bool,
        #[case] first_method: http::Method,
        #[case] second_source: u64,
        #[case] ok: bool,
    ) {
        let pg = realistic_site(compact);
        let host = "realistic.localhost";
        let graph = ExpectedRawGraph::from_spec("raw", &pg.url(host, "/sites/17/1"), 17, false)
            .expect("realistic graph");
        for page in 1..=17 {
            if page == 7 || page == 17 {
                let source = if page == 7 { 7 } else { second_source };
                assert_eq!(
                    pg.http_get(Some(host), &format!("/sites/17/moved/{source}"))
                        .expect("redirect")
                        .0,
                    301
                );
            }
            let method = if page == 1 {
                first_method.clone()
            } else {
                http::Method::GET
            };
            assert_eq!(
                pg.http_request(
                    method,
                    Some(host),
                    &format!("/sites/17/{page}"),
                    None,
                    Vec::new()
                )
                .expect("article")
                .0,
                200
            );
        }
        let obs = pg.observations().expect("server observations");
        let verdict = verify_raw_server_observations(&graph, Some(&obs));
        assert!(verdict.eligibility.is_eligible(), "{verdict:?}");
        assert_eq!(
            verdict.ok, ok,
            "{first_method} /moved/{second_source}: {verdict:?}"
        );
    }

    #[derive(Clone, Copy)]
    enum VisitEvidence {
        Complete,
        Head,
        SubstitutedRedirect,
        ExtraRedirect,
    }

    fn full_site_evidence(evidence: VisitEvidence) -> Value {
        let mut log = full_realistic_observations(1_000, false);
        let requests = log["requests"].as_array_mut().expect("full log");
        match evidence {
            VisitEvidence::Complete => {}
            VisitEvidence::Head => requests[0]["method"] = json!("HEAD"),
            VisitEvidence::SubstitutedRedirect => {
                let moved = requests
                    .iter_mut()
                    .find(|r| r["target"] == "/sites/1000/moved/17")
                    .expect("redirect");
                moved["target"] = json!("/sites/1000/moved/7");
            }
            VisitEvidence::ExtraRedirect => {
                requests.push(obs_req(1_101, "realistic.localhost", "/extra", 302));
            }
        }
        log
    }

    fn compact_site_evidence(evidence: VisitEvidence) -> Value {
        let mut summary = aggregated_realistic_observations(1_000, false, 0, 0);
        let counters = &mut summary["hosts"]["realistic.localhost"];
        match evidence {
            VisitEvidence::Complete => {}
            VisitEvidence::Head => counters["case_non_get_requests"] = json!(1),
            VisitEvidence::SubstitutedRedirect => {
                // Same local receipt with /moved/7 requested twice instead of /moved/17.
                counters["case_301_visit_digest"] =
                    json!("33610092b719c2e5ef9ab109e8cb08f2a1d575cfa49691215a50ae66e4071f5b");
            }
            VisitEvidence::ExtraRedirect => {
                counters["case_requests"] = json!(1_101);
                counters["requests"] = json!(1_101);
                counters["statuses"]["302"] = json!(1);
                summary["case_requests"] = json!(1_101);
                summary["total_requests"] = json!(1_101);
            }
        }
        summary
    }

    #[rstest::rstest]
    #[case::full_complete(full_site_evidence(VisitEvidence::Complete), true)]
    #[case::compact_complete(compact_site_evidence(VisitEvidence::Complete), true)]
    #[case::full_head(full_site_evidence(VisitEvidence::Head), false)]
    #[case::compact_head(compact_site_evidence(VisitEvidence::Head), false)]
    #[case::full_replaced_301(full_site_evidence(VisitEvidence::SubstitutedRedirect), false)]
    #[case::compact_replaced_301(compact_site_evidence(VisitEvidence::SubstitutedRedirect), false)]
    #[case::full_extra_302(full_site_evidence(VisitEvidence::ExtraRedirect), false)]
    #[case::compact_extra_302(compact_site_evidence(VisitEvidence::ExtraRedirect), false)]
    fn full_and_compact_observations_reject_the_same_incomplete_work(
        #[case] observations: Value,
        #[case] ok: bool,
    ) {
        let graph = ExpectedRawGraph::from_spec(
            "raw",
            "http://realistic.localhost:8000/sites/1000/1",
            1_000,
            false,
        )
        .expect("realistic graph");

        let result = verify_raw_server_observations(&graph, Some(&observations));

        assert_eq!(result.ok, ok, "{result:?}");
        assert!(result.eligibility.is_eligible(), "{result:?}");
    }

    #[rstest::rstest]
    #[case::full(999, true, full_realistic_observations(999, false))]
    #[case::compact(1_001, false, aggregated_realistic_observations(1_001, false, 0, 0))]
    fn verifies_raw_visits_independently_at_999_and_1001_without_article_records(
        #[case] pages: u64,
        #[case] use_moved: bool,
        #[case] obs: Value,
    ) {
        let items = realistic_client_items(pages, use_moved, false);
        assert!(
            items
                .iter()
                .all(|i| i.title.is_none() && i.main_text.is_none() && i.format.is_none())
        );
        let verdict = trial_at_fixed_total(pages, &items, &obs, false);
        assert!(
            verdict.ok,
            "expected {pages}-page raw visit trial to pass: {verdict:?}"
        );
        assert_eq!(verdict.eligibility, WitnessEligibility::Eligible);
        assert_eq!(verdict.verified_pages, pages);
        assert_eq!(verdict.false_success_count, 0);
    }

    #[rstest::rstest]
    #[case::reports_distinct_count(3)]
    #[case::reports_all_items(4)]
    fn an_extra_duplicate_contradicts_success_without_erasing_distinct_visits(
        #[case] reported_pages: u64,
    ) {
        let mut items = realistic_client_items(3, false, false);
        items.push(items[0].clone());
        let log = full_realistic_observations(3, false);

        let verdict = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://realistic.localhost:8080/sites/3/1",
            expected_pages: 3,
            respect_robots: false,
            adapter_ok: true,
            reported_pages,
            items: &items,
            observations: Some(&log),
        });

        let client = verdict.client.expect("client evidence");
        assert_eq!(client.verified_distinct_pages, 3);
        assert_eq!(client.duplicate_visits, 1);
        assert!(verdict.server.expect("independent site evidence").ok);
        assert!(!verdict.ok);
        assert_eq!(verdict.false_success_count, 1);
        assert_eq!(verdict.verified_pages, 0);
    }

    fn trial_at_fixed_total(
        pages: u64,
        items: &[AdapterItem],
        observations: &Value,
        respect_robots: bool,
    ) -> RawVisitTrialVerdict {
        evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: &format!("http://realistic.localhost:8080/sites/{pages}/1"),
            expected_pages: pages,
            respect_robots,
            adapter_ok: true,
            reported_pages: pages,
            items,
            observations: Some(observations),
        })
    }

    #[rstest::rstest]
    #[case::full(999, full_realistic_observations(999, false))]
    #[case::compact(1_001, aggregated_realistic_observations(1_001, false, 0, 0))]
    fn client_duplicate_cannot_replace_a_missing_page_at_fixed_total(
        #[case] pages: u64,
        #[case] observations: Value,
    ) {
        let items = realistic_client_items(pages, false, true);

        let verdict = trial_at_fixed_total(pages, &items, &observations, false);

        assert!(!verdict.ok);
        assert!(verdict.server.expect("complete visits").ok);
        let client = verdict.client.expect("client evidence");
        assert!(!client.ok);
        assert_eq!(client.duplicate_visits, 1);
        assert_eq!(client.missing_identities, 1);
        assert_eq!(verdict.false_success_count, 1);
        assert_eq!(verdict.verified_pages, 0);
    }

    #[rstest::rstest]
    #[case::full(
        999,
        full_realistic_observations(999, true),
        ServerObservationKind::FullRequestLog
    )]
    #[case::compact(
        1_001,
        aggregated_realistic_observations(1_001, true, 0, 0),
        ServerObservationKind::AggregatedCounters
    )]
    fn server_duplicate_cannot_replace_a_missing_page_at_fixed_total(
        #[case] pages: u64,
        #[case] observations: Value,
        #[case] kind: ServerObservationKind,
    ) {
        let items = realistic_client_items(pages, false, false);

        let verdict = trial_at_fixed_total(pages, &items, &observations, false);

        assert!(!verdict.ok);
        assert!(verdict.client.expect("complete delivery").ok);
        let server = verdict.server.expect("server evidence");
        assert_eq!(server.observation_kind, kind);
        assert!(!server.ok);
        assert_eq!(server.verified_pages, 0);
        assert_eq!(server.forbidden_requests, 0);
        assert_eq!(verdict.false_success_count, pages);
        assert_eq!(verdict.verified_pages, 0);
    }

    fn full_log_with_robots_request() -> Value {
        let mut obs = full_realistic_observations(999, false);
        obs["requests"].as_array_mut().expect("array").push(obs_req(
            99_999,
            "realistic.localhost",
            "/robots.txt",
            404,
        ));
        obs
    }

    #[rstest::rstest]
    #[case::full_robots(999, full_log_with_robots_request(), false)]
    #[case::compact_robots(1_001, aggregated_realistic_observations(1_001, false, 1, 0), false)]
    #[case::compact_private(1_001, aggregated_realistic_observations(1_001, false, 0, 1), true)]
    fn forbidden_requests_invalidate_success_on_both_sides_of_boundary(
        #[case] pages: u64,
        #[case] observations: Value,
        #[case] respect_robots: bool,
    ) {
        let items = realistic_client_items(pages, false, false);

        let verdict = trial_at_fixed_total(pages, &items, &observations, respect_robots);

        assert!(!verdict.ok);
        assert_eq!(verdict.eligibility, WitnessEligibility::Eligible);
        assert!(verdict.client.expect("complete delivery").ok);
        let server = verdict.server.expect("server evidence");
        assert!(!server.ok);
        assert_eq!(server.forbidden_requests, 1);
        assert_eq!(verdict.false_success_count, pages);
        assert_eq!(verdict.verified_pages, 0);
    }

    #[test]
    fn unsupported_host_is_ineligible_before_inspecting_evidence() {
        let unknown_host = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://unknown.example:8080/custom",
            expected_pages: 10,
            respect_robots: false,
            adapter_ok: true,
            reported_pages: 10,
            items: &[],
            observations: Some(&json!({ "requests": [] })),
        });
        assert!(!unknown_host.ok);
        assert!(!unknown_host.eligibility.is_eligible());
        assert!(unknown_host.server.is_none());
        assert!(unknown_host.client.is_none());
    }

    #[test]
    fn missing_visit_digest_makes_compact_evidence_ineligible() {
        let mut legacy_obs = aggregated_realistic_observations(1_001, false, 0, 0);
        legacy_obs
            .as_object_mut()
            .expect("compact observations")
            .remove("case_200_visit_digest")
            .expect("complete receipt has a visit digest");
        let items = realistic_client_items(1_001, false, false);

        let verdict = trial_at_fixed_total(1_001, &items, &legacy_obs, false);

        assert!(!verdict.ok);
        assert!(!verdict.eligibility.is_eligible());
        assert_eq!(verdict.verified_pages, 0);
        assert_eq!(verdict.false_success_count, 0);
        assert!(verdict.client.is_none());
        assert_eq!(
            verdict.server.expect("server evidence").observation_kind,
            ServerObservationKind::Unsupported
        );
    }

    #[test]
    fn delivery_timing_retains_first_last_close_and_steady_rate_separately() {
        let timing = DeliveryTiming::from_milestones(Some(25.0), Some(525.0), 610.0, 1_001);
        assert_eq!(timing.first_result_ms, Some(25.0));
        assert_eq!(timing.last_consumed_ms, Some(525.0));
        assert_eq!(timing.close_completed_ms, 610.0);
        // (1001 - 1) / ((525 - 25) / 1000) = 1000 / 0.5 = 2000.0 pages/s
        assert!((timing.steady_rate_per_sec.expect("steady rate") - 2_000.0).abs() < 1e-9);
    }

    #[test]
    fn raw_outcomes_drain_paginates_past_1001_and_skips_non_wire_skips() {
        let mut drain =
            RawOutcomesDrainState::new(goodfetch_engine::clock::Clock::system().now().into_std());
        let mut cursor = 0_u64;
        while cursor < 1_001 {
            let start = cursor + 1;
            let end = (cursor + 256).min(1_001);
            let mut outcomes: Vec<Value> = (start..=end)
                .map(|pos| {
                    json!({
                        "position": pos,
                        "request": { "id": format!("r{pos}"), "url": format!("http://realistic.localhost:8080/sites/1001/{pos}"), "label": "page", "depth": 1 },
                        "attempts": 1,
                        "errors": [],
                        "ended_at": "2026-12-13T00:00:00Z",
                        "kind": "succeeded",
                        "records": []
                    })
                })
                .collect();
            let ended = end == 1_001;
            if ended {
                // Append one robots-skipped item that must not be emitted as a fetched visit.
                outcomes.push(json!({
                    "position": 1_002,
                    "request": { "id": "skip1", "url": "http://realistic.localhost:8080/sites/1001/private", "label": "page", "depth": 1 },
                    "attempts": 0,
                    "errors": [],
                    "ended_at": "2026-12-13T00:00:00Z",
                    "kind": "skipped",
                    "reason": "robots_txt"
                }));
            }
            let reply = json!({
                "result": {
                    "outcomes": outcomes,
                    "next": if ended { 1_002 } else { end },
                    "ended": ended
                }
            });
            cursor = end;
            match drain.accept_page(&reply).expect("valid page") {
                Some(done) => {
                    assert_eq!(done.items.len(), 1_001);
                    assert_eq!(done.pages_read, 4);
                    assert!(done.first_result_ms.is_some());
                    assert!(done.last_consumed_ms.is_some());
                }
                None => assert!(!ended),
            }
        }
    }
}
