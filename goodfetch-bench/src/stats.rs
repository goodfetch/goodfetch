//! Paired-block statistical inference for Layer 3 Standings (spec #4144,
//! ticket #4173).
//!
//! Computes intra-block log-ratios with hierarchical block bootstrap (and exact
//! Wilcoxon signed-rank / paired Hodges-Lehmann on single-task cells), enforces
//! the `B >= 5` block floor (`B < 5` stays unranked `inconclusive`), applies
//! Holm-Bonferroni FWER across one declared primary metric per family (BH only
//! in explicit exploratory mode), applies ROPE `±Δ` and TOST (90% CI) for
//! `equivalent`, enters failed/timed-out/`same_work`-violating blocks as worst
//! rank beside completion rate `k_ok / B` (zero trial retries; blocking `ahead`
//! below 100% against a 100% rival; `> 20%` failures = `unreliable`), and
//! propagates all host/network/oracle invalidations.

use std::collections::BTreeMap;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};

use crate::calibration::load_builtin_calibration;
use crate::competitor::{CompileAxis, GuaranteeAxis};
use crate::trial_schema::{InvalidationState, Layer3TrialRecord};
use crate::views::{ComputeRateCard, geometric_mean};

/// Minimum number of paired blocks `B` required before any Standing may rank.
pub const MIN_PAIRED_BLOCKS: usize = 5;

/// Maximum candidate block failure fraction (`20%`) before marking `Unreliable`.
pub const MAX_FAILURE_RATE_RELIABLE: f64 = 0.20;

/// Default number of deterministic hierarchical block bootstrap resamples.
pub const DEFAULT_BOOTSTRAP_RESAMPLES: usize = 2_000;

/// Declared primary metric per ADR 0025 family for confirmatory Holm-Bonferroni FWER.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrimaryMetric {
    /// Higher-is-better verified throughput (`verified_results / true_window_seconds`).
    ThroughputVerifiedPerSec,
    /// Lower-is-better true cell wall milliseconds per verified result.
    WallMsPerVerified,
    /// Lower-is-better normalized compute-density cost (`$/1,000 verified`).
    ComputeDensityUsdPer1k,
    /// Lower-is-better dedicated host cost (`$/1,000 verified`).
    DedicatedUsdPer1k,
    /// Lower-is-better process-tree peak resident memory (`memory.peak`).
    PeakMemoryBytes,
}

impl PrimaryMetric {
    /// Returns `true` when higher numerical values are better.
    #[must_use]
    pub const fn higher_is_better(self) -> bool {
        matches!(self, Self::ThroughputVerifiedPerSec)
    }

    /// Stable `snake_case` metric name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ThroughputVerifiedPerSec => "throughput_verified_per_sec",
            Self::WallMsPerVerified => "wall_ms_per_verified",
            Self::ComputeDensityUsdPer1k => "compute_density_usd_per_1k",
            Self::DedicatedUsdPer1k => "dedicated_usd_per_1k",
            Self::PeakMemoryBytes => "peak_memory_bytes",
        }
    }
}

/// Multiple-testing correction strategy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionMode {
    /// Confirmatory Holm-Bonferroni family-wise error rate control (default).
    #[default]
    HolmBonferroni,
    /// Exploratory Benjamini-Hochberg false discovery rate control (never used for release Standings).
    BenjaminiHochbergExploratory,
}

/// Published Standing verdict for a paired candidate vs rival comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandingVerdict {
    /// Candidate demonstrably beats rival beyond ROPE with 100% completion parity.
    Ahead,
    /// Rival demonstrably beats candidate beyond ROPE.
    Behind,
    /// 90% TOST CI lies entirely inside `[-rope_delta, +rope_delta]`.
    Equivalent,
    /// Insufficient blocks (`B < 5`), CI crosses ROPE, or not significant after FWER.
    Inconclusive,
    /// Candidate failed `> 20%` of blocks (worst-rank reliability gate).
    Unreliable,
    /// Host, network, or oracle invalidation propagated from raw trials.
    Invalidated,
}

/// Configuration for [`compare_paired_blocks`].
#[derive(Clone, Debug)]
pub struct PairedStatsConfig {
    /// Candidate arm name (for example `"foxhound"` or `"collie"`).
    pub candidate_arm: String,
    /// One declared primary metric per family (default: `ThroughputVerifiedPerSec`).
    pub primary_metrics: BTreeMap<String, PrimaryMetric>,
    /// Region of Practical Equivalence half-width `Δ` on the log-ratio scale (default: `0.05` ≈ ±5%).
    pub rope_delta: f64,
    /// Significance level `alpha` for Holm-Bonferroni / 95% CI (default: `0.05`).
    pub alpha: f64,
    /// Multiple-testing correction mode (default: `HolmBonferroni`).
    pub correction: CorrectionMode,
    /// Number of deterministic hierarchical block bootstrap resamples.
    pub bootstrap_resamples: usize,
    /// Versioned compute rate card for cost-based primary metrics.
    pub rate_card: ComputeRateCard,
}

impl PairedStatsConfig {
    /// Default confirmatory configuration targeting `candidate_arm`, seeded
    /// from [`load_builtin_calibration`] (`goodfetch-bench/calibration.toml`).
    #[must_use]
    pub fn confirmatory(candidate_arm: impl Into<String>) -> Self {
        let cal = load_builtin_calibration();
        Self {
            candidate_arm: candidate_arm.into(),
            primary_metrics: BTreeMap::new(),
            rope_delta: cal.rope_delta,
            alpha: cal.alpha,
            correction: CorrectionMode::HolmBonferroni,
            bootstrap_resamples: cal.bootstrap_resamples,
            rate_card: ComputeRateCard::default_public(),
        }
    }

    /// Overrides the Region of Practical Equivalence half-width `Δ` on the log-ratio scale.
    #[must_use]
    pub const fn with_rope_delta(mut self, rope_delta: f64) -> Self {
        self.rope_delta = rope_delta;
        self
    }

    /// Overrides the compute rate card used for cost-based primary metrics.
    #[must_use]
    pub fn with_rate_card(mut self, rate_card: ComputeRateCard) -> Self {
        self.rate_card = rate_card;
        self
    }

    /// Resolves the single declared primary metric for `family`.
    #[must_use]
    pub fn primary_metric_for(&self, family: &str) -> PrimaryMetric {
        self.primary_metrics
            .get(family)
            .copied()
            .unwrap_or(PrimaryMetric::ThroughputVerifiedPerSec)
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "paired cell evaluation keeps block pairing, fail-closed checks, and bootstrap estimation cohesive"
    )]
    #[expect(
        clippy::cast_precision_loss,
        reason = "block counts fit well within f64 exact integer range"
    )]
    fn evaluate_pair(
        &self,
        campaign: &str,
        family: &str,
        compile_axis: CompileAxis,
        guarantee_axis: GuaranteeAxis,
        concurrency: u32,
        rival_arm: &str,
        metric: PrimaryMetric,
        cand_blocks: &BTreeMap<u32, Vec<&Layer3TrialRecord>>,
        rival_blocks: &BTreeMap<u32, Vec<&Layer3TrialRecord>>,
    ) -> StandingComparison {
        let paired_block_ids: Vec<u32> = cand_blocks
            .keys()
            .filter(|b| rival_blocks.contains_key(*b))
            .copied()
            .collect();
        let blocks_total = paired_block_ids.len();

        let mut invalidation = InvalidationState::Valid;
        let mut cand_ok = 0usize;
        let mut rival_ok = 0usize;
        let mut cand_abs_vals = Vec::new();
        let mut rival_abs_vals = Vec::new();
        let mut block_pairs: Vec<(BlockArmMetric, BlockArmMetric)> =
            Vec::with_capacity(blocks_total);

        for block_id in &paired_block_ids {
            let c_metric = summarize_block_arm(&cand_blocks[block_id], metric, &self.rate_card);
            let r_metric = summarize_block_arm(&rival_blocks[block_id], metric, &self.rate_card);
            invalidation = invalidation
                .combine(&c_metric.invalidation)
                .combine(&r_metric.invalidation);
            if !c_metric.failed {
                cand_ok += 1;
                if let Some(v) = c_metric.block_value {
                    cand_abs_vals.push(v);
                }
            }
            if !r_metric.failed {
                rival_ok += 1;
                if let Some(v) = r_metric.block_value {
                    rival_abs_vals.push(v);
                }
            }
            block_pairs.push((c_metric, r_metric));
        }

        let cand_rate = if blocks_total > 0 {
            cand_ok as f64 / blocks_total as f64
        } else {
            0.0
        };
        let rival_rate = if blocks_total > 0 {
            rival_ok as f64 / blocks_total as f64
        } else {
            0.0
        };
        let candidate_absolute = mean_opt(&cand_abs_vals);
        let rival_absolute = mean_opt(&rival_abs_vals);

        let mut base = StandingComparison {
            campaign: campaign.to_owned(),
            family: family.to_owned(),
            compile_axis,
            guarantee_axis,
            concurrency,
            candidate_arm: self.candidate_arm.clone(),
            rival_arm: rival_arm.to_owned(),
            primary_metric: metric,
            blocks_total,
            candidate_blocks_ok: cand_ok,
            rival_blocks_ok: rival_ok,
            candidate_completion_rate: cand_rate,
            rival_completion_rate: rival_rate,
            effect_ratio_geomean: None,
            candidate_absolute,
            rival_absolute,
            ci95_log_low: None,
            ci95_log_high: None,
            tost90_log_low: None,
            tost90_log_high: None,
            hodges_lehmann_log_ratio: None,
            wilcoxon_p_value: None,
            raw_p_value: None,
            adjusted_p_value: None,
            rope_delta: self.rope_delta,
            verdict: StandingVerdict::Inconclusive,
            reason: String::new(),
            invalidation: invalidation.clone(),
        };

        if !invalidation.is_valid() {
            base.verdict = StandingVerdict::Invalidated;
            base.reason = format!(
                "propagated {}: {}",
                invalidation.label(),
                invalidation.reason().unwrap_or("unspecified")
            );
            return base;
        }

        if blocks_total < MIN_PAIRED_BLOCKS {
            base.verdict = StandingVerdict::Inconclusive;
            base.reason = format!(
                "insufficient_blocks: observed B={blocks_total} < {MIN_PAIRED_BLOCKS} minimum paired blocks"
            );
            return base;
        }

        let failure_rate = 1.0 - cand_rate;
        if failure_rate > MAX_FAILURE_RATE_RELIABLE {
            base.verdict = StandingVerdict::Unreliable;
            base.reason = format!(
                "candidate failure rate {:.1}% exceeds {:.0}% reliability threshold ({cand_ok}/{blocks_total} blocks ok)",
                failure_rate * 100.0,
                MAX_FAILURE_RATE_RELIABLE * 100.0
            );
            return base;
        }

        let log_ratios = compute_worst_rank_log_ratios(&block_pairs, metric);
        let ratios: Vec<f64> = log_ratios.iter().map(|d| d.exp()).collect();
        base.effect_ratio_geomean = geometric_mean(&ratios);

        let single_task_cell = block_pairs
            .iter()
            .all(|(c, r)| c.task_values.len() <= 1 && r.task_values.len() <= 1);
        if single_task_cell {
            base.hodges_lehmann_log_ratio = paired_hodges_lehmann(&log_ratios);
        }

        let seed = derive_cell_seed(
            campaign,
            family,
            compile_axis,
            guarantee_axis,
            concurrency,
            &self.candidate_arm,
            rival_arm,
        );
        let boot = hierarchical_block_bootstrap(
            &block_pairs,
            &log_ratios,
            metric,
            self.bootstrap_resamples.max(200),
            seed,
        );
        base.ci95_log_low = Some(boot.ci95_low);
        base.ci95_log_high = Some(boot.ci95_high);
        base.tost90_log_low = Some(boot.tost90_low);
        base.tost90_log_high = Some(boot.tost90_high);

        // Exact Wilcoxon signed-rank is retained as a secondary diagnostic on
        // single-task cells; primary p-values come from the hierarchical block
        // bootstrap so both multi-task cells and B = 5 cells can rank cleanly.
        base.wilcoxon_p_value = single_task_cell
            .then(|| exact_wilcoxon_signed_rank_p(&log_ratios))
            .flatten();
        base.raw_p_value = Some(boot.two_sided_p);
        base
    }
}

/// Paired-block Standing comparison between `candidate_arm` and `rival_arm`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StandingComparison {
    /// Campaign identifier.
    pub campaign: String,
    /// ADR 0025 family / scenario name.
    pub family: String,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Active concurrency (never paired across different concurrencies).
    pub concurrency: u32,
    /// Candidate arm name.
    pub candidate_arm: String,
    /// Rival arm name.
    pub rival_arm: String,
    /// Single declared primary metric for this family.
    pub primary_metric: PrimaryMetric,
    /// Effective paired block count `B` (multi-task blocks count as 1 block each).
    pub blocks_total: usize,
    /// Candidate completed blocks `k_ok`.
    pub candidate_blocks_ok: usize,
    /// Rival completed blocks `k_ok`.
    pub rival_blocks_ok: usize,
    /// Candidate completion rate `k_ok / B`.
    pub candidate_completion_rate: f64,
    /// Rival completion rate `k_ok / B`.
    pub rival_completion_rate: f64,
    /// Geometric mean of favorable paired ratios (`> 1.0` favors candidate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_ratio_geomean: Option<f64>,
    /// Candidate absolute metric value beside the dimensionless ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_absolute: Option<f64>,
    /// Rival absolute metric value beside the dimensionless ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_absolute: Option<f64>,
    /// 95% hierarchical block bootstrap CI lower bound on favorable log-ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci95_log_low: Option<f64>,
    /// 95% hierarchical block bootstrap CI upper bound on favorable log-ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci95_log_high: Option<f64>,
    /// 90% TOST CI lower bound on favorable log-ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tost90_log_low: Option<f64>,
    /// 90% TOST CI upper bound on favorable log-ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tost90_log_high: Option<f64>,
    /// Paired Hodges-Lehmann location estimator on favorable log-ratios (single-task cells).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hodges_lehmann_log_ratio: Option<f64>,
    /// Exact two-sided Wilcoxon signed-rank p-value over block log-ratios.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wilcoxon_p_value: Option<f64>,
    /// Raw two-sided p-value before FWER/FDR correction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_p_value: Option<f64>,
    /// FWER (Holm-Bonferroni) or exploratory FDR (BH) adjusted p-value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjusted_p_value: Option<f64>,
    /// Configured ROPE half-width `Δ` on the log-ratio scale.
    pub rope_delta: f64,
    /// Final Standing verdict.
    pub verdict: StandingVerdict,
    /// Machine- and human-readable explanation of the verdict.
    pub reason: String,
    /// Propagated invalidation status.
    pub invalidation: InvalidationState,
}

type CellScopeKey = (String, String, CompileAxis, GuaranteeAxis, u32);

#[derive(Clone, Debug)]
struct BlockArmMetric {
    failed: bool,
    invalidation: InvalidationState,
    task_values: Vec<f64>,
    block_value: Option<f64>,
}

/// Computes paired-block Standings for `config.candidate_arm` against every rival
/// arm sharing `(campaign, family, compile_axis, guarantee_axis, concurrency)`.
///
/// Strictly row-permutation invariant: inputs are canonically sorted before pairing.
#[must_use]
pub fn compare_paired_blocks(
    records: &[Layer3TrialRecord],
    config: &PairedStatsConfig,
) -> Vec<StandingComparison> {
    let mut active: Vec<&Layer3TrialRecord> = records.iter().filter(|r| r.is_active()).collect();
    active.sort_by(|a, b| a.canonical_sort_key().cmp(&b.canonical_sort_key()));

    let mut cells: BTreeMap<CellScopeKey, Vec<&Layer3TrialRecord>> = BTreeMap::new();
    for rec in active {
        let scope = (
            rec.key.campaign.clone(),
            rec.family.clone(),
            rec.key.compile_axis,
            rec.key.guarantee_axis,
            rec.key.concurrency,
        );
        cells.entry(scope).or_default().push(rec);
    }

    let mut results = Vec::new();
    for ((campaign, family, compile_axis, guarantee_axis, concurrency), cell_recs) in cells {
        let metric = config.primary_metric_for(&family);
        let mut arms: BTreeMap<&str, BTreeMap<u32, Vec<&Layer3TrialRecord>>> = BTreeMap::new();
        for &rec in &cell_recs {
            arms.entry(rec.key.arm.as_str())
                .or_default()
                .entry(rec.key.block)
                .or_default()
                .push(rec);
        }
        let Some(cand_blocks) = arms.get(config.candidate_arm.as_str()) else {
            continue;
        };
        for (&rival_arm, rival_blocks) in &arms {
            if rival_arm == config.candidate_arm {
                continue;
            }
            let comp = config.evaluate_pair(
                &campaign,
                &family,
                compile_axis,
                guarantee_axis,
                concurrency,
                rival_arm,
                metric,
                cand_blocks,
                rival_blocks,
            );
            results.push(comp);
        }
    }

    apply_multiple_testing_correction(&mut results, config);
    results
}

fn summarize_block_arm(
    records: &[&Layer3TrialRecord],
    metric: PrimaryMetric,
    rate_card: &ComputeRateCard,
) -> BlockArmMetric {
    let mut invalidation = InvalidationState::Valid;
    let mut failed = false;
    let mut block_window_ms = 0.0_f64;
    let mut total_verified = 0_u64;
    let mut total_cpu = 0.0_f64;
    let mut saw_cpu = false;
    let mut total_ram = 0.0_f64;
    let mut saw_ram = false;
    let mut peak_mem: Option<u64> = None;
    let mut task_values = Vec::with_capacity(records.len());

    for &rec in records {
        invalidation = invalidation.combine(&rec.invalidation);
        if rec.is_failed_or_disqualified() {
            failed = true;
        }
        if rec.window_ms.is_finite() && rec.window_ms > block_window_ms {
            block_window_ms = rec.window_ms;
        }
        total_verified = total_verified.saturating_add(rec.verified_results);
        if let Some(cpu) = rec.usage.cpu.copied_value() {
            total_cpu += cpu.total_seconds().max(0.0);
            saw_cpu = true;
        }
        if let Some(ram) = rec.usage.ram_gb_seconds.copied_value() {
            total_ram += ram.max(0.0);
            saw_ram = true;
        }
        if let Some(peak) = rec.usage.peak_memory_bytes.copied_value() {
            peak_mem = Some(peak_mem.map_or(peak, |p| p.max(peak)));
        }
        if let Some(tv) = single_record_metric(rec, metric, rate_card) {
            task_values.push(tv);
        }
    }

    let block_value = if failed {
        None
    } else {
        aggregate_block_metric(
            metric,
            block_window_ms,
            total_verified,
            saw_cpu.then_some(total_cpu),
            saw_ram.then_some(total_ram),
            peak_mem,
            rate_card,
        )
    };

    BlockArmMetric {
        failed: failed || block_value.is_none(),
        invalidation,
        task_values,
        block_value,
    }
}

fn single_record_metric(
    rec: &Layer3TrialRecord,
    metric: PrimaryMetric,
    rate_card: &ComputeRateCard,
) -> Option<f64> {
    if rec.is_failed_or_disqualified() {
        return None;
    }
    aggregate_block_metric(
        metric,
        rec.window_ms,
        rec.verified_results,
        rec.usage
            .cpu
            .copied_value()
            .map(|c| c.total_seconds().max(0.0)),
        rec.usage.ram_gb_seconds.copied_value().map(|r| r.max(0.0)),
        rec.usage.peak_memory_bytes.copied_value(),
        rate_card,
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "verified counts and peak memory bytes fit well within f64 range"
)]
fn aggregate_block_metric(
    metric: PrimaryMetric,
    window_ms: f64,
    verified: u64,
    cpu_seconds: Option<f64>,
    ram_gb_seconds: Option<f64>,
    peak_memory_bytes: Option<u64>,
    rate_card: &ComputeRateCard,
) -> Option<f64> {
    let window_secs = window_ms / 1000.0;
    let val = match metric {
        PrimaryMetric::ThroughputVerifiedPerSec => {
            if window_secs > 0.0 && verified > 0 {
                Some(verified as f64 / window_secs)
            } else {
                None
            }
        }
        PrimaryMetric::WallMsPerVerified => {
            if window_ms > 0.0 && verified > 0 {
                Some(window_ms / verified as f64)
            } else {
                None
            }
        }
        PrimaryMetric::DedicatedUsdPer1k => {
            let hr = rate_card.dedicated_host_usd_per_hour?;
            if window_secs > 0.0 && verified > 0 && hr > 0.0 {
                Some(((window_secs / 3600.0) * hr / verified as f64) * 1000.0)
            } else {
                None
            }
        }
        PrimaryMetric::ComputeDensityUsdPer1k => {
            let cpu_r = rate_card.usd_per_cpu_second?;
            let ram_r = rate_card.usd_per_ram_gb_second?;
            let cpu = cpu_seconds?;
            let ram = ram_gb_seconds?;
            if verified > 0 {
                let cost = ((cpu * cpu_r + ram * ram_r) / verified as f64) * 1000.0;
                (cost > 0.0).then_some(cost)
            } else {
                None
            }
        }
        PrimaryMetric::PeakMemoryBytes => {
            let peak = peak_memory_bytes?;
            (peak > 0).then_some(peak as f64)
        }
    };
    val.filter(|v| v.is_finite() && *v > 0.0)
}

/// Computes favorable intra-block log-ratios where positive values ALWAYS favor
/// the candidate arm, placing failed/disqualified blocks at worst rank.
fn compute_worst_rank_log_ratios(
    block_pairs: &[(BlockArmMetric, BlockArmMetric)],
    metric: PrimaryMetric,
) -> Vec<f64> {
    let mut observed_mag = 0.0_f64;
    for (c, r) in block_pairs {
        if let (Some(cv), Some(rv)) = (c.block_value, r.block_value) {
            let lr = favorable_log_ratio(cv, rv, metric).abs();
            if lr > observed_mag {
                observed_mag = lr;
            }
        }
    }
    let worst_penalty = (observed_mag + 1.0).max(2.0);

    block_pairs
        .iter()
        .map(|(c, r)| match (c.block_value, r.block_value) {
            (Some(cv), Some(rv)) => favorable_log_ratio(cv, rv, metric),
            (None, Some(_)) => -worst_penalty,
            (Some(_), None) => worst_penalty,
            (None, None) => 0.0,
        })
        .collect()
}

fn favorable_log_ratio(candidate: f64, rival: f64, metric: PrimaryMetric) -> f64 {
    if metric.higher_is_better() {
        (candidate / rival).ln()
    } else {
        (rival / candidate).ln()
    }
}

struct BootstrapIntervals {
    ci95_low: f64,
    ci95_high: f64,
    tost90_low: f64,
    tost90_high: f64,
    two_sided_p: f64,
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bootstrap resample counts and percentile indices stay small and non-negative"
)]
fn hierarchical_block_bootstrap(
    block_pairs: &[(BlockArmMetric, BlockArmMetric)],
    block_log_ratios: &[f64],
    metric: PrimaryMetric,
    resamples: usize,
    seed: u64,
) -> BootstrapIntervals {
    let n = block_pairs.len();
    let mut seed_bytes = [0u8; 32];
    seed_bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let mut rng = ChaCha20Rng::from_seed(seed_bytes);

    let mut means = Vec::with_capacity(resamples);
    let mut le_zero = 0usize;
    let mut ge_zero = 0usize;

    for _ in 0..resamples {
        let mut sum = 0.0_f64;
        for _ in 0..n {
            let b_idx = usize::try_from(rng.next_u64()).unwrap_or(0) % n;
            let (c, r) = &block_pairs[b_idx];
            // Hierarchical step: when a block contains multiple verified tasks,
            // resample tasks inside the sampled block; otherwise use block log-ratio.
            let sample_lr = if !c.failed
                && !r.failed
                && c.task_values.len() > 1
                && c.task_values.len() == r.task_values.len()
            {
                let m = c.task_values.len();
                let mut inner_sum = 0.0_f64;
                for _ in 0..m {
                    let t_idx = usize::try_from(rng.next_u64()).unwrap_or(0) % m;
                    inner_sum +=
                        favorable_log_ratio(c.task_values[t_idx], r.task_values[t_idx], metric);
                }
                inner_sum / m as f64
            } else {
                block_log_ratios[b_idx]
            };
            sum += sample_lr;
        }
        let mean = sum / n as f64;
        if mean <= 0.0 {
            le_zero += 1;
        }
        if mean >= 0.0 {
            ge_zero += 1;
        }
        means.push(mean);
    }

    means.sort_by(f64::total_cmp);
    let pct = |p: f64| -> f64 {
        let idx = ((p * (means.len() - 1) as f64).round() as usize).min(means.len() - 1);
        means[idx]
    };
    let tail = le_zero.min(ge_zero) as f64 / resamples as f64;
    let two_sided_p = (2.0 * tail).min(1.0);

    BootstrapIntervals {
        ci95_low: pct(0.025),
        ci95_high: pct(0.975),
        tost90_low: pct(0.05),
        tost90_high: pct(0.95),
        two_sided_p,
    }
}

/// Exact paired Hodges-Lehmann location estimator (median of Walsh averages `(d_i + d_j) / 2`).
#[must_use]
pub fn paired_hodges_lehmann(diffs: &[f64]) -> Option<f64> {
    if diffs.is_empty() {
        return None;
    }
    let mut walsh = Vec::with_capacity(diffs.len() * (diffs.len() + 1) / 2);
    for (i, &a) in diffs.iter().enumerate() {
        for &b in &diffs[i..] {
            walsh.push(f64::midpoint(a, b));
        }
    }
    walsh.sort_by(f64::total_cmp);
    let mid = walsh.len() / 2;
    if walsh.len() % 2 == 1 {
        Some(walsh[mid])
    } else {
        Some(f64::midpoint(walsh[mid - 1], walsh[mid]))
    }
}

/// Exact two-sided Wilcoxon signed-rank p-value (exact enumeration for `n <= 20`,
/// continuity-corrected normal approximation for `n > 20`).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "rank sums and exact subset counts fit well inside f64"
)]
pub fn exact_wilcoxon_signed_rank_p(diffs: &[f64]) -> Option<f64> {
    let mut nonzero: Vec<f64> = diffs
        .iter()
        .copied()
        .filter(|d| d.is_finite() && d.abs() > 1e-12)
        .collect();
    let n = nonzero.len();
    if n == 0 {
        return Some(1.0);
    }
    nonzero.sort_by(|a, b| a.abs().total_cmp(&b.abs()));

    let mut ranks = vec![0.0_f64; n];
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && (nonzero[j].abs() - nonzero[i].abs()).abs() <= 1e-12 {
            j += 1;
        }
        let avg_rank = (i + 1 + j) as f64 / 2.0;
        for r in &mut ranks[i..j] {
            *r = avg_rank;
        }
        i = j;
    }

    let w_pos: f64 = nonzero
        .iter()
        .zip(&ranks)
        .filter(|(d, _)| **d > 0.0)
        .map(|(_, r)| *r)
        .sum();
    let total_rank = (n * (n + 1)) as f64 / 2.0;
    let w_obs = w_pos.min(total_rank - w_pos);

    if n <= 20 {
        let subsets = 1usize << n;
        let mut extreme = 0usize;
        for mask in 0..subsets {
            let mut sum = 0.0_f64;
            for (bit, &r) in ranks.iter().enumerate() {
                if (mask & (1usize << bit)) != 0 {
                    sum += r;
                }
            }
            if sum <= w_obs + 1e-9 {
                extreme += 1;
            }
        }
        let p = (2.0 * extreme as f64 / subsets as f64).min(1.0);
        return Some(p);
    }

    let mean = total_rank / 2.0;
    // Exact tie-corrected variance: sum(R_i^2) / 4 = n(n+1)(2n+1)/24 - sum(t_k^3 - t_k)/48.
    // Using the sum of squared averaged ranks also avoids usize overflow on large n.
    let var = ranks.iter().map(|r| r * r).sum::<f64>() * 0.25;
    if var <= 0.0 {
        return Some(1.0);
    }
    let z = ((w_obs - mean).abs() - 0.5).max(0.0) / var.sqrt();
    Some(erfc_approx(z / std::f64::consts::SQRT_2).clamp(0.0, 1.0))
}

fn apply_multiple_testing_correction(
    results: &mut [StandingComparison],
    config: &PairedStatsConfig,
) {
    // Collect indices of testable comparisons that carry a raw p-value.
    let testable: Vec<usize> = results
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            !matches!(
                c.verdict,
                StandingVerdict::Invalidated | StandingVerdict::Unreliable
            ) && c.blocks_total >= MIN_PAIRED_BLOCKS
                && c.raw_p_value.is_some()
        })
        .map(|(idx, _)| idx)
        .collect();

    if !testable.is_empty() {
        let mut ordered = testable;
        ordered.sort_by(|&a, &b| {
            let pa = results[a].raw_p_value.unwrap_or(1.0);
            let pb = results[b].raw_p_value.unwrap_or(1.0);
            pa.total_cmp(&pb).then_with(|| a.cmp(&b))
        });

        let m = ordered.len();
        match config.correction {
            CorrectionMode::HolmBonferroni => {
                let mut running_max = 0.0_f64;
                for (rank, &idx) in ordered.iter().enumerate() {
                    let p = results[idx].raw_p_value.unwrap_or(1.0);
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "number of hypotheses stays small"
                    )]
                    let factor = (m - rank) as f64;
                    let adj = (p * factor).min(1.0).max(running_max);
                    running_max = adj;
                    results[idx].adjusted_p_value = Some(adj);
                }
            }
            CorrectionMode::BenjaminiHochbergExploratory => {
                let mut running_min = 1.0_f64;
                for (rev_i, &idx) in ordered.iter().rev().enumerate() {
                    let rank = m - rev_i;
                    let p = results[idx].raw_p_value.unwrap_or(1.0);
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "number of hypotheses stays small"
                    )]
                    let adj = (p * m as f64 / rank as f64).min(running_min).min(1.0);
                    running_min = adj;
                    results[idx].adjusted_p_value = Some(adj);
                }
            }
        }
    }

    for comp in results.iter_mut() {
        if matches!(
            comp.verdict,
            StandingVerdict::Invalidated | StandingVerdict::Unreliable
        ) || comp.blocks_total < MIN_PAIRED_BLOCKS
        {
            continue;
        }
        assign_final_verdict(comp, config.alpha);
    }
}

fn assign_final_verdict(comp: &mut StandingComparison, alpha: f64) {
    let delta = comp.rope_delta.abs();
    let (Some(ci_lo), Some(ci_hi), Some(tost_lo), Some(tost_hi)) = (
        comp.ci95_log_low,
        comp.ci95_log_high,
        comp.tost90_log_low,
        comp.tost90_log_high,
    ) else {
        comp.verdict = StandingVerdict::Inconclusive;
        "missing confidence intervals".clone_into(&mut comp.reason);
        return;
    };
    let adj_p = comp.adjusted_p_value.unwrap_or(1.0);

    // TOST equivalence: 90% CI lies completely inside [-delta, +delta].
    if tost_lo >= -delta && tost_hi <= delta {
        comp.verdict = StandingVerdict::Equivalent;
        comp.reason =
            format!("90% TOST CI [{tost_lo:.4}, {tost_hi:.4}] lies within ROPE ±{delta:.4}");
        return;
    }

    // Ahead: 95% CI entirely > +delta AND significant after FWER AND completion-rate rule.
    if ci_lo > delta && adj_p < alpha {
        if comp.candidate_completion_rate < 1.0 && (comp.rival_completion_rate - 1.0).abs() < 1e-12
        {
            comp.verdict = StandingVerdict::Inconclusive;
            comp.reason = format!(
                "blocked ahead verdict: candidate completion {:.1}% < 100% against 100% rival",
                comp.candidate_completion_rate * 100.0
            );
            return;
        }
        comp.verdict = StandingVerdict::Ahead;
        comp.reason =
            format!("95% CI [{ci_lo:.4}, {ci_hi:.4}] > +ROPE ({delta:.4}), p_adj={adj_p:.4}");
        return;
    }

    // Behind: 95% CI entirely < -delta AND significant after FWER.
    if ci_hi < -delta && adj_p < alpha {
        comp.verdict = StandingVerdict::Behind;
        comp.reason =
            format!("95% CI [{ci_lo:.4}, {ci_hi:.4}] < -ROPE (-{delta:.4}), p_adj={adj_p:.4}");
        return;
    }

    comp.verdict = StandingVerdict::Inconclusive;
    comp.reason = format!(
        "95% CI [{ci_lo:.4}, {ci_hi:.4}] overlaps ROPE ±{delta:.4} or p_adj={adj_p:.4} >= {alpha}"
    );
}

#[expect(clippy::cast_precision_loss, reason = "sample counts stay small")]
fn mean_opt(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(values.iter().sum::<f64>() / values.len() as f64)
}

fn derive_cell_seed(
    campaign: &str,
    family: &str,
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    concurrency: u32,
    candidate: &str,
    rival: &str,
) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let feed = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
        *h ^= 0xff;
    };
    feed(&mut hash, campaign.as_bytes());
    feed(&mut hash, family.as_bytes());
    feed(&mut hash, compile_axis.label().as_bytes());
    feed(&mut hash, guarantee_axis.label().as_bytes());
    feed(&mut hash, &concurrency.to_le_bytes());
    feed(&mut hash, candidate.as_bytes());
    feed(&mut hash, rival.as_bytes());
    hash
}

/// Abramowitz & Stegun 7.1.26 complementary error function approximation (max error < 1.5e-7).
fn erfc_approx(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * z);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let r = poly * (-z * z).exp();
    if x >= 0.0 { r } else { 2.0 - r }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;
    use crate::competitor::LifecycleKind;
    use crate::trial_schema::{LAYER3_TRIAL_SCHEMA_VERSION, PairingKey};
    use crate::types::{CpuUsage, MemorySample, Metric, ProcessTreeUsage};

    fn make_single_task_block(
        family: &str,
        arm: &str,
        block: u32,
        throughput: f64,
    ) -> Layer3TrialRecord {
        let verified = 1_000_u32;
        let window_ms = (f64::from(verified) / throughput) * 1_000.0;
        let verified = u64::from(verified);
        Layer3TrialRecord {
            schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
            key: PairingKey {
                campaign: "stats-unit".to_owned(),
                product_version: "0.0.0".to_owned(),
                commit: "test".to_owned(),
                run_id: "run-0".to_owned(),
                host_id: "host-0".to_owned(),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 4,
                block,
                task: "t0".to_owned(),
                arm: arm.to_owned(),
                attempt_id: format!("{family}-{arm}-b{block}"),
            },
            family: family.to_owned(),
            product: arm.to_owned(),
            lifecycle: LifecycleKind::Warm,
            window_ms,
            wall_ms: window_ms,
            verified_results: verified,
            false_success_count: 0,
            same_work_ok: true,
            oracle_ok: true,
            timed_out: false,
            failed_reason: None,
            usage: ProcessTreeUsage {
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: 0.1,
                    system_seconds: 0.05,
                }),
                peak_memory_bytes: Metric::Measured(32 * 1024 * 1024),
                ram_gb_seconds: Metric::Measured(0.032),
                memory_samples: 4,
                memory_sample: MemorySample::not_applicable(),
                processes_observed: 1,
                wall_seconds: window_ms / 1_000.0,
            },
            surviving_children: 0,
            open_loop: None,
            latency_histogram: None,
            invalidation: InvalidationState::Valid,
            archived: false,
            archived_at_utc: None,
            redo_generation: 0,
            redo_seed: None,
            extraction_f1: None,
            extraction_rouge_lsum: None,
            collie_actions: None,
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "53-bit uniform mantissa conversion is exact in f64"
    )]
    fn next_unit_open(rng: &mut ChaCha20Rng) -> f64 {
        let bits = (rng.next_u64() >> 11).max(1);
        bits as f64 / ((1_u64 << 53) as f64)
    }

    fn next_standard_normal(rng: &mut ChaCha20Rng) -> f64 {
        let u1 = next_unit_open(rng);
        let u2 = next_unit_open(rng);
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }

    #[test]
    fn wilcoxon_signed_rank_matches_exact_and_tie_corrected_oracles() {
        // All-zero differences -> p = 1.0.
        assert_eq!(exact_wilcoxon_signed_rank_p(&[0.0, 0.0, 0.0]), Some(1.0));

        // Case 1: n = 10, no ties (exact enumeration: 2 * 3 / 1024 = 0.005859375).
        let c1 = [1.0, -2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        let p1 = exact_wilcoxon_signed_rank_p(&c1).expect("p1");
        assert!(
            (p1 - 0.005_859_375).abs() < 1e-12,
            "n=10 no-ties exact oracle mismatch: got {p1}"
        );

        // Case 2: n = 8 nonzero + 2 zeros + ties (exact enumeration: 2 * 3 / 256 = 0.0234375).
        let c2 = [0.0, 1.0, -1.0, 2.0, 2.0, 2.0, 3.0, 4.0, 0.0, 5.0];
        let p2 = exact_wilcoxon_signed_rank_p(&c2).expect("p2");
        assert!(
            (p2 - 0.023_437_5).abs() < 1e-12,
            "n=8 ties+zeros exact oracle mismatch: got {p2}"
        );

        // Case 3: n = 25, no ties (continuity-corrected normal approx oracle).
        let c3: Vec<f64> = (1..=25)
            .map(|i| {
                if i % 5 == 0 {
                    -f64::from(i)
                } else {
                    f64::from(i)
                }
            })
            .collect();
        let p3 = exact_wilcoxon_signed_rank_p(&c3).expect("p3");
        assert!(
            (p3 - 0.019_237_250_787_199_386).abs() < 1e-5,
            "n=25 no-ties oracle mismatch: got {p3}"
        );

        // Case 4: n = 30, heavy ties (3 groups of 10 equal magnitudes).
        // Exact tie-corrected variance = 2301.875 -> p = 0.01799726
        // (uncorrected buggy variance = 2363.75 -> p = 0.01956922).
        let mut c4 = Vec::with_capacity(30);
        c4.extend(std::iter::repeat_n(1.0, 8));
        c4.extend(std::iter::repeat_n(-1.0, 2));
        c4.extend(std::iter::repeat_n(2.0, 8));
        c4.extend(std::iter::repeat_n(-2.0, 2));
        c4.extend(std::iter::repeat_n(3.0, 7));
        c4.extend(std::iter::repeat_n(-3.0, 3));
        let p4 = exact_wilcoxon_signed_rank_p(&c4).expect("p4");
        assert!(
            (p4 - 0.017_997_258_432_721_47).abs() < 1e-5,
            "n=30 heavy-ties oracle mismatch: got {p4}"
        );

        // Case 5: n = 24, all magnitudes tied (19 pos, 5 neg).
        // Exact tie-corrected variance = 937.5 -> p = 0.00449148
        // (uncorrected buggy variance = 1225.0 -> p = 0.01292917).
        let mut c5 = Vec::with_capacity(24);
        c5.extend(std::iter::repeat_n(1.0, 19));
        c5.extend(std::iter::repeat_n(-1.0, 5));
        let p5 = exact_wilcoxon_signed_rank_p(&c5).expect("p5");
        assert!(
            (p5 - 0.004_491_479_485_477_659).abs() < 1e-5,
            "n=24 all-tied oracle mismatch: got {p5}"
        );
    }

    fn find_family<'a>(cells: &'a [StandingComparison], fam: &str) -> &'a StandingComparison {
        cells
            .iter()
            .find(|c| c.family == fam)
            .unwrap_or_else(|| panic!("missing family {fam}"))
    }

    fn build_multi_hypothesis_records() -> Vec<Layer3TrialRecord> {
        let mut records = Vec::new();
        let blocks = 12_u32;

        // 1. "a-null": balanced +/-0.15 swings around 0 (high raw_p, CI wider than ROPE -> Inconclusive).
        for b in 0..blocks {
            let lr: f64 = if b % 2 == 0 { 0.15 } else { -0.15 };
            records.push(make_single_task_block(
                "a-null",
                "foxhound",
                b,
                100.0 * lr.exp(),
            ));
            records.push(make_single_task_block("a-null", "spider", b, 100.0));
        }

        // 2-4. Three borderline families: 11 blocks at +0.50 log-ratio and 1 outlier block at
        // -1.20 log-ratio -> P(Bin(12, 1/12) >= 4) ~= 0.014 -> raw_p ~= 0.02-0.03 (< 0.05) with
        // 95% CI lower bound > ROPE (0.05). Because the 3 cells have close raw_p values, Holm
        // triggers running_max clamping and demotes them (>= 0.05), while BH triggers running_min
        // clamping and keeps them Ahead (< 0.05).
        for family in ["b-border-1", "d-border-2", "e-border-3"] {
            for b in 0..blocks {
                let lr: f64 = if b == 0 { -1.20 } else { 0.50 };
                records.push(make_single_task_block(
                    family,
                    "foxhound",
                    b,
                    100.0 * lr.exp(),
                ));
                records.push(make_single_task_block(family, "spider", b, 100.0));
            }
        }

        // 5. "c-strong": unambiguous +30% across all 12 blocks (raw_p == 0.0 -> Ahead).
        for b in 0..blocks {
            let lr = 1.30_f64.ln();
            records.push(make_single_task_block(
                "c-strong",
                "foxhound",
                b,
                100.0 * lr.exp(),
            ));
            records.push(make_single_task_block("c-strong", "spider", b, 100.0));
        }
        records
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "small hypothesis counts convert cleanly to f64"
    )]
    fn assert_holm_adjusted_p_exact(holm: &[StandingComparison], raw_ps: &[f64], order: &[usize]) {
        let m = holm.len();
        let mut running_max = 0.0_f64;
        let mut holm_clamped = false;
        let mut prev_adj = 0.0_f64;
        for (rank, &idx) in order.iter().enumerate() {
            let unmonotone = (raw_ps[idx] * (m - rank) as f64).min(1.0);
            if unmonotone < running_max - 1e-12 {
                holm_clamped = true;
            }
            let expected = unmonotone.max(running_max);
            running_max = expected;
            let actual = holm[idx].adjusted_p_value.expect("holm adjusted_p");
            assert!(
                (actual - expected).abs() < 1e-12,
                "Holm adjusted_p mismatch at rank {rank} ({}): got {actual}, expected {expected}",
                holm[idx].family
            );
            assert!(
                actual + 1e-12 >= prev_adj,
                "Holm adjusted_p must be non-decreasing"
            );
            prev_adj = actual;
        }
        assert!(
            holm_clamped,
            "expected Holm running_max clamp to activate across close borderline raw_p values: {raw_ps:?}"
        );
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "small hypothesis counts convert cleanly to f64"
    )]
    fn assert_bh_adjusted_p_exact(bh: &[StandingComparison], raw_ps: &[f64], order: &[usize]) {
        let m = bh.len();
        let mut running_min = 1.0_f64;
        let mut bh_clamped = false;
        let mut expected_bh = vec![0.0_f64; m];
        for (rev_i, &idx) in order.iter().rev().enumerate() {
            let rank = m - rev_i;
            let unmonotone = (raw_ps[idx] * m as f64 / rank as f64).min(1.0);
            if unmonotone > running_min + 1e-12 {
                bh_clamped = true;
            }
            let expected = unmonotone.min(running_min);
            running_min = expected;
            expected_bh[idx] = expected;
        }
        assert!(
            bh_clamped,
            "expected BH running_min clamp to activate across close borderline raw_p values: {raw_ps:?}"
        );
        let mut prev_bh = 0.0_f64;
        for &idx in order {
            let actual = bh[idx].adjusted_p_value.expect("bh adjusted_p");
            assert!(
                (actual - expected_bh[idx]).abs() < 1e-12,
                "BH adjusted_p mismatch for {}: got {actual}, expected {}",
                bh[idx].family,
                expected_bh[idx]
            );
            assert!(
                actual + 1e-12 >= prev_bh,
                "BH adjusted_p must be non-decreasing"
            );
            prev_bh = actual;
        }
    }

    #[test]
    fn holm_bonferroni_and_bh_multi_hypothesis_correction_enforce_monotonicity_and_demote_borderline()
     {
        let records = build_multi_hypothesis_records();
        let mut shuffled = records.clone();
        shuffled.reverse();

        let mut holm_cfg = PairedStatsConfig::confirmatory("foxhound");
        holm_cfg.bootstrap_resamples = 1_000;
        let holm = compare_paired_blocks(&shuffled, &holm_cfg);
        assert_eq!(
            holm,
            compare_paired_blocks(&records, &holm_cfg),
            "compare_paired_blocks must be row-order invariant"
        );
        assert_eq!(holm.len(), 5);

        let raw_ps: Vec<f64> = holm
            .iter()
            .map(|c| c.raw_p_value.expect("raw_p_value present"))
            .collect();
        assert!(
            !raw_ps.windows(2).all(|w| w[0] <= w[1]),
            "input families must be unsorted by raw_p to exercise internal sorting: {raw_ps:?}"
        );

        let mut order: Vec<usize> = (0..holm.len()).collect();
        order.sort_by(|&a, &b| raw_ps[a].total_cmp(&raw_ps[b]).then_with(|| a.cmp(&b)));
        assert_holm_adjusted_p_exact(&holm, &raw_ps, &order);

        assert_eq!(
            find_family(&holm, "c-strong").verdict,
            StandingVerdict::Ahead
        );
        assert_eq!(
            find_family(&holm, "a-null").verdict,
            StandingVerdict::Inconclusive
        );
        for fam in ["b-border-1", "d-border-2", "e-border-3"] {
            let cell = find_family(&holm, fam);
            assert!(
                cell.raw_p_value.expect("raw_p") < holm_cfg.alpha,
                "{fam} must have raw_p < alpha before correction, got {:?}",
                cell.raw_p_value
            );
            assert!(
                cell.adjusted_p_value.expect("adj_p") >= holm_cfg.alpha,
                "{fam} must be pushed >= alpha by Holm, got {:?}",
                cell.adjusted_p_value
            );
            assert_eq!(
                cell.verdict,
                StandingVerdict::Inconclusive,
                "Holm must demote borderline family {fam} to Inconclusive"
            );
        }

        let mut bh_cfg = holm_cfg;
        bh_cfg.correction = CorrectionMode::BenjaminiHochbergExploratory;
        let bh = compare_paired_blocks(&shuffled, &bh_cfg);
        assert_eq!(bh.len(), 5);
        assert_bh_adjusted_p_exact(&bh, &raw_ps, &order);

        assert_eq!(find_family(&bh, "c-strong").verdict, StandingVerdict::Ahead);
        assert_eq!(
            find_family(&bh, "a-null").verdict,
            StandingVerdict::Inconclusive
        );
        assert!(
            ["b-border-1", "d-border-2", "e-border-3"]
                .iter()
                .all(|fam| find_family(&bh, fam).verdict == StandingVerdict::Ahead),
            "BH exploratory FDR should keep borderline cells Ahead: {bh:#?}"
        );
    }

    #[derive(Clone, Copy)]
    enum NoiseKind {
        Gaussian,
        LogNormal,
        HeavyTailedOutlier,
    }

    fn sample_log_noise(rng: &mut ChaCha20Rng, kind: NoiseKind) -> f64 {
        match kind {
            NoiseKind::Gaussian => 0.04 * next_standard_normal(rng),
            NoiseKind::LogNormal => {
                // Multiplicative log-normal jitter on both arms.
                let a = (0.06 * next_standard_normal(rng)).exp();
                let b = (0.06 * next_standard_normal(rng)).exp();
                (a / b).ln()
            }
            NoiseKind::HeavyTailedOutlier => {
                // 90% tight Gaussian + 10% heavy outlier shock.
                let u = next_unit_open(rng);
                if u < 0.10 {
                    0.22 * next_standard_normal(rng)
                } else {
                    0.03 * next_standard_normal(rng)
                }
            }
        }
    }

    #[rstest]
    #[case::gaussian(NoiseKind::Gaussian, "gaussian", 0x53B4_C0DE_0001_u64, 0.90)]
    #[case::log_normal(NoiseKind::LogNormal, "log_normal", 0x53B4_C0DE_0002_u64, 0.85)]
    #[case::heavy_tailed(
        NoiseKind::HeavyTailedOutlier,
        "heavy_tailed",
        0x53B4_C0DE_0003_u64,
        0.70
    )]
    fn monte_carlo_type_i_and_power_calibration_across_noise_distributions(
        #[case] kind: NoiseKind,
        #[case] label: &str,
        #[case] seed: u64,
        #[case] min_power: f64,
    ) {
        let replicates = 150_u32;
        let blocks = 12_u32;
        let shift_15pct = 1.15_f64.ln();
        let mut cfg = PairedStatsConfig::confirmatory("foxhound");
        cfg.bootstrap_resamples = 200;

        let mut rng = ChaCha20Rng::seed_from_u64(seed);
        let mut h0_false_positives = 0_u32;
        let mut h0_wilcoxon_fp = 0_u32;
        let mut h1_detections = 0_u32;

        for _ in 0..replicates {
            // H0: identical arms (true log-ratio = 0.0).
            let mut h0_rows = Vec::with_capacity((blocks as usize) * 2);
            for b in 0..blocks {
                let lr = sample_log_noise(&mut rng, kind);
                let rival_tp = 100.0;
                let cand_tp = rival_tp * lr.exp();
                h0_rows.push(make_single_task_block("raw", "foxhound", b, cand_tp));
                h0_rows.push(make_single_task_block("raw", "spider", b, rival_tp));
            }
            let h0_res = compare_paired_blocks(&h0_rows, &cfg);
            assert_eq!(h0_res.len(), 1);
            if matches!(
                h0_res[0].verdict,
                StandingVerdict::Ahead | StandingVerdict::Behind
            ) {
                h0_false_positives += 1;
            }
            if h0_res[0].wilcoxon_p_value.is_some_and(|p| p < 0.05) {
                h0_wilcoxon_fp += 1;
            }

            // H1: candidate has true +15% speedup (ln(1.15) ~= 0.1398 > ROPE 0.05).
            let mut h1_rows = Vec::with_capacity((blocks as usize) * 2);
            for b in 0..blocks {
                let lr = shift_15pct + sample_log_noise(&mut rng, kind);
                let rival_tp = 100.0;
                let cand_tp = rival_tp * lr.exp();
                h1_rows.push(make_single_task_block("raw", "foxhound", b, cand_tp));
                h1_rows.push(make_single_task_block("raw", "spider", b, rival_tp));
            }
            let h1_res = compare_paired_blocks(&h1_rows, &cfg);
            assert_eq!(h1_res.len(), 1);
            if h1_res[0].verdict == StandingVerdict::Ahead {
                h1_detections += 1;
            }
        }

        let false_positive_rate = f64::from(h0_false_positives) / f64::from(replicates);
        let wilcoxon_fp_rate = f64::from(h0_wilcoxon_fp) / f64::from(replicates);
        let power = f64::from(h1_detections) / f64::from(replicates);

        assert!(
            false_positive_rate <= 0.05,
            "{label}: Standing false-positive rate under H0 exceeded 0.05: {false_positive_rate:.3} ({h0_false_positives}/{replicates})"
        );
        assert!(
            wilcoxon_fp_rate <= 0.08,
            "{label}: Wilcoxon false-positive rate under H0 drifted above 0.08: {wilcoxon_fp_rate:.3} ({h0_wilcoxon_fp}/{replicates})"
        );
        assert!(
            power >= min_power,
            "{label}: Power for +15% shift fell below {min_power:.2}: {power:.3} ({h1_detections}/{replicates})"
        );
    }

    proptest! {
        #![proptest_config(goodfetch_test_support::proptest_config())]

        #[test]
        fn statistical_invariants_antisymmetry_scale_invariance_and_bounds(
            pairs in prop_oneof![
                prop::collection::vec((1.0_f64..10_000.0_f64, 1.0_f64..10_000.0_f64), 5..=14),
                prop::collection::vec((1.0_f64..10_000.0_f64, 1.0_f64..10_000.0_f64), 21..=28),
            ],
            scale in 0.01_f64..1_000.0_f64,
        ) {
            let diffs_ab: Vec<f64> = pairs.iter().map(|&(a, b)| (a / b).ln()).collect();
            let diffs_rev: Vec<f64> = pairs.iter().map(|&(a, b)| (b / a).ln()).collect();
            let diffs_scaled: Vec<f64> = pairs
                .iter()
                .map(|&(a, b)| ((scale * a) / (scale * b)).ln())
                .collect();

            // 1. Hodges-Lehmann antisymmetry, scale invariance, and range bounds.
            let hl_ab = paired_hodges_lehmann(&diffs_ab).expect("non-empty hl_ab");
            let hl_rev = paired_hodges_lehmann(&diffs_rev).expect("non-empty hl_rev");
            let hl_scaled = paired_hodges_lehmann(&diffs_scaled).expect("non-empty hl_scaled");
            prop_assert!((hl_ab + hl_rev).abs() < 1e-12, "HL antisymmetry violated: {hl_ab} vs {hl_rev}");
            prop_assert!((hl_ab - hl_scaled).abs() < 1e-11, "HL scale invariance violated: {hl_ab} vs {hl_scaled}");
            let min_d = diffs_ab.iter().copied().fold(f64::INFINITY, f64::min);
            let max_d = diffs_ab.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            prop_assert!(hl_ab >= min_d - 1e-12 && hl_ab <= max_d + 1e-12);

            // 2. Wilcoxon signed-rank symmetry, scale invariance, and p in [0, 1].
            let p_ab = exact_wilcoxon_signed_rank_p(&diffs_ab).expect("p_ab");
            let p_rev = exact_wilcoxon_signed_rank_p(&diffs_rev).expect("p_rev");
            let p_scaled = exact_wilcoxon_signed_rank_p(&diffs_scaled).expect("p_scaled");
            prop_assert!(p_ab.is_finite() && (0.0..=1.0).contains(&p_ab));
            prop_assert!((p_ab - p_rev).abs() < 1e-12, "Wilcoxon symmetry violated: {p_ab} vs {p_rev}");
            prop_assert!((p_ab - p_scaled).abs() < 1e-11, "Wilcoxon scale invariance violated: {p_ab} vs {p_scaled}");

            // 3. End-to-end public `compare_paired_blocks` CI ordering, p-value bounds, and
            // consistency with public Hodges-Lehmann and Wilcoxon estimators.
            let mut records = Vec::with_capacity(pairs.len() * 2);
            for (idx, &(a, b)) in pairs.iter().enumerate() {
                let block = u32::try_from(idx).expect("fits u32");
                records.push(make_single_task_block("raw", "foxhound", block, a));
                records.push(make_single_task_block("raw", "spider", block, b));
            }
            let mut cfg = PairedStatsConfig::confirmatory("foxhound");
            cfg.bootstrap_resamples = 200;
            let comps = compare_paired_blocks(&records, &cfg);
            prop_assert_eq!(comps.len(), 1);
            let comp = &comps[0];

            let raw_p = comp.raw_p_value.expect("raw_p_value present");
            let adj_p = comp.adjusted_p_value.expect("adjusted_p_value present");
            prop_assert!(raw_p.is_finite() && (0.0..=1.0).contains(&raw_p));
            prop_assert!(adj_p.is_finite() && (0.0..=1.0).contains(&adj_p));
            prop_assert!(
                (comp.hodges_lehmann_log_ratio.expect("hl") - hl_ab).abs() < 1e-11,
                "compare_paired_blocks HL mismatch"
            );
            prop_assert!(
                (comp.wilcoxon_p_value.expect("wilcoxon") - p_ab).abs() < 1e-11,
                "compare_paired_blocks Wilcoxon mismatch"
            );
            let ci95_low = comp.ci95_log_low.expect("ci95_low");
            let ci95_high = comp.ci95_log_high.expect("ci95_high");
            let tost90_low = comp.tost90_log_low.expect("tost90_low");
            let tost90_high = comp.tost90_log_high.expect("tost90_high");
            prop_assert!(ci95_low <= tost90_low + 1e-12);
            prop_assert!(tost90_low <= tost90_high + 1e-12);
            prop_assert!(tost90_high <= ci95_high + 1e-12);
        }
    }
}
