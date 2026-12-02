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
    let mut total_ram = 0.0_f64;
    let mut peak_mem = 0_u64;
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
        total_cpu += rec.usage.cpu.total_seconds().max(0.0);
        total_ram += rec.usage.ram_gb_seconds.max(0.0);
        peak_mem = peak_mem.max(rec.usage.peak_memory_bytes);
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
            total_cpu,
            total_ram,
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
        rec.usage.cpu.total_seconds().max(0.0),
        rec.usage.ram_gb_seconds.max(0.0),
        rec.usage.peak_memory_bytes,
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
    cpu_seconds: f64,
    ram_gb_seconds: f64,
    peak_memory_bytes: u64,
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
            if verified > 0 {
                let cost =
                    ((cpu_seconds * cpu_r + ram_gb_seconds * ram_r) / verified as f64) * 1000.0;
                (cost > 0.0).then_some(cost)
            } else {
                None
            }
        }
        PrimaryMetric::PeakMemoryBytes => {
            (peak_memory_bytes > 0).then_some(peak_memory_bytes as f64)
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
    let var = (n * (n + 1) * (2 * n + 1)) as f64 / 24.0;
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
