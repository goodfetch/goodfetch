//! Discovery map (`crawl.map`, spec #4753, #4822): maps allowed sitemaps and
//! seed HTTP HTML without visiting discovered candidates, answering classified
//! candidates, source statuses, and bounded omission reasons in one round trip
//! or across deterministic pages. Foxhound's own.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::catalog::{
    Entries, Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Stability, schema_of,
};
use crate::foxhound::frontier::NotAddedReason;
use crate::settings::ProjectSettings;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Which discovery sources `crawl.map` reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MapSources {
    /// Allowed sitemaps plus seed HTTP HTML.
    #[default]
    SitemapsAndSeed,
    /// Allowed sitemaps only.
    SitemapsOnly,
}

impl MapSources {
    /// Whether this is the default (`sitemaps_and_seed`).
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::SitemapsAndSeed)
    }
}

/// Independent discovery bounds for `crawl.map`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MapLimits {
    /// Max sitemap nesting depth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_sitemap_depth: Option<u32>,
    /// Max sitemap HTTP requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_sitemap_requests: Option<u64>,
    /// Max total uncompressed sitemap bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_sitemap_bytes: Option<u64>,
    /// Max distinct candidates kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_candidates: Option<u64>,
}

impl MapLimits {
    /// Whether every bound is unset.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.max_sitemap_depth.is_none()
            && self.max_sitemap_requests.is_none()
            && self.max_sitemap_bytes.is_none()
            && self.max_candidates.is_none()
    }
}

/// One deterministic presentation-priority rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MapPriorityRule {
    /// URL glob pattern.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pattern: String,
    /// Priority score added when matched.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub priority: i64,
}

/// Optional deterministic presentation-priority configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MapPriority {
    /// Priority rules evaluated in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub rules: Vec<MapPriorityRule>,
}

/// What `crawl.map` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlMapParams {
    /// Seed URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Discovery sources.
    #[serde(default, skip_serializing_if = "MapSources::is_default")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sources: MapSources,
    /// Map limits.
    #[serde(default, skip_serializing_if = "MapLimits::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub map_limits: MapLimits,
    /// Optional presentation priority rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub priority: Option<MapPriority>,
    /// Pagination cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub after: Option<String>,
    /// Max candidates per page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit: Option<u32>,
    /// Max response bytes per page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_bytes: Option<u64>,
    /// Run settings.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub settings: Map<String, Value>,
    /// Project settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub project: Option<ProjectSettings>,
    /// Timeout in ms (`null` for none).
    #[serde(
        default,
        deserialize_with = "crate::settings::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(extend("arrived_in" = "0.1", "setting" = "timeout.run"))]
    pub timeout: Option<Option<u64>>,
}

/// Overall discovery outcome of `crawl.map`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MapStatus {
    /// Every allowed discovery source was read within limits and yielded candidates.
    Complete,
    /// Every allowed discovery source was read cleanly within limits with zero candidates.
    Empty,
    /// No discovery source could be read (unreachable, failed, or refused).
    Unavailable,
    /// Some sources succeeded while one or more failed, were malformed, or were policy-excluded.
    Partial,
    /// Discovery stopped early because one or more map limits were exhausted.
    Truncated,
}

/// Read-only admission verdict for one mapped candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionDecision {
    /// Candidate would be admitted under current Scope, policy, learned rules, and Bounds.
    Eligible,
    /// Candidate is refused by Scope, policy, robots.txt, learned rules, or Bounds.
    Denied,
    /// Candidate eligibility could not be verified (e.g. robots.txt unreachable).
    Unknown,
}

/// Kind of discovery source that produced a candidate or was read.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MapSourceKind {
    /// The submitted seed URL itself.
    Seed,
    /// Links extracted from the fetched seed HTML document.
    SeedHtml,
    /// Entries or nested sitemaps from an XML/gzip sitemap.
    Sitemap,
    /// Sitemap directives from an origin's `robots.txt`.
    RobotsTxt,
}

/// One occurrence of a candidate in a discovery source, preserving duplicate origins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CandidateSourceOccurrence {
    /// Kind of discovery source.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: MapSourceKind,
    /// URL of the source where the candidate appeared.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source_url: String,
    /// Zero-based position within that source.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub document_order: u64,
}

/// One discovered candidate classified without visiting it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MapCandidate {
    /// Resolved URL (or raw URL if unparseable).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Canonical Frontier URL key when parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub canonical_url: Option<String>,
    /// Read-only admission decision.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub decision: AdmissionDecision,
    /// Frontier refusal reason when denied by Scope, policy, rules, or Bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: Option<NotAddedReason>,
    /// Additional refusal or uncertainty detail (such as `robots_txt` or `robots_txt_unreachable`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub detail: Option<String>,
    /// Every discovery source occurrence of this candidate, preserving duplicate origins.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sources: Vec<CandidateSourceOccurrence>,
    /// Stable zero-based presentation index preserved across pages.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub order: u64,
    /// Deterministic presentation priority score; present only when `priority` was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub priority_score: Option<i64>,
}

/// Outcome of reading one discovery source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MapSourceOutcome {
    /// Source was read and yielded entries or links.
    Read,
    /// Source was valid and readable but contained zero entries or links.
    ValidEmpty,
    /// Fetching the source failed.
    Failed,
    /// Source body was malformed or exceeded sitemap parse limits.
    Malformed,
    /// Source was excluded by Scope, domain policy, or robots.txt.
    PolicyExcluded,
    /// Source was omitted because a map limit was exhausted.
    LimitOmitted,
}

/// Per-source discovery report entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MapSourceStatus {
    /// Kind of discovery source.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: MapSourceKind,
    /// Source URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Nesting depth (0 for seed/root sources, 1+ for nested sitemaps).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub depth: u32,
    /// Outcome for this source.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub outcome: MapSourceOutcome,
    /// Candidates discovered from this source.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub candidates_found: u64,
    /// Uncompressed bytes read from this source.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub bytes_read: u64,
    /// Optional detail explaining failure, malformation, exclusion, or omission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub detail: Option<String>,
}

/// Why sources or candidates were omitted from the map.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MapOmissionKind {
    /// Nested sitemap exceeded `max_sitemap_depth`.
    MaxSitemapDepth,
    /// Sitemap fetch skipped because `max_sitemap_requests` was reached.
    MaxSitemapRequests,
    /// Sitemap skipped or stopped because `max_sitemap_bytes` was reached.
    MaxSitemapBytes,
    /// Additional candidates omitted because `max_candidates` was reached.
    MaxCandidates,
    /// Source excluded by Scope, domain policy, or robots.txt.
    PolicyExcluded,
    /// Source fetch failed.
    SourceFailed,
    /// Source body was malformed or unreadable.
    SourceMalformed,
}

/// Bounded summary of omitted sources or candidates for one reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MapOmission {
    /// Reason for omission.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: MapOmissionKind,
    /// Total number of omitted items for this reason.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub count: u64,
    /// Applied limit value when a limit triggered the omission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit: Option<u64>,
    /// Bounded sample of omitted URLs (at most 5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sample_urls: Vec<String>,
}

/// What `crawl.map` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlMapResult {
    /// Overall discovery status (`complete`, `empty`, `unavailable`, `partial`, or `truncated`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: MapStatus,
    /// Seed URL submitted to `crawl.map`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub seed_url: String,
    /// Final seed URL after policy-permitted redirects, when fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub final_seed_url: Option<String>,
    /// Candidates on this page, preserving origin, decision, reason, order, and optional score.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub candidates: Vec<MapCandidate>,
    /// Status of every discovery source considered.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sources_read: Vec<MapSourceStatus>,
    /// Bounded omission summaries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub omissions: Vec<MapOmission>,
    /// Effective limits applied to this discovery map.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limits_applied: MapLimits,
    /// Cursor for the next page; absent on the final page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub next: Option<String>,
}

/// `crawl.map`.
pub const CRAWL_MAP: Operation = Operation {
    name: "crawl.map",
    description: "Maps allowed sitemaps and seed HTML without visiting candidates, returning classified candidates, source statuses, and bounded omissions.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<CrawlMapParams>,
    result: schema_of::<CrawlMapResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[CRAWL_MAP],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};
