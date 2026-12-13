//! ADR 0025 3+1 views, normalized compute-density economics, exact aggregation
//! algebra, and full invalidation propagation (spec #4144, ticket #4173).
//!
//! Renders all three ADR 0025 views plus View 4 normalized compute-density cost:
//! 1. **View 1 (Raw):** verified throughput (computed over true cell `window_ms`,
//!    fixing legacy bug B), verified & `false_success` counts, merged `HdrHistogram`
//!    quantiles (`p95` suppressed `< 20`, `p99` suppressed `< 100`).
//! 2. **View 2 (Per Verified Result):** `wall_ms`, `CPU·s`, `RAM·GB·s`, `memory.peak`.
//! 3. **View 3 (Dedicated Host Economics, ADR 0025):** dedicated host-seconds and
//!    `$/1,000 verified` from the versioned rate card (`"unknown"` when missing).
//! 4. **View 4 (Normalized Compute-Density Economics):** `CPU·s / 1,000 verified`,
//!    `RAM·GB·s / 1,000 verified`, and `$/1,000 verified` (`"unknown"` when missing).
//!
//! Size: one cohesive concern — ADR 0025 3+1 views, separated memory histories,
//! external service charges, and per-origin fixed-rate work accounting.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::open_loop::histogram::{HdrHistogram, HdrHistogramSnapshot, QuantileSummary};
use crate::schema::MicroError;
use crate::trial_schema::{InvalidationState, Layer3TrialRecord, PlannedBlockJoinKey};
use crate::types::{
    ComparisonVersionTrack, DocumentCacheState, ExcludedRecoveryTool, ExecutableCacheEvidence,
    ExecutionClass, Metric, MissingReason, NetworkLatencyProfile, PageCacheMode, ProvenanceAudit,
    ProvenanceViolation, ProvenanceViolationKind, RecoveryCapability, SHIPPED_LINUX_MUSL_TARGET,
    SandboxCondition, is_first_party_arm_name,
};

/// Default versioned public compute rate card (`hetzner-ccx53-usd-v1`).
///
/// Reflects the owner's Hetzner CCX53 dedicated host (`32 vCPU / 128 GB RAM`,
/// ~€1.017/hr incl. VAT ≈ $1.10/hr USD) and standard cloud vCPU/RAM unit rates
/// (aligned with Layer 2 ablation `USD_PER_CPU_SECOND` / `USD_PER_RAM_GB_SECOND`).
pub const DEFAULT_RATE_CARD_VERSION: &str = "goodfetch-rate-card.v1";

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
    /// Zero planned blocks; feasibility is undefined.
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
    /// Default versioned public compute rate card.
    #[must_use]
    pub fn default_public() -> Self {
        Self {
            version: DEFAULT_RATE_CARD_VERSION.to_owned(),
            effective_date: "2026-11-30".to_owned(),
            source: "Hetzner CCX53 (32 vCPU / 128 GB RAM) + cloud vCPU/RAM reference".to_owned(),
            dedicated_host_usd_per_hour: Some(1.10),
            usd_per_cpu_second: Some(0.000_011_5),
            usd_per_ram_gb_second: Some(0.000_001_3),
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
    /// Verified throughput (`verified_results / true_window_seconds`), using true cell `window_ms`.
    pub throughput_verified_per_sec: f64,
    /// Weighted harmonic mean of per-block fixed-work verified rates.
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
    /// Count of consecutive dispatches to this origin that violated `policy_min_interval_ms`.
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
    /// Total verified deliveries used as the sole cost divisor.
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
    /// Completion rate `k_ok / B`.
    pub completion_rate: f64,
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
    allocator: Option<&'a str>,
    concurrency: u32,
    network_profile: NetworkLatencyProfile,
    arm: &'a str,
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
/// Returns [`MicroError`] if merging incompatible `HdrHistogram` snapshots fails.
pub fn build_views(
    records: &[Layer3TrialRecord],
    rate_card: &ComputeRateCard,
) -> Result<Vec<CellThreePlusOneViews>, MicroError> {
    let mut active: Vec<&Layer3TrialRecord> = records
        .iter()
        .filter(|r| r.is_active() && !r.is_descriptive_site_ledger())
        .collect();
    active.sort_by(|a, b| a.canonical_sort_key().cmp(&b.canonical_sort_key()));

    let mut groups: BTreeMap<CellGroupKey<'_>, Vec<&Layer3TrialRecord>> = BTreeMap::new();
    for rec in active {
        let key = CellGroupKey {
            campaign: rec.key.campaign.as_str(),
            host_hard_hash: rec.key.host_id.as_str(),
            family: rec.family.as_str(),
            lifecycle: rec.lifecycle,
            workload_digest: rec.key.workload_digest.as_str(),
            workload_size: rec.key.workload_size,
            compile_axis: rec.key.compile_axis,
            guarantee_axis: rec.key.guarantee_axis,
            settings_profile: rec.key.settings_profile.as_deref(),
            allocator: rec.key.allocator.as_deref(),
            concurrency: rec.key.concurrency,
            network_profile: rec.network_profile,
            arm: rec.key.arm.as_str(),
        };
        groups.entry(key).or_default().push(rec);
    }

    let mut views = Vec::with_capacity(groups.len());
    for (key, cell_records) in groups {
        views.push(aggregate_cell_view(key, &cell_records, rate_card)?);
    }
    Ok(views)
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
        match self {
            Self::Empty => *self = Self::Sum(value),
            Self::Sum(acc) => *acc += value,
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
                Metric::Measured(v) | Metric::Partial { value: v, .. }
                    if v.is_finite() && *v >= 0.0 =>
                {
                    self.external_usd.add(*v);
                }
                Metric::NotApplicable => {}
                _ => self.external_usd.mark_missing(),
            }
        }
    }

    fn record_usage(&mut self, usage: &crate::types::ProcessTreeUsage) {
        if let Some(cpu) = usage.cpu.copied_value() {
            self.cpu.add(cpu.total_seconds().max(0.0));
        } else {
            self.cpu.mark_missing();
        }
        if let Some(ram) = usage.ram_gb_seconds.copied_value() {
            self.ram.add(ram.max(0.0));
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

fn accumulate_peak_u64(
    peak: &mut Option<u64>,
    first_absent: &mut Option<Metric<u64>>,
    saw_missing_among_measured: &mut bool,
    sample: &Metric<u64>,
) {
    match sample {
        Metric::Measured(v) | Metric::Partial { value: v, .. } => {
            *peak = Some(peak.map_or(*v, |p| p.max(*v)));
        }
        absent => {
            if matches!(absent, Metric::Missing(_) | Metric::Denied) {
                *saw_missing_among_measured = true;
            }
            if first_absent.is_none() {
                *first_absent = Some(absent.clone());
            }
        }
    }
}

fn finalize_peak_u64(
    peak: Option<u64>,
    first_absent: Option<Metric<u64>>,
    saw_missing_among_measured: bool,
    metric_name: &str,
) -> Metric<u64> {
    match peak {
        Some(v) if saw_missing_among_measured => Metric::Partial {
            value: v,
            reason: format!("one or more trials lacked a `{metric_name}` sample"),
        },
        Some(v) => Metric::Measured(v),
        None => first_absent.unwrap_or(Metric::Missing(MissingReason::NoSamplesCollected)),
    }
}

/// Evaluates per-origin pacing timestamps and fixed-rate resource/cost accounting
/// across one or more origins with independent policies (`#4789`).
///
/// Charges all attempts (including failures, retries, and client processes) in
/// CPU seconds, integrated memory, host wall time, and external service charges,
/// while dividing strictly by verified deliveries.
#[must_use]
#[expect(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    reason = "fixed-rate work evaluation keeps per-origin pacing verification and resource/cost accounting cohesive"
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
        events.sort_by(|a, b| a.dispatched_at_ms.total_cmp(&b.dispatched_at_ms));
        let policy = policy_map.get(origin).copied();
        let min_interval = policy.map_or(0.0, |p| p.min_interval_ms.max(0.0));
        if policy.is_none() && !events.is_empty() {
            all_origin_policies_respected = false;
        }
        let mut observed_min_gap: Option<f64> = None;
        let mut violations = 0_u64;
        let mut prev_dispatch: Option<f64> = None;
        let mut origin_verified = 0_u64;
        let mut origin_retries = 0_u64;
        let mut origin_failed = 0_u64;
        let mut origin_start = f64::INFINITY;
        let mut origin_end = f64::NEG_INFINITY;

        for ev in &events {
            total_attempts = total_attempts.saturating_add(1);
            if ev.is_retry {
                origin_retries = origin_retries.saturating_add(1);
            }
            if ev.verified {
                origin_verified = origin_verified.saturating_add(1);
                dispatch_verified = dispatch_verified.saturating_add(1);
            } else {
                origin_failed = origin_failed.saturating_add(1);
            }
            if ev.dispatched_at_ms.is_finite() {
                origin_start = origin_start.min(ev.dispatched_at_ms);
                global_min_start = global_min_start.min(ev.dispatched_at_ms);
                if let Some(prev) = prev_dispatch {
                    let gap = (ev.dispatched_at_ms - prev).max(0.0);
                    observed_min_gap = Some(observed_min_gap.map_or(gap, |g| g.min(gap)));
                    if min_interval > 0.0 && gap + 1e-6 < min_interval {
                        violations = violations.saturating_add(1);
                    }
                }
                prev_dispatch = Some(ev.dispatched_at_ms);
            }
            if ev.completed_at_ms.is_finite() {
                origin_end = origin_end.max(ev.completed_at_ms);
                global_max_end = global_max_end.max(ev.completed_at_ms);
            }
        }
        if violations > 0 {
            all_origin_policies_respected = false;
        }
        let origin_span_secs =
            if origin_end.is_finite() && origin_start.is_finite() && origin_end > origin_start {
                (origin_end - origin_start) / 1_000.0
            } else {
                0.0
            };
        let achieved_rate_per_sec = (origin_verified > 0 && origin_span_secs > 0.0)
            .then_some(origin_verified as f64 / origin_span_secs);

        per_origin.insert(
            origin.to_owned(),
            PerOriginPacingReport {
                origin: origin.to_owned(),
                policy_min_interval_ms: min_interval,
                total_attempts: events.len() as u64,
                retry_attempts: origin_retries,
                failed_attempts: origin_failed,
                verified_results: origin_verified,
                observed_min_gap_ms: observed_min_gap,
                pacing_violations: violations,
                achieved_rate_per_sec,
            },
        );
    }

    let mut by_block: BTreeMap<u32, f64> = BTreeMap::new();
    let mut resources = TrialResourceAccumulator::default();
    let mut trial_verified = 0_u64;

    for rec in trials
        .iter()
        .filter(|r| r.is_active() && !r.is_descriptive_site_ledger())
    {
        if rec.window_ms.is_finite() && rec.window_ms > 0.0 {
            let entry = by_block.entry(rec.key.block).or_insert(0.0);
            *entry = (*entry).max(rec.window_ms);
        }
        if rec.is_verified_delivery() {
            trial_verified = trial_verified.saturating_add(rec.verified_results);
        }
        resources.record_trial(rec);
    }

    let verified_results = if trials.is_empty() {
        dispatch_verified
    } else {
        trial_verified
    };
    let true_window_seconds: f64 = by_block.values().sum::<f64>() / 1_000.0;
    let global_span_secs = if global_max_end.is_finite()
        && global_min_start.is_finite()
        && global_max_end > global_min_start
    {
        (global_max_end - global_min_start) / 1_000.0
    } else {
        true_window_seconds
    };
    let achieved_verified_rate_per_sec = (verified_results > 0 && global_span_secs > 0.0)
        .then_some(verified_results as f64 / global_span_secs);

    let total_cpu_opt = resources.total_cpu_seconds();
    let total_ram_opt = resources.total_ram_gb_seconds();
    let total_cpu_metric = total_cpu_opt.map_or(
        Metric::Missing(MissingReason::NoSamplesCollected),
        Metric::Measured,
    );
    let total_ram_metric = total_ram_opt.map_or(
        Metric::Missing(MissingReason::NoSamplesCollected),
        Metric::Measured,
    );

    let cpu_per_1k = (verified_results > 0)
        .then(|| total_cpu_opt.map(|c| (c / verified_results as f64) * 1_000.0))
        .flatten();
    let ram_per_1k = (verified_results > 0)
        .then(|| total_ram_opt.map(|r| (r / verified_results as f64) * 1_000.0))
        .flatten();

    let compute_usd_per_1k_verified = match (
        rate_card.usd_per_cpu_second,
        rate_card.usd_per_ram_gb_second,
        cpu_per_1k,
        ram_per_1k,
    ) {
        (Some(cr), Some(rr), Some(c1k), Some(r1k))
            if cr.is_finite() && cr >= 0.0 && rr.is_finite() && rr >= 0.0 =>
        {
            CostValue::Usd(c1k * cr + r1k * rr)
        }
        _ => CostValue::unknown(),
    };
    let dedicated_host_usd_per_1k_verified =
        match (rate_card.dedicated_host_usd_per_hour, verified_results) {
            (Some(hr), v) if hr.is_finite() && hr >= 0.0 && v > 0 && true_window_seconds > 0.0 => {
                CostValue::Usd((((true_window_seconds / 3600.0) * hr) / v as f64) * 1_000.0)
            }
            _ => CostValue::unknown(),
        };
    let external_service_usd_per_1k_verified = resources
        .external_service_view(verified_results)
        .usd_per_1k_verified;

    FixedRateWorkSummary {
        per_origin,
        achieved_verified_rate_per_sec,
        total_cpu_seconds: total_cpu_metric,
        total_ram_gb_seconds: total_ram_metric,
        cpu_seconds_per_1k_verified: cpu_per_1k,
        ram_gb_seconds_per_1k_verified: ram_per_1k,
        compute_usd_per_1k_verified,
        dedicated_host_usd_per_1k_verified,
        external_service_usd_per_1k_verified,
        rate_card_version: rate_card.version.clone(),
        total_attempts: total_attempts.max(trials.len() as u64),
        verified_results,
        includes_client_processes: resources.includes_client_processes,
        all_origin_policies_respected,
    }
}

/// Canonical set of Spider HTTP allocators required under identical guarantees
/// for any claimed Spider HTTP row (`#4790`).
pub const SPIDER_REQUIRED_HTTP_ALLOCATORS: [&str; 3] = ["system", "jemalloc", "mimalloc"];

/// Returns the workload-preselected documented primary allocator for Spider HTTP
/// rows (`#4790`, Spider README):
/// - Pure crawl workloads (`raw`, `polite`, `realistic`, `scale`): `"jemalloc"`
/// - Parsing / extraction workloads (`handled`, `extraction`, `auto`): `"mimalloc"`
#[must_use]
pub fn spider_documented_primary_allocator(workload: &str) -> &'static str {
    match workload.trim().to_ascii_lowercase().as_str() {
        "handled" | "extraction" | "auto" => "mimalloc",
        _ => "jemalloc",
    }
}

/// Returns `true` when `family` is a Spider HTTP workload requiring the full
/// `{system, jemalloc, mimalloc}` allocator set under identical guarantees.
#[must_use]
pub fn is_spider_http_workload(family: &str) -> bool {
    matches!(
        family.trim().to_ascii_lowercase().as_str(),
        "raw" | "polite" | "realistic" | "handled" | "extraction" | "auto" | "scale"
    )
}

/// Audits build provenance, executable and document cache independence, browser
/// sandbox parity, declared guarantees, clean-stop accounting, required recovery
/// exclusions, version-track separation, Default pacing overrides, and Spider
/// HTTP allocator completeness across raw trials (`#4790`).
///
/// Under [`ExecutionClass::StrictExclusive`], any violation makes the claim
/// ineligible (`claim_eligible = false`, `publishable = false`). Under
/// [`ExecutionClass::DevIsolated`], exploratory trials remain preserved
/// (`preserved_exploratory_trials > 0`, `publishable = false`) alongside all
/// findings.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "single canonical provenance audit enforces every #4790 invariant coherently across publish and release-gate"
)]
pub fn audit_trials_provenance(
    trials: &[Layer3TrialRecord],
    execution_class: ExecutionClass,
) -> ProvenanceAudit {
    type CacheStatePair = (Option<PageCacheMode>, Option<DocumentCacheState>);
    type SpiderGuaranteeScope<'a> = (&'a str, GuaranteeAxis, LifecycleKind, &'a str, u32);

    let active: Vec<&Layer3TrialRecord> = trials
        .iter()
        .filter(|r| r.is_active() && !r.is_descriptive_site_ledger())
        .collect();

    let mut violations: Vec<ProvenanceViolation> = Vec::new();
    let mut excluded_tools: Vec<ExcludedRecoveryTool> = Vec::new();
    let mut seen_excluded: BTreeSet<(String, String)> = BTreeSet::new();

    // Track binary identity -> (arm, compile_axis, declared_shared_binary) to detect
    // undeclared binary reuse across distinct axes or products.
    let mut binary_owners: BTreeMap<String, (&str, CompileAxis, bool)> = BTreeMap::new();
    // Track per-pair sandbox, guarantees, cache state, and version track across arms.
    let mut pair_sandboxes: BTreeMap<PlannedBlockJoinKey, Vec<(&str, SandboxCondition)>> =
        BTreeMap::new();
    let mut pair_matched_guarantees: BTreeMap<PlannedBlockJoinKey, Vec<(&str, BTreeSet<String>)>> =
        BTreeMap::new();
    let mut pair_cache_states: BTreeMap<PlannedBlockJoinKey, BTreeSet<CacheStatePair>> =
        BTreeMap::new();
    let mut family_version_tracks: BTreeMap<
        (&str, CompileAxis, GuaranteeAxis, u32),
        BTreeSet<ComparisonVersionTrack>,
    > = BTreeMap::new();
    // Track Spider HTTP allocators under identical guarantees whenever provenance is present.
    let mut spider_http_allocators: BTreeMap<SpiderGuaranteeScope<'_>, BTreeSet<String>> =
        BTreeMap::new();

    for rec in &active {
        let base_arm = rec
            .key
            .arm
            .strip_suffix("@previous")
            .unwrap_or(rec.key.arm.as_str());
        let first_party = is_first_party_arm_name(base_arm);

        // Check rendered_lifetime page-cache mismatch even when provenance is absent.
        if let Some(lt) = &rec.rendered_lifetime
            && lt.requested_page_cache != PageCacheMode::Unchanged
            && lt.applied_page_cache != lt.requested_page_cache
        {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::MissingExecutableCacheEvidence,
                arm: rec.key.arm.clone(),
                family: rec.family.clone(),
                message: format!(
                    "arm `{}` requested executable page cache `{}` but applied `{}`",
                    rec.key.arm,
                    lt.requested_page_cache.label(),
                    lt.applied_page_cache.label()
                ),
            });
        }

        let Some(prov) = &rec.provenance else {
            continue;
        };

        // 1. Shipped Linux musl target for first-party binaries.
        if first_party
            && let Some(target) = prov.binary_target_triple.as_deref()
            && target != SHIPPED_LINUX_MUSL_TARGET
        {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::WrongBinaryTarget,
                arm: rec.key.arm.clone(),
                family: rec.family.clone(),
                message: format!(
                    "first-party arm `{}` ran binary target `{target}` instead of shipped Linux musl target `{SHIPPED_LINUX_MUSL_TARGET}`",
                    rec.key.arm
                ),
            });
        }

        // 2. Linked fallback disallowed for publishable claims.
        if prov.used_linked_fallback {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::LinkedFallbackDisallowed,
                arm: rec.key.arm.clone(),
                family: rec.family.clone(),
                message: format!(
                    "arm `{}` fell back to in-process linked execution instead of the verified shipped binary",
                    rec.key.arm
                ),
            });
        }

        // 3. Undeclared binary reuse (explicit flag or duplicate digest/path across distinct axes/arms).
        if prov.undeclared_binary_reuse {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::UndeclaredBinaryReuse,
                arm: rec.key.arm.clone(),
                family: rec.family.clone(),
                message: format!(
                    "arm `{}` recorded undeclared binary reuse across build axes or products",
                    rec.key.arm
                ),
            });
        }
        let bin_key = prov
            .binary_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                prov.binary_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if let Some(identity) = bin_key {
            if let Some(&(prev_arm, prev_axis, prev_declared)) = binary_owners.get(identity) {
                let distinct_owner = prev_arm != base_arm || prev_axis != rec.key.compile_axis;
                if distinct_owner && !prev_declared && !prov.declared_shared_binary {
                    violations.push(ProvenanceViolation {
                        kind: ProvenanceViolationKind::UndeclaredBinaryReuse,
                        arm: rec.key.arm.clone(),
                        family: rec.family.clone(),
                        message: format!(
                            "undeclared binary reuse: `{identity}` was used for both `{prev_arm}:{}` and `{base_arm}:{}`",
                            prev_axis.label(),
                            rec.key.compile_axis.label()
                        ),
                    });
                }
            } else {
                binary_owners.insert(
                    identity.to_owned(),
                    (base_arm, rec.key.compile_axis, prov.declared_shared_binary),
                );
            }
        }

        // 4. Executable cache evidence.
        match &prov.executable_cache_evidence {
            ExecutableCacheEvidence::Missing { reason } => {
                violations.push(ProvenanceViolation {
                    kind: ProvenanceViolationKind::MissingExecutableCacheEvidence,
                    arm: rec.key.arm.clone(),
                    family: rec.family.clone(),
                    message: format!(
                        "arm `{}` is missing executable cache evidence: {reason}",
                        rec.key.arm
                    ),
                });
            }
            ExecutableCacheEvidence::Mismatched { requested, applied } => {
                violations.push(ProvenanceViolation {
                    kind: ProvenanceViolationKind::MissingExecutableCacheEvidence,
                    arm: rec.key.arm.clone(),
                    family: rec.family.clone(),
                    message: format!(
                        "arm `{}` executable cache mismatch: requested `{}`, applied `{}`",
                        rec.key.arm,
                        requested.label(),
                        applied.label()
                    ),
                });
            }
            ExecutableCacheEvidence::Verified { applied, method } => {
                if method.trim().is_empty() {
                    violations.push(ProvenanceViolation {
                        kind: ProvenanceViolationKind::MissingExecutableCacheEvidence,
                        arm: rec.key.arm.clone(),
                        family: rec.family.clone(),
                        message: format!(
                            "arm `{}` reported verified executable cache without naming verification method",
                            rec.key.arm
                        ),
                    });
                } else if let Some(req) = prov.requested_executable_cache
                    && req != PageCacheMode::Unchanged
                    && *applied != req
                {
                    violations.push(ProvenanceViolation {
                        kind: ProvenanceViolationKind::MissingExecutableCacheEvidence,
                        arm: rec.key.arm.clone(),
                        family: rec.family.clone(),
                        message: format!(
                            "arm `{}` requested executable cache `{}`, but evidence verified `{}`",
                            rec.key.arm,
                            req.label(),
                            applied.label()
                        ),
                    });
                }
            }
            ExecutableCacheEvidence::NotRequired => {
                if let Some(req) = prov.requested_executable_cache
                    && req != PageCacheMode::Unchanged
                {
                    violations.push(ProvenanceViolation {
                        kind: ProvenanceViolationKind::MissingExecutableCacheEvidence,
                        arm: rec.key.arm.clone(),
                        family: rec.family.clone(),
                        message: format!(
                            "arm `{}` requested executable cache `{}` without verification evidence",
                            rec.key.arm,
                            req.label()
                        ),
                    });
                }
            }
        }

        // 5. Browser sandbox parity (per-trial contract and cross-arm pairing).
        let observed_sb = prov
            .observed_browser_sandbox
            .clone()
            .or_else(|| rec.rendered_lifetime.as_ref().map(|lt| lt.sandbox.clone()));
        if let Some(expected_sb) = &prov.expected_browser_sandbox {
            match &observed_sb {
                Some(obs) if obs == expected_sb => {}
                Some(obs) => {
                    violations.push(ProvenanceViolation {
                        kind: ProvenanceViolationKind::MismatchedBrowserSandbox,
                        arm: rec.key.arm.clone(),
                        family: rec.family.clone(),
                        message: format!(
                            "arm `{}` browser sandbox mismatch: expected `{expected_sb:?}`, observed `{obs:?}`",
                            rec.key.arm
                        ),
                    });
                }
                None => {
                    violations.push(ProvenanceViolation {
                        kind: ProvenanceViolationKind::MismatchedBrowserSandbox,
                        arm: rec.key.arm.clone(),
                        family: rec.family.clone(),
                        message: format!(
                            "arm `{}` missing observed browser sandbox evidence (expected `{expected_sb:?}`)",
                            rec.key.arm
                        ),
                    });
                }
            }
        }
        let join_key = rec.planned_block_join_key();
        if let Some(obs) = observed_sb {
            pair_sandboxes
                .entry(join_key.clone())
                .or_default()
                .push((rec.key.arm.as_str(), obs));
        }

        // 6. Declared guarantees vs required guarantees & matched pair parity.
        let declared_set: BTreeSet<String> = prov
            .declared_guarantees
            .iter()
            .map(|g| g.trim().to_ascii_lowercase())
            .filter(|g| !g.is_empty())
            .collect();
        for req_g in &prov.required_guarantees {
            let norm = req_g.trim().to_ascii_lowercase();
            if !norm.is_empty() && !declared_set.contains(&norm) {
                violations.push(ProvenanceViolation {
                    kind: ProvenanceViolationKind::MissingDeclaredGuarantees,
                    arm: rec.key.arm.clone(),
                    family: rec.family.clone(),
                    message: format!(
                        "arm `{}` omitted required guarantee `{req_g}` from declared_guarantees",
                        rec.key.arm
                    ),
                });
            }
        }
        if rec.key.guarantee_axis == GuaranteeAxis::Matched && !declared_set.is_empty() {
            pair_matched_guarantees
                .entry(join_key.clone())
                .or_default()
                .push((rec.key.arm.as_str(), declared_set));
        }

        // 7. Unavoidable extra clean-stop work must be included in reported totals.
        if let Some(cs) = &prov.unavoidable_clean_stop_work {
            if !cs.included_in_totals {
                violations.push(ProvenanceViolation {
                    kind: ProvenanceViolationKind::ExcludedCleanStopWork,
                    arm: rec.key.arm.clone(),
                    family: rec.family.clone(),
                    message: format!(
                        "arm `{}` excluded unavoidable clean-stop work ({}) from simple-visit totals",
                        rec.key.arm, cs.reason
                    ),
                });
            } else if cs.extra_wall_ms.is_finite()
                && cs.extra_wall_ms > 0.0
                && rec.wall_ms + 1e-9 < cs.extra_wall_ms
            {
                violations.push(ProvenanceViolation {
                    kind: ProvenanceViolationKind::ExcludedCleanStopWork,
                    arm: rec.key.arm.clone(),
                    family: rec.family.clone(),
                    message: format!(
                        "arm `{}` reported wall_ms={:.3} smaller than unavoidable clean-stop extra_wall_ms={:.3}",
                        rec.key.arm, rec.wall_ms, cs.extra_wall_ms
                    ),
                });
            } else if let Some(cpu) = rec
                .usage
                .cpu
                .copied_value()
                .map(crate::types::CpuUsage::total_seconds)
                && cs.extra_cpu_seconds.is_finite()
                && cs.extra_cpu_seconds > 0.0
                && cpu + 1e-9 < cs.extra_cpu_seconds
            {
                violations.push(ProvenanceViolation {
                    kind: ProvenanceViolationKind::ExcludedCleanStopWork,
                    arm: rec.key.arm.clone(),
                    family: rec.family.clone(),
                    message: format!(
                        "arm `{}` reported cpu_seconds={cpu:.4} smaller than unavoidable clean-stop extra_cpu_seconds={:.4}",
                        rec.key.arm, cs.extra_cpu_seconds
                    ),
                });
            }
        }

        // 8. Required recovery capability: exclude tools lacking required recovery.
        if let Some(RecoveryCapability::Lacking { required, reason }) = &prov.recovery_capability {
            if seen_excluded.insert((rec.key.arm.clone(), rec.family.clone())) {
                excluded_tools.push(ExcludedRecoveryTool {
                    arm: rec.key.arm.clone(),
                    family: rec.family.clone(),
                    required: required.clone(),
                    reason: reason.clone(),
                });
            }
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::LackingRequiredRecovery,
                arm: rec.key.arm.clone(),
                family: rec.family.clone(),
                message: format!(
                    "arm `{}` lacks required recovery `{required}` ({reason}) and must be excluded from comparative ranking",
                    rec.key.arm
                ),
            });
        }

        // 9. Historical vs functional version-track separation.
        if let Some(track) = prov.version_track {
            family_version_tracks
                .entry((
                    rec.family.as_str(),
                    rec.key.compile_axis,
                    rec.key.guarantee_axis,
                    rec.key.concurrency,
                ))
                .or_default()
                .insert(track);
        }

        // 10. Default pacing override must preserve all non-pacing normal work.
        if rec.key.guarantee_axis == GuaranteeAxis::Default
            && let Some(ovr) = &prov.default_pacing_override
            && (!ovr.normal_work_preserved || !ovr.weakened_non_pacing_controls.is_empty())
        {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::UnauthorizedDefaultWorkWeakening,
                arm: rec.key.arm.clone(),
                family: rec.family.clone(),
                message: format!(
                    "arm `{}` at Default weakened non-pacing normal work (normal_work_preserved={}, weakened={:?})",
                    rec.key.arm, ovr.normal_work_preserved, ovr.weakened_non_pacing_controls
                ),
            });
        }

        // 11. Independent cold/warm executable cache & document-cache state tracking per pair.
        if prov.requested_executable_cache.is_some() || prov.document_cache_state.is_some() {
            pair_cache_states
                .entry(join_key)
                .or_default()
                .insert((prov.requested_executable_cache, prov.document_cache_state));
        }

        // 12. Spider HTTP allocator set tracking under identical guarantees.
        if base_arm.eq_ignore_ascii_case("spider")
            && is_spider_http_workload(&rec.family)
            && let Some(alloc) = rec.key.allocator.as_deref()
        {
            spider_http_allocators
                .entry((
                    rec.family.as_str(),
                    rec.key.guarantee_axis,
                    rec.lifecycle,
                    rec.key.workload_digest.as_str(),
                    rec.key.concurrency,
                ))
                .or_default()
                .insert(alloc.trim().to_ascii_lowercase());
        }
    }

    // Cross-arm pair checks.
    for (join_key, entries) in pair_sandboxes {
        if let Some((_, first)) = entries.first()
            && let Some((other_arm, other_sb)) = entries.iter().find(|(_, sb)| sb != first)
        {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::MismatchedBrowserSandbox,
                arm: (*other_arm).to_owned(),
                family: join_key.family.clone().unwrap_or_default(),
                message: format!(
                    "paired block {} has mismatched browser sandbox states (`{first:?}` vs `{other_sb:?}`)",
                    join_key.block
                ),
            });
        }
    }

    for (join_key, entries) in pair_matched_guarantees {
        if let Some((first_arm, first_set)) = entries.first()
            && let Some((other_arm, other_set)) = entries.iter().find(|(_, s)| s != first_set)
        {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::MissingDeclaredGuarantees,
                arm: (*other_arm).to_owned(),
                family: join_key.family.clone().unwrap_or_default(),
                message: format!(
                    "matched pair block {} has unequal declared guarantees (`{first_arm}`={first_set:?} vs `{other_arm}`={other_set:?})",
                    join_key.block
                ),
            });
        }
    }

    for (join_key, states) in pair_cache_states {
        if states.len() > 1 {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::MixedCacheStates,
                arm: "pair".to_owned(),
                family: join_key.family.clone().unwrap_or_default(),
                message: format!(
                    "block {} mixes independent executable/document cache states: {states:?}",
                    join_key.block
                ),
            });
        }
    }

    for ((family, compile_axis, guarantee_axis, concurrency), tracks) in family_version_tracks {
        if tracks.len() > 1 {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::MixedVersionTrack,
                arm: "all".to_owned(),
                family: family.to_owned(),
                message: format!(
                    "family `{family}` ({}/{}/c{concurrency}) mixes historical and functional versions: {tracks:?}",
                    compile_axis.label(),
                    guarantee_axis.label()
                ),
            });
        }
    }

    for ((family, guarantee_axis, lifecycle, _, concurrency), observed) in spider_http_allocators {
        let missing: Vec<&str> = SPIDER_REQUIRED_HTTP_ALLOCATORS
            .iter()
            .copied()
            .filter(|req| !observed.contains(*req))
            .collect();
        if !missing.is_empty() {
            violations.push(ProvenanceViolation {
                kind: ProvenanceViolationKind::IncompleteSpiderAllocatorSet,
                arm: "spider".to_owned(),
                family: family.to_owned(),
                message: format!(
                    "claimed Spider HTTP row `{family}` ({}/{}/c{concurrency}) must show all of {:?} under identical guarantees; missing {missing:?}",
                    guarantee_axis.label(),
                    lifecycle.label(),
                    SPIDER_REQUIRED_HTTP_ALLOCATORS
                ),
            });
        }
    }

    let claim_eligible = violations.is_empty();
    let publishable = execution_class.publishable() && claim_eligible;
    let preserved_exploratory_trials = if execution_class == ExecutionClass::DevIsolated {
        active.len()
    } else {
        0
    };

    ProvenanceAudit {
        execution_class,
        publishable,
        claim_eligible,
        preserved_exploratory_trials,
        violations,
        excluded_tools,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "cell aggregation computes all four ADR 0025 views, separated memory histories, and external service charges in one pass over canonically grouped blocks"
)]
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

    let mut by_block: BTreeMap<u32, Vec<&Layer3TrialRecord>> = BTreeMap::new();
    for &rec in cell_records {
        by_block.entry(rec.key.block).or_default().push(rec);
    }

    let blocks_total = by_block.len();
    let mut blocks_completed = 0usize;
    let mut invalidation = InvalidationState::Valid;
    let mut true_window_seconds = 0.0_f64;
    let mut total_verified = 0_u64;
    let mut total_false_success = 0_u64;
    let mut resources = TrialResourceAccumulator::default();
    let mut peak_memory_bytes: Option<u64> = None;
    let mut first_absent_peak: Option<Metric<u64>> = None;
    let mut missing_peak_among = false;
    let mut peak_sum_pss: Option<u64> = None;
    let mut first_absent_pss: Option<Metric<u64>> = None;
    let mut missing_pss_among = false;
    let mut peak_cgroup: Option<u64> = None;
    let mut first_absent_cgroup: Option<Metric<u64>> = None;
    let mut missing_cgroup_among = false;
    let mut peak_max_rss: Option<u64> = None;
    let mut first_absent_max_rss: Option<Metric<u64>> = None;
    let mut missing_max_rss_among = false;
    let mut peak_idle: Option<u64> = None;
    let mut first_absent_idle: Option<Metric<u64>> = None;
    let mut missing_idle_among = false;
    let mut block_rates: Vec<(f64, f64)> = Vec::new();
    let mut snapshots: Vec<&HdrHistogramSnapshot> = Vec::new();
    let mut f1_values: Vec<(f64, f64)> = Vec::new();
    let mut rouge_values: Vec<(f64, f64)> = Vec::new();

    for block_recs in by_block.values() {
        let mut block_window_ms = 0.0_f64;
        let mut block_verified = 0_u64;
        let mut block_failed = false;

        for &rec in block_recs {
            invalidation = invalidation.combine(&rec.invalidation);
            if rec.window_ms.is_finite() && rec.window_ms > block_window_ms {
                block_window_ms = rec.window_ms;
            }
            if rec.is_failed_or_disqualified() {
                block_failed = true;
            }
            if rec.is_verified_delivery() {
                block_verified = block_verified.saturating_add(rec.verified_results);
            }
            total_false_success = total_false_success.saturating_add(rec.false_success_count);
            resources.record_trial(rec);
            accumulate_peak_u64(
                &mut peak_memory_bytes,
                &mut first_absent_peak,
                &mut missing_peak_among,
                &rec.usage.peak_memory_bytes,
            );
            accumulate_peak_u64(
                &mut peak_sum_pss,
                &mut first_absent_pss,
                &mut missing_pss_among,
                &rec.usage.memory_sample.sum_pss_bytes,
            );
            accumulate_peak_u64(
                &mut peak_cgroup,
                &mut first_absent_cgroup,
                &mut missing_cgroup_among,
                &rec.usage.memory_sample.cgroup_peak_bytes,
            );
            accumulate_peak_u64(
                &mut peak_max_rss,
                &mut first_absent_max_rss,
                &mut missing_max_rss_among,
                &rec.usage.memory_sample.max_rss_bytes,
            );
            accumulate_peak_u64(
                &mut peak_idle,
                &mut first_absent_idle,
                &mut missing_idle_among,
                &rec.usage.memory_sample.idle_memory_bytes,
            );
            if let Some(snap) = &rec.latency_histogram {
                snapshots.push(snap);
            }
            if let Some(f1) = rec.extraction_f1 {
                f1_values.push((f1, 1.0));
            }
            if let Some(rouge) = rec.extraction_rouge_lsum {
                rouge_values.push((rouge, 1.0));
            }
        }

        let block_window_secs = block_window_ms / 1000.0;
        true_window_seconds += block_window_secs;
        total_verified = total_verified.saturating_add(block_verified);
        if !block_failed {
            blocks_completed += 1;
        }
        if block_window_secs > 0.0 && block_verified > 0 {
            block_rates.push((
                block_verified as f64 / block_window_secs,
                block_verified as f64,
            ));
        }
    }

    let throughput_verified_per_sec = if true_window_seconds > 0.0 {
        total_verified as f64 / true_window_seconds
    } else {
        0.0
    };
    let harmonic_mean_rate_per_sec = weighted_harmonic_mean(&block_rates);
    let latency_quantiles = merge_histograms(&snapshots)?;

    let (wall_ms_per_verified, cpu_per_ver, ram_per_ver, cpu_per_1k, ram_per_1k) =
        if total_verified > 0 {
            let v = total_verified as f64;
            let cpu_v = resources.total_cpu_seconds().map(|c| c / v);
            let ram_v = resources.total_ram_gb_seconds().map(|r| r / v);
            (
                Some((true_window_seconds * 1000.0) / v),
                cpu_v,
                ram_v,
                cpu_v.map(|c| c * 1000.0),
                ram_v.map(|r| r * 1000.0),
            )
        } else {
            (None, None, None, None, None)
        };
    let peak_memory_metric = finalize_peak_u64(
        peak_memory_bytes,
        first_absent_peak,
        missing_peak_among,
        "peak_memory_bytes",
    );
    let peak_sum_pss_metric = finalize_peak_u64(
        peak_sum_pss,
        first_absent_pss,
        missing_pss_among,
        "sum_pss_bytes",
    );
    let cgroup_peak_metric = finalize_peak_u64(
        peak_cgroup,
        first_absent_cgroup,
        missing_cgroup_among,
        "cgroup_peak_bytes",
    );
    let max_child_rss_metric = finalize_peak_u64(
        peak_max_rss,
        first_absent_max_rss,
        missing_max_rss_among,
        "max_rss_bytes",
    );
    let idle_memory_metric = finalize_peak_u64(
        peak_idle,
        first_absent_idle,
        missing_idle_among,
        "idle_memory_bytes",
    );

    let dedicated_usd_per_1k = match (rate_card.dedicated_host_usd_per_hour, total_verified) {
        (Some(hr), v) if hr.is_finite() && hr >= 0.0 && v > 0 && true_window_seconds > 0.0 => {
            let total_usd = (true_window_seconds / 3600.0) * hr;
            CostValue::Usd((total_usd / v as f64) * 1000.0)
        }
        _ => CostValue::unknown(),
    };

    let density_usd_per_1k = match (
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
    };

    let external_service_charges = resources.external_service_view(total_verified);

    let completion_rate = if blocks_total > 0 {
        blocks_completed as f64 / blocks_total as f64
    } else {
        0.0
    };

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
        settings_profile: key.settings_profile.map(str::to_owned),
        allocator: key.allocator.map(str::to_owned),
        concurrency: key.concurrency,
        network_profile: key.network_profile,
        arm: key.arm.to_owned(),
        blocks_total,
        blocks_completed,
        completion_rate,
        feasibility: FeasibilityStatus::from_counts(blocks_completed, blocks_total),
        invalidation,
        rate_card_version: rate_card.version.clone(),
        view1_raw: RawView {
            throughput_verified_per_sec,
            harmonic_mean_rate_per_sec,
            true_window_seconds,
            verified_results: total_verified,
            false_success_count: total_false_success,
            latency_quantiles,
        },
        view2_per_verified: PerVerifiedView {
            wall_ms_per_verified,
            cpu_seconds_per_verified: cpu_per_ver,
            ram_gb_seconds_per_verified: ram_per_ver,
            peak_memory_bytes: peak_memory_metric,
            peak_sum_pss_bytes: peak_sum_pss_metric,
            cgroup_peak_bytes: cgroup_peak_metric,
            max_child_rss_bytes: max_child_rss_metric,
            idle_memory_bytes: idle_memory_metric,
        },
        view3_dedicated_host: DedicatedHostView {
            dedicated_host_seconds: true_window_seconds,
            usd_per_1k_verified: dedicated_usd_per_1k,
        },
        view4_compute_density: ComputeDensityView {
            cpu_seconds_per_1k_verified: cpu_per_1k,
            ram_gb_seconds_per_1k_verified: ram_per_1k,
            usd_per_1k_verified: density_usd_per_1k,
        },
        external_service_charges,
        mean_extraction_f1: weighted_arithmetic_mean(&f1_values),
        mean_extraction_rouge_lsum: weighted_arithmetic_mean(&rouge_values),
    })
}
