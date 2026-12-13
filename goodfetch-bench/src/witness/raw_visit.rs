//! Independent raw-visit witness evaluator for both sides of the aggregation
//! boundary (`#4776`).
//!
//! Verifies normalized identities, HTTP status, and exact multiplicity against
//! a deterministic server-side Proving ground graph under the declared policy
//! at both `< 1,000` pages (full `ReceivedRequests` log, e.g. 999 pages) and
//! `>= 1,000` pages (`--benchmark-observations` aggregated counters +
//! commutative 256-bit `case_200_visit_digest`, e.g. 1,001 pages).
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
use std::time::Instant;

use goodfetch_test_support::ReceivedRequests;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use url::Url;

use crate::adapter::AdapterItem;
use crate::types::{DeliveryTiming, WitnessEligibility};

/// Wire mode tag emitted by `goodfetch-proving-ground --benchmark-observations`.
const OBSERVATIONS_MODE_BENCHMARK_COUNTERS: &str = "benchmark_counters";

/// Domain separator mirrored from `proving-ground/src/observation/benchmark.rs`
/// for the client-independent commutative 256-bit `200` case-visit digest.
pub const CASE_200_VISIT_DIGEST_DOMAIN: &[u8] = b"goodfetch.proving_ground.case_200_visit.v1\0";

/// Number of domains in the Proving ground `polite` multi-domain site
/// (`proving-ground/src/crawl/comparison.rs::DOMAINS`).
const POLITE_DOMAINS: u64 = 1_000;

/// Proving ground auxiliary targets excluded from case visits
/// (`proving-ground/src/interface.rs::OWN_TARGETS`).
const OWN_TARGETS: &[&str] = &[
    "/robots.txt",
    "/favicon.ico",
    "/.well-known/apple-touch-icon.png",
    "/.well-known/traffic-advice",
];

/// Scenarios whose trials are governed by the raw-visit witness (`#4776`).
#[must_use]
pub fn is_raw_visit_scenario(scenario: &str) -> bool {
    matches!(scenario, "raw" | "polite" | "realistic")
}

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
        let Some(host) = parsed.host_str() else {
            return Err(format!("visit URL `{raw_url}` missing hostname"));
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
        if expected_pages == 0 {
            return Err(UnsupportedWitnessError::UnsupportedGraph {
                detail: "expected_pages must be >= 1".to_owned(),
            });
        }
        let seed_id = NormalizedIdentity::parse_url(seed_url).map_err(|detail| {
            UnsupportedWitnessError::InvalidSeedUrl {
                seed_url: seed_url.to_owned(),
                detail,
            }
        })?;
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

        let expected_host_200_digests = builder
            .host_lanes
            .into_iter()
            .map(|(host, lanes)| (host, format_digest_lanes(lanes)))
            .collect();

        Ok(Self {
            scenario: scenario.to_owned(),
            respect_robots,
            expected_pages,
            expected_200: builder.expected_200,
            redirect_aliases: builder.redirect_aliases,
            expected_host_200_counts: builder.host_counts,
            expected_host_200_digests,
            expected_total_200_digest: format_digest_lanes(builder.total_lanes),
        })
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
        if path_only.ends_with("/private") {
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
    let mut hasher = Sha256::new();
    hasher.update(CASE_200_VISIT_DIGEST_DOMAIN);
    hasher.update((host.len() as u64).to_be_bytes());
    hasher.update(host.as_bytes());
    hasher.update((target.len() as u64).to_be_bytes());
    hasher.update(target.as_bytes());
    hasher.update(200_u16.to_be_bytes());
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
        let id = match NormalizedIdentity::parse_url(&item.url) {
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
        if item.status != 200 {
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
    let ok = tally.missing == 0
        && tally.duplicates == 0
        && unexpected_identities == 0
        && forbidden_requests == 0
        && error_items == 0;
    let failure_reason = if ok {
        None
    } else {
        let detail = format_sample_issues(&sample_issues);
        Some(format!(
            "client raw-visit witness failed: verified={}/{}, missing={}, duplicates={}, unexpected={unexpected_identities}, forbidden={forbidden_requests}, errors={error_items}{detail}",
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
    /// Aggregated lock-free counters + commutative `case_200_visit_digest` (`>= 1,000` pages).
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

/// Verifies server-side Proving ground observations against `graph` on both
/// sides of the aggregation boundary (`< 1,000` full request log and `>= 1,000`
/// `benchmark_counters` with `case_200_visit_digest`).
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
    let mut counts_200: BTreeMap<NormalizedIdentity, u64> = BTreeMap::new();
    let mut observed_301_sources: BTreeSet<NormalizedIdentity> = BTreeSet::new();
    let mut forbidden_requests = 0_u64;
    let mut unexpected_requests = 0_u64;
    let mut error_requests = 0_u64;
    let mut sample_issues: Vec<String> = Vec::new();

    for req in received.every() {
        let id = NormalizedIdentity::from_parts(&req.host, &req.target);
        if graph.is_forbidden_target(&id.target) {
            forbidden_requests += 1;
            push_sample(
                &mut sample_issues,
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
        match req.status {
            Some(200) => {
                if graph.expected_200.contains(&id) {
                    *counts_200.entry(id).or_default() += 1;
                } else {
                    unexpected_requests += 1;
                    push_sample(
                        &mut sample_issues,
                        format!("unexpected 200 `{}`", id.display_key()),
                    );
                }
            }
            Some(301) => {
                if graph.redirect_aliases.contains_key(&id) {
                    observed_301_sources.insert(id);
                } else {
                    unexpected_requests += 1;
                    push_sample(
                        &mut sample_issues,
                        format!("unexpected 301 `{}`", id.display_key()),
                    );
                }
            }
            other => {
                error_requests += 1;
                push_sample(
                    &mut sample_issues,
                    format!("unexpected status {other:?} for `{}`", id.display_key()),
                );
            }
        }
    }

    let tally = tally_expected_multiplicity(&graph.expected_200, &counts_200, &mut sample_issues);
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

struct AggregatedHeader<'a> {
    hosts: &'a serde_json::Map<String, Value>,
    total_digest: &'a str,
    total_case_200: u64,
    total_case_errors: u64,
    total_robots: u64,
    total_private: u64,
}

fn parse_aggregated_header(obs: &Value) -> Result<AggregatedHeader<'_>, &'static str> {
    Ok(AggregatedHeader {
        hosts: obs
            .get("hosts")
            .and_then(Value::as_object)
            .ok_or("raw-visit server witness ineligible: benchmark_counters payload missing `hosts` map")?,
        total_digest: obs
            .get("case_200_visit_digest")
            .and_then(Value::as_str)
            .ok_or("raw-visit server witness ineligible: benchmark_counters payload missing `case_200_visit_digest`")?,
        total_case_200: obs
            .get("case_200_requests")
            .and_then(Value::as_u64)
            .ok_or("raw-visit server witness ineligible: benchmark_counters payload missing `case_200_requests`")?,
        total_case_errors: obs
            .get("case_error_requests")
            .and_then(Value::as_u64)
            .ok_or("raw-visit server witness ineligible: benchmark_counters payload missing `case_error_requests`")?,
        total_robots: obs
            .get("robots_requests")
            .and_then(Value::as_u64)
            .ok_or("raw-visit server witness ineligible: benchmark_counters payload missing `robots_requests`")?,
        total_private: obs
            .get("private_requests")
            .and_then(Value::as_u64)
            .ok_or("raw-visit server witness ineligible: benchmark_counters payload missing `private_requests`")?,
    })
}

fn check_aggregated_hosts(
    graph: &ExpectedRawGraph,
    hosts: &serde_json::Map<String, Value>,
    issues: &mut Vec<String>,
) -> Result<u64, String> {
    for (host, snap) in hosts {
        let host_case_200 = snap
            .get("case_200_requests")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                format!(
                    "raw-visit server witness ineligible: host `{host}` missing `case_200_requests`"
                )
            })?;
        if host_case_200 > 0 && !graph.expected_host_200_counts.contains_key(host.as_str()) {
            push_sample(
                issues,
                format!("unexpected host `{host}` served {host_case_200} case 200 request(s)"),
            );
        }
    }

    let mut observed_301 = 0_u64;
    for (expected_host, &expected_count) in &graph.expected_host_200_counts {
        let Some(snap) = hosts.get(expected_host.as_str()) else {
            push_sample(
                issues,
                format!(
                    "missing expected host `{expected_host}` (expected {expected_count} visits)"
                ),
            );
            continue;
        };
        let host_case_200 = snap.get("case_200_requests").and_then(Value::as_u64).ok_or_else(|| {
            format!(
                "raw-visit server witness ineligible: host `{expected_host}` missing `case_200_requests`"
            )
        })?;
        let host_digest = snap.get("case_200_visit_digest").and_then(Value::as_str).ok_or_else(|| {
            format!(
                "raw-visit server witness ineligible: host `{expected_host}` missing `case_200_visit_digest`"
            )
        })?;
        if host_case_200 != expected_count {
            push_sample(
                issues,
                format!(
                    "host `{expected_host}` saw {host_case_200} case 200 visits, expected {expected_count}"
                ),
            );
        }
        let expected_digest = &graph.expected_host_200_digests[expected_host.as_str()];
        if host_digest != expected_digest.as_str() {
            push_sample(
                issues,
                format!(
                    "host `{expected_host}` case_200_visit_digest mismatch (identity or multiplicity substitution detected at total={host_case_200})"
                ),
            );
        }
        observed_301 += snap
            .get("statuses")
            .and_then(Value::as_object)
            .and_then(|s| s.get("301"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
    }
    Ok(observed_301)
}

fn verify_aggregated_server_counters(graph: &ExpectedRawGraph, obs: &Value) -> RawServerVerdict {
    let header = match parse_aggregated_header(obs) {
        Ok(h) => h,
        Err(reason) => return RawServerVerdict::ineligible(reason),
    };

    let mut issues = Vec::new();
    let mut forbidden_requests = 0_u64;
    if !graph.respect_robots && header.total_robots > 0 {
        forbidden_requests += header.total_robots;
        push_sample(
            &mut issues,
            format!(
                "observed {} forbidden `/robots.txt` request(s) while respect_robots=false",
                header.total_robots
            ),
        );
    }
    if header.total_private > 0 {
        forbidden_requests += header.total_private;
        push_sample(
            &mut issues,
            format!(
                "observed {} forbidden `/private` request(s)",
                header.total_private
            ),
        );
    }
    if header.total_case_errors > 0 {
        push_sample(
            &mut issues,
            format!(
                "observed {} 4xx/5xx case response(s)",
                header.total_case_errors
            ),
        );
    }

    let observed_301 = match check_aggregated_hosts(graph, header.hosts, &mut issues) {
        Ok(count) => count,
        Err(reason) => return RawServerVerdict::ineligible(reason),
    };

    if header.total_case_200 != graph.expected_pages {
        push_sample(
            &mut issues,
            format!(
                "aggregate case_200_requests={}, expected {}",
                header.total_case_200, graph.expected_pages
            ),
        );
    }
    if header.total_digest != graph.expected_total_200_digest.as_str() {
        push_sample(
            &mut issues,
            format!(
                "aggregate case_200_visit_digest mismatch (identity/multiplicity violation at total={})",
                header.total_case_200
            ),
        );
    }
    if graph.expected_301_count() > 0 && observed_301 < graph.expected_301_count() {
        push_sample(
            &mut issues,
            format!(
                "observed {observed_301} 301 redirect(s), expected at least {}",
                graph.expected_301_count()
            ),
        );
    }

    let ok = issues.is_empty();
    let failure_reason = if ok {
        None
    } else {
        Some(format!(
            "server raw-visit witness (aggregated counters) failed ({})",
            issues.join("; ")
        ))
    };

    RawServerVerdict {
        eligibility: WitnessEligibility::Eligible,
        observation_kind: ServerObservationKind::AggregatedCounters,
        ok,
        verified_pages: if ok { graph.expected_pages } else { 0 },
        forbidden_requests,
        failure_reason,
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
    /// Verified page count (`expected_pages` only when both sides pass).
    pub verified_pages: u64,
    /// Adapter-reported count minus verified pages when the trial failed.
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
    let graph = match ExpectedRawGraph::from_spec(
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

    let client = verify_raw_client_items(&graph, input.items, input.reported_pages);
    let ok = input.adapter_ok && client.ok && server.ok;
    let verified_pages = if ok {
        graph.expected_pages
    } else if input.adapter_ok {
        client.verified_distinct_pages.min(server.verified_pages)
    } else {
        0
    };
    let false_success_count = if input.adapter_ok && !ok {
        input
            .reported_pages
            .saturating_sub(verified_pages)
            .max(u64::from(
                client.duplicate_visits > 0 || !server.ok || !client.ok,
            ))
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
        verified_pages,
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

            // Skipped requests (e.g. robots.txt refusal or frontier URL rule)
            // were never fetched on the wire and are not visited pages.
            let status = match kind {
                "succeeded" => 200_u16,
                "blocked" => 403_u16,
                "failed" => entry
                    .get("error")
                    .and_then(|err| err.get("details"))
                    .and_then(|d| d.get("status"))
                    .and_then(Value::as_u64)
                    .and_then(|code| u16::try_from(code).ok())
                    .unwrap_or(500),
                "skipped" | "unchanged" | "gone" => continue,
                _ => 500_u16,
            };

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

    fn aggregated_realistic_observations(
        pages: u64,
        replace_42_with_1: bool,
        robots_requests: u64,
        private_requests: u64,
    ) -> Value {
        let mut lanes = [0_u64; 4];
        for page in 1..=pages {
            let target = if replace_42_with_1 && page == 42 {
                format!("/sites/{pages}/1")
            } else {
                format!("/sites/{pages}/{page}")
            };
            let delta = case_200_visit_digest_lanes("realistic.localhost", &target);
            for (acc, d) in lanes.iter_mut().zip(delta) {
                *acc = acc.wrapping_add(d);
            }
        }
        let digest = format_digest_lanes(lanes);
        let redirects = (1..=pages).filter(|p| p % 10 == 7).count() as u64;
        json!({
            "mode": OBSERVATIONS_MODE_BENCHMARK_COUNTERS,
            "total_requests": pages + redirects + robots_requests + private_requests,
            "case_200_requests": pages + private_requests,
            "case_error_requests": 0,
            "robots_requests": robots_requests,
            "private_requests": private_requests,
            "case_200_visit_digest": digest,
            "hosts": {
                "realistic.localhost": {
                    "requests": pages + redirects + robots_requests + private_requests,
                    "case_requests": pages + redirects + private_requests,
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
                    format!("http://REALISTIC.LOCALHOST:18080/sites/{pages}/moved/{effective}#frag")
                } else {
                    format!("http://realistic.localhost:18080/sites/{pages}/{effective}")
                };
                raw_item(url, 200)
            })
            .collect()
    }

    #[test]
    fn verifies_raw_visits_independently_at_999_and_1001_without_article_records() {
        for (pages, use_moved, obs) in [
            (999_u64, true, full_realistic_observations(999, false)),
            (
                1_001_u64,
                false,
                aggregated_realistic_observations(1_001, false, 0, 0),
            ),
        ] {
            let items = realistic_client_items(pages, use_moved, false);
            assert!(
                items
                    .iter()
                    .all(|i| i.title.is_none() && i.main_text.is_none() && i.format.is_none())
            );
            let verdict = evaluate_raw_visit_trial(&RawVisitTrialInput {
                scenario: "raw",
                seed_url: &format!("http://realistic.localhost:18080/sites/{pages}/1"),
                expected_pages: pages,
                respect_robots: false,
                adapter_ok: true,
                reported_pages: pages,
                items: &items,
                observations: Some(&obs),
            });
            assert!(
                verdict.ok,
                "expected {pages}-page raw visit trial to pass: {verdict:?}"
            );
            assert_eq!(verdict.eligibility, WitnessEligibility::Eligible);
            assert_eq!(verdict.verified_pages, pages);
            assert_eq!(verdict.false_success_count, 0);
        }
    }

    #[test]
    fn rejects_duplicate_substitution_at_fixed_total_on_both_sides_of_aggregation_boundary() {
        // 999 pages (full log side): replace page 42 with duplicate of page 1.
        let clean_999_items = realistic_client_items(999, false, false);
        let dup_999_items = realistic_client_items(999, false, true);
        let clean_999_obs = full_realistic_observations(999, false);
        let dup_999_obs = full_realistic_observations(999, true);

        let client_dup_999 = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://realistic.localhost:8080/sites/999/1",
            expected_pages: 999,
            respect_robots: false,
            adapter_ok: true,
            reported_pages: 999,
            items: &dup_999_items,
            observations: Some(&clean_999_obs),
        });
        assert!(!client_dup_999.ok);
        assert!(
            client_dup_999
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("duplicates=1") && r.contains("missing=1"))
        );

        let server_dup_999 = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://realistic.localhost:8080/sites/999/1",
            expected_pages: 999,
            respect_robots: false,
            adapter_ok: true,
            reported_pages: 999,
            items: &clean_999_items,
            observations: Some(&dup_999_obs),
        });
        assert!(!server_dup_999.ok);
        assert!(
            server_dup_999
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("full log") && r.contains("duplicates=1"))
        );

        // 1,001 pages (aggregated benchmark_counters side): replace page 42 with duplicate of page 1.
        let clean_1001_items = realistic_client_items(1_001, false, false);
        let dup_1001_items = realistic_client_items(1_001, false, true);
        let clean_1001_obs = aggregated_realistic_observations(1_001, false, 0, 0);
        let dup_1001_obs = aggregated_realistic_observations(1_001, true, 0, 0);

        let client_dup_1001 = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://realistic.localhost:8080/sites/1001/1",
            expected_pages: 1_001,
            respect_robots: false,
            adapter_ok: true,
            reported_pages: 1_001,
            items: &dup_1001_items,
            observations: Some(&clean_1001_obs),
        });
        assert!(!client_dup_1001.ok);
        assert!(
            client_dup_1001
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("duplicates=1") && r.contains("missing=1"))
        );

        let server_dup_1001 = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://realistic.localhost:8080/sites/1001/1",
            expected_pages: 1_001,
            respect_robots: false,
            adapter_ok: true,
            reported_pages: 1_001,
            items: &clean_1001_items,
            observations: Some(&dup_1001_obs),
        });
        assert!(!server_dup_1001.ok);
        assert!(
            server_dup_1001
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("aggregated counters") && r.contains("digest mismatch"))
        );
    }

    #[test]
    fn forbidden_requests_invalidate_success_on_both_sides_of_boundary() {
        let items_999 = realistic_client_items(999, false, false);
        let mut obs_999 = full_realistic_observations(999, false);
        obs_999["requests"]
            .as_array_mut()
            .expect("array")
            .push(obs_req(99_999, "realistic.localhost", "/robots.txt", 404));
        let forbidden_999 = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://realistic.localhost:8080/sites/999/1",
            expected_pages: 999,
            respect_robots: false,
            adapter_ok: true,
            reported_pages: 999,
            items: &items_999,
            observations: Some(&obs_999),
        });
        assert!(!forbidden_999.ok);
        assert!(
            forbidden_999
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("forbidden"))
        );

        let items_1001 = realistic_client_items(1_001, false, false);
        let obs_1001_robots = aggregated_realistic_observations(1_001, false, 1, 0);
        let forbidden_1001 = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://realistic.localhost:8080/sites/1001/1",
            expected_pages: 1_001,
            respect_robots: false,
            adapter_ok: true,
            reported_pages: 1_001,
            items: &items_1001,
            observations: Some(&obs_1001_robots),
        });
        assert!(!forbidden_1001.ok);
        assert!(
            forbidden_1001
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("/robots.txt"))
        );

        let obs_1001_private = aggregated_realistic_observations(1_001, false, 0, 1);
        let forbidden_private = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://realistic.localhost:8080/sites/1001/1",
            expected_pages: 1_001,
            respect_robots: true,
            adapter_ok: true,
            reported_pages: 1_001,
            items: &items_1001,
            observations: Some(&obs_1001_private),
        });
        assert!(!forbidden_private.ok);
        assert!(
            forbidden_private
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("/private"))
        );
    }

    #[test]
    fn reports_unsupported_witnesses_as_ineligible() {
        // Unsupported host graph.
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

        // Legacy benchmark_counters payload missing case_200_visit_digest.
        let legacy_obs = json!({
            "mode": OBSERVATIONS_MODE_BENCHMARK_COUNTERS,
            "total_requests": 1001,
            "hosts": {
                "realistic.localhost": {
                    "requests": 1001,
                    "case_requests": 1001,
                    "statuses": { "200": 1001 }
                }
            }
        });
        let legacy = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: "raw",
            seed_url: "http://realistic.localhost:8080/sites/1001/1",
            expected_pages: 1_001,
            respect_robots: false,
            adapter_ok: true,
            reported_pages: 1_001,
            items: &realistic_client_items(1_001, false, false),
            observations: Some(&legacy_obs),
        });
        assert!(!legacy.ok);
        assert!(!legacy.eligibility.is_eligible());
        assert!(
            legacy
                .eligibility
                .reason()
                .is_some_and(|r| r.contains("case_200_visit_digest"))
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
    #[expect(
        clippy::disallowed_methods,
        reason = "benchmark witness drain timing uses monotonic wall-clock Instant outside engine Clock"
    )]
    fn raw_outcomes_drain_paginates_past_1001_and_skips_non_wire_skips() {
        let mut drain = RawOutcomesDrainState::new(Instant::now());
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
