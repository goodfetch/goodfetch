//! ADR 0025 3+1 views, normalized compute-density economics, exact aggregation
//! algebra, and full invalidation propagation (spec #4144, ticket #4173).
//!
//! Renders all three ADR 0025 views plus View 4 normalized compute-density cost:
//! 1. **View 1 (Raw):** verified throughput (computed over true cell `window_ms`,
//!    fixing legacy bug B), verified & `false_success` counts, merged `HdrHistogram`
//!    quantiles (`p95` suppressed below 59 samples, `p99` below 299).
//! 2. **View 2 (Per Verified Result):** `wall_ms`, `CPU·s`, `RAM·GB·s`, `memory.peak`.
//! 3. **View 3 (Dedicated Host Economics, ADR 0025):** dedicated host-seconds and
//!    `$/1,000 verified` from the versioned rate card (`"unknown"` when missing).
//! 4. **View 4 (Normalized Compute-Density Economics):** `CPU·s / 1,000 verified`,
//!    `RAM·GB·s / 1,000 verified`, and `$/1,000 verified` (`"unknown"` when missing).
//!
//! Size: one cohesive concern — ADR 0025 3+1 views, separated memory histories,
//! external service charges, and per-origin fixed-rate work accounting
//! (with provenance auditing isolated in [`provenance`]).

mod http;
mod provenance;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

pub use http::{HttpClientSummary, ObservedCount};
pub use provenance::{
    SPIDER_REQUIRED_HTTP_ALLOCATORS, audit_trials_provenance, is_spider_http_workload,
    spider_documented_primary_allocator,
};

use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::open_loop::histogram::{HdrHistogram, HdrHistogramSnapshot, QuantileSummary};
use crate::schema::MicroError;
use crate::trial_schema::{InvalidationState, Layer3TrialRecord};
use crate::types::{JobInputs, Metric, MissingReason, NetworkLatencyProfile};

/// Default versioned public compute Price table identifier (`goodfetch-bench/price-table.toml`).
pub const DEFAULT_RATE_CARD_VERSION: &str = "goodfetch-price-table.v1";

const BUILTIN_PRICE_TABLE_TOML: &str = include_str!("../price-table.toml");

/// Unconditional completion-rate feasibility floor (`95%`), reported separately
/// from correctness and comparative superiority (Spec #4749, #4788).
pub const COMPLETION_FEASIBILITY_FLOOR: f64 = 0.95;

/// Feasibility status relative to [`COMPLETION_FEASIBILITY_FLOOR`] (`95%`), kept
/// strictly separate from correctness (`same_work_ok` / `oracle_ok`) and
/// comparative Standing superiority (`Ahead` / `Behind` / `Equivalent`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeasibilityStatus {
    /// Unconditional completion rate meets or exceeds 95% (`>= 95/100`).
    MeetsFloor,
    /// Unconditional completion rate is strictly below 95% (`< 95/100`, e.g. `94/100`).
    BelowFloor,
    /// There are no planned blocks or the cell was invalidated.
    Unavailable,
}

impl FeasibilityStatus {
    /// Evaluates feasibility from exact integer counts `completed / total`
    /// against 95% (`20 * completed >= 19 * total`, free of float rounding drift).
    #[must_use]
    pub const fn from_counts(completed: usize, total: usize) -> Self {
        if total == 0 {
            return Self::Unavailable;
        }
        if (completed as u128) * 20 >= (total as u128) * 19 {
            Self::MeetsFloor
        } else {
            Self::BelowFloor
        }
    }

    /// Default serde fallback for historical artifacts predating `feasibility`.
    #[must_use]
    pub const fn unavailable() -> Self {
        Self::Unavailable
    }

    /// Stable `snake_case` label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MeetsFloor => "meets_floor",
            Self::BelowFloor => "below_floor",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Versioned public compute rate card pricing dedicated hosts and normalized
/// compute density (`vCPU·s` and `RAM·GB·s`).
///
/// Any missing (`None`) price produces [`CostValue::Unknown`] (`"unknown"`),
/// never `0.00`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputeRateCard {
    /// Rate card schema/version identifier.
    pub version: String,
    /// Effective date (`YYYY-MM-DD`).
    pub effective_date: String,
    /// Public source reference for the unit rates.
    pub source: String,
    /// Dedicated host hourly rate in USD (View 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedicated_host_usd_per_hour: Option<f64>,
    /// Normalized vCPU unit price in USD per `CPU·s` (View 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_cpu_second: Option<f64>,
    /// Normalized memory unit price in USD per `RAM·GB·s` (View 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_ram_gb_second: Option<f64>,
}

impl ComputeRateCard {
    /// Loads the default versioned public compute Price table embedded from
    /// `goodfetch-bench/price-table.toml` (never hardcoded in Rust).
    #[must_use]
    pub fn default_public() -> Self {
        #[derive(Deserialize)]
        struct RawCompute {
            dedicated_host_usd_per_hour: Option<f64>,
            usd_per_cpu_second: Option<f64>,
            usd_per_ram_gb_second: Option<f64>,
        }
        #[derive(Deserialize)]
        struct RawPriceTable {
            version: String,
            effective_date: String,
            source: String,
            compute: RawCompute,
        }
        let parsed: RawPriceTable = toml::from_str(BUILTIN_PRICE_TABLE_TOML)
            .expect("invariant: embedded goodfetch-bench/price-table.toml is valid TOML");
        Self {
            version: parsed.version,
            effective_date: parsed.effective_date,
            source: parsed.source,
            dedicated_host_usd_per_hour: parsed.compute.dedicated_host_usd_per_hour,
            usd_per_cpu_second: parsed.compute.usd_per_cpu_second,
            usd_per_ram_gb_second: parsed.compute.usd_per_ram_gb_second,
        }
    }

    /// Rate card with all prices omitted (for testing fail-honest `"unknown"` cost reporting).
    #[must_use]
    pub fn missing_prices() -> Self {
        Self {
            version: DEFAULT_RATE_CARD_VERSION.to_owned(),
            effective_date: "2026-11-30".to_owned(),
            source: "unpriced".to_owned(),
            dedicated_host_usd_per_hour: None,
            usd_per_cpu_second: None,
            usd_per_ram_gb_second: None,
        }
    }
}

/// Honest dollar figure: either a finite positive/zero USD cost computed from a
/// sourced price, or `"unknown"` when a unit price or verified count is missing.
/// Never coerces a missing price to `0.00`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CostValue {
    /// Sourced cost in USD.
    Usd(f64),
    /// Explicitly unknown cost (serialized as `"unknown"`).
    Unknown(UnknownCostTag),
}

/// Unit tag serializing strictly as `"unknown"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownCostTag {
    /// Price unavailable or zero verified results.
    Unknown,
}

impl CostValue {
    /// Constructs [`CostValue::Unknown`].
    #[must_use]
    pub const fn unknown() -> Self {
        Self::Unknown(UnknownCostTag::Unknown)
    }

    /// Returns the numeric USD value if known.
    #[must_use]
    pub const fn as_usd(self) -> Option<f64> {
        match self {
            Self::Usd(v) => Some(v),
            Self::Unknown(_) => None,
        }
    }

    /// Formats the cost for Markdown tables (`$0.0123` or `unknown`).
    #[must_use]
    pub fn format_markdown(self) -> String {
        match self {
            Self::Usd(v) => format!("${v:.6}"),
            Self::Unknown(_) => "unknown".to_owned(),
        }
    }
}

/// View 1 (ADR 0025): Raw throughput, latency quantiles, verified and false-success counts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RawView {
    /// Verified results per second over the full window, absent for an invalidated cell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub throughput_verified_per_sec: Option<f64>,
    /// Weighted harmonic mean of per-block fixed-work rates, undefined if a block delivered nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harmonic_mean_rate_per_sec: Option<f64>,
    /// True cumulative cell window wall seconds (`sum_blocks window_ms / 1000`).
    pub true_window_seconds: f64,
    /// Total independently verified results.
    pub verified_results: u64,
    /// Total adapter-claimed successes refuted by the oracle.
    pub false_success_count: u64,
    /// Merged `HdrHistogram` latency quantiles (never averaged across trials).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_quantiles: Option<QuantileSummary>,
}

/// View 2 (ADR 0025): Resource consumption per verified result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerVerifiedView {
    /// True cell wall milliseconds per verified result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms_per_verified: Option<f64>,
    /// Whole-tree `CPU·s` per verified result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_seconds_per_verified: Option<f64>,
    /// Whole-tree `RAM·GB·s` per verified result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_gb_seconds_per_verified: Option<f64>,
    /// Peak resident memory observed across the process tree (`memory.peak`).
    pub peak_memory_bytes: Metric<u64>,
    /// Simultaneous process-tree proportional set size peak (`sum(PSS)`), the
    /// promised memory ranking metric (`#4789`).
    #[serde(default = "metric_not_applicable_u64")]
    pub peak_sum_pss_bytes: Metric<u64>,
    /// Group peak memory (`cgroup v2` `memory.peak`), kept strictly separate from `sum(PSS)` (`#4789`).
    #[serde(default = "metric_not_applicable_u64")]
    pub cgroup_peak_bytes: Metric<u64>,
    /// Maximum child/lifetime RSS (`max_rss_bytes`), kept strictly separate from `sum(PSS)` (`#4789`).
    #[serde(default = "metric_not_applicable_u64")]
    pub max_child_rss_bytes: Metric<u64>,
    /// Idle baseline/history memory, kept strictly separate from active peaks (`#4789`).
    #[serde(default = "metric_not_applicable_u64")]
    pub idle_memory_bytes: Metric<u64>,
}

const fn metric_not_applicable_u64() -> Metric<u64> {
    Metric::NotApplicable
}

/// Separate external / third-party service charges (proxy, API, model fees),
/// never blended into normalized compute density (View 4) or dedicated host
/// rental (View 3) (Spec #4749, #4789).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExternalServiceChargesView {
    /// Total external service charges across all attempts (including failures/retries/timeouts) in USD.
    pub total_usd: CostValue,
    /// External service charges per 1,000 verified results (`"unknown"` when missing or zero verified).
    pub usd_per_1k_verified: CostValue,
    /// Whether any trial in this cell declared external service usage.
    pub applicable: bool,
}

impl ExternalServiceChargesView {
    /// Default view when no external service charges apply.
    #[must_use]
    pub const fn not_applicable() -> Self {
        Self {
            total_usd: CostValue::unknown(),
            usd_per_1k_verified: CostValue::unknown(),
            applicable: false,
        }
    }
}

/// Per-origin fixed-rate pacing policy for one target site (`#4789`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OriginPacingPolicy {
    /// Canonical origin identifier (for example `alpha.proving-ground.test`).
    pub origin: String,
    /// Minimum allowed interval between consecutive dispatches to this origin in milliseconds.
    pub min_interval_ms: f64,
    /// Maximum allowed concurrent in-flight requests to this origin.
    pub max_in_flight: u32,
}

/// One timestamped request dispatch against a single origin under fixed-rate pacing (`#4789`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OriginDispatchTimestamp {
    /// Target origin identifier.
    pub origin: String,
    /// Monotonic dispatch timestamp from window start in milliseconds.
    pub dispatched_at_ms: f64,
    /// Monotonic completion timestamp from window start in milliseconds.
    pub completed_at_ms: f64,
    /// `true` strictly for independently verified deliveries (divisor); `false` for failures/timeouts/retries.
    pub verified: bool,
    /// Whether this dispatch was a retry attempt.
    pub is_retry: bool,
}

/// Per-origin pacing and achieved-rate summary (`#4789`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerOriginPacingReport {
    /// Target origin identifier.
    pub origin: String,
    /// Configured minimum dispatch interval in milliseconds (`0.0` if undeclared).
    pub policy_min_interval_ms: f64,
    /// Configured maximum concurrent in-flight requests (`0` if undeclared/unlimited).
    #[serde(default)]
    pub policy_max_in_flight: u32,
    /// Total dispatch attempts (verified + failed + retries).
    pub total_attempts: u64,
    /// Retry dispatch attempts.
    pub retry_attempts: u64,
    /// Failed / unverified dispatch attempts.
    pub failed_attempts: u64,
    /// Verified deliveries for this origin.
    pub verified_results: u64,
    /// Minimum observed gap between consecutive dispatches to this origin (milliseconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_min_gap_ms: Option<f64>,
    /// Peak simultaneous in-flight requests observed for this origin across `[dispatched_at_ms, completed_at_ms)`.
    #[serde(default)]
    pub observed_max_in_flight: u32,
    /// Count of dispatches to this origin that violated `policy_min_interval_ms` or `policy_max_in_flight`.
    pub pacing_violations: u64,
    /// Achieved verified rate on this origin (`verified_results / span_seconds`), kept
    /// strictly separate from CPU seconds and integrated memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub achieved_rate_per_sec: Option<f64>,
}

/// Complete fixed-rate work accounting summary keeping per-origin timestamps,
/// achieved rate, CPU seconds, integrated memory, host rental, normalized compute,
/// and external service charges strictly distinct (`#4789`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FixedRateWorkSummary {
    /// First invalid active block or ledger error. Retain observations but
    /// withhold rates and unit costs for an invalid window.
    pub invalidation: InvalidationState,
    /// Per-origin timestamp and policy compliance breakdown.
    pub per_origin: BTreeMap<String, PerOriginPacingReport>,
    /// Overall achieved verified delivery rate across the window (distinct from resource cost).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub achieved_verified_rate_per_sec: Option<f64>,
    /// Total whole-tree + client-process CPU seconds across all attempts (including failures and retries).
    pub total_cpu_seconds: Metric<f64>,
    /// Total whole-tree + client-process integrated memory (`RAM·GB·s`) across all attempts.
    pub total_ram_gb_seconds: Metric<f64>,
    /// CPU seconds per 1,000 verified deliveries (`None` when zero verified or missing CPU).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_seconds_per_1k_verified: Option<f64>,
    /// Integrated memory (`RAM·GB·s`) per 1,000 verified deliveries (`None` when zero verified or missing RAM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_gb_seconds_per_1k_verified: Option<f64>,
    /// Normalized compute cost per 1,000 verified deliveries against the versioned rate card.
    pub compute_usd_per_1k_verified: CostValue,
    /// Actual dedicated host rental per 1,000 verified deliveries (kept separate from compute).
    pub dedicated_host_usd_per_1k_verified: CostValue,
    /// External / third-party service charges per 1,000 verified deliveries (kept separate from compute and host).
    pub external_service_usd_per_1k_verified: CostValue,
    /// Versioned rate card identifier applied.
    pub rate_card_version: String,
    /// Total dispatch attempts across all origins (including failures and retries).
    pub total_attempts: u64,
    /// Total verified deliveries. Only a valid window can use this count as a cost divisor.
    pub verified_results: u64,
    /// Whether any trial included separate client-process resource accounting.
    pub includes_client_processes: bool,
    /// `true` iff every observed origin was declared and recorded zero pacing violations.
    pub all_origin_policies_respected: bool,
}

/// View 3 (ADR 0025): Dedicated host economics (`$/1,000 verified`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DedicatedHostView {
    /// Total dedicated host-seconds occupied across blocks (from true `window_ms`).
    pub dedicated_host_seconds: f64,
    /// Dedicated host cost per 1,000 verified results (`"unknown"` if rate missing).
    pub usd_per_1k_verified: CostValue,
}

/// View 4: Normalized compute-density economics (`CPU·s` + `RAM·GB·s` -> `$/1,000 verified`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputeDensityView {
    /// Whole-tree `CPU·s` per 1,000 verified results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_seconds_per_1k_verified: Option<f64>,
    /// Whole-tree `RAM·GB·s` per 1,000 verified results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_gb_seconds_per_1k_verified: Option<f64>,
    /// Normalized compute-density cost per 1,000 verified results (`"unknown"` if any unit rate missing).
    pub usd_per_1k_verified: CostValue,
}

/// Whether one set of planned inputs describes every active job in a cell.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JobConstraints {
    /// Common inputs across all active jobs.
    Consistent(JobInputs),
    /// The records disagree or only some records supply an input contract.
    Inconsistent,
}

/// Browser delivery under the observed profile, excluded from comparison and cost divisors.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DescriptiveDelivery {
    /// Blocks where every requested job delivered its full result.
    pub blocks_completed: usize,
    /// Fraction of attempted blocks that completed, absent for an invalidated cell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_rate: Option<f64>,
    /// Pages delivered by jobs that passed the independent delivery oracle.
    pub delivered_results: u64,
    /// Delivered pages per second including failures, absent for an invalidated cell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered_per_sec: Option<f64>,
}

/// Complete ADR 0025 3+1 view bundle for one `(campaign, host_hard_hash, family,
/// compile, guarantee, concurrency, network_profile, arm)` cell.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CellThreePlusOneViews {
    /// Campaign identifier.
    pub campaign: String,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint (`key.host_id`).
    pub host_hard_hash: String,
    /// ADR 0025 family / scenario name.
    pub family: String,
    /// Product identifier.
    pub product: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    #[serde(default = "default_warm_lifecycle")]
    pub lifecycle: LifecycleKind,
    /// Deterministic workload configuration digest.
    #[serde(default)]
    pub workload_digest: String,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Settings/controls profile distinguishing configurations beyond `guarantee_axis`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Predeclared exclusions in the active records of this cell.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub descriptive_reasons: BTreeSet<String>,
    /// Requested inputs alongside the effective workload size and concurrency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_constraints: Option<JobConstraints>,
    /// Client-side dispatches, actual settings and site observations, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_client: Option<HttpClientSummary>,
    /// Allocation strategy (`system`, `jemalloc`, `mimalloc`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocator: Option<String>,
    /// Active worker concurrency.
    pub concurrency: u32,
    /// Active network latency profile (`none`, `rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    pub network_profile: NetworkLatencyProfile,
    /// Arm identifier.
    pub arm: String,
    /// Total active blocks observed in this cell.
    pub blocks_total: usize,
    /// Count of active blocks passing all verification & `same_work` checks.
    pub blocks_completed: usize,
    /// Completion rate `k_ok / B`, absent for an invalidated cell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_rate: Option<f64>,
    /// Functional completion on a descriptive browser or rendered arm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptive_delivery: Option<DescriptiveDelivery>,
    /// 95% completion feasibility status, reported separately from correctness and superiority (`#4788`).
    #[serde(default = "FeasibilityStatus::unavailable")]
    pub feasibility: FeasibilityStatus,
    /// Propagated invalidation state across every active trial in this cell.
    pub invalidation: InvalidationState,
    /// Rate card version applied to Views 3 and 4.
    pub rate_card_version: String,
    /// View 1: Raw throughput, verified/false-success counts, merged `HdrHistogram` quantiles.
    pub view1_raw: RawView,
    /// View 2: Per verified result resource costs.
    pub view2_per_verified: PerVerifiedView,
    /// View 3: Dedicated host economics.
    pub view3_dedicated_host: DedicatedHostView,
    /// View 4: Normalized compute-density economics.
    pub view4_compute_density: ComputeDensityView,
    /// Separate external / third-party service charges (`#4789`).
    #[serde(default = "ExternalServiceChargesView::not_applicable")]
    pub external_service_charges: ExternalServiceChargesView,
    /// Optional mean extraction F1 across active trials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_extraction_f1: Option<f64>,
    /// Optional mean extraction ROUGE-LSum across active trials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_extraction_rouge_lsum: Option<f64>,
    /// Aggregated Level 3 anti-bot `W8` cell evidence (`#4675`, ADR 0035, ADR 0150).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antibot_w8: Option<crate::antibot_w8::W8CellSummary>,
}

impl CellThreePlusOneViews {
    /// Rates share the same active blocks and are unavailable together on invalidation.
    pub(crate) fn verified_rates(&self) -> Option<(f64, f64)> {
        self.completion_rate
            .zip(self.view1_raw.throughput_verified_per_sec)
            .filter(|_| self.invalidation.is_valid())
    }

    /// Descriptive views retain the observed work without establishing a Standing or target.
    #[must_use]
    pub fn is_descriptive(&self) -> bool {
        crate::types::is_descriptive_site_ledger_family(&self.family)
            || !self.descriptive_reasons.is_empty()
            || self
                .settings_profile
                .as_deref()
                .and_then(crate::types::descriptive_controls)
                .is_some()
    }
}

/// Weighted harmonic mean for fixed-work rates: `sum(w_i) / sum(w_i / r_i)`.
///
/// Returns `None` if input is empty or any weight/rate is non-positive or non-finite.
#[must_use]
pub fn weighted_harmonic_mean(rate_weight_pairs: &[(f64, f64)]) -> Option<f64> {
    if rate_weight_pairs.is_empty() {
        return None;
    }
    let mut weight_sum = 0.0_f64;
    let mut denom = 0.0_f64;
    for &(rate, weight) in rate_weight_pairs {
        if !rate.is_finite() || rate <= 0.0 || !weight.is_finite() || weight <= 0.0 {
            return None;
        }
        weight_sum += weight;
        denom += weight / rate;
    }
    (denom > 0.0 && denom.is_finite()).then_some(weight_sum / denom)
}

/// Weighted arithmetic mean for times and costs: `sum(w_i * x_i) / sum(w_i)`.
#[must_use]
pub fn weighted_arithmetic_mean(value_weight_pairs: &[(f64, f64)]) -> Option<f64> {
    if value_weight_pairs.is_empty() {
        return None;
    }
    let mut num = 0.0_f64;
    let mut weight_sum = 0.0_f64;
    for &(value, weight) in value_weight_pairs {
        if !value.is_finite() || !weight.is_finite() || weight <= 0.0 {
            return None;
        }
        num += value * weight;
        weight_sum += weight;
    }
    (weight_sum > 0.0).then_some(num / weight_sum)
}

/// Exact geometric mean for positive dimensionless ratios: `exp(mean(ln(r_i)))`.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "ratio count stays well within f64 exact integer range"
)]
pub fn geometric_mean(ratios: &[f64]) -> Option<f64> {
    if ratios.is_empty() {
        return None;
    }
    let mut log_sum = 0.0_f64;
    for &r in ratios {
        if !r.is_finite() || r <= 0.0 {
            return None;
        }
        log_sum += r.ln();
    }
    Some((log_sum / ratios.len() as f64).exp())
}

/// Merges multiple [`HdrHistogramSnapshot`] distributions without ever averaging percentiles.
///
/// # Errors
///
/// Returns [`MicroError`] if two histograms have incompatible parameters.
pub fn merge_histograms(
    snapshots: &[&HdrHistogramSnapshot],
) -> Result<Option<QuantileSummary>, MicroError> {
    let Some((first, rest)) = snapshots.split_first() else {
        return Ok(None);
    };
    let mut merged = HdrHistogram::from_snapshot(first)?;
    for snap in rest {
        let hist = HdrHistogram::from_snapshot(snap)?;
        merged.merge(&hist)?;
    }
    Ok(Some(QuantileSummary::from_histogram(&merged)))
}

const fn default_warm_lifecycle() -> LifecycleKind {
    LifecycleKind::Warm
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CellGroupKey<'a> {
    campaign: &'a str,
    host_hard_hash: &'a str,
    family: &'a str,
    lifecycle: LifecycleKind,
    workload_digest: &'a str,
    workload_size: Option<u64>,
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    settings_profile: Option<&'a str>,
    descriptive: bool,
    allocator: Option<&'a str>,
    concurrency: u32,
    network_profile: NetworkLatencyProfile,
    arm: &'a str,
}

impl CellGroupKey<'_> {
    fn settings_label(self) -> Option<String> {
        self.settings_profile.map(|label| {
            if self.descriptive {
                crate::types::descriptive_profile(label)
            } else {
                label.to_owned()
            }
        })
    }
}

/// Builds deterministic ADR 0025 3+1 views for every active `(campaign,
/// host_hard_hash, family, compile_axis, guarantee_axis, concurrency,
/// network_profile, arm)` cell in `records`.
///
/// Row-permutation invariant: sorting occurs before aggregation. Archived
/// `--redo` originals are excluded from active totals while remaining in the
/// audit ledger. Any host, network, or oracle invalidation propagates to the cell view.
///
/// # Errors
///
/// Returns [`MicroError`] for duplicate tasks, missing windows, mixed builds
/// in one arm or incompatible `HdrHistogram` snapshots.
pub fn build_views(
    records: &[Layer3TrialRecord],
    rate_card: &ComputeRateCard,
) -> Result<Vec<CellThreePlusOneViews>, MicroError> {
    group_cells(records, |r| !r.is_descriptive_site_ledger())?
        .into_iter()
        .map(|(key, records)| aggregate_cell_view(key, &records, rate_card))
        .collect()
}

fn group_cells(
    records: &[Layer3TrialRecord],
    include: impl Fn(&Layer3TrialRecord) -> bool,
) -> Result<BTreeMap<CellGroupKey<'_>, Vec<&Layer3TrialRecord>>, MicroError> {
    crate::trial_schema::validate_active_identities(records)
        .map_err(|error| MicroError::InvalidArgument(error.to_string()))?;
    let mut active: Vec<_> = records
        .iter()
        .filter(|r| r.is_active() && include(r))
        .collect();
    active.sort_by(|a, b| a.canonical_sort_key().cmp(&b.canonical_sort_key()));

    let mut groups: BTreeMap<CellGroupKey<'_>, Vec<&Layer3TrialRecord>> = BTreeMap::new();
    for rec in active {
        let descriptive = rec.is_descriptive();
        let settings_profile = if descriptive {
            let label = rec
                .key
                .settings_profile
                .as_deref()
                .unwrap_or_else(|| rec.key.guarantee_axis.label());
            Some(crate::types::descriptive_controls(label).unwrap_or(label))
        } else {
            rec.key.settings_profile.as_deref()
        };
        let key = CellGroupKey {
            campaign: rec.key.campaign.as_str(),
            host_hard_hash: rec.key.host_id.as_str(),
            family: rec.family.as_str(),
            lifecycle: rec.lifecycle,
            workload_digest: rec.key.workload_digest.as_str(),
            workload_size: rec.key.workload_size,
            compile_axis: rec.key.compile_axis,
            guarantee_axis: rec.key.guarantee_axis,
            settings_profile,
            descriptive,
            allocator: rec.key.allocator.as_deref(),
            concurrency: rec.key.concurrency,
            network_profile: rec.network_profile,
            arm: rec.key.arm.as_str(),
        };
        groups.entry(key).or_default().push(rec);
    }

    for (key, cell_records) in &groups {
        let mut tasks = BTreeSet::new();
        let mut identity = None;
        for &rec in cell_records {
            if !rec.has_measured_window() {
                return Err(MicroError::InvalidArgument(format!(
                    "invalid window for task `{}` of arm `{}` in block {} of family `{}`",
                    rec.key.task, key.arm, rec.key.block, key.family
                )));
            }
            // Validate declared builds here. Missing or wrong binary provenance
            // has its own detailed audit, including prior-release trials.
            let variant = (&rec.product, &rec.key.product_version, &rec.key.commit);
            if identity
                .replace(variant)
                .is_some_and(|previous| previous != variant)
            {
                return Err(MicroError::InvalidArgument(format!(
                    "mixed builds for arm `{}` in family `{}`",
                    key.arm, key.family
                )));
            }
            if !tasks.insert((rec.key.block, &rec.key.task)) {
                return Err(MicroError::InvalidArgument(format!(
                    "duplicate active task `{}` for arm `{}` in block {} of family `{}`",
                    rec.key.task, key.arm, rec.key.block, key.family
                )));
            }
        }
    }
    Ok(groups)
}

#[derive(Clone, Copy, Debug, Default)]
enum SumState {
    #[default]
    Empty,
    Sum(f64),
    Missing,
}

impl SumState {
    fn add(&mut self, value: f64) {
        if !value.is_finite() || value < 0.0 {
            self.mark_missing();
            return;
        }
        match self {
            Self::Empty => *self = Self::Sum(value),
            Self::Sum(acc) if (*acc + value).is_finite() => *acc += value,
            Self::Sum(_) => self.mark_missing(),
            Self::Missing => {}
        }
    }

    const fn mark_missing(&mut self) {
        *self = Self::Missing;
    }

    const fn measured(self) -> Option<f64> {
        match self {
            Self::Sum(v) => Some(v),
            Self::Empty | Self::Missing => None,
        }
    }
}

/// Shared fail-honest CPU, integrated RAM, and external-charge accumulator
/// charging all attempts (including failures, retries, timeouts, and client
/// processes) without coercing missing samples to zero (`#4789`).
#[derive(Clone, Debug, Default)]
pub(crate) struct TrialResourceAccumulator {
    cpu: SumState,
    ram: SumState,
    external_usd: SumState,
    pub(crate) includes_client_processes: bool,
}

impl TrialResourceAccumulator {
    pub(crate) fn record_trial(&mut self, rec: &Layer3TrialRecord) {
        self.record_usage(&rec.usage);
        if let Some(client) = &rec.client_usage {
            self.includes_client_processes = true;
            self.record_usage(client);
        }
        if let Some(ext) = &rec.external_service_charge_usd {
            match ext {
                Metric::Measured(v) => self.external_usd.add(*v),
                Metric::NotApplicable => {}
                _ => self.external_usd.mark_missing(),
            }
        }
    }

    fn record_usage(&mut self, usage: &crate::types::ProcessTreeUsage) {
        if let Some(cpu) = usage.cpu.measured_value()
            && cpu.user_seconds >= 0.0
            && cpu.system_seconds >= 0.0
        {
            self.cpu.add(cpu.total_seconds());
        } else {
            self.cpu.mark_missing();
        }
        if let Some(ram) = usage.ram_gb_seconds.measured_value() {
            self.ram.add(*ram);
        } else {
            self.ram.mark_missing();
        }
    }

    pub(crate) const fn total_cpu_seconds(&self) -> Option<f64> {
        self.cpu.measured()
    }

    pub(crate) const fn total_ram_gb_seconds(&self) -> Option<f64> {
        self.ram.measured()
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "verified counts fit cleanly within f64 exact integer range"
    )]
    pub(crate) fn external_service_view(&self, verified: u64) -> ExternalServiceChargesView {
        match self.external_usd {
            SumState::Empty => ExternalServiceChargesView::not_applicable(),
            SumState::Missing => ExternalServiceChargesView {
                total_usd: CostValue::unknown(),
                usd_per_1k_verified: CostValue::unknown(),
                applicable: true,
            },
            SumState::Sum(total_ext_usd) => ExternalServiceChargesView {
                total_usd: CostValue::Usd(total_ext_usd),
                usd_per_1k_verified: if verified > 0 {
                    CostValue::Usd((total_ext_usd / verified as f64) * 1_000.0)
                } else {
                    CostValue::unknown()
                },
                applicable: true,
            },
        }
    }
}

/// A client recorded separately contributes its own peak without a common
/// timestamp. Only the single-tree measurement can establish a simultaneous
/// peak. Preserve independent maxima for diagnostics and keep their sum out
/// of the ranking, even when both were fully measured.
#[must_use]
pub(crate) fn combined_trial_sum_pss_bytes(rec: &Layer3TrialRecord) -> Metric<u64> {
    let primary = &rec.usage.memory_sample.sum_pss_bytes;
    let Some(client) = &rec.client_usage else {
        // A zero sample cannot establish a live process-tree peak. Mark the
        // gap before taking maxima so another block cannot hide it.
        if matches!(primary, Metric::Measured(0)) {
            return Metric::Missing(MissingReason::SourceUnavailable {
                detail: "zero sum(PSS) sample for the process tree".to_owned(),
            });
        }
        return primary.clone();
    };
    let other = &client.memory_sample.sum_pss_bytes;
    if let (Metric::NotApplicable, reported) | (reported, Metric::NotApplicable) = (primary, other)
    {
        return match reported {
            Metric::Measured(value) => {
                Metric::partial(*value, "only one process tree reported PSS")
            }
            _ => reported.clone(),
        };
    }
    let Some(engine_peak) = primary.copied_value() else {
        return primary.clone();
    };
    let Some(client_peak) = other.copied_value() else {
        return other.clone();
    };
    let Some(sum) = engine_peak.checked_add(client_peak) else {
        return Metric::Missing(MissingReason::SourceUnavailable {
            detail: "sum of independent PSS peaks exceeds the byte counter".to_owned(),
        });
    };
    let reason = if primary.is_measured() && other.is_measured() {
        "upper bound from independent primary and client PSS peaks"
    } else {
        "incomplete coverage of independent primary and client PSS peaks"
    };
    Metric::partial(sum, reason)
}

#[derive(Default)]
struct PeakMetricTracker {
    peak: Option<u64>,
    first_absent: Option<Metric<u64>>,
    partial_reason: Option<String>,
}

impl PeakMetricTracker {
    fn record(&mut self, sample: &Metric<u64>) {
        match sample {
            Metric::Measured(v) => {
                self.peak = Some(self.peak.map_or(*v, |p| p.max(*v)));
            }
            Metric::Partial { value: v, reason } => {
                self.partial_reason.get_or_insert_with(|| reason.clone());
                self.peak = Some(self.peak.map_or(*v, |p| p.max(*v)));
            }
            absent => {
                // Inapplicable only describes the cell when every block agrees.
                if matches!(self.first_absent, None | Some(Metric::NotApplicable)) {
                    self.first_absent = Some(absent.clone());
                }
            }
        }
    }

    fn finalize(self, metric_name: &str) -> Metric<u64> {
        match self.peak {
            Some(v) if self.partial_reason.is_some() || self.first_absent.is_some() => {
                Metric::Partial {
                    value: v,
                    reason: self.partial_reason.unwrap_or_else(|| {
                        format!("one or more trials lacked a `{metric_name}` sample")
                    }),
                }
            }
            Some(v) => Metric::Measured(v),
            None => self
                .first_absent
                .unwrap_or(Metric::Missing(MissingReason::NoSamplesCollected {})),
        }
    }
}

#[derive(Default)]
struct CellMemoryHistories {
    peak_memory: PeakMetricTracker,
    peak_sum_pss: PeakMetricTracker,
    cgroup_peak: PeakMetricTracker,
    max_child_rss: PeakMetricTracker,
    idle_memory: PeakMetricTracker,
}

impl CellMemoryHistories {
    fn record_trial(&mut self, rec: &Layer3TrialRecord) {
        match (&rec.usage.peak_memory_bytes, &rec.client_usage) {
            (Metric::Measured(bytes), Some(_)) => self.peak_memory.record(&Metric::partial(
                *bytes,
                "primary tree only, separate client peak lacks a shared observation",
            )),
            (sample, _) => self.peak_memory.record(sample),
        }
        let combined_pss = combined_trial_sum_pss_bytes(rec);
        self.peak_sum_pss.record(&combined_pss);
        self.cgroup_peak
            .record(&rec.usage.memory_sample.cgroup_peak_bytes);
        self.max_child_rss
            .record(&rec.usage.memory_sample.max_rss_bytes);
        self.idle_memory
            .record(&rec.usage.memory_sample.idle_memory_bytes);
    }
}

fn compute_density_usd_per_1k(
    rate_card: &ComputeRateCard,
    cpu_per_1k: Option<f64>,
    ram_per_1k: Option<f64>,
) -> CostValue {
    match (
        rate_card.usd_per_cpu_second,
        rate_card.usd_per_ram_gb_second,
        cpu_per_1k,
        ram_per_1k,
    ) {
        (Some(cpu_rate), Some(ram_rate), Some(c1k), Some(r1k))
            if cpu_rate.is_finite()
                && cpu_rate >= 0.0
                && ram_rate.is_finite()
                && ram_rate >= 0.0 =>
        {
            CostValue::Usd(c1k * cpu_rate + r1k * ram_rate)
        }
        _ => CostValue::unknown(),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "verified result counts fit cleanly within f64 exact integer precision"
)]
fn dedicated_host_usd_per_1k(
    rate_card: &ComputeRateCard,
    true_window_seconds: f64,
    verified_results: u64,
) -> CostValue {
    match (rate_card.dedicated_host_usd_per_hour, verified_results) {
        (Some(hr), v) if hr.is_finite() && hr >= 0.0 && v > 0 && true_window_seconds > 0.0 => {
            CostValue::Usd((((true_window_seconds / 3600.0) * hr) / v as f64) * 1_000.0)
        }
        _ => CostValue::unknown(),
    }
}

/// Sweep-line peak concurrency and violation count over half-open `[dispatched_at_ms, completed_at_ms)`
/// intervals for one origin.
fn compute_in_flight_peak_and_violations(
    events: &[&OriginDispatchTimestamp],
    max_in_flight: u32,
) -> (u32, u64) {
    // Event ordering at equal timestamps:
    // 0 = completion of an earlier non-zero interval (frees slot before new dispatch at same ms),
    // 1 = dispatch start,
    // 2 = completion of a zero-duration interval (occupied 1 slot at that instant).
    const END_NONZERO: u8 = 0;
    const START: u8 = 1;
    const END_INSTANT: u8 = 2;

    let mut sweep: Vec<(f64, u8)> = Vec::with_capacity(events.len() * 2);
    let mut timestamp_violations: u64 = 0;
    for ev in events {
        if !ev.dispatched_at_ms.is_finite() {
            timestamp_violations = timestamp_violations.saturating_add(1);
            continue;
        }
        let start = ev.dispatched_at_ms;
        sweep.push((start, START));
        if !ev.completed_at_ms.is_finite() {
            // Unterminated / timed-out request remains in-flight for subsequent dispatches.
            continue;
        }
        if ev.completed_at_ms < start {
            // Inverted completion timestamp is a pacing violation and remains in-flight.
            timestamp_violations = timestamp_violations.saturating_add(1);
            continue;
        }
        if ev.completed_at_ms > start {
            sweep.push((ev.completed_at_ms, END_NONZERO));
        } else {
            sweep.push((start, END_INSTANT));
        }
    }
    sweep.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut active: u32 = 0;
    let mut peak: u32 = 0;
    let mut violations: u64 = timestamp_violations;
    for (_, kind) in sweep {
        match kind {
            START => {
                active = active.saturating_add(1);
                peak = peak.max(active);
                if max_in_flight > 0 && active > max_in_flight {
                    violations = violations.saturating_add(1);
                }
            }
            END_NONZERO | END_INSTANT => {
                active = active.saturating_sub(1);
            }
            _ => {}
        }
    }
    (peak, violations)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "verified result counts fit cleanly within f64 exact integer precision"
)]
fn evaluate_origin_pacing(
    origin: &str,
    policy: Option<&OriginPacingPolicy>,
    events: &mut [&OriginDispatchTimestamp],
    global_min_start: &mut f64,
    global_max_end: &mut f64,
) -> (PerOriginPacingReport, bool) {
    events.sort_by(|a, b| a.dispatched_at_ms.total_cmp(&b.dispatched_at_ms));
    let min_interval = policy.map_or(0.0, |p| p.min_interval_ms.max(0.0));
    let max_in_flight = policy.map_or(0, |p| p.max_in_flight);
    let mut respected = policy.is_some() || events.is_empty();

    let mut observed_min_gap: Option<f64> = None;
    let mut interval_violations = 0_u64;
    let mut prev_dispatch: Option<f64> = None;
    let mut origin_verified = 0_u64;
    let mut origin_retries = 0_u64;
    let mut origin_failed = 0_u64;
    let mut origin_start = f64::INFINITY;
    let mut origin_end = f64::NEG_INFINITY;

    for ev in events.iter() {
        if ev.is_retry {
            origin_retries = origin_retries.saturating_add(1);
        }
        if ev.verified {
            origin_verified = origin_verified.saturating_add(1);
        } else {
            origin_failed = origin_failed.saturating_add(1);
        }
        if ev.dispatched_at_ms.is_finite() {
            origin_start = origin_start.min(ev.dispatched_at_ms);
            *global_min_start = (*global_min_start).min(ev.dispatched_at_ms);
            if let Some(prev) = prev_dispatch {
                let gap = (ev.dispatched_at_ms - prev).max(0.0);
                observed_min_gap = Some(observed_min_gap.map_or(gap, |g| g.min(gap)));
                if min_interval > 0.0 && gap + 1e-6 < min_interval {
                    interval_violations = interval_violations.saturating_add(1);
                }
            }
            prev_dispatch = Some(ev.dispatched_at_ms);
        }
        if ev.completed_at_ms.is_finite() {
            origin_end = origin_end.max(ev.completed_at_ms);
            *global_max_end = (*global_max_end).max(ev.completed_at_ms);
        }
    }

    let (observed_max_in_flight, in_flight_violations) =
        compute_in_flight_peak_and_violations(events, max_in_flight);
    let violations = interval_violations.saturating_add(in_flight_violations);
    if violations > 0 {
        respected = false;
    }

    let origin_span_secs =
        if origin_end.is_finite() && origin_start.is_finite() && origin_end > origin_start {
            (origin_end - origin_start) / 1_000.0
        } else {
            0.0
        };
    let achieved_rate_per_sec = (origin_verified > 0 && origin_span_secs > 0.0)
        .then_some(origin_verified as f64 / origin_span_secs);

    let report = PerOriginPacingReport {
        origin: origin.to_owned(),
        policy_min_interval_ms: min_interval,
        policy_max_in_flight: max_in_flight,
        total_attempts: events.len() as u64,
        retry_attempts: origin_retries,
        failed_attempts: origin_failed,
        verified_results: origin_verified,
        observed_min_gap_ms: observed_min_gap,
        observed_max_in_flight,
        pacing_violations: violations,
        achieved_rate_per_sec,
    };
    (report, respected)
}

#[derive(Default)]
struct FixedRateTotals {
    resources: TrialResourceAccumulator,
    verified_results: u64,
    trial_count: u64,
    true_window_seconds: f64,
    invalidation: InvalidationState,
}

/// Evaluate each assignment once, retaining the first invalidation and
/// distinguishing an unavailable observation from a measured zero.
pub(crate) fn observed_delivery(
    row: &Layer3TrialRecord,
    invalidation: &mut InvalidationState,
) -> Option<u64> {
    match row.delivered_results() {
        Ok(count) => Some(count),
        Err(cause) => {
            *invalidation = invalidation.combine(&cause);
            None
        }
    }
}

fn fixed_rate_totals(
    trials: &[Layer3TrialRecord],
    dispatch_verified: u64,
) -> Result<FixedRateTotals, MicroError> {
    let cells = group_cells(trials, |r| !r.is_previous_release() && !r.is_descriptive())?;
    crate::trial_schema::validate_fixed_rate_source(trials, cells.values().flatten().copied())
        .map_err(|error| MicroError::InvalidArgument(error.to_string()))?;
    let mut totals = FixedRateTotals::default();
    if cells.is_empty() {
        totals.verified_results = dispatch_verified;
    }
    for records in cells.values() {
        let mut windows = BTreeMap::new();
        for &rec in records {
            let window = windows.entry(rec.key.block).or_insert(0.0_f64);
            *window = (*window).max(rec.window_ms);
            totals.trial_count += 1;
            if let Some(count) = observed_delivery(rec, &mut totals.invalidation) {
                totals.verified_results = totals.verified_results.saturating_add(count);
            }
            totals.resources.record_trial(rec);
        }
        totals.true_window_seconds += windows.values().sum::<f64>() / 1_000.0;
    }
    Ok(totals)
}

/// Evaluates per-origin pacing timestamps and fixed-rate resource/cost accounting
/// across one or more origins with independent policies (`#4789`).
///
/// Charges the current release's attempts (including failures, retries, and
/// client processes) in CPU seconds, integrated memory, host wall time, and
/// external service charges, while dividing strictly by verified deliveries.
/// Include the complete history of each replaced block. Ambiguous sources
/// retain only dispatch observations.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "verified result counts fit cleanly within f64 exact integer precision"
)]
pub fn evaluate_fixed_rate_work(
    policies: &[OriginPacingPolicy],
    dispatches: &[OriginDispatchTimestamp],
    trials: &[Layer3TrialRecord],
    rate_card: &ComputeRateCard,
) -> FixedRateWorkSummary {
    let policy_map: BTreeMap<&str, &OriginPacingPolicy> =
        policies.iter().map(|p| (p.origin.as_str(), p)).collect();
    let mut by_origin: BTreeMap<&str, Vec<&OriginDispatchTimestamp>> = BTreeMap::new();
    for p in policies {
        by_origin.entry(p.origin.as_str()).or_default();
    }
    for d in dispatches {
        by_origin.entry(d.origin.as_str()).or_default().push(d);
    }

    let mut per_origin = BTreeMap::new();
    let mut all_origin_policies_respected = true;
    let mut total_attempts = 0_u64;
    let mut dispatch_verified = 0_u64;
    let mut global_min_start = f64::INFINITY;
    let mut global_max_end = f64::NEG_INFINITY;

    for (origin, mut events) in by_origin {
        let policy = policy_map.get(origin).copied();
        let (report, respected) = evaluate_origin_pacing(
            origin,
            policy,
            &mut events,
            &mut global_min_start,
            &mut global_max_end,
        );
        if !respected {
            all_origin_policies_respected = false;
        }
        total_attempts = total_attempts.saturating_add(report.total_attempts);
        dispatch_verified = dispatch_verified.saturating_add(report.verified_results);
        per_origin.insert(origin.to_owned(), report);
    }

    let mut missing = MissingReason::NoSamplesCollected {};
    let FixedRateTotals {
        resources,
        verified_results,
        trial_count,
        true_window_seconds,
        invalidation,
    } = fixed_rate_totals(trials, dispatch_verified).unwrap_or_else(|err| {
        // Ambiguous ledger entries prove neither delivery nor a resource total.
        let reason = err.to_string();
        missing = MissingReason::SourceUnavailable {
            detail: reason.clone(),
        };
        FixedRateTotals {
            invalidation: InvalidationState::InvalidatedOracle { reason },
            ..FixedRateTotals::default()
        }
    });
    let divisor = if invalidation.is_valid() {
        verified_results
    } else {
        // Dispatches have no block id. Keep pacing observations without
        // inferring a rate from a window that includes invalidated work.
        for origin in per_origin.values_mut() {
            origin.achieved_rate_per_sec = None;
        }
        0
    };
    let global_span_secs = if global_max_end.is_finite()
        && global_min_start.is_finite()
        && global_max_end > global_min_start
    {
        (global_max_end - global_min_start) / 1_000.0
    } else {
        true_window_seconds
    };
    let achieved_verified_rate_per_sec =
        (divisor > 0 && global_span_secs > 0.0).then(|| divisor as f64 / global_span_secs);

    let total_cpu_opt = resources.total_cpu_seconds();
    let total_ram_opt = resources.total_ram_gb_seconds();
    let per_1k = |total: f64| (divisor > 0).then(|| (total / divisor as f64) * 1_000.0);
    let cpu_per_1k = total_cpu_opt.and_then(per_1k);
    let ram_per_1k = total_ram_opt.and_then(per_1k);

    FixedRateWorkSummary {
        invalidation,
        per_origin,
        achieved_verified_rate_per_sec,
        total_cpu_seconds: total_cpu_opt
            .map_or_else(|| Metric::Missing(missing.clone()), Metric::Measured),
        total_ram_gb_seconds: total_ram_opt.map_or(Metric::Missing(missing), Metric::Measured),
        cpu_seconds_per_1k_verified: cpu_per_1k,
        ram_gb_seconds_per_1k_verified: ram_per_1k,
        compute_usd_per_1k_verified: compute_density_usd_per_1k(rate_card, cpu_per_1k, ram_per_1k),
        dedicated_host_usd_per_1k_verified: dedicated_host_usd_per_1k(
            rate_card,
            true_window_seconds,
            divisor,
        ),
        external_service_usd_per_1k_verified: resources
            .external_service_view(divisor)
            .usd_per_1k_verified,
        rate_card_version: rate_card.version.clone(),
        total_attempts: total_attempts.max(trial_count),
        verified_results,
        includes_client_processes: resources.includes_client_processes,
        all_origin_policies_respected,
    }
}

/// The delivery oracle can pass under an incompatible profile. Replay still
/// requires the job's process and site observations, including every resource.
fn descriptive_browser_results(row: &Layer3TrialRecord, verified: u64) -> Option<u64> {
    use crate::witness::browser::{known_profile_difference, verify_browser_lifetime};
    use crate::witness::traffic::confirms_job;

    let size = row.key.workload_size.filter(|&n| n > 0)?;
    if row.family == "browser" && size != 1 {
        return None;
    }
    let proof = row.provenance.as_ref()?;
    let job = proof.workload.as_ref()?;
    let life = row.rendered_lifetime.as_ref()?;
    let incompatible = !row.same_work_ok
        && !row.witness_eligibility.is_eligible()
        && row.verified_results == 0
        && known_profile_difference(&row.key.arm, &row.family, &life.sandbox);
    let matched = verified == size;
    ((matched || incompatible)
        && row.oracle_ok
        && !row.timed_out
        && row.failed_reason.is_none()
        && row.false_success_count == 0
        && row.surviving_children == 0
        && !row.has_action_witness_failure()
        && job.adapter_reported_success == Some(true)
        && job.adapter_reported_browser_launch == Some(true)
        && proof.observed_browser_sandbox.as_ref() == Some(&life.sandbox)
        && verify_browser_lifetime(&row.key.arm, row.lifecycle, &job.inputs.controls, life).is_ok()
        && confirms_job(job.traffic.as_ref()?, &row.family, size, &job.inputs.target))
    .then_some(size)
}

struct CellBlockRollup<'a> {
    blocks_total: usize,
    blocks_completed: usize,
    descriptive_delivery: Option<DescriptiveDelivery>,
    invalidation: InvalidationState,
    true_window_seconds: f64,
    total_verified: u64,
    total_false_success: u64,
    resources: TrialResourceAccumulator,
    mem: CellMemoryHistories,
    block_rates: Vec<(f64, f64)>,
    snapshots: Vec<&'a HdrHistogramSnapshot>,
    f1_values: Vec<(f64, f64)>,
    rouge_values: Vec<(f64, f64)>,
    w8_evidence: Vec<&'a crate::antibot_w8::AntibotW8TrialEvidence>,
}

impl<'a> CellBlockRollup<'a> {
    /// Uneven instrumentation must not let a fast subset represent the cell.
    fn latency_quantiles(&self, trials: usize) -> Result<Option<QuantileSummary>, MicroError> {
        if self.snapshots.len() != trials
            || self
                .snapshots
                .iter()
                .any(|snapshot| snapshot.total_count == 0)
        {
            return Ok(None);
        }
        merge_histograms(&self.snapshots)
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "verified result counts fit well within f64 exact integer precision"
    )]
    fn accumulate(key: CellGroupKey<'_>, cell_records: &[&'a Layer3TrialRecord]) -> Self {
        let mut by_block: BTreeMap<u32, Vec<&'a Layer3TrialRecord>> = BTreeMap::new();
        for &rec in cell_records {
            by_block.entry(rec.key.block).or_default().push(rec);
        }

        let mut out = Self {
            blocks_total: by_block.len(),
            blocks_completed: 0,
            descriptive_delivery: (key.descriptive && matches!(key.family, "browser" | "rendered"))
                .then(DescriptiveDelivery::default),
            invalidation: InvalidationState::Valid,
            true_window_seconds: 0.0,
            total_verified: 0,
            total_false_success: 0,
            resources: TrialResourceAccumulator::default(),
            mem: CellMemoryHistories::default(),
            block_rates: Vec::new(),
            snapshots: Vec::new(),
            f1_values: Vec::new(),
            rouge_values: Vec::new(),
            w8_evidence: Vec::new(),
        };

        for block_recs in by_block.values() {
            let mut block_window_ms = 0.0_f64;
            let mut block_verified = 0_u64;
            let mut block_failed = false;
            let mut delivered = true;

            for &rec in block_recs {
                let credit = observed_delivery(rec, &mut out.invalidation);
                if rec.window_ms.is_finite() && rec.window_ms > block_window_ms {
                    block_window_ms = rec.window_ms;
                }
                if let Some(count) = credit.filter(|&count| count > 0) {
                    block_verified = block_verified.saturating_add(count);
                } else {
                    block_failed = true;
                }
                if let Some(summary) = &mut out.descriptive_delivery {
                    if let Some(pages) = credit.and_then(|n| descriptive_browser_results(rec, n)) {
                        summary.delivered_results = summary.delivered_results.saturating_add(pages);
                    } else {
                        delivered = false;
                    }
                }
                out.total_false_success = out
                    .total_false_success
                    .saturating_add(rec.false_success_count);
                out.resources.record_trial(rec);
                out.mem.record_trial(rec);
                if let Some(snap) = &rec.latency_histogram {
                    out.snapshots.push(snap);
                }
                if let Some(f1) = rec.extraction_f1 {
                    out.f1_values.push((f1, 1.0));
                }
                if let Some(rouge) = rec.extraction_rouge_lsum {
                    out.rouge_values.push((rouge, 1.0));
                }
                if let Some(ev) = &rec.antibot_w8 {
                    out.w8_evidence.push(ev);
                }
            }

            let block_window_secs = block_window_ms / 1000.0;
            out.true_window_seconds += block_window_secs;
            out.total_verified = out.total_verified.saturating_add(block_verified);
            if !block_failed {
                out.blocks_completed += 1;
            }
            if let Some(summary) = &mut out.descriptive_delivery {
                summary.blocks_completed += usize::from(delivered);
            }
            if block_window_secs > 0.0 && block_verified > 0 {
                out.block_rates.push((
                    block_verified as f64 / block_window_secs,
                    block_verified as f64,
                ));
            }
        }
        out
    }
}

fn job_constraints(records: &[&Layer3TrialRecord]) -> Option<JobConstraints> {
    let mut jobs = records.iter().map(|record| {
        let job = record.provenance.as_ref()?.workload.as_ref()?;
        Some(&job.inputs)
    });
    let first = jobs.next()?;
    // Keep diagnostics available to callers. The claims verifier rejects a
    // mismatched digest with the offending trial and precise reason.
    if jobs.any(|job| job != first) {
        return Some(JobConstraints::Inconsistent);
    }
    first.cloned().map(JobConstraints::Consistent)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "verified result counts and block counts fit well within f64 exact integer precision"
)]
fn aggregate_cell_view(
    key: CellGroupKey<'_>,
    cell_records: &[&Layer3TrialRecord],
    rate_card: &ComputeRateCard,
) -> Result<CellThreePlusOneViews, MicroError> {
    let product = cell_records
        .first()
        .map_or_else(|| key.arm.to_owned(), |r| r.product.clone());
    let mut rollup = CellBlockRollup::accumulate(key, cell_records);
    let latency_quantiles = rollup.latency_quantiles(cell_records.len())?;

    // Keep every observed count and the entire window. A single invalid block
    // removes the basis for estimates, even if other blocks delivered results.
    let valid = rollup.invalidation.is_valid();
    let completion = |blocks: usize| {
        (valid && rollup.blocks_total > 0).then(|| blocks as f64 / rollup.blocks_total as f64)
    };
    let per_second = |pages: u64| {
        (valid && rollup.true_window_seconds > 0.0)
            .then(|| pages as f64 / rollup.true_window_seconds)
    };
    if let Some(summary) = &mut rollup.descriptive_delivery {
        summary.completion_rate = completion(summary.blocks_completed);
        summary.delivered_per_sec = per_second(summary.delivered_results);
    }
    let cost_divisor = if valid { rollup.total_verified } else { 0 };
    let per_verified = |total: f64| (cost_divisor > 0).then(|| total / cost_divisor as f64);
    let cpu_per_ver = rollup.resources.total_cpu_seconds().and_then(per_verified);
    let ram_per_ver = rollup
        .resources
        .total_ram_gb_seconds()
        .and_then(per_verified);
    let cpu_per_1k = cpu_per_ver.map(|c| c * 1_000.0);
    let ram_per_1k = ram_per_ver.map(|r| r * 1_000.0);

    Ok(CellThreePlusOneViews {
        campaign: key.campaign.to_owned(),
        host_hard_hash: key.host_hard_hash.to_owned(),
        family: key.family.to_owned(),
        product,
        lifecycle: key.lifecycle,
        workload_digest: key.workload_digest.to_owned(),
        workload_size: key.workload_size,
        compile_axis: key.compile_axis,
        guarantee_axis: key.guarantee_axis,
        descriptive_reasons: cell_records
            .iter()
            .filter_map(|record| record.provenance.as_ref()?.descriptive_reason.clone())
            .collect(),
        job_constraints: job_constraints(cell_records),
        http_client: HttpClientSummary::from_trials(cell_records)?,
        settings_profile: key.settings_label(),
        allocator: key.allocator.map(str::to_owned),
        concurrency: key.concurrency,
        network_profile: key.network_profile,
        arm: key.arm.to_owned(),
        blocks_total: rollup.blocks_total,
        blocks_completed: rollup.blocks_completed,
        completion_rate: completion(rollup.blocks_completed),
        descriptive_delivery: rollup.descriptive_delivery,
        feasibility: if valid {
            FeasibilityStatus::from_counts(rollup.blocks_completed, rollup.blocks_total)
        } else {
            FeasibilityStatus::Unavailable
        },
        invalidation: rollup.invalidation,
        rate_card_version: rate_card.version.clone(),
        view1_raw: RawView {
            throughput_verified_per_sec: per_second(rollup.total_verified),
            harmonic_mean_rate_per_sec: if valid && rollup.block_rates.len() == rollup.blocks_total
            {
                weighted_harmonic_mean(&rollup.block_rates)
            } else {
                None
            },
            true_window_seconds: rollup.true_window_seconds,
            verified_results: rollup.total_verified,
            false_success_count: rollup.total_false_success,
            latency_quantiles,
        },
        view2_per_verified: PerVerifiedView {
            wall_ms_per_verified: per_verified(rollup.true_window_seconds * 1_000.0),
            cpu_seconds_per_verified: cpu_per_ver,
            ram_gb_seconds_per_verified: ram_per_ver,
            peak_memory_bytes: rollup.mem.peak_memory.finalize("peak_memory_bytes"),
            peak_sum_pss_bytes: rollup.mem.peak_sum_pss.finalize("sum_pss_bytes"),
            cgroup_peak_bytes: rollup.mem.cgroup_peak.finalize("cgroup_peak_bytes"),
            max_child_rss_bytes: rollup.mem.max_child_rss.finalize("max_rss_bytes"),
            idle_memory_bytes: rollup.mem.idle_memory.finalize("idle_memory_bytes"),
        },
        view3_dedicated_host: DedicatedHostView {
            dedicated_host_seconds: rollup.true_window_seconds,
            usd_per_1k_verified: dedicated_host_usd_per_1k(
                rate_card,
                rollup.true_window_seconds,
                cost_divisor,
            ),
        },
        view4_compute_density: ComputeDensityView {
            cpu_seconds_per_1k_verified: cpu_per_1k,
            ram_gb_seconds_per_1k_verified: ram_per_1k,
            usd_per_1k_verified: compute_density_usd_per_1k(rate_card, cpu_per_1k, ram_per_1k),
        },
        external_service_charges: rollup.resources.external_service_view(cost_divisor),
        mean_extraction_f1: weighted_arithmetic_mean(&rollup.f1_values),
        mean_extraction_rouge_lsum: weighted_arithmetic_mean(&rollup.rouge_values),
        antibot_w8: crate::antibot_w8::W8CellSummary::aggregate(&rollup.w8_evidence),
    })
}
