//! Bounded crawl quality comparison (`run.compare_quality`, spec #4752,
//! issue #4849): compares field presence coverage, Record volume, blocked
//! responses, unavailable responses, and page failures across a bounded history
//! window through an authorized Client.
//!
//! `Reach::SdkOnly` keeps `foxhound/full` MCP `tools/list` wire bytes untouched
//! (0 B delta) while projecting strongly typed structs to Rust, TypeScript, and
//! Python Foxhound SDKs.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{
    Entries, Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Stability, schema_of,
};
use crate::foxhound::yield_check::YieldEndingSnapshot;
use crate::run::{Completeness, Lifecycle, RunId, Verdict};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Default bounded history window when `window` is omitted.
pub const DEFAULT_QUALITY_WINDOW: u32 = 10;

/// Maximum bounded history window permitted by `run.compare_quality`.
pub const MAX_QUALITY_WINDOW: u32 = 50;

/// Maximum basis-point value (100.00%).
pub const MAX_BASIS_POINTS: u32 = 10_000;

/// Explicit deterministic thresholds for `run.compare_quality`, expressed in
/// basis points (`0..=10_000`, where `10_000` equals 100.00%).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QualityThresholds {
    /// Minimum required field presence coverage (`observed_bps < min` breaches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub min_field_coverage_bps: Option<u32>,
    /// Maximum allowed field presence coverage drop vs comparable history (`drop_bps > max` breaches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_field_drop_bps: Option<u32>,
    /// Maximum allowed Record volume drop vs comparable history (`drop_bps > max` breaches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_volume_drop_bps: Option<u32>,
    /// Maximum allowed blocked-response share (`blocked_bps > max` breaches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_blocked_bps: Option<u32>,
    /// Maximum allowed page-failure share (`failed_bps > max` breaches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_error_bps: Option<u32>,
    /// Maximum allowed response-unavailable share (`unavailable_bps > max` breaches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_unavailable_bps: Option<u32>,
}

/// Parameters for `run.compare_quality`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunCompareQualityParams {
    /// Current crawl Run ID to evaluate.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Bounded prior crawl Run IDs to compare against.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub history_run_ids: Vec<RunId>,
    /// Dataset to inspect; defaults to `default` (or `pages` if `default` is undeclared).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: Option<String>,
    /// Field names to measure presence coverage on; empty infers observed top-level fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fields: Vec<String>,
    /// Maximum number of history Runs to read (default 10, max 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub window: Option<u32>,
    /// When set, inspect at most this many committed Records per Run (sample can warn only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sample_size: Option<u32>,
    /// Expected deterministic eligibility filter; mismatches mark history incomparable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub eligibility: Option<String>,
    /// Explicit deterministic comparison thresholds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub thresholds: Option<QualityThresholds>,
    /// When `true`, disables comparison with zero Run or Dataset reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub disabled: Option<bool>,
}

/// Whether field coverage inspected the complete population or a bounded sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QualityPopulation {
    /// Every committed Record in the Dataset was inspected.
    Complete,
    /// A bounded sample of Records was inspected (can warn only, never reject).
    Sample,
}

/// Overall assessment outcome of `run.compare_quality`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QualityStatus {
    /// Comparison was disabled; zero Run or Dataset reads were performed.
    Disabled,
    /// Conclusions were suppressed due to missing/inaccessible/incomparable history or zero denominator.
    Suppressed,
    /// All declared deterministic checks passed.
    Passed,
    /// One or more checks breached on a sample (advisory warning only).
    Warned,
    /// One or more declared deterministic checks failed on complete comparable evidence.
    Rejected,
}

/// Severity of one threshold finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QualityFindingSeverity {
    /// Advisory warning (e.g., from a sampled inspection).
    Warn,
    /// Deterministic rejection backed by complete comparable evidence.
    Reject,
}

/// One deterministic threshold finding produced by `run.compare_quality`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QualityFinding {
    /// Machine-readable finding code.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
    /// Finding severity (`warn` for samples, `reject` only on complete comparable evidence).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub severity: QualityFindingSeverity,
    /// Affected field name, if field-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub field: Option<String>,
    /// Observed rate or drop in basis points.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub observed_bps: u32,
    /// Declared threshold in basis points.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub threshold_bps: u32,
    /// Baseline rate in basis points when comparing against history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub baseline_bps: Option<u32>,
    /// Human-readable explanation.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
}

/// Distinct breakdown of succeeded, blocked, response-unavailable, failed, and
/// skipped requests for one Run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QualityErrorBreakdown {
    /// Requests that succeeded.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub succeeded: u64,
    /// Requests blocked by the site (counted separately from failures).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub blocked: u64,
    /// Requests where the site response was unavailable (5xx/408/network/timeout/Retry-After).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub response_unavailable: u64,
    /// Requests that ended in a page/handler failure (excluding blocked and unavailable).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub failed: u64,
    /// Requests skipped by crawl rules.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub skipped: u64,
    /// Denominator (`succeeded + blocked + response_unavailable + failed`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub denominator: u64,
    /// Blocked share in basis points; `None` when `denominator == 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub blocked_bps: Option<u32>,
    /// Response-unavailable share in basis points; `None` when `denominator == 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unavailable_bps: Option<u32>,
    /// Page-failure share in basis points; `None` when `denominator == 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub failed_bps: Option<u32>,
}

/// Field presence coverage for one named field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FieldCoverage {
    /// Top-level Record field name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub field: String,
    /// Inspected Records in the current Run where the field is present and non-null.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub numerator: u64,
    /// Total inspected Records in the current Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub denominator: u64,
    /// Current presence coverage in basis points; `None` when `denominator == 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub coverage_bps: Option<u32>,
    /// Aggregated numerator across comparable history Runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub baseline_numerator: Option<u64>,
    /// Aggregated denominator across comparable history Runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub baseline_denominator: Option<u64>,
    /// Comparable history coverage in basis points; `None` when unavailable or denominator is zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub baseline_coverage_bps: Option<u32>,
    /// Signed change (`coverage_bps - baseline_coverage_bps`); `None` when incomparable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delta_bps: Option<i32>,
}

/// Preserved summary of one Run inspected by `run.compare_quality`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunQualityEntry {
    /// Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Whether this Run was accessible to the calling Client (false reveals zero row data).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accessible: bool,
    /// Whether this Run is comparable with the current Run's scope and eligibility.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub comparable: bool,
    /// Reason this Run was inaccessible or excluded from historical comparison, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exclusion_reason: Option<String>,
    /// Run Lifecycle when accessible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lifecycle: Option<Lifecycle>,
    /// Run Verdict when accessible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub verdict: Option<Verdict>,
    /// Run Completeness when accessible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub completeness: Option<Completeness>,
    /// Effective eligibility filter recorded on this Run, when accessible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub eligibility: Option<String>,
    /// Total committed Records in the inspected Dataset; `None` when inaccessible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub records_total: Option<u64>,
    /// Committed Records inspected for field coverage (`<= sample_size` when sampled).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub records_inspected: u64,
    /// Separate breakdown of succeeded, blocked, response-unavailable, failed, and skipped requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub errors: Option<QualityErrorBreakdown>,
    /// Distinct older endings preserved across resume cycles, kept separate from the current Run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub prior_endings: Vec<YieldEndingSnapshot>,
}

/// Answer of `run.compare_quality`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunCompareQualityResult {
    /// Evaluated current Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Inspected Dataset name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// Overall comparison status (`disabled`, `suppressed`, `passed`, `warned`, or `rejected`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: QualityStatus,
    /// Whether the comparison inspected the complete population or a sample.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub population: QualityPopulation,
    /// Effective bounded history window applied.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub window: u32,
    /// Sample cap per Run when sampling was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sample_size: Option<u32>,
    /// Number of Runs opened/read (`0` when disabled).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reads_performed: u64,
    /// True when sampling, inaccessible history, or incomplete crawl coverage prevented complete evidence.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub incomplete_coverage: bool,
    /// Reasons conclusions were suppressed, empty when not suppressed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub suppressed_reasons: Vec<String>,
    /// Current Run's preserved quality summary.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub current: RunQualityEntry,
    /// Bounded history Runs inspected, preserving known counts and marking inaccessible or incomparable entries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub history: Vec<RunQualityEntry>,
    /// Field presence coverage table with numerator, denominator, coverage, and baseline delta.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub field_coverage: Vec<FieldCoverage>,
    /// Threshold findings (warnings on sample; rejections only on complete comparable evidence).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub findings: Vec<QualityFinding>,
}

/// `run.compare_quality` (spec #4752, issue #4849).
pub const RUN_COMPARE_QUALITY: Operation = Operation {
    name: "run.compare_quality",
    description: "Compares field presence coverage, Record volume, blocked responses, unavailable responses, and page failures across a bounded history window of crawl Runs.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<RunCompareQualityParams>,
    result: schema_of::<RunCompareQualityResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Every catalog entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[RUN_COMPARE_QUALITY],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};
