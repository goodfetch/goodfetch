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

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::open_loop::histogram::{HdrHistogram, HdrHistogramSnapshot, QuantileSummary};
use crate::schema::MicroError;
use crate::trial_schema::{InvalidationState, Layer3TrialRecord};
use crate::types::{Metric, MissingReason, NetworkLatencyProfile};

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

#[expect(
    clippy::too_many_lines,
    reason = "cell aggregation computes all four ADR 0025 views in one pass over canonically grouped blocks"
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
    let mut total_cpu_seconds = 0.0_f64;
    let mut saw_cpu = false;
    let mut total_ram_gb_seconds = 0.0_f64;
    let mut saw_ram = false;
    let mut peak_memory_bytes: Option<u64> = None;
    let mut first_absent_peak: Option<Metric<u64>> = None;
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
            block_verified = block_verified.saturating_add(rec.verified_results);
            total_false_success = total_false_success.saturating_add(rec.false_success_count);
            if let Some(cpu) = rec.usage.cpu.copied_value() {
                total_cpu_seconds += cpu.total_seconds().max(0.0);
                saw_cpu = true;
            }
            if let Some(ram) = rec.usage.ram_gb_seconds.copied_value() {
                total_ram_gb_seconds += ram.max(0.0);
                saw_ram = true;
            }
            match &rec.usage.peak_memory_bytes {
                Metric::Measured(v) | Metric::Partial { value: v, .. } => {
                    peak_memory_bytes = Some(peak_memory_bytes.map_or(*v, |p| p.max(*v)));
                }
                absent => {
                    if first_absent_peak.is_none() {
                        first_absent_peak = Some(absent.clone());
                    }
                }
            }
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
            let cpu_v = saw_cpu.then_some(total_cpu_seconds / v);
            let ram_v = saw_ram.then_some(total_ram_gb_seconds / v);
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
    let peak_memory_metric = peak_memory_bytes.map_or_else(
        || first_absent_peak.unwrap_or(Metric::Missing(MissingReason::NoSamplesCollected)),
        Metric::Measured,
    );

    let dedicated_usd_per_1k = match (rate_card.dedicated_host_usd_per_hour, total_verified) {
        (Some(hr), v) if hr.is_finite() && hr >= 0.0 && v > 0 => {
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
        mean_extraction_f1: weighted_arithmetic_mean(&f1_values),
        mean_extraction_rouge_lsum: weighted_arithmetic_mean(&rouge_values),
    })
}
