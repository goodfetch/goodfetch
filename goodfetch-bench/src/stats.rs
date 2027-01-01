//! Paired-block and unpaired nonparametric statistical inference for Goodfetch
//! benchmarks (spec #4144, ticket #4173; amended by spec #4659 / ticket #4444
//! and spec #4661 / ticket #4693).
//!
//! Size: one concern — the paired-block statistical inference engine (exact
//! sign-flip permutation, Hodges-Lehmann point estimates and test-inversion
//! intervals, confirmatory block-count floors, manifest-joined cell pairing,
//! ordinal-only Lachin worst-rank, Wilson completion-rate intervals, and
//! single-family Holm-Bonferroni correction) kept cohesive in one module,
//! re-exporting dedicated submodules for studentized permutation
//! Brunner-Munzel (`brunner_munzel`) and Harrell-Davis Shift Function deciles
//! (`shift_function`).
//!
//! Computes intra-block log-ratios with exact paired-block sign-flip
//! permutation (`2^n` exhaustive enumeration for `n <= 20`, Phipson-Smyth
//! `(1 + b) / (1 + R)` Monte Carlo for `n > 20`), Hodges-Lehmann point
//! estimates, exact sign-flip test-inversion intervals (marginal `90%` TOST
//! and `95%` superiority, campaign-adjusted bounds for practical decisions),
//! confirmatory paired-block floors `ceil(log2(2m / alpha))`
//! (allowing `dev-isolated` runs with `n >= 5` tagged exploratory and
//! non-publishable, clamped to `Inconclusive` below the confirmatory floor),
//! explicit manifest-joined pairing on
//! `(experiment, host_hard_hash, lifecycle, workload_digest, compile_axis,
//! guarantee_axis, concurrency, block, task_id)`, ordinal-only Lachin
//! worst-rank failure handling alongside completed-pair effect ratios and
//! Wilson 95% completion-rate intervals, and single-family Holm-Bonferroni
//! correction across a campaign's full pre-registered claims manifest.

mod beta;
pub mod brunner_munzel;
pub mod shift_function;

pub use brunner_munzel::{
    BrunnerMunzelConfig, BrunnerMunzelError, BrunnerMunzelResult, BrunnerMunzelStatistic,
    DEFAULT_BM_EXACT_COMBINATION_LIMIT, DEFAULT_BM_PERMUTATION_RESAMPLES, DEFAULT_BM_SEED,
    PermutationMode, brunner_munzel_permutation,
};
pub use shift_function::{
    DEFAULT_SHIFT_BOOTSTRAP_RESAMPLES, DEFAULT_SHIFT_DECILES, DEFAULT_SHIFT_SEED,
    ShiftDecileComparison, ShiftFunctionConfig, ShiftFunctionError, ShiftFunctionResult,
    harrell_davis_quantile, shift_function, shift_function_deciles,
};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use crate::calibration::{LiteralMarginBounds, MarginConvention, RopeMarginClass};
use crate::calibration::{
    confirmatory_block_floor as calibration_confirmatory_block_floor, load_builtin_calibration,
    per_comparison_alpha,
};
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::trial_schema::{InvalidationState, Layer3TrialRecord, PlannedBlockJoinKey, TrialArm};
use crate::types::ExecutionClass;
pub use crate::views::{COMPLETION_FEASIBILITY_FLOOR, FeasibilityStatus};
use crate::views::{ComputeRateCard, TrialResourceAccumulator, geometric_mean, observed_delivery};

/// Minimum number of paired blocks `B` permitted for exploratory `dev-isolated` runs.
pub const MIN_EXPLORATORY_BLOCKS: usize = 5;

/// Default confirmatory paired block count (`ceil(log2(2 * 100 / 0.05)) = 12`).
pub const DEFAULT_CONFIRMATORY_BLOCKS: usize = 12;

/// Exhaustive `2^n` sign-flip enumeration threshold (`n <= 20`).
pub const EXACT_SIGN_FLIP_MAX_BLOCKS: usize = 20;

/// Minimum Phipson-Smyth Monte Carlo sign-flip resamples for `n > 20`.
pub const MIN_MONTE_CARLO_RESAMPLES: usize = 9_999;

/// Bound the sample to the largest exhaustive sign space (8 MiB of means).
/// Never truncate a campaign's required sample to this limit.
const MAX_MONTE_CARLO_RESAMPLES: usize = 1 << EXACT_SIGN_FLIP_MAX_BLOCKS;

/// Maximum block failure fraction (`20%`) for either arm before marking `Unreliable`.
pub const MAX_FAILURE_RATE_RELIABLE: f64 = 0.20;

/// Two-sided 95% standard normal quantile (`z_{0.975}`) for Wilson score intervals.
const WILSON_Z95: f64 = 1.959_963_984_540_054;

/// Computes the confirmatory paired-block floor `ceil(log2(2m / alpha))`.
///
/// At `alpha = 0.05` the resolution floor is `6` for one claim and `12` for
/// 100 claims. A strict calibration plan also requires at least 12 blocks.
#[must_use]
pub fn confirmatory_block_floor(hypotheses: usize, alpha: f64) -> usize {
    calibration_confirmatory_block_floor(hypotheses, alpha)
}

/// Computes the minimum Phipson-Smyth Monte Carlo sign-flip resample count
/// `R >= max(9_999, ceil(2m / alpha))` so both tails of the campaign-adjusted
/// superiority interval resolve at least one order statistic.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "required counts saturate and are checked before sampling"
)]
pub fn monte_carlo_resamples_for(hypotheses: usize, alpha: f64) -> usize {
    let min_for_fwer = (2.0 / per_comparison_alpha(hypotheses, alpha)).ceil() as usize;
    MIN_MONTE_CARLO_RESAMPLES.max(min_for_fwer)
}

fn feasible_resamples(hypotheses: usize, alpha: f64) -> Option<usize> {
    let required = monte_carlo_resamples_for(hypotheses, alpha);
    (required <= MAX_MONTE_CARLO_RESAMPLES).then_some(required)
}

/// Apply identical resolution limits before calibration and on ledger replay.
pub(crate) fn check_inference_resolution(
    blocks: usize,
    hypotheses: usize,
    alpha: f64,
) -> Result<(), String> {
    if !(0.0 < alpha && alpha < 1.0) {
        return Err("campaign alpha must be between zero and one".to_owned());
    }
    if blocks > EXACT_SIGN_FLIP_MAX_BLOCKS && feasible_resamples(hypotheses, alpha).is_none() {
        return Err(format!(
            "Monte Carlo resolution requires more than {MAX_MONTE_CARLO_RESAMPLES} draws for m={hypotheses}, alpha={alpha:.4e}"
        ));
    }
    Ok(())
}

/// Wilson 95% score confidence interval for an unconditional completion rate.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WilsonInterval {
    /// Lower bound in `[0.0, 1.0]`.
    pub low: f64,
    /// Upper bound in `[0.0, 1.0]`.
    pub high: f64,
}

/// Computes the exact Wilson 95% score confidence interval for `successes / total`.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "block counts fit exactly in f64"
)]
pub fn wilson_ci95(successes: usize, total: usize) -> Option<WilsonInterval> {
    if total == 0 {
        return None;
    }
    let k = successes.min(total) as f64;
    let n = total as f64;
    let p = k / n;
    let z2 = WILSON_Z95 * WILSON_Z95;
    let denom = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denom;
    let half = (WILSON_Z95 * ((p * (1.0 - p)) / n + z2 / (4.0 * n * n)).sqrt()) / denom;
    Some(WilsonInterval {
        low: (center - half).clamp(0.0, 1.0),
        high: (center + half).clamp(0.0, 1.0),
    })
}

/// One pre-registered comparative claim in a campaign's single Holm-Bonferroni family.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PreRegisteredClaim {
    /// Optional explicit stable claim identifier; derived canonically when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Candidate arm identifier (`foxhound`, `collie`, etc.).
    pub candidate_arm: String,
    /// Rival arm identifier (`spider`, `crawlee-js`, `foxhound@previous`, etc.).
    pub rival_arm: String,
    /// ADR 0025 family / scenario name.
    pub family: String,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Active worker concurrency.
    pub concurrency: u32,
    /// Single declared primary metric for this claim.
    pub primary_metric: PrimaryMetric,
    /// Optional declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Optional declared workload digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_digest: Option<String>,
    /// Optional declared symmetric adapter lifecycle (`cold` or `warm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<LifecycleKind>,
    /// Optional declared `HostIdentityHard` SHA-256 fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_hard_hash: Option<String>,
    /// Optional declared settings/controls profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Optional declared candidate allocation strategy (`mimalloc`, `system`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_allocator: Option<String>,
    /// Optional declared rival allocation strategy (`system`, `jemalloc`, `mimalloc`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_allocator: Option<String>,
    /// Optional declared candidate build identifier (commit SHA or release version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_build: Option<String>,
    /// Optional declared rival build identifier (commit SHA or pinned release version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_build: Option<String>,
}

impl PreRegisteredClaim {
    /// Returns the explicit `id` if non-empty, or derives a deterministic
    /// canonical claim identifier spanning all full key dimensions.
    #[must_use]
    pub fn resolved_id(&self) -> String {
        if let Some(id) = self.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return id.to_owned();
        }
        let mut out = format!(
            "{}-vs-{}-{}-{}-{}",
            self.candidate_arm,
            self.rival_arm,
            self.family,
            self.compile_axis.label(),
            self.guarantee_axis.label(),
        );
        if let Some(size) = self.workload_size {
            let _ = write!(out, "-sz{size}");
        }
        if let Some(wd) = self
            .workload_digest
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = write!(out, "-wd-{wd}");
        }
        if let Some(lc) = self.lifecycle {
            let _ = write!(out, "-{}", lc.label());
        }
        if let Some(host) = self
            .host_hard_hash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = write!(out, "-host-{host}");
        }
        if let Some(sp) = &self.settings_profile {
            let _ = write!(out, "-{sp}");
        }
        if let Some(calloc) = &self.candidate_allocator {
            let _ = write!(out, "-calloc-{calloc}");
        }
        if let Some(alloc) = &self.rival_allocator {
            let _ = write!(out, "-alloc-{alloc}");
        }
        if let Some(cbuild) = &self.candidate_build {
            let _ = write!(out, "-cbuild-{cbuild}");
        }
        if let Some(rbuild) = &self.rival_build {
            let _ = write!(out, "-rbuild-{rbuild}");
        }
        let _ = write!(
            out,
            "-c{}-{}",
            self.concurrency,
            self.primary_metric.label()
        );
        out
    }

    /// Returns `true` when `standing` matches every identity attribute of this claim.
    #[must_use]
    pub fn matches_standing(&self, standing: &StandingComparison) -> bool {
        standing.candidate_arm == self.candidate_arm
            && standing.rival_arm == self.rival_arm
            && standing.family == self.family
            && standing.compile_axis == self.compile_axis
            && standing.guarantee_axis == self.guarantee_axis
            && standing.concurrency == self.concurrency
            && standing.primary_metric == self.primary_metric
            && self
                .workload_size
                .is_none_or(|sz| standing.workload_size == Some(sz))
            && self
                .workload_digest
                .as_deref()
                .is_none_or(|d| standing.workload_digest == d)
            && self.lifecycle.is_none_or(|lc| standing.lifecycle == lc)
            && self
                .host_hard_hash
                .as_deref()
                .is_none_or(|h| standing.host_hard_hash == h)
            && self
                .settings_profile
                .as_deref()
                .is_none_or(|sp| standing.settings_profile.as_deref() == Some(sp))
            && self
                .candidate_allocator
                .as_deref()
                .is_none_or(|a| standing.candidate_allocator.as_deref() == Some(a))
            && self
                .rival_allocator
                .as_deref()
                .is_none_or(|a| standing.rival_allocator.as_deref() == Some(a))
            && self
                .candidate_build
                .as_deref()
                .is_none_or(|b| standing.candidate_build.as_deref() == Some(b))
            && self
                .rival_build
                .as_deref()
                .is_none_or(|b| standing.rival_build.as_deref() == Some(b))
    }
}

/// Pre-registered claims manifest defining one unified Holm-Bonferroni family
/// per published campaign (`#4444`, `#4787`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimsManifest {
    /// Pre-registered comparative claims evaluated in a single FWER pass.
    pub claims: Vec<PreRegisteredClaim>,
    /// Optional explicit planned-block join keys that all paired trials must match.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_blocks: Vec<PlannedBlockJoinKey>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SpiderClaimScope<'a> {
    candidate_arm: &'a str,
    family: &'a str,
    guarantee_axis: GuaranteeAxis,
    workload_size: Option<u64>,
    workload_digest: Option<&'a str>,
    lifecycle: Option<LifecycleKind>,
    host_hard_hash: Option<&'a str>,
    settings_profile: Option<&'a str>,
    concurrency: u32,
    primary_metric: PrimaryMetric,
}

impl<'a> SpiderClaimScope<'a> {
    fn from_claim(claim: &'a PreRegisteredClaim) -> Self {
        Self {
            candidate_arm: claim.candidate_arm.as_str(),
            family: claim.family.as_str(),
            guarantee_axis: claim.guarantee_axis,
            workload_size: claim.workload_size,
            workload_digest: claim.workload_digest.as_deref(),
            lifecycle: claim.lifecycle,
            host_hard_hash: claim.host_hard_hash.as_deref(),
            settings_profile: claim.settings_profile.as_deref(),
            concurrency: claim.concurrency,
            primary_metric: claim.primary_metric,
        }
    }
}

/// Validates that every pre-registered `Peak` Spider HTTP claim specifies
/// Spider's workload-preselected documented primary allocator (`jemalloc` for
/// pure crawls; `mimalloc` for parsing/extraction crawls; `#4790`).
///
/// When a manifest explicitly declares all three sibling allocators (`system`,
/// `jemalloc`, `mimalloc`) within the exact same scope (same candidate arm,
/// family, guarantee axis, workload size/digest, lifecycle, host, settings
/// profile, concurrency, and primary metric) AND includes the workload's
/// preselected primary allocator under `CompileAxis::Peak`, sibling disclosure
/// rows are allowed alongside the preselected primary.
#[must_use]
pub fn audit_spider_http_claims_primary(
    manifest: &ClaimsManifest,
) -> Vec<crate::types::ProvenanceViolation> {
    let mut violations = Vec::new();
    let mut allocs_by_scope: BTreeMap<SpiderClaimScope<'_>, BTreeSet<String>> = BTreeMap::new();
    let mut peak_allocs_by_scope: BTreeMap<SpiderClaimScope<'_>, BTreeSet<String>> =
        BTreeMap::new();
    for claim in &manifest.claims {
        if claim.rival_arm.eq_ignore_ascii_case("spider")
            && crate::views::is_spider_http_workload(&claim.family)
            && let Some(alloc) = claim
                .rival_allocator
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let scope = SpiderClaimScope::from_claim(claim);
            let norm = alloc.to_ascii_lowercase();
            allocs_by_scope
                .entry(scope)
                .or_default()
                .insert(norm.clone());
            if claim.compile_axis == CompileAxis::Peak {
                peak_allocs_by_scope.entry(scope).or_default().insert(norm);
            }
        }
    }

    for claim in &manifest.claims {
        if !claim.rival_arm.eq_ignore_ascii_case("spider")
            || claim.compile_axis != CompileAxis::Peak
            || !crate::views::is_spider_http_workload(&claim.family)
        {
            continue;
        }
        let expected_primary = crate::views::spider_documented_primary_allocator(&claim.family);
        let Some(alloc) = claim
            .rival_allocator
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            violations.push(crate::types::ProvenanceViolation {
                kind: crate::types::ProvenanceViolationKind::WrongSpiderPrimaryAllocator,
                arm: claim.rival_arm.clone(),
                family: claim.family.clone(),
                message: format!(
                    "Spider HTTP Peak claim `{}` on `{}` omitted `rival_allocator` instead of selecting workload-preselected documented primary `{expected_primary}`",
                    claim.resolved_id(),
                    claim.family
                ),
            });
            continue;
        };
        let scope = SpiderClaimScope::from_claim(claim);
        let all_three_disclosed = allocs_by_scope.get(&scope).is_some_and(|set| {
            crate::views::SPIDER_REQUIRED_HTTP_ALLOCATORS
                .iter()
                .all(|req| set.contains(*req))
        });
        let peak_has_primary = peak_allocs_by_scope
            .get(&scope)
            .is_some_and(|set| set.contains(expected_primary));
        let primary_ok = alloc.eq_ignore_ascii_case(expected_primary)
            || (all_three_disclosed && peak_has_primary);
        if !primary_ok {
            violations.push(crate::types::ProvenanceViolation {
                kind: crate::types::ProvenanceViolationKind::WrongSpiderPrimaryAllocator,
                arm: claim.rival_arm.clone(),
                family: claim.family.clone(),
                message: format!(
                    "Spider HTTP claim `{}` on `{}` selected `rival_allocator = {alloc}` instead of workload-preselected documented primary `{expected_primary}`",
                    claim.resolved_id(),
                    claim.family
                ),
            });
        }
    }
    violations
}

/// Fail-closed pairing and manifest validation errors (`#4444`, `#4787`).
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum PairingError {
    /// Arms or blocks failed to match on the explicit planned-block join key.
    #[error("mismatched planned-block join key: {detail}")]
    MismatchedJoinKey {
        /// Specific key mismatch diagnostic.
        detail: String,
    },
    /// One or more planned paired blocks declared in the manifest are missing from raw trials.
    #[error("missing planned paired block(s): {detail}")]
    MissingPlannedPair {
        /// Specific missing planned-pair diagnostic.
        detail: String,
    },
    /// Raw trials contain active evidence not declared in the pre-registered claims manifest.
    #[error("undeclared trial evidence outside claims manifest: {detail}")]
    UndeclaredEvidence {
        /// Specific undeclared-evidence diagnostic.
        detail: String,
    },
    /// Pre-registered claims manifest was empty or invalid.
    #[error("invalid claims manifest: {detail}")]
    InvalidManifest {
        /// Specific manifest validation diagnostic.
        detail: String,
    },
}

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
    /// Lower-is-better simultaneous process-tree and client peak `sum(PSS)`.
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
    /// The TOST interval lies entirely within the literal relative margins.
    Equivalent,
    /// Insufficient blocks (`B < 5`), CI crosses ROPE, or not significant after FWER.
    Inconclusive,
    /// Either arm failed more than 20% of blocks, stopping inference.
    Unreliable,
    /// Host, network, or oracle invalidation propagated from raw trials.
    Invalidated,
}

/// Configuration for [`compare_paired_blocks`], [`compare_campaign_arms`], and
/// [`compare_campaign_claims`].
#[derive(Clone, Debug)]
pub struct PairedStatsConfig {
    /// Candidate arm name (for example `"foxhound"` or `"collie"`).
    pub candidate_arm: String,
    /// One declared primary metric per family (default: `ThroughputVerifiedPerSec`).
    pub primary_metrics: BTreeMap<String, PrimaryMetric>,
    /// Literal margin relative to the reference value (default `0.05`, or ±5%).
    pub rope_delta: f64,
    /// Significance level for the campaign's zero-effect and practical tests.
    pub alpha: f64,
    /// Multiple-testing correction mode (default: `HolmBonferroni`).
    pub correction: CorrectionMode,
    /// Execution class (`StrictExclusive` confirmatory vs `DevIsolated` exploratory).
    pub execution_class: ExecutionClass,
    /// Optional pre-registered hypothesis count `m` for confirmatory block floor
    /// and Monte Carlo resample sizing.
    pub expected_hypotheses: Option<usize>,
    /// Versioned compute rate card for cost-based primary metrics.
    pub rate_card: ComputeRateCard,
}

impl PairedStatsConfig {
    /// Default confirmatory (`strict-exclusive`) configuration targeting `candidate_arm`,
    /// seeded from [`load_builtin_calibration`] (`goodfetch-bench/calibration.toml`).
    #[must_use]
    pub fn confirmatory(candidate_arm: impl Into<String>) -> Self {
        let cal = load_builtin_calibration();
        Self {
            candidate_arm: candidate_arm.into(),
            primary_metrics: BTreeMap::new(),
            rope_delta: cal.rope_delta,
            alpha: cal.alpha,
            correction: CorrectionMode::HolmBonferroni,
            execution_class: ExecutionClass::StrictExclusive,
            expected_hypotheses: None,
            rate_card: ComputeRateCard::default_public(),
        }
    }

    /// Exploratory (`dev-isolated`, non-publishable) configuration allowing `n >= 5`
    /// while clamping any comparison below the confirmatory floor to `Inconclusive`.
    #[must_use]
    pub fn exploratory_dev_isolated(candidate_arm: impl Into<String>) -> Self {
        Self::confirmatory(candidate_arm).with_execution_class(ExecutionClass::DevIsolated)
    }

    /// Sets the execution class (`StrictExclusive` vs `DevIsolated`).
    #[must_use]
    pub const fn with_execution_class(mut self, execution_class: ExecutionClass) -> Self {
        self.execution_class = execution_class;
        self
    }

    /// Sets an explicit pre-registered hypothesis count `m` for FWER and floor sizing.
    #[must_use]
    pub const fn with_expected_hypotheses(mut self, hypotheses: usize) -> Self {
        self.expected_hypotheses = Some(hypotheses);
        self
    }

    /// Overrides the relative practical equivalence margin `m` (e.g. `0.05`, `0.02`, `0.01`).
    #[must_use]
    pub const fn with_rope_delta(mut self, rope_delta: f64) -> Self {
        self.rope_delta = rope_delta;
        self
    }

    /// Sets the relative practical equivalence margin from a fixed ADR 0025 [`RopeMarginClass`].
    #[must_use]
    pub const fn with_margin_class(mut self, margin_class: RopeMarginClass) -> Self {
        self.rope_delta = margin_class.rope_delta();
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
        reason = "paired cell evaluation keeps manifest-joined pairing, fail-closed checks, and exact sign-flip inference cohesive"
    )]
    #[expect(
        clippy::cast_precision_loss,
        reason = "block counts fit well within f64 exact integer range"
    )]
    fn evaluate_pair(
        &self,
        scope: &CellScopeKey,
        candidate_arm: &str,
        rival_arm: &str,
        metric: PrimaryMetric,
        cand_blocks: &BTreeMap<u32, Vec<&Layer3TrialRecord>>,
        rival_blocks: &BTreeMap<u32, Vec<&Layer3TrialRecord>>,
        family_hypotheses: usize,
    ) -> StandingComparison {
        let paired_block_ids: Vec<u32> = cand_blocks
            .keys()
            .chain(rival_blocks.keys())
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let blocks_total = paired_block_ids.len();
        let floor = confirmatory_block_floor(family_hypotheses, self.alpha);
        let is_exploratory = self.execution_class == ExecutionClass::DevIsolated
            || self.correction == CorrectionMode::BenjaminiHochbergExploratory;

        let mut invalidation = InvalidationState::Valid;
        let mut cand_ok = 0usize;
        let mut rival_ok = 0usize;
        let mut cand_abs_vals = Vec::new();
        let mut rival_abs_vals = Vec::new();
        let mut block_pairs: Vec<(BlockArmMetric, BlockArmMetric)> =
            Vec::with_capacity(blocks_total);

        let mut any_metric_unavailable = false;
        for block_id in &paired_block_ids {
            let c_recs = cand_blocks.get(block_id).map_or(&[][..], Vec::as_slice);
            let r_recs = rival_blocks.get(block_id).map_or(&[][..], Vec::as_slice);
            if let Err(detail) = verify_block_task_pairing(*block_id, c_recs, r_recs) {
                invalidation =
                    invalidation.combine(&InvalidationState::InvalidatedOracle { reason: detail });
                // Preserve both unconditional completion counts even when a peer is absent.
                cand_ok += usize::from(
                    !c_recs.is_empty() && c_recs.iter().all(|r| r.is_verified_delivery()),
                );
                rival_ok += usize::from(
                    !r_recs.is_empty() && r_recs.iter().all(|r| r.is_verified_delivery()),
                );
                continue;
            }
            let c_metric = summarize_block_arm(c_recs, metric, &self.rate_card);
            let r_metric = summarize_block_arm(r_recs, metric, &self.rate_card);
            invalidation = invalidation
                .combine(&c_metric.invalidation)
                .combine(&r_metric.invalidation);
            if c_metric.metric_unavailable || r_metric.metric_unavailable {
                any_metric_unavailable = true;
            }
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

        // The planned union and observed counts survive invalidation. An
        // invalid pair has no denominator for either completion estimate.
        let total = (invalidation.is_valid() && blocks_total > 0).then_some(blocks_total);
        let rate = |ok: usize| total.map(|n| ok as f64 / n as f64);
        let interval = |ok| total.and_then(|n| wilson_ci95(ok, n));
        let feasibility = |ok| {
            total.map_or(FeasibilityStatus::Unavailable, |n| {
                FeasibilityStatus::from_counts(ok, n)
            })
        };
        let candidate_absolute = (!any_metric_unavailable)
            .then(|| mean_opt(&cand_abs_vals))
            .flatten();
        let rival_absolute = (!any_metric_unavailable)
            .then(|| mean_opt(&rival_abs_vals))
            .flatten();

        let first_cand = cand_blocks.values().find_map(|v| v.first().copied());
        let first_rival = rival_blocks.values().find_map(|v| v.first().copied());

        let bounds =
            LiteralMarginBounds::from_relative_margin(self.rope_delta, metric.higher_is_better());

        let mut base = StandingComparison {
            claim_id: None,
            campaign: scope.experiment.clone(),
            family: scope.family.clone(),
            host_hard_hash: scope.host_hard_hash.clone(),
            lifecycle: scope.lifecycle,
            workload_digest: scope.workload_digest.clone(),
            workload_size: scope.workload_size,
            compile_axis: scope.compile_axis,
            guarantee_axis: scope.guarantee_axis,
            settings_profile: scope.settings_profile.clone(),
            concurrency: scope.concurrency,
            candidate_arm: candidate_arm.to_owned(),
            rival_arm: rival_arm.to_owned(),
            candidate_allocator: first_cand.and_then(|r| r.key.allocator.clone()),
            rival_allocator: first_rival.and_then(|r| r.key.allocator.clone()),
            candidate_build: first_cand.map(record_build_label),
            rival_build: first_rival.map(record_build_label),
            primary_metric: metric,
            blocks_total,
            confirmatory_block_floor: floor,
            exploratory: is_exploratory,
            publishable: !is_exploratory
                && self.execution_class == ExecutionClass::StrictExclusive
                && invalidation.is_valid()
                && !any_metric_unavailable
                && blocks_total >= floor,
            candidate_blocks_ok: cand_ok,
            rival_blocks_ok: rival_ok,
            candidate_completion_rate: rate(cand_ok),
            rival_completion_rate: rate(rival_ok),
            candidate_completion_ci95: interval(cand_ok),
            rival_completion_ci95: interval(rival_ok),
            candidate_feasibility: feasibility(cand_ok),
            rival_feasibility: feasibility(rival_ok),
            effect_ratio_geomean: None,
            effect_ratio_hodges_lehmann: None,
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
            margin_convention: MarginConvention::current(),
            rope_log_low: Some(bounds.favorable_log_low),
            rope_log_high: Some(bounds.favorable_log_high),
            verdict: StandingVerdict::Inconclusive,
            reason: String::new(),
            invalidation: invalidation.clone(),
        };

        if !invalidation.is_valid() {
            base.verdict = StandingVerdict::Invalidated;
            base.publishable = false;
            base.candidate_absolute = None;
            base.rival_absolute = None;
            base.reason = format!(
                "propagated {}: {}",
                invalidation.label(),
                invalidation.reason().unwrap_or("unspecified")
            );
            return base;
        }

        if blocks_total < MIN_EXPLORATORY_BLOCKS {
            base.verdict = StandingVerdict::Inconclusive;
            base.publishable = false;
            base.reason = format!(
                "insufficient_blocks: observed B={blocks_total} < {MIN_EXPLORATORY_BLOCKS} minimum paired blocks"
            );
            return base;
        }

        let failure_rate = |ok| (blocks_total - ok) as f64 / blocks_total as f64;
        if failure_rate(cand_ok) > MAX_FAILURE_RATE_RELIABLE
            || failure_rate(rival_ok) > MAX_FAILURE_RATE_RELIABLE
        {
            base.verdict = StandingVerdict::Unreliable;
            base.reason = format!(
                "failure rates: {candidate_arm} {:.1}% ({cand_ok}/{blocks_total} blocks ok), {rival_arm} {:.1}% ({rival_ok}/{blocks_total} blocks ok). Reliability threshold {:.0}%",
                failure_rate(cand_ok) * 100.0,
                failure_rate(rival_ok) * 100.0,
                MAX_FAILURE_RATE_RELIABLE * 100.0
            );
            return base;
        }

        if any_metric_unavailable {
            base.verdict = StandingVerdict::Inconclusive;
            base.publishable = false;
            base.reason = format!(
                "unavailable_rank: required input, sample, or rate-card price missing for `{}`",
                metric.label()
            );
            return base;
        }

        // The ordinal test can include more blocks than the completed-pair
        // intervals, so reserve resolution for the whole experiment.
        if let Err(reason) = check_inference_resolution(blocks_total, family_hypotheses, self.alpha)
        {
            base.publishable = false;
            base.reason = reason;
            return base;
        }

        // Completed-pair log-ratios ONLY — never inject synthetic failure penalties
        // into exponentiated effect ratios or Hodges-Lehmann location estimates.
        let completed_log_ratios: Vec<f64> = block_pairs
            .iter()
            .filter_map(|(c, r)| match (c.block_value, r.block_value) {
                (Some(cv), Some(rv)) => Some(favorable_log_ratio(cv, rv, metric)),
                _ => None,
            })
            .collect();
        let completed_ratios: Vec<f64> = completed_log_ratios.iter().map(|d| d.exp()).collect();
        base.effect_ratio_geomean = geometric_mean(&completed_ratios);
        base.hodges_lehmann_log_ratio = paired_hodges_lehmann(&completed_log_ratios);
        base.effect_ratio_hodges_lehmann = base.hodges_lehmann_log_ratio.map(f64::exp);

        let seed = derive_cell_seed(scope, candidate_arm, rival_arm);
        let any_failed = block_pairs.iter().any(|(c, r)| c.failed || r.failed);

        let decision_alpha = match self.correction {
            CorrectionMode::HolmBonferroni => per_comparison_alpha(family_hypotheses, self.alpha),
            CorrectionMode::BenjaminiHochbergExploratory => self.alpha,
        };
        let intervals =
            SignFlipInversion::new(&completed_log_ratios, family_hypotheses, self.alpha, seed)
                .record_intervals(&mut base, decision_alpha);

        if any_failed {
            // Lachin (1999) worst-rank strictly for ordinal ranking — never alters
            // completed-pair effect ratios or intervals.
            let ordinal_scores = lachin_worst_rank_signed_scores(&block_pairs, metric);
            let worst_rank_p =
                exact_sign_flip_p(&ordinal_scores, family_hypotheses, self.alpha, seed);
            base.wilcoxon_p_value = worst_rank_p;
            base.raw_p_value = worst_rank_p;
        } else {
            base.wilcoxon_p_value = exact_wilcoxon_signed_rank_p(&completed_log_ratios);
            base.raw_p_value =
                exact_sign_flip_p(&completed_log_ratios, family_hypotheses, self.alpha, seed);
        }

        // The zero-effect correction still has to confirm each direction
        // once all pairs have been evaluated.
        assign_practical_verdict(&mut base, &intervals, bounds, self.execution_class);
        base
    }
}

/// Paired-block Standing comparison between `candidate_arm` and `rival_arm`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StandingComparison {
    /// Optional pre-registered claim identifier (`#4787`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_id: Option<String>,
    /// Campaign / experiment identifier.
    pub campaign: String,
    /// ADR 0025 family / scenario name.
    pub family: String,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint for this paired cell.
    pub host_hard_hash: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`) for this paired cell.
    pub lifecycle: LifecycleKind,
    /// Deterministic workload digest for this paired cell.
    pub workload_digest: String,
    /// Declared workload size (for example page count) for this paired cell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Settings/controls profile for this paired cell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Active concurrency (never paired across different concurrencies).
    pub concurrency: u32,
    /// Candidate arm name.
    pub candidate_arm: String,
    /// Rival arm name.
    pub rival_arm: String,
    /// Candidate allocation strategy (`mimalloc`, `system`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_allocator: Option<String>,
    /// Rival allocation strategy (`system`, `jemalloc`, `mimalloc`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_allocator: Option<String>,
    /// Candidate build identifier (commit SHA or release version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_build: Option<String>,
    /// Rival build identifier (commit SHA or pinned release version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_build: Option<String>,
    /// Single declared primary metric for this family.
    pub primary_metric: PrimaryMetric,
    /// Effective paired block count `B` (multi-task blocks count as 1 block each).
    pub blocks_total: usize,
    /// Required confirmatory paired-block floor `ceil(log2(2m / alpha))` for this campaign.
    pub confirmatory_block_floor: usize,
    /// Whether this result is exploratory (dev isolation, BH or an unmet calibration).
    pub exploratory: bool,
    /// Whether this Standing is eligible for publication (`false` for `dev-isolated`,
    /// exploratory runs, invalidated runs, or `B < confirmatory_block_floor`).
    pub publishable: bool,
    /// Candidate completed blocks `k_ok`.
    pub candidate_blocks_ok: usize,
    /// Rival completed blocks `k_ok`.
    pub rival_blocks_ok: usize,
    /// Candidate unconditional completion rate `k_ok / B` for a valid pair.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_completion_rate: Option<f64>,
    /// Rival unconditional completion rate `k_ok / B` for a valid pair.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rival_completion_rate: Option<f64>,
    /// Wilson 95% score confidence interval for candidate unconditional completion rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_completion_ci95: Option<WilsonInterval>,
    /// Wilson 95% score confidence interval for rival unconditional completion rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_completion_ci95: Option<WilsonInterval>,
    /// Candidate 95% completion feasibility status, reported separately from correctness and superiority (`#4788`).
    #[serde(default = "FeasibilityStatus::unavailable")]
    pub candidate_feasibility: FeasibilityStatus,
    /// Rival 95% completion feasibility status, reported separately from correctness and superiority (`#4788`).
    #[serde(default = "FeasibilityStatus::unavailable")]
    pub rival_feasibility: FeasibilityStatus,
    /// Geometric mean of completed-pair favorable ratios (`> 1.0` favors candidate;
    /// never distorted by synthetic worst-rank failure penalties).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_ratio_geomean: Option<f64>,
    /// Exponentiated Hodges-Lehmann completed-pair effect ratio (`exp(hodges_lehmann_log_ratio)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_ratio_hodges_lehmann: Option<f64>,
    /// Candidate absolute metric value beside the dimensionless ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_absolute: Option<f64>,
    /// Rival absolute metric value beside the dimensionless ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_absolute: Option<f64>,
    /// Marginal 95% sign-flip test-inversion CI lower bound on favorable log-ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci95_log_low: Option<f64>,
    /// Marginal 95% sign-flip test-inversion CI upper bound on favorable log-ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci95_log_high: Option<f64>,
    /// Marginal 90% sign-flip TOST CI lower bound on favorable log-ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tost90_log_low: Option<f64>,
    /// Marginal 90% sign-flip TOST CI upper bound on favorable log-ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tost90_log_high: Option<f64>,
    /// Paired Hodges-Lehmann median of Walsh averages on completed favorable log-ratios.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hodges_lehmann_log_ratio: Option<f64>,
    /// Exact two-sided Wilcoxon signed-rank (or ordinal Lachin worst-rank) p-value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wilcoxon_p_value: Option<f64>,
    /// Raw strictly-positive two-sided sign-flip p-value before FWER/FDR correction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_p_value: Option<f64>,
    /// FWER (single-family Holm-Bonferroni) or exploratory FDR (BH) adjusted p-value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjusted_p_value: Option<f64>,
    /// Configured relative practical equivalence margin `m` (`0.05` / `0.02` / `0.01`).
    pub rope_delta: f64,
    /// Margin convention applied (`literal_reference_relative` for current runs;
    /// defaults to `legacy_symmetric_log_delta` when reading historical artifacts).
    #[serde(default = "MarginConvention::legacy")]
    pub margin_convention: MarginConvention,
    /// Adverse (lower) literal ROPE bound on favorable log-ratio scale
    /// (`ln(1 - m)` for higher-is-better, `-ln(1 + m)` for lower-is-better).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rope_log_low: Option<f64>,
    /// Favorable (upper) literal ROPE bound on favorable log-ratio scale
    /// (`ln(1 + m)` for higher-is-better, `-ln(1 - m)` for lower-is-better).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rope_log_high: Option<f64>,
    /// Final Standing verdict.
    pub verdict: StandingVerdict,
    /// Machine- and human-readable explanation of the verdict.
    pub reason: String,
    /// Propagated invalidation status.
    pub invalidation: InvalidationState,
}

/// Check the calibration used for the immediate campaign report. Calibration
/// experiments and offline replays pass their own configuration separately.
pub(crate) fn apply_campaign_calibration(
    standings: &mut [StandingComparison],
    blocks: u32,
    calibration: &crate::calibration::CalibrationConfig,
) -> bool {
    let floor = calibration_confirmatory_block_floor(standings.len(), calibration.alpha);
    let reason = match calibration.require_calibrated() {
        Err(error) => format!("campaign calibration unavailable: {error}"),
        Ok(()) if blocks < calibration.blocks || (blocks as usize) < floor => format!(
            "campaign calibration requires {} blocks and the planned family requires {floor}, observed {blocks}",
            calibration.blocks
        ),
        Ok(()) => return true,
    };
    for standing in standings {
        standing.exploratory = true;
        standing.publishable = false;
        standing.adjusted_p_value = None;
        match standing.verdict {
            StandingVerdict::Ahead | StandingVerdict::Behind | StandingVerdict::Equivalent => {
                standing.verdict = StandingVerdict::Inconclusive;
                standing.reason.clone_from(&reason);
            }
            StandingVerdict::Unreliable
            | StandingVerdict::Invalidated
            | StandingVerdict::Inconclusive => {
                standing.reason.push_str(" · ");
                standing.reason.push_str(&reason);
            }
        }
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CellScopeKey {
    experiment: String,
    family: String,
    host_hard_hash: String,
    lifecycle: LifecycleKind,
    workload_digest: String,
    workload_size: Option<u64>,
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    settings_profile: Option<String>,
    concurrency: u32,
}

pub(crate) fn record_build_label(rec: &Layer3TrialRecord) -> String {
    if crate::types::is_first_party_arm_name(&rec.key.arm) {
        let commit = rec.key.commit.trim();
        if !commit.is_empty() {
            return commit.to_owned();
        }
    }
    let ver = rec.key.product_version.trim();
    if ver.is_empty() {
        rec.key.commit.clone()
    } else {
        ver.to_owned()
    }
}

#[derive(Clone, Debug)]
struct BlockArmMetric {
    failed: bool,
    metric_unavailable: bool,
    invalidation: InvalidationState,
    block_value: Option<f64>,
}

/// Computes paired-block Standings for `config.candidate_arm` against every rival
/// arm sharing `(experiment, family, host_hard_hash, lifecycle, workload_digest,
/// compile_axis, guarantee_axis, concurrency)`.
///
/// Inputs are canonically sorted before pairing. Contradictory product
/// labels or mixed invocations within a block yield no standings.
#[must_use]
pub fn compare_paired_blocks(
    records: &[Layer3TrialRecord],
    config: &PairedStatsConfig,
) -> Vec<StandingComparison> {
    compare_campaign_arms(records, &[config.candidate_arm.as_str()], config)
}

type ArmBlocks<'a> = BTreeMap<TrialArm<'a>, BTreeMap<u32, Vec<&'a Layer3TrialRecord>>>;

fn comparable_arms(candidate: &str, rival: &str) -> bool {
    if let Some(previous) = rival.strip_suffix("@previous") {
        return previous == candidate;
    }
    candidate != rival
        && !(crate::types::is_first_party_arm_name(candidate)
            && crate::types::is_first_party_arm_name(rival))
}

/// The declared Level 2a scope used by both planning and publication.
pub(crate) fn is_self_ablation_scope(family: &str, profile: Option<&str>) -> bool {
    let family = family.trim().to_ascii_lowercase();
    let profile = profile.unwrap_or_default().trim().to_ascii_lowercase();
    family.starts_with("ablation:")
        || family.starts_with("self-ablation:")
        || family.starts_with("l2-ablation:")
        || family == "ablation"
        || family == "self-ablation"
        || profile.starts_with("ablation")
        || profile.starts_with("self-ablation")
        || profile.starts_with("toggle:")
}

fn declared_self_ablation(claim: &PreRegisteredClaim) -> bool {
    let candidate = claim.candidate_arm.trim_start_matches("goodfetch-");
    let rival = claim.rival_arm.trim_start_matches("goodfetch-");
    candidate != rival
        && crate::types::is_first_party_arm_name(&claim.candidate_arm)
        && crate::types::is_first_party_arm_name(&claim.rival_arm)
        && candidate.split('-').next() == rival.split('-').next()
        && is_self_ablation_scope(&claim.family, claim.settings_profile.as_deref())
}

/// Computes paired-block Standings across ALL `candidate_arms` in a campaign and
/// applies Holm-Bonferroni (or exploratory BH) correction in ONE unified pass.
///
/// Replaces fragmented per-arm calls so FWER scales by the true campaign-wide
/// hypothesis count `m` rather than smaller per-arm subsets.
#[must_use]
pub fn compare_campaign_arms(
    records: &[Layer3TrialRecord],
    candidate_arms: &[&str],
    config: &PairedStatsConfig,
) -> Vec<StandingComparison> {
    if crate::trial_schema::validate_active_identities(records).is_err() {
        return Vec::new();
    }
    let mut active: Vec<&Layer3TrialRecord> = records
        .iter()
        .filter(|r| r.is_active() && !r.is_descriptive())
        .collect();
    active.sort_by(|a, b| a.canonical_sort_key().cmp(&b.canonical_sort_key()));

    let mut cells: BTreeMap<_, ArmBlocks<'_>> = BTreeMap::new();
    for rec in active {
        let scope = CellScopeKey {
            experiment: rec.key.campaign.clone(),
            family: rec.family.clone(),
            host_hard_hash: rec.key.host_id.clone(),
            lifecycle: rec.lifecycle,
            workload_digest: rec.key.workload_digest.clone(),
            workload_size: rec.key.workload_size,
            compile_axis: rec.key.compile_axis,
            guarantee_axis: rec.key.guarantee_axis,
            settings_profile: rec.key.settings_profile.clone(),
            concurrency: rec.key.concurrency,
        };
        cells
            .entry((scope, rec.network_profile))
            .or_default()
            .entry(rec.into())
            .or_default()
            .entry(rec.key.block)
            .or_default()
            .push(rec);
    }

    // Fix the entire family before evaluating a pair. One arm may have multiple builds.
    let mut planned_pairs = Vec::new();
    for ((scope, _), arms) in &cells {
        for (candidate, cand_blocks) in arms {
            if !candidate_arms.contains(&candidate.name) {
                continue;
            }
            for (rival, rival_blocks) in arms {
                if comparable_arms(candidate.name, rival.name) {
                    planned_pairs.push((
                        scope,
                        candidate.name,
                        rival.name,
                        cand_blocks,
                        rival_blocks,
                    ));
                }
            }
        }
    }

    let family_hypotheses = config
        .expected_hypotheses
        .unwrap_or(0)
        .max(planned_pairs.len())
        .max(1);

    let mut results = Vec::with_capacity(planned_pairs.len());
    for (scope, cand_arm, rival_arm, cand_blocks, rival_blocks) in planned_pairs {
        let metric = config.primary_metric_for(&scope.family);
        let mut comp = config.evaluate_pair(
            scope,
            cand_arm,
            rival_arm,
            metric,
            cand_blocks,
            rival_blocks,
            family_hypotheses,
        );
        comp.claim_id = Some(derived_claim_id_for_standing(scope, &comp));
        results.push(comp);
    }

    apply_multiple_testing_correction(&mut results, config, family_hypotheses);
    results
}

fn derived_claim_id_for_standing(scope: &CellScopeKey, comp: &StandingComparison) -> String {
    PreRegisteredClaim {
        id: None,
        candidate_arm: comp.candidate_arm.clone(),
        rival_arm: comp.rival_arm.clone(),
        family: scope.family.clone(),
        compile_axis: scope.compile_axis,
        guarantee_axis: scope.guarantee_axis,
        concurrency: scope.concurrency,
        primary_metric: comp.primary_metric,
        workload_size: scope.workload_size,
        workload_digest: Some(scope.workload_digest.clone()),
        lifecycle: Some(scope.lifecycle),
        host_hard_hash: Some(scope.host_hard_hash.clone()),
        settings_profile: scope.settings_profile.clone(),
        candidate_allocator: comp.candidate_allocator.clone(),
        rival_allocator: comp.rival_allocator.clone(),
        candidate_build: comp.candidate_build.clone(),
        rival_build: comp.rival_build.clone(),
    }
    .resolved_id()
}

/// Evaluates a campaign's full pre-registered [`ClaimsManifest`] in ONE unified
/// Holm-Bonferroni pass and fails closed on any mismatched join key, missing
/// planned pair, duplicate task, host mismatch, undeclared trial evidence, or
/// multiple primary metrics within one family (`#4444`, `#4787`).
///
/// # Errors
///
/// Returns [`PairingError::InvalidManifest`] if the manifest is empty, declares
/// duplicate claims or planned blocks, names a descriptive site-ledger family,
/// or assigns more than one primary metric to the same family;
/// [`PairingError::MissingPlannedPair`] if a planned paired block is absent;
/// [`PairingError::UndeclaredEvidence`] if active trials exist outside the
/// manifest; or [`PairingError::MismatchedJoinKey`] on host/lifecycle/workload/
/// size/settings/build/allocator/task mismatch or duplicate task.
fn validate_claims_manifest<'m>(
    manifest: &'m ClaimsManifest,
) -> Result<BTreeSet<&'m PlannedBlockJoinKey>, PairingError> {
    if manifest.claims.is_empty() {
        return Err(PairingError::InvalidManifest {
            detail: "pre-registered claims manifest must contain at least one claim".to_owned(),
        });
    }

    let mut family_metrics: BTreeMap<&str, PrimaryMetric> = BTreeMap::new();
    let mut seen_claim_ids = BTreeSet::new();
    for claim in &manifest.claims {
        if crate::types::is_descriptive_site_ledger_family(&claim.family)
            || claim
                .settings_profile
                .as_deref()
                .and_then(crate::types::descriptive_controls)
                .is_some()
        {
            return Err(PairingError::InvalidManifest {
                detail: format!(
                    "descriptive site-ledger family `{}` confers no comparative Standing (#4883)",
                    claim.family
                ),
            });
        }
        if !comparable_arms(&claim.candidate_arm, &claim.rival_arm)
            && !declared_self_ablation(claim)
        {
            return Err(PairingError::InvalidManifest {
                detail: format!(
                    "claim `{}` does not identify a distinct rival or the candidate's previous build",
                    claim.resolved_id()
                ),
            });
        }
        if claim.candidate_arm.trim().is_empty() || claim.rival_arm.trim().is_empty() {
            return Err(PairingError::InvalidManifest {
                detail: "pre-registered claim candidate_arm and rival_arm must not be empty"
                    .to_owned(),
            });
        }
        if let Some(&prev_metric) = family_metrics.get(claim.family.as_str()) {
            if prev_metric != claim.primary_metric {
                return Err(PairingError::InvalidManifest {
                    detail: format!(
                        "family `{}` declares multiple primary metrics (`{}` vs `{}`); ADR 0025 allows one primary metric per family",
                        claim.family,
                        prev_metric.label(),
                        claim.primary_metric.label()
                    ),
                });
            }
        } else {
            family_metrics.insert(claim.family.as_str(), claim.primary_metric);
        }
        if !seen_claim_ids.insert(claim.resolved_id()) {
            return Err(PairingError::InvalidManifest {
                detail: format!(
                    "duplicate pre-registered claim `{}` in manifest",
                    claim.resolved_id()
                ),
            });
        }
    }

    let mut allowed_planned_set: BTreeSet<&'m PlannedBlockJoinKey> = BTreeSet::new();
    for key in &manifest.planned_blocks {
        if !allowed_planned_set.insert(key) {
            return Err(PairingError::InvalidManifest {
                detail: format!("duplicate planned_blocks entry {key:?} in manifest"),
            });
        }
    }
    Ok(allowed_planned_set)
}

fn verify_claims_coverage(
    active: &[&Layer3TrialRecord],
    matched_record_indices: &BTreeSet<usize>,
    allowed_planned: Option<&BTreeSet<&PlannedBlockJoinKey>>,
    covered_planned_blocks: &BTreeSet<&PlannedBlockJoinKey>,
) -> Result<(), PairingError> {
    if matched_record_indices.len() != active.len() {
        let undeclared: Vec<String> = active
            .iter()
            .enumerate()
            .filter(|(idx, _)| !matched_record_indices.contains(idx))
            .take(5)
            .map(|(_, r)| {
                format!(
                    "{}:{}:size={:?}:c{}:block={}:attempt={}",
                    r.family,
                    r.key.arm,
                    r.key.workload_size,
                    r.key.concurrency,
                    r.key.block,
                    r.key.attempt_id
                )
            })
            .collect();
        return Err(PairingError::UndeclaredEvidence {
            detail: format!(
                "{} active trial record(s) do not belong to any pre-registered claim in manifest (examples: {})",
                active.len() - matched_record_indices.len(),
                undeclared.join(", ")
            ),
        });
    }

    if let Some(planned) = allowed_planned
        && covered_planned_blocks.len() != planned.len()
    {
        let missing: Vec<&PlannedBlockJoinKey> = planned
            .difference(covered_planned_blocks)
            .copied()
            .take(5)
            .collect();
        return Err(PairingError::MissingPlannedPair {
            detail: format!(
                "{} planned_blocks entry/entries were not covered by any claim (examples: {missing:?})",
                planned.len() - covered_planned_blocks.len()
            ),
        });
    }
    Ok(())
}

pub fn compare_campaign_claims(
    records: &[Layer3TrialRecord],
    manifest: &ClaimsManifest,
    config: &PairedStatsConfig,
) -> Result<Vec<StandingComparison>, PairingError> {
    let allowed_planned_set = validate_claims_manifest(manifest)?;
    crate::trial_schema::validate_active_identities(records).map_err(|error| {
        PairingError::MismatchedJoinKey {
            detail: error.to_string(),
        }
    })?;
    let allowed_planned: Option<&BTreeSet<&PlannedBlockJoinKey>> =
        (!allowed_planned_set.is_empty()).then_some(&allowed_planned_set);

    let mut active: Vec<&Layer3TrialRecord> = records
        .iter()
        .filter(|r| r.is_active() && !r.is_descriptive())
        .collect();
    active.sort_by(|a, b| a.canonical_sort_key().cmp(&b.canonical_sort_key()));

    // Sort claims canonically so output order and Holm-Bonferroni tie-breaking
    // are strictly invariant to manifest and trial input ordering (#4787).
    let mut ordered_claims: Vec<&PreRegisteredClaim> = manifest.claims.iter().collect();
    ordered_claims.sort();

    let family_hypotheses = config
        .expected_hypotheses
        .unwrap_or(0)
        .max(ordered_claims.len());

    let mut matched_record_indices: BTreeSet<usize> = BTreeSet::new();
    let mut covered_planned_blocks: BTreeSet<&PlannedBlockJoinKey> = BTreeSet::new();
    let mut matched_pairs = BTreeSet::new();
    let mut results = Vec::with_capacity(ordered_claims.len());

    for claim in &ordered_claims {
        let (scope, cand_blocks, rival_blocks) = collect_claim_paired_blocks(
            &active,
            claim,
            &manifest.claims,
            allowed_planned,
            &mut matched_record_indices,
            &mut covered_planned_blocks,
        )?;
        // Optional scope fields and custom IDs cannot create a second hypothesis
        // from the same two arms and the same underlying evidence.
        let pair = (
            scope.clone(),
            cand_blocks
                .values()
                .flatten()
                .next()
                .copied()
                .map(TrialArm::from),
            rival_blocks
                .values()
                .flatten()
                .next()
                .copied()
                .map(TrialArm::from),
        );
        if !matched_pairs.insert(pair) {
            return Err(PairingError::InvalidManifest {
                detail: format!("claim `{}` repeats a registered pair", claim.resolved_id()),
            });
        }
        let mut comp = config.evaluate_pair(
            &scope,
            &claim.candidate_arm,
            &claim.rival_arm,
            claim.primary_metric,
            &cand_blocks,
            &rival_blocks,
            family_hypotheses,
        );
        comp.claim_id = Some(claim.resolved_id());
        if let Some(alloc) = &claim.candidate_allocator {
            comp.candidate_allocator = Some(alloc.clone());
        }
        if let Some(alloc) = &claim.rival_allocator {
            comp.rival_allocator = Some(alloc.clone());
        }
        if let Some(build) = &claim.candidate_build {
            comp.candidate_build = Some(build.clone());
        }
        if let Some(build) = &claim.rival_build {
            comp.rival_build = Some(build.clone());
        }
        results.push(comp);
    }

    verify_claims_coverage(
        &active,
        &matched_record_indices,
        allowed_planned,
        &covered_planned_blocks,
    )?;

    apply_multiple_testing_correction(&mut results, config, family_hypotheses);
    Ok(results)
}

type ClaimBlockPair<'a> = (
    CellScopeKey,
    BTreeMap<u32, Vec<&'a Layer3TrialRecord>>,
    BTreeMap<u32, Vec<&'a Layer3TrialRecord>>,
);

fn planned_block_matches_claim(key: &PlannedBlockJoinKey, claim: &PreRegisteredClaim) -> bool {
    key.family
        .as_deref()
        .is_none_or(|f| f == claim.family.as_str())
        && key.compile_axis == claim.compile_axis
        && key.guarantee_axis == claim.guarantee_axis
        && key.concurrency == claim.concurrency
        && claim
            .workload_size
            .is_none_or(|sz| key.workload_size == Some(sz))
        && claim
            .workload_digest
            .as_deref()
            .is_none_or(|d| key.workload_digest == d)
        && claim.lifecycle.is_none_or(|lc| key.lifecycle == lc)
        && claim
            .host_hard_hash
            .as_deref()
            .is_none_or(|h| key.host_hard_hash == h)
        && claim
            .settings_profile
            .as_deref()
            .is_none_or(|sp| key.settings_profile.as_deref() == Some(sp))
}

fn record_matches_claim_arm(
    rec: &Layer3TrialRecord,
    claim: &PreRegisteredClaim,
    all_claims: &[PreRegisteredClaim],
    expected_arm: &str,
    expected_allocator: Option<&str>,
    expected_build: Option<&str>,
) -> bool {
    let host_matches = match claim.host_hard_hash.as_deref() {
        Some(expected_host) if rec.key.host_id != expected_host => {
            // In multi-host manifests, skip records belonging to another claim's
            // declared host; keep undeclared rogue hosts so `index_arm_records_by_join_key`
            // still reports `PairingError::MismatchedJoinKey`.
            !all_claims.iter().any(|other| {
                other.host_hard_hash.as_deref() == Some(rec.key.host_id.as_str())
                    && other.family == rec.family
                    && other.compile_axis == rec.key.compile_axis
                    && other.guarantee_axis == rec.key.guarantee_axis
                    && other.concurrency == rec.key.concurrency
            })
        }
        _ => true,
    };
    host_matches
        && rec.key.arm == expected_arm
        && rec.family == claim.family
        && rec.key.compile_axis == claim.compile_axis
        && rec.key.guarantee_axis == claim.guarantee_axis
        && rec.key.concurrency == claim.concurrency
        && claim
            .workload_size
            .is_none_or(|sz| rec.key.workload_size == Some(sz))
        && claim
            .workload_digest
            .as_deref()
            .is_none_or(|d| rec.key.workload_digest == d)
        && claim.lifecycle.is_none_or(|lc| rec.lifecycle == lc)
        && claim
            .settings_profile
            .as_deref()
            .is_none_or(|sp| rec.key.settings_profile.as_deref() == Some(sp))
        && expected_allocator.is_none_or(|a| rec.key.allocator.as_deref() == Some(a))
        && expected_build.is_none_or(|b| rec.key.commit == b || rec.key.product_version == b)
}

fn index_arm_records_by_join_key<'a>(
    records: &[&'a Layer3TrialRecord],
    role: &str,
    arm: &str,
    expected_host: Option<&str>,
    allowed_planned: Option<&BTreeSet<&PlannedBlockJoinKey>>,
) -> Result<BTreeMap<PlannedBlockJoinKey, &'a Layer3TrialRecord>, PairingError> {
    let mut by_key: BTreeMap<PlannedBlockJoinKey, &'a Layer3TrialRecord> = BTreeMap::new();
    for &rec in records {
        if let Some(host) = expected_host
            && rec.key.host_id != host
        {
            return Err(PairingError::MismatchedJoinKey {
                detail: format!(
                    "{role} `{arm}` record `{}` ran on host `{}`, expected manifest host `{host}`",
                    rec.key.attempt_id, rec.key.host_id
                ),
            });
        }
        let key = rec.planned_block_join_key();
        if let Some(allowed) = allowed_planned
            && !allowed.contains(&key)
        {
            return Err(PairingError::MismatchedJoinKey {
                detail: format!(
                    "{role} `{arm}` record with key {key:?} is not in planned_blocks manifest"
                ),
            });
        }
        if by_key.insert(key.clone(), rec).is_some() {
            return Err(PairingError::MismatchedJoinKey {
                detail: format!("duplicate {role} `{arm}` record for join key {key:?}"),
            });
        }
    }
    Ok(by_key)
}

fn resolve_uniform_claim_scope(
    claim: &PreRegisteredClaim,
    cand_by_key: &BTreeMap<PlannedBlockJoinKey, &Layer3TrialRecord>,
) -> Result<CellScopeKey, PairingError> {
    let first_key = cand_by_key
        .keys()
        .next()
        .expect("invariant: cand_by_key is non-empty");
    let scope = CellScopeKey {
        experiment: first_key.experiment.clone(),
        family: claim.family.clone(),
        host_hard_hash: first_key.host_hard_hash.clone(),
        lifecycle: first_key.lifecycle,
        workload_digest: first_key.workload_digest.clone(),
        workload_size: first_key.workload_size,
        compile_axis: first_key.compile_axis,
        guarantee_axis: first_key.guarantee_axis,
        settings_profile: first_key.settings_profile.clone(),
        concurrency: first_key.concurrency,
    };
    for key in cand_by_key.keys() {
        if key.experiment != scope.experiment
            || key.host_hard_hash != scope.host_hard_hash
            || key.lifecycle != scope.lifecycle
            || key.workload_digest != scope.workload_digest
            || key.workload_size != scope.workload_size
            || key.settings_profile != scope.settings_profile
        {
            return Err(PairingError::MismatchedJoinKey {
                detail: format!(
                    "claim `{}` vs `{}` spans mixed scopes ({scope:?} vs {key:?})",
                    claim.candidate_arm, claim.rival_arm
                ),
            });
        }
    }
    Ok(scope)
}

fn verify_planned_block_coverage<'m>(
    claim: &PreRegisteredClaim,
    planned: &BTreeSet<&'m PlannedBlockJoinKey>,
    cand_by_key: &BTreeMap<PlannedBlockJoinKey, &Layer3TrialRecord>,
    rival_by_key: &BTreeMap<PlannedBlockJoinKey, &Layer3TrialRecord>,
    covered_planned_blocks: &mut BTreeSet<&'m PlannedBlockJoinKey>,
) -> Result<(), PairingError> {
    let expected_for_claim: BTreeSet<&'m PlannedBlockJoinKey> = planned
        .iter()
        .copied()
        .filter(|k| planned_block_matches_claim(k, claim))
        .collect();
    if expected_for_claim.is_empty() {
        return Err(PairingError::MissingPlannedPair {
            detail: format!(
                "claim `{}` matched zero planned_blocks entries in manifest",
                claim.resolved_id()
            ),
        });
    }
    for &expected_key in &expected_for_claim {
        if !cand_by_key.contains_key(expected_key) || !rival_by_key.contains_key(expected_key) {
            return Err(PairingError::MissingPlannedPair {
                detail: format!(
                    "claim `{}` is missing planned paired block {expected_key:?}",
                    claim.resolved_id()
                ),
            });
        }
        covered_planned_blocks.insert(expected_key);
    }
    Ok(())
}

fn collect_claim_paired_blocks<'a, 'm>(
    active: &[&'a Layer3TrialRecord],
    claim: &PreRegisteredClaim,
    all_claims: &[PreRegisteredClaim],
    allowed_planned: Option<&BTreeSet<&'m PlannedBlockJoinKey>>,
    matched_record_indices: &mut BTreeSet<usize>,
    covered_planned_blocks: &mut BTreeSet<&'m PlannedBlockJoinKey>,
) -> Result<ClaimBlockPair<'a>, PairingError> {
    let mut cand_recs: Vec<&'a Layer3TrialRecord> = Vec::new();
    let mut rival_recs: Vec<&'a Layer3TrialRecord> = Vec::new();
    for (idx, &rec) in active.iter().enumerate() {
        if record_matches_claim_arm(
            rec,
            claim,
            all_claims,
            &claim.candidate_arm,
            claim.candidate_allocator.as_deref(),
            claim.candidate_build.as_deref(),
        ) {
            cand_recs.push(rec);
            matched_record_indices.insert(idx);
        } else if record_matches_claim_arm(
            rec,
            claim,
            all_claims,
            &claim.rival_arm,
            claim.rival_allocator.as_deref(),
            claim.rival_build.as_deref(),
        ) {
            rival_recs.push(rec);
            matched_record_indices.insert(idx);
        }
    }

    if cand_recs.is_empty() || rival_recs.is_empty() {
        let detail = format!(
            "claim `{}` (`{}` vs `{}` in `{}`) missing records (candidate={}, rival={})",
            claim.resolved_id(),
            claim.candidate_arm,
            claim.rival_arm,
            claim.family,
            cand_recs.len(),
            rival_recs.len()
        );
        return Err(if allowed_planned.is_some() {
            PairingError::MissingPlannedPair { detail }
        } else {
            PairingError::MismatchedJoinKey { detail }
        });
    }

    let cand_by_key = index_arm_records_by_join_key(
        &cand_recs,
        "candidate",
        &claim.candidate_arm,
        claim.host_hard_hash.as_deref(),
        allowed_planned,
    )?;
    let rival_by_key = index_arm_records_by_join_key(
        &rival_recs,
        "rival",
        &claim.rival_arm,
        claim.host_hard_hash.as_deref(),
        allowed_planned,
    )?;

    if cand_by_key.len() != rival_by_key.len() || !cand_by_key.keys().eq(rival_by_key.keys()) {
        return Err(PairingError::MismatchedJoinKey {
            detail: format!(
                "candidate `{}` and rival `{}` in family `{}` have mismatched planned-block join keys (host/lifecycle/workload_digest/size/settings/block/task_id must match identically)",
                claim.candidate_arm, claim.rival_arm, claim.family
            ),
        });
    }

    if let Some(planned) = allowed_planned {
        verify_planned_block_coverage(
            claim,
            planned,
            &cand_by_key,
            &rival_by_key,
            covered_planned_blocks,
        )?;
    }

    let scope = resolve_uniform_claim_scope(claim, &cand_by_key)?;

    let profile = cand_recs[0].network_profile;
    if cand_recs
        .iter()
        .chain(&rival_recs)
        .any(|rec| rec.network_profile != profile)
    {
        return Err(PairingError::MismatchedJoinKey {
            detail: format!(
                "claim `{}` spans mixed network profiles",
                claim.resolved_id()
            ),
        });
    }
    // Verify uniform allocator and build within each arm of the claim.
    verify_uniform_arm_identity(&cand_recs, "candidate", &claim.candidate_arm)?;
    verify_uniform_arm_identity(&rival_recs, "rival", &claim.rival_arm)?;

    let mut cand_blocks: BTreeMap<u32, Vec<&'a Layer3TrialRecord>> = BTreeMap::new();
    let mut rival_blocks: BTreeMap<u32, Vec<&'a Layer3TrialRecord>> = BTreeMap::new();
    for (key, &c_rec) in &cand_by_key {
        let r_rec = rival_by_key[key];
        cand_blocks.entry(key.block).or_default().push(c_rec);
        rival_blocks.entry(key.block).or_default().push(r_rec);
    }

    Ok((scope, cand_blocks, rival_blocks))
}

fn verify_uniform_arm_identity(
    recs: &[&Layer3TrialRecord],
    role: &str,
    arm: &str,
) -> Result<(), PairingError> {
    let Some(first) = recs.first() else {
        return Ok(());
    };
    let expected_alloc = first.key.allocator.as_deref();
    let expected_build = record_build_label(first);
    for &rec in recs.iter().skip(1) {
        if rec.key.allocator.as_deref() != expected_alloc {
            return Err(PairingError::MismatchedJoinKey {
                detail: format!(
                    "{role} `{arm}` spans mixed allocators ({expected_alloc:?} vs {:?})",
                    rec.key.allocator
                ),
            });
        }
        let build = record_build_label(rec);
        if TrialArm::from(rec) != TrialArm::from(*first) {
            return Err(PairingError::MismatchedJoinKey {
                detail: format!(
                    "{role} `{arm}` spans mixed builds (`{expected_build}` vs `{build}`)"
                ),
            });
        }
    }
    Ok(())
}

fn verify_block_task_pairing(
    block_id: u32,
    cand_recs: &[&Layer3TrialRecord],
    rival_recs: &[&Layer3TrialRecord],
) -> Result<(), String> {
    let mut cand_keys: BTreeSet<PlannedBlockJoinKey> = BTreeSet::new();
    for &rec in cand_recs {
        let key = rec.planned_block_join_key();
        if !cand_keys.insert(key.clone()) {
            return Err(format!(
                "duplicate candidate task_id `{}` in block {block_id}",
                key.task_id
            ));
        }
    }
    let mut rival_keys: BTreeSet<PlannedBlockJoinKey> = BTreeSet::new();
    for &rec in rival_recs {
        let key = rec.planned_block_join_key();
        if !rival_keys.insert(key.clone()) {
            return Err(format!(
                "duplicate rival task_id `{}` in block {block_id}",
                key.task_id
            ));
        }
    }
    if cand_keys != rival_keys {
        return Err(format!(
            "mismatched planned-block join keys in block {block_id}: candidate tasks {:?} vs rival tasks {:?}",
            cand_keys
                .iter()
                .map(|k| k.task_id.as_str())
                .collect::<Vec<_>>(),
            rival_keys
                .iter()
                .map(|k| k.task_id.as_str())
                .collect::<Vec<_>>(),
        ));
    }
    Ok(())
}

fn summarize_block_arm(
    records: &[&Layer3TrialRecord],
    metric: PrimaryMetric,
    rate_card: &ComputeRateCard,
) -> BlockArmMetric {
    let mut invalidation = InvalidationState::Valid;
    let mut correctness_failed = false;
    let mut any_trial_failed = false;
    let mut block_window_ms = 0.0_f64;
    let mut total_verified = 0_u64;
    let mut resources = TrialResourceAccumulator::default();
    let mut peak_sum_pss: Option<u64> = None;
    let mut missing_sum_pss = false;

    for &rec in records {
        let verified = observed_delivery(rec, &mut invalidation).unwrap_or(0);
        if rec.has_work_mismatch()
            || rec.has_oracle_failure()
            || !rec.witness_eligibility.is_eligible()
            || rec.surviving_children > 0
        {
            correctness_failed = true;
        }
        any_trial_failed |= verified == 0;
        if rec.window_ms.is_finite() && rec.window_ms > block_window_ms {
            block_window_ms = rec.window_ms;
        }
        total_verified = total_verified.saturating_add(verified);
        resources.record_trial(rec);
        // Only simultaneous tree + client `sum(PSS)` feeds `PeakMemoryBytes` ranking (#4789);
        // never fall back to `cgroup_peak_bytes`, `max_rss_bytes`, `idle_memory_bytes`,
        // generic `peak_memory_bytes`, or zero (including when `client_usage` lacks `sum_pss_bytes`).
        if let Some(combined) = crate::views::combined_trial_sum_pss_bytes(rec)
            .measured_value()
            .copied()
            .filter(|v| *v > 0)
        {
            peak_sum_pss = Some(peak_sum_pss.map_or(combined, |p| p.max(combined)));
        } else {
            missing_sum_pss = true;
        }
    }

    let is_cost_metric = matches!(
        metric,
        PrimaryMetric::ComputeDensityUsdPer1k | PrimaryMetric::DedicatedUsdPer1k
    );
    // For cost metrics, a block that produced verified deliveries alongside failed/timed-out
    // attempts (with zero correctness violation) charges ALL attempts in the numerator and
    // divides strictly by verified deliveries (#4789).
    let arm_failed = !invalidation.is_valid()
        || total_verified == 0
        || correctness_failed
        || (!is_cost_metric && any_trial_failed);

    let pss_arg = (!missing_sum_pss).then_some(peak_sum_pss).flatten();

    let block_value = if arm_failed {
        None
    } else {
        aggregate_block_metric(
            metric,
            block_window_ms,
            total_verified,
            resources.total_cpu_seconds(),
            resources.total_ram_gb_seconds(),
            pss_arg,
            rate_card,
        )
    };

    // Failed attempts are still charged. A missing counter on a failed block
    // cannot disappear from the cost comparison when success ratios are formed.
    let metric_unavailable = records.iter().any(|rec| !rec.has_measured_window())
        || (!arm_failed && block_value.is_none())
        || match metric {
            PrimaryMetric::ComputeDensityUsdPer1k => {
                resources.total_cpu_seconds().is_none()
                    || resources.total_ram_gb_seconds().is_none()
            }
            PrimaryMetric::PeakMemoryBytes => missing_sum_pss,
            _ => false,
        };

    BlockArmMetric {
        failed: arm_failed,
        metric_unavailable,
        invalidation,
        block_value,
    }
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
            if verified > 0 && cpu_r >= 0.0 && ram_r >= 0.0 {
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

/// Computes ordinal-only Lachin (1999) worst-rank signed scores across all
/// paired blocks. Completed pairs receive midranks `1..=k` by `|log_ratio|`;
/// single-arm failures tie strictly above all completed pairs with sign `-` for
/// candidate failure and `+` for rival failure; both-failed pairs score `0.0`.
///
/// Because only ordinal ranks are produced, no arbitrary numerical penalty ever
/// enters exponentiated effect ratios.
#[expect(
    clippy::cast_precision_loss,
    reason = "block counts fit cleanly in f64"
)]
fn lachin_worst_rank_signed_scores(
    block_pairs: &[(BlockArmMetric, BlockArmMetric)],
    metric: PrimaryMetric,
) -> Vec<f64> {
    let mut completed_nonzero: Vec<(usize, f64)> = Vec::new();
    let mut single_failures: Vec<(usize, f64)> = Vec::new();
    let mut scores = vec![0.0_f64; block_pairs.len()];

    for (idx, (c, r)) in block_pairs.iter().enumerate() {
        match (c.block_value, r.block_value) {
            (Some(cv), Some(rv)) => {
                let lr = favorable_log_ratio(cv, rv, metric);
                if lr.is_finite() && lr.abs() > 1e-12 {
                    completed_nonzero.push((idx, lr));
                }
            }
            (None, Some(_)) => single_failures.push((idx, -1.0)),
            (Some(_), None) => single_failures.push((idx, 1.0)),
            (None, None) => {}
        }
    }

    completed_nonzero.sort_by(|a, b| a.1.abs().total_cmp(&b.1.abs()));
    let k = completed_nonzero.len();
    let mut i = 0;
    while i < k {
        let mut j = i + 1;
        while j < k && (completed_nonzero[j].1.abs() - completed_nonzero[i].1.abs()).abs() <= 1e-12
        {
            j += 1;
        }
        let avg_rank = (i + 1 + j) as f64 / 2.0;
        for &(orig_idx, lr) in &completed_nonzero[i..j] {
            scores[orig_idx] = avg_rank.copysign(lr);
        }
        i = j;
    }

    if !single_failures.is_empty() {
        let f = single_failures.len();
        let worst_rank = k as f64 + f64::midpoint(f as f64, 1.0);
        for (orig_idx, sign) in single_failures {
            scores[orig_idx] = worst_rank * sign;
        }
    }

    scores
}

fn favorable_log_ratio(candidate: f64, rival: f64, metric: PrimaryMetric) -> f64 {
    if metric.higher_is_better() {
        (candidate / rival).ln()
    } else {
        (rival / candidate).ln()
    }
}

/// Exact paired-block sign-flip two-sided p-value:
/// - Exhaustive `2^n` enumeration via meet-in-the-middle for `n <= 20` (`p >= 2 / 2^n`),
/// - Phipson-Smyth plus-one Monte Carlo `(1 + b) / (1 + R)` with
///   [enough resamples for both tails](monte_carlo_resamples_for) for
///   `n > 20` (`p >= 1 / (1 + R)`).
///
/// The returned probability is strictly positive. Returns `None` if there
/// are no finite observations or the required sample exceeds the budget.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "exact permutation counts (<= 2^20) and Monte Carlo counts fit cleanly in f64"
)]
pub fn exact_sign_flip_p(diffs: &[f64], hypotheses: usize, alpha: f64, seed: u64) -> Option<f64> {
    let finite: Vec<f64> = diffs.iter().copied().filter(|d| d.is_finite()).collect();
    let n = finite.len();
    if n == 0 {
        return None;
    }
    let t_obs = finite.iter().copied().sum::<f64>().abs();
    let eps = sign_flip_tolerance(&finite, 0.0);
    if t_obs <= eps {
        return Some(1.0);
    }
    let threshold = (t_obs - eps).max(0.0);

    if n <= EXACT_SIGN_FLIP_MAX_BLOCKS {
        // Every pattern has an opposite, so either tail gives the same count.
        let lower_tail = HalfSums::default().count_le(&finite, -threshold, |d| (-d, d));
        let total = 1u64 << n;
        let extreme = lower_tail.saturating_mul(2).clamp(2, total);
        return Some(extreme as f64 / total as f64);
    }

    let resamples = feasible_resamples(hypotheses, alpha)?;
    let mut rng = rng_from_u64(seed);
    let mut extreme = 0usize;
    for _ in 0..resamples {
        let mut sum = 0.0_f64;
        for (d, positive) in sampled_signs(&finite, &mut rng) {
            sum += if positive { d } else { -d };
        }
        if sum.abs() >= threshold {
            extreme += 1;
        }
    }
    Some((1 + extreme) as f64 / (1 + resamples) as f64)
}

fn sign_flip_tolerance(diffs: &[f64], shift: f64) -> f64 {
    let scale = diffs.iter().map(|d| (d - shift).abs()).sum::<f64>();
    64.0 * f64::EPSILON * scale.max(1.0)
}

/// One sign per block, least significant bit first. Each draw starts on a
/// fresh word even if the previous draw used only part of its last word.
fn sampled_signs(diffs: &[f64], rng: &mut ChaCha20Rng) -> impl Iterator<Item = (f64, bool)> {
    diffs.chunks(64).flat_map(move |chunk| {
        let signs = rng.next_u64();
        chunk
            .iter()
            .enumerate()
            .map(move |(bit, &d)| (d, signs & (1 << bit) != 0))
    })
}

struct DecisionIntervals {
    alpha: f64,
    superiority: Option<(f64, f64)>,
    tost: Option<(f64, f64)>,
}

/// Computes exact paired-block sign-flip test-inversion confidence intervals
/// (`95%` superiority at `tail_alpha = 0.025` and `90%` TOST at `tail_alpha = 0.05`).
#[must_use]
pub fn sign_flip_inversion_ci(
    diffs: &[f64],
    tail_alpha: f64,
    hypotheses: usize,
    alpha: f64,
    seed: u64,
) -> Option<(f64, f64)> {
    SignFlipInversion::new(diffs, hypotheses, alpha, seed).interval(tail_alpha)
}

/// Share one sample across all interval levels for a given pair.
enum SignFlipInversion {
    ExactDiffs(Vec<f64>),
    SampledMeans { means: Vec<f64>, draws: usize },
    Unavailable,
}

impl SignFlipInversion {
    fn new(diffs: &[f64], hypotheses: usize, alpha: f64, seed: u64) -> Self {
        let finite: Vec<_> = diffs.iter().copied().filter(|d| d.is_finite()).collect();
        if finite.len() <= EXACT_SIGN_FLIP_MAX_BLOCKS {
            Self::ExactDiffs(finite)
        } else if let Some(draws) = feasible_resamples(hypotheses, alpha) {
            Self::SampledMeans {
                means: mc_sign_flip_subset_means(&finite, draws, seed),
                draws,
            }
        } else {
            Self::Unavailable
        }
    }

    fn interval(&self, tail: f64) -> Option<(f64, f64)> {
        if !(0.0 < tail && tail < 0.5) {
            return None;
        }
        match self {
            Self::ExactDiffs(diffs) if diffs.is_empty() => None,
            Self::ExactDiffs(diffs) => exact_sign_flip_ci_exhaustive(diffs, tail),
            Self::SampledMeans { means, draws } => select_mc_inversion_ci(means, *draws, tail),
            Self::Unavailable => None,
        }
    }

    /// Retain the marginal intervals for readers, including the 95% release
    /// diagnostic. A test of zero effect cannot protect a claim at either
    /// practical margin. Invert those tests at the Bonferroni level for the
    /// entire planned family, including unavailable pairs and withheld rows.
    fn record_intervals(&self, comp: &mut StandingComparison, alpha: f64) -> DecisionIntervals {
        let ci95 = self.interval(0.025);
        let tost90 = self.interval(0.05);
        comp.ci95_log_low = ci95.map(|(lo, _)| lo);
        comp.ci95_log_high = ci95.map(|(_, hi)| hi);
        comp.tost90_log_low = tost90.map(|(lo, _)| lo);
        comp.tost90_log_high = tost90.map(|(_, hi)| hi);

        let (superiority, tost) = match alpha {
            0.05 => (ci95, tost90),
            _ => (self.interval(alpha / 2.0), self.interval(alpha)),
        };
        DecisionIntervals {
            alpha,
            superiority,
            tost,
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "exact permutation counts (<= 2^20) fit cleanly in f64 and u64"
)]
pub(crate) fn exact_inversion_target(n: usize, tail_alpha: f64) -> Option<u64> {
    if n > EXACT_SIGN_FLIP_MAX_BLOCKS || !(0.0 < tail_alpha && tail_alpha < 0.5) {
        return None;
    }
    let total = 1u64 << n;
    let reject_max = (tail_alpha * total as f64 + 1e-12).floor() as u64;
    (reject_max >= 1).then_some(reject_max + 1)
}

fn exact_sign_flip_ci_exhaustive(diffs: &[f64], tail_alpha: f64) -> Option<(f64, f64)> {
    let target = exact_inversion_target(diffs.len(), tail_alpha)?;
    let min = diffs.iter().copied().fold(f64::INFINITY, f64::min);
    let max = diffs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let span = max - min;
    if span <= 1e-15 {
        return Some((min, max));
    }

    // A nonempty subset has mean <= theta iff its sum after shifting by
    // theta is <= 0. The target already includes the empty subset's tie.
    let mut sums = HalfSums::default();
    let mut lower_bound = |values: &[f64], start: f64, end: f64| {
        let mut lo = start - span * 1e-12 - 1e-12;
        let mut hi = end;
        for _ in 0..56 {
            let theta = f64::midpoint(lo, hi);
            let tolerance = sign_flip_tolerance(values, theta);
            if sums.count_le(values, tolerance, |d| (0.0, d - theta)) >= target {
                hi = theta;
            } else {
                lo = theta;
            }
        }
        hi.clamp(start, end)
    };
    let low = lower_bound(diffs, min, max);
    let negated: Vec<_> = diffs.iter().map(|&d| -d).collect();
    let high = -lower_bound(&negated, -max, -min);
    Some((low.min(high), low.max(high)))
}

/// Meet-in-the-middle storage reused across both tails of an interval.
#[derive(Default)]
struct HalfSums {
    left: Vec<f64>,
    right: Vec<f64>,
}

impl HalfSums {
    /// Each value contributes one of two terms (either sign, or omit/include).
    /// Enumerate each half separately to keep at most `2^10` sums per side.
    fn count_le(&mut self, values: &[f64], limit: f64, terms: impl Fn(f64) -> (f64, f64)) -> u64 {
        let (left, right) = values.split_at(values.len() / 2);
        for (half, sums) in [(left, &mut self.left), (right, &mut self.right)] {
            sums.clear();
            sums.reserve(1 << half.len());
            sums.push(0.0);
            for &value in half {
                let (a, b) = terms(value);
                for i in 0..sums.len() {
                    let base = sums[i];
                    sums[i] = base + a;
                    sums.push(base + b);
                }
            }
            sums.sort_unstable_by(f64::total_cmp);
        }

        // The eligible right prefix only shrinks as the left sum increases.
        let mut count = 0u64;
        let mut end = self.right.len();
        for &a in &self.left {
            while end > 0 && a + self.right[end - 1] > limit {
                end -= 1;
            }
            if end == 0 {
                break;
            }
            count += end as u64;
        }
        count
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "subset sizes stay small and convert cleanly to f64"
)]
fn mc_sign_flip_subset_means(diffs: &[f64], resamples: usize, seed: u64) -> Vec<f64> {
    let mut rng = rng_from_u64(seed ^ 0x9E37_79B9_7F4A_7C15);
    let mut means = Vec::with_capacity(resamples);
    for _ in 0..resamples {
        let mut sum = 0.0_f64;
        let mut count = 0usize;
        for (d, selected) in sampled_signs(diffs, &mut rng) {
            if selected {
                sum += d;
                count += 1;
            }
        }
        if count > 0 {
            means.push(sum / count as f64);
        }
    }
    means.sort_by(f64::total_cmp);
    means
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Monte Carlo order-statistic indices are small positive integers"
)]
fn select_mc_inversion_ci(
    sorted_means: &[f64],
    draws: usize,
    tail_alpha: f64,
) -> Option<(f64, f64)> {
    // The empty subset has no mean. It leaves every sign unchanged and
    // ties the observed statistic for every shift in both one-sided tests.
    let identities = draws - sorted_means.len();
    let reject_max = (tail_alpha * (1 + draws) as f64 + 1e-12).floor() as usize;
    let k = reject_max.checked_sub(identities)?;
    if k == 0 || k > sorted_means.len() / 2 {
        return None;
    }
    let low = sorted_means[k - 1];
    let high = sorted_means[sorted_means.len() - k];
    Some((low.min(high), low.max(high)))
}

fn rng_from_u64(seed: u64) -> ChaCha20Rng {
    let mut seed_bytes = [0u8; 32];
    seed_bytes[..8].copy_from_slice(&seed.to_le_bytes());
    ChaCha20Rng::from_seed(seed_bytes)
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

    if n <= EXACT_SIGN_FLIP_MAX_BLOCKS {
        let extreme = HalfSums::default().count_le(&ranks, w_obs + 1e-9, |rank| (0.0, rank));
        let total = 1u64 << n;
        let p = (2.0 * extreme as f64 / total as f64).min(1.0);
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
    family_hypotheses: usize,
) {
    // Collect indices of testable comparisons that carry a raw p-value.
    let testable: Vec<usize> = results
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            !matches!(
                c.verdict,
                StandingVerdict::Invalidated | StandingVerdict::Unreliable
            ) && c.blocks_total >= MIN_EXPLORATORY_BLOCKS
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

        let m = family_hypotheses.max(ordered.len());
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
                let observed_m = ordered.len();
                for (rev_i, &idx) in ordered.iter().rev().enumerate() {
                    let rank = observed_m - rev_i;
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

    for comp in results {
        if !matches!(
            comp.verdict,
            StandingVerdict::Ahead | StandingVerdict::Behind
        ) {
            continue;
        }
        let adj_p = comp.adjusted_p_value.unwrap_or(1.0);
        let _ = write!(comp.reason, ", p_adj={adj_p:.4}");
        if adj_p >= config.alpha {
            comp.verdict = StandingVerdict::Inconclusive;
            let _ = write!(comp.reason, " >= {}", config.alpha);
        }
    }
}

fn assign_practical_verdict(
    comp: &mut StandingComparison,
    intervals: &DecisionIntervals,
    bounds: LiteralMarginBounds,
    execution_class: ExecutionClass,
) {
    if comp.blocks_total < comp.confirmatory_block_floor {
        comp.verdict = StandingVerdict::Inconclusive;
        comp.publishable = false;
        if execution_class == ExecutionClass::DevIsolated {
            comp.exploratory = true;
            comp.reason = format!(
                "exploratory dev-isolated run clamped to inconclusive: observed B={} < confirmatory floor {} (non-publishable)",
                comp.blocks_total, comp.confirmatory_block_floor
            );
        } else {
            comp.reason = format!(
                "insufficient_blocks: observed B={} < confirmatory floor {} (ceil(log2(2m / alpha)))",
                comp.blocks_total, comp.confirmatory_block_floor
            );
        }
        return;
    }

    let DecisionIntervals {
        alpha,
        superiority: Some((ci_lo, ci_hi)),
        tost: Some((tost_lo, tost_hi)),
    } = *intervals
    else {
        comp.verdict = StandingVerdict::Inconclusive;
        comp.publishable = false;
        comp.reason = format!(
            "insufficient sign-flip tail resolution on completed pairs for alpha={:.4e}",
            intervals.alpha
        );
        return;
    };

    // Both one-sided tests must pass and completion counts must match.
    if bounds.is_within_rope(tost_lo, tost_hi) && comp.candidate_blocks_ok == comp.rival_blocks_ok {
        comp.verdict = StandingVerdict::Equivalent;
        comp.reason = format!(
            "TOST CI (one-sided alpha={alpha:.4e}) [{tost_lo:.4}, {tost_hi:.4}] lies within literal {:.1}% ROPE [{:.4}, {:.4}]",
            bounds.margin * 100.0,
            bounds.favorable_log_low,
            bounds.favorable_log_high,
        );
        return;
    }

    // Completion parity also binds the faster arm in either direction (#4788).
    let completion = |ok, rate: Option<f64>| {
        let mut label = format!("{ok}/{}", comp.blocks_total);
        if let Some(rate) = rate {
            let _ = write!(label, " ({:.1}%)", rate * 100.0);
        }
        label
    };
    if bounds.exceeds_ahead_margin(ci_lo) {
        if comp.candidate_blocks_ok < comp.rival_blocks_ok {
            comp.verdict = StandingVerdict::Inconclusive;
            comp.reason = format!(
                "blocked ahead verdict: candidate completion {} < rival completion {}",
                completion(comp.candidate_blocks_ok, comp.candidate_completion_rate),
                completion(comp.rival_blocks_ok, comp.rival_completion_rate),
            );
            return;
        }
        comp.verdict = StandingVerdict::Ahead;
        comp.reason = format!(
            "CI (alpha={alpha:.4e}) [{ci_lo:.4}, {ci_hi:.4}] > literal +{:.1}% ROPE ({:.4})",
            bounds.margin * 100.0,
            bounds.favorable_log_high,
        );
        return;
    }

    if bounds.exceeds_behind_margin(ci_hi) {
        if comp.rival_blocks_ok < comp.candidate_blocks_ok {
            comp.verdict = StandingVerdict::Inconclusive;
            comp.reason = format!(
                "blocked behind verdict: rival completion {} < candidate completion {}",
                completion(comp.rival_blocks_ok, comp.rival_completion_rate),
                completion(comp.candidate_blocks_ok, comp.candidate_completion_rate),
            );
            return;
        }
        comp.verdict = StandingVerdict::Behind;
        comp.reason = format!(
            "CI (alpha={alpha:.4e}) [{ci_lo:.4}, {ci_hi:.4}] < literal -{:.1}% ROPE ({:.4})",
            bounds.margin * 100.0,
            bounds.favorable_log_low,
        );
        return;
    }

    comp.verdict = StandingVerdict::Inconclusive;
    comp.reason = format!(
        "CI (alpha={alpha:.4e}) [{ci_lo:.4}, {ci_hi:.4}] overlaps literal {:.1}% ROPE [{:.4}, {:.4}] and TOST with completion parity did not establish equivalence",
        bounds.margin * 100.0,
        bounds.favorable_log_low,
        bounds.favorable_log_high,
    );
}

#[expect(clippy::cast_precision_loss, reason = "sample counts stay small")]
fn mean_opt(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(values.iter().sum::<f64>() / values.len() as f64)
}

fn derive_cell_seed(scope: &CellScopeKey, candidate: &str, rival: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let feed = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
        *h ^= 0xff;
    };
    feed(&mut hash, scope.experiment.as_bytes());
    feed(&mut hash, scope.family.as_bytes());
    feed(&mut hash, scope.host_hard_hash.as_bytes());
    feed(&mut hash, scope.lifecycle.label().as_bytes());
    feed(&mut hash, scope.workload_digest.as_bytes());
    if let Some(size) = scope.workload_size {
        feed(&mut hash, &size.to_le_bytes());
    }
    if let Some(sp) = &scope.settings_profile {
        feed(&mut hash, sp.as_bytes());
    }
    feed(&mut hash, scope.compile_axis.label().as_bytes());
    feed(&mut hash, scope.guarantee_axis.label().as_bytes());
    feed(&mut hash, &scope.concurrency.to_le_bytes());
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

    use super::StandingVerdict::{Ahead, Behind, Equivalent, Inconclusive, Unreliable};
    use super::*;
    use crate::competitor::LifecycleKind;
    use crate::trial_schema::{LAYER3_TRIAL_SCHEMA_VERSION, PairingKey};
    use crate::types::{CpuUsage, MemorySample, Metric, NetworkLatencyProfile, ProcessTreeUsage};
    use crate::views::{CostValue, evaluate_fixed_rate_work};

    /// Paired differences few enough to count every sign pattern and subset.
    /// `xtask/src/chromium/perf_delta.rs` tests its own sign-flip code on the
    /// same ones, so the two cannot drift apart.
    const SHARED_DIFFS: [f64; 8] = [-2.0, 0.0, 1.0, 1.0, 2.0, 3.0, 5.0, 6.0];

    #[test]
    fn sign_flip_p_is_the_share_of_the_shared_vectors_signs_at_least_as_extreme() {
        let p = exact_sign_flip_p(&SHARED_DIFFS, 1, 0.05, 0).unwrap();

        // 24 of the 256 sign patterns reach the observed absolute sum.
        assert!((p - 24.0 / 256.0).abs() < f64::EPSILON, "p = {p}");
    }

    /// The ends are the sixth and the twelfth mean from each end of the 255
    /// nonempty subsets.
    #[rstest]
    #[case::tail_of_a_fortieth(0.025, (-1.0 / 3.0, 13.0 / 3.0))]
    #[case::tail_of_a_twentieth(0.05, (0.25, 3.75))]
    fn sign_flip_interval_ends_on_the_shared_vectors_subset_means(
        #[case] tail: f64,
        #[case] expected: (f64, f64),
    ) {
        let (low, high) =
            sign_flip_inversion_ci(&SHARED_DIFFS, tail, 1, 0.05, 0).expect("a finite interval");

        assert!(
            (low - expected.0).abs() < 1e-12 && (high - expected.1).abs() < 1e-12,
            "interval = {low}..{high}"
        );
    }

    #[test]
    fn sign_flip_interval_of_equal_differences_is_that_difference_past_the_exact_limit() {
        // Every subset has the same mean, whatever subsets are drawn.
        let interval = sign_flip_inversion_ci(&[2.0; 21], 0.025, 1, 0.05, 0);

        assert_eq!(interval, Some((2.0, 2.0)));
    }

    // Place the nonzero differences on both sides of the 64-bit draw boundary.
    const LONG_DIFFS: [f64; 65] = {
        let mut diffs = [0.0; 65];
        diffs[0] = 1.0;
        diffs[63] = -2.0;
        diffs[64] = 4.0;
        diffs
    };

    #[test]
    fn sampled_sign_flip_p_preserves_the_seeded_draws_across_words() {
        // Of 9,999 draws with seed 42, only 2,472 give |sum| = 1.
        // The other 7,527 reach the observed |sum| of 3.
        let p = exact_sign_flip_p(&LONG_DIFFS, 1, 0.05, 42);
        assert_eq!(p, Some(0.7528));
    }

    #[test]
    fn sampled_interval_counts_selected_zero_differences_across_words() {
        // In the independently seeded interval stream the 250th subset
        // from each end includes 29 blocks, including the selected zeros.
        let interval = sign_flip_inversion_ci(&LONG_DIFFS, 0.025, 1, 0.05, 42);
        assert_eq!(interval, Some((-2.0 / 29.0, 5.0 / 29.0)));
    }

    #[rstest]
    #[case::one_event(0.000_005, None)]
    #[case::two_events(0.000_010, Some((2.0, 2.0)))]
    fn identity_permutations_count_as_ties_in_both_interval_tails(
        #[case] tail: f64,
        #[case] expected: Option<(f64, f64)>,
    ) {
        // Draw 160,481 is the identity in this 200,000-draw stream. All
        // shifts therefore have at least two extreme events including
        // the observed statistic, so a one-event tail cannot be inverted.
        let diffs = [2.0; 21];
        assert_eq!(
            sign_flip_inversion_ci(&diffs, tail, 5_000, 0.05, 1),
            expected
        );
    }

    #[test]
    fn stand_alone_sign_flip_tests_decline_an_infeasible_sample() {
        let diffs = [1.0; 21];
        assert_eq!(exact_sign_flip_p(&diffs, 26_215, 0.05, 1), None);
        assert_eq!(sign_flip_inversion_ci(&diffs, 0.025, 26_215, 0.05, 1), None);
    }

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
                workload_digest: format!("workload-{family}"),
                workload_size: None,
                allocator: None,
                settings_profile: None,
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
            network_profile: crate::types::NetworkLatencyProfile::None,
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
            client_usage: None,
            external_service_charge_usd: None,
            surviving_children: 0,
            open_loop: None,
            latency_histogram: None,
            invalidation: InvalidationState::Valid,
            archived: false,
            archived_at_utc: None,
            redo_generation: 0,
            redo_seed: None,
            redo_reason: None,
            extraction_f1: None,
            extraction_rouge_lsum: None,
            collie_actions: None,
            delivery_timing: None,
            witness_eligibility: crate::types::WitnessEligibility::Eligible,
            rendered_lifetime: None,
            action_witness: None,
            provenance: None,
            antibot_w8: None,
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

    fn near_margin(family: &str, boundary: f64, direction: f64) -> Vec<Layer3TrialRecord> {
        // Of the 4096 sign patterns, 56 reach the observed one-sided shift
        // at the boundary. All 16 subsets of the four opposing blocks count,
        // plus one of eight favorable blocks and at least three opposing (8 × 5).
        (0..12)
            .flat_map(|block| {
                let offset = direction * if block < 8 { 0.026 } else { -0.010 };
                [
                    make_single_task_block(family, "foxhound", block, boundary * offset.exp()),
                    make_single_task_block(family, "spider", block, 100.0),
                ]
            })
            .collect()
    }

    #[rstest]
    #[case::upper_tost(105.0, -1.0, StandingVerdict::Equivalent)]
    #[case::lower_tost(95.0, 1.0, StandingVerdict::Equivalent)]
    #[case::ahead(105.0, 1.0, StandingVerdict::Ahead)]
    #[case::behind(95.0, -1.0, StandingVerdict::Behind)]
    fn practical_decisions_account_for_the_campaign_size(
        #[case] boundary: f64,
        #[case] direction: f64,
        #[case] isolated: StandingVerdict,
    ) {
        let config = PairedStatsConfig::confirmatory("foxhound");
        let mut records = near_margin("a", boundary, direction);
        let single = compare_paired_blocks(&records, &config);
        assert_eq!(single[0].verdict, isolated);

        // 56/4096 is above 0.05/4. The adjusted zero-effect test still
        // passes, so using only that test cannot protect a practical claim.
        for family in ["b", "c", "d"] {
            records.extend(near_margin(family, boundary, direction));
        }
        let campaign = compare_paired_blocks(&records, &config);
        assert_eq!(campaign.len(), 4);
        assert!(campaign.iter().all(|c| c.adjusted_p_value.unwrap() < 0.05));
        assert_eq!(campaign[0].ci95_log_low, single[0].ci95_log_low);
        assert_eq!(campaign[0].tost90_log_high, single[0].tost90_log_high);
        assert_eq!(
            campaign.iter().map(|c| c.verdict).collect::<Vec<_>>(),
            [StandingVerdict::Inconclusive; 4]
        );
    }

    #[rstest]
    #[case::tost_at_half_alpha(0.025, 1, -1.0, StandingVerdict::Equivalent)]
    #[case::tost_at_strict_alpha(0.01, 1, -1.0, StandingVerdict::Inconclusive)]
    #[case::prespecified_tost(0.05, 2, -1.0, StandingVerdict::Equivalent)]
    #[case::prespecified_direction(0.05, 2, 1.0, StandingVerdict::Inconclusive)]
    #[case::prespecified_tost_exceeds_alpha(0.05, 4, -1.0, StandingVerdict::Inconclusive)]
    fn claim_decisions_use_the_declared_alpha_and_prespecified_family(
        #[case] alpha: f64,
        #[case] hypotheses: usize,
        #[case] direction: f64,
        #[case] expected: StandingVerdict,
    ) {
        let rows = near_margin("raw", 105.0, direction);
        let manifest = ClaimsManifest {
            claims: vec![raw_claim()],
            planned_blocks: Vec::new(),
        };
        let mut config =
            PairedStatsConfig::confirmatory("foxhound").with_expected_hypotheses(hypotheses);
        config.alpha = alpha;
        let result = compare_campaign_claims(&rows, &manifest, &config).unwrap();
        assert_eq!(result[0].verdict, expected);
    }

    fn monte_carlo_rows() -> Vec<Layer3TrialRecord> {
        (0..21)
            .flat_map(|b| {
                [
                    make_single_task_block("raw", "foxhound", b, 150.0),
                    make_single_task_block("raw", "spider", b, 100.0),
                ]
            })
            .collect()
    }

    #[test]
    fn monte_carlo_resolves_both_tails_for_large_campaigns() {
        let config = PairedStatsConfig::confirmatory("foxhound").with_expected_hypotheses(1000);
        let result = compare_paired_blocks(&monte_carlo_rows(), &config);
        assert_eq!(
            result[0].verdict,
            StandingVerdict::Ahead,
            "{}",
            result[0].reason
        );
    }

    #[rstest]
    #[case::over_budget(26_215, 0.05)]
    #[case::tiny_alpha(1, f64::MIN_POSITIVE)]
    #[case::hypothesis_overflow(usize::MAX, 0.05)]
    fn infeasible_monte_carlo_resolution_cannot_produce_a_claim(
        #[case] hypotheses: usize,
        #[case] alpha: f64,
    ) {
        let mut config =
            PairedStatsConfig::confirmatory("foxhound").with_expected_hypotheses(hypotheses);
        config.alpha = alpha;
        let results = compare_paired_blocks(&monte_carlo_rows(), &config);
        let cell = &results[0];
        assert_eq!(cell.verdict, StandingVerdict::Inconclusive);
        assert!(!cell.publishable);
        assert_eq!(cell.raw_p_value, None);
        assert_eq!(cell.adjusted_p_value, None);
        assert_eq!(cell.ci95_log_low, None);
        assert_eq!(cell.ci95_log_high, None);
        assert_eq!(cell.effect_ratio_geomean, None);
    }

    #[rstest]
    #[case::zero(0.0)]
    #[case::nonfinite(f64::NAN)]
    #[case::one(1.0)]
    fn invalid_campaign_alpha_cannot_become_a_valid_per_claim_threshold(#[case] alpha: f64) {
        let mut config = PairedStatsConfig::confirmatory("foxhound").with_expected_hypotheses(4);
        config.alpha = alpha;
        let result = compare_paired_blocks(&raw_pairs(), &config);
        assert_eq!(result[0].verdict, StandingVerdict::Inconclusive);
        assert!(!result[0].publishable);
        assert_eq!(result[0].raw_p_value, None);
        assert_eq!(result[0].adjusted_p_value, None);
        assert_eq!(result[0].ci95_log_low, None);
        assert_eq!(result[0].ci95_log_high, None);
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

        let holm_cfg = PairedStatsConfig::confirmatory("foxhound");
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
        let cfg = PairedStatsConfig::confirmatory("foxhound");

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
            let cfg = PairedStatsConfig::confirmatory("foxhound");
            let comps = compare_paired_blocks(&records, &cfg);
            prop_assert_eq!(comps.len(), 1);
            let comp = &comps[0];

            let raw_p = comp.raw_p_value.expect("raw_p_value present");
            let adj_p = comp.adjusted_p_value.expect("adjusted_p_value present");
            prop_assert!(raw_p.is_finite() && raw_p > 0.0 && raw_p <= 1.0);
            prop_assert!(adj_p.is_finite() && adj_p > 0.0 && adj_p <= 1.0);
            prop_assert!(
                (comp.hodges_lehmann_log_ratio.expect("hl") - hl_ab).abs() < 1e-11,
                "compare_paired_blocks HL mismatch"
            );
            prop_assert!(
                (comp.wilcoxon_p_value.expect("wilcoxon") - p_ab).abs() < 1e-11,
                "compare_paired_blocks Wilcoxon mismatch"
            );
            let tost90_low = comp.tost90_log_low.expect("tost90_low");
            let tost90_high = comp.tost90_log_high.expect("tost90_high");
            prop_assert!(tost90_low <= tost90_high + 1e-12);
            if pairs.len() >= 6 {
                let ci95_low = comp.ci95_log_low.expect("ci95_low");
                let ci95_high = comp.ci95_log_high.expect("ci95_high");
                prop_assert!(ci95_low <= tost90_low + 1e-12);
                prop_assert!(tost90_high <= ci95_high + 1e-12);
            }
        }
    }

    #[test]
    fn exact_sign_flip_all_same_sign_small_sample_and_phipson_smyth_never_emit_zero_p() {
        // n = 5..=20: exhaustive 2^n enumeration yields exact 2 / 2^n > 0.0.
        for n in [5_u32, 6, 8, 12, 20] {
            let diffs = vec![0.25_f64; n as usize];
            let p = exact_sign_flip_p(&diffs, 1, 0.05, 42).expect("p");
            let expected = 2.0 / f64::from(1_u32 << n);
            assert!(
                p > 0.0 && (p - expected).abs() < 1e-15,
                "n={n}: expected exact 2/2^n = {expected}, got {p}"
            );
        }

        // n = 25 (> 20) uses Phipson-Smyth (1 + b) / (1 + R).
        let diffs_25 = vec![0.35_f64; 25];
        let p_25_m1 = exact_sign_flip_p(&diffs_25, 1, 0.05, 7).expect("p_25_m1");
        let expected_min_r1 = monte_carlo_resamples_for(1, 0.05);
        assert!(expected_min_r1 >= 9_999);
        let min_r1_f64 = f64::from(u32::try_from(expected_min_r1).expect("fits u32"));
        assert!(
            p_25_m1 >= 1.0 / (1.0 + min_r1_f64) - 1e-15 && p_25_m1 > 0.0,
            "Phipson-Smyth p must be strictly positive, got {p_25_m1}"
        );

        // Both tails need 2m / alpha = 40,000 draws for m = 1000.
        let r_m1000 = monte_carlo_resamples_for(1_000, 0.05);
        assert!(
            r_m1000 >= 40_000,
            "expected R >= 40,000 for m=1000, alpha=0.05, got {r_m1000}"
        );
    }

    #[rstest]
    #[case::n6(6_u32, 250_u32, 0x4444_0006_u64)]
    #[case::n12(12_u32, 250_u32, 0x4444_0012_u64)]
    #[case::n25(25_u32, 120_u32, 0x4444_0025_u64)]
    fn null_type_i_error_controlled_across_block_counts(
        #[case] blocks: u32,
        #[case] replicates: u32,
        #[case] seed: u64,
    ) {
        let mut rng = ChaCha20Rng::seed_from_u64(seed);
        let cfg = PairedStatsConfig::confirmatory("foxhound");
        let mut false_positives = 0_u32;
        let mut raw_p_rejections = 0_u32;

        for _ in 0..replicates {
            let mut rows = Vec::with_capacity((blocks as usize) * 2);
            for b in 0..blocks {
                let lr = 0.05 * next_standard_normal(&mut rng);
                rows.push(make_single_task_block(
                    "raw",
                    "foxhound",
                    b,
                    100.0 * lr.exp(),
                ));
                rows.push(make_single_task_block("raw", "spider", b, 100.0));
            }
            let res = compare_paired_blocks(&rows, &cfg);
            assert_eq!(res.len(), 1);
            let raw_p = res[0].raw_p_value.expect("raw_p");
            assert!(raw_p > 0.0 && raw_p <= 1.0);
            if raw_p < 0.05 {
                raw_p_rejections += 1;
            }
            if matches!(
                res[0].verdict,
                StandingVerdict::Ahead | StandingVerdict::Behind
            ) {
                false_positives += 1;
            }
        }

        let fp_rate = f64::from(false_positives) / f64::from(replicates);
        let raw_rate = f64::from(raw_p_rejections) / f64::from(replicates);
        assert!(
            fp_rate <= 0.05,
            "n={blocks}: Standing Type I error exceeded 0.05: {fp_rate:.3} ({false_positives}/{replicates})"
        );
        assert!(
            raw_rate <= 0.09,
            "n={blocks}: raw sign-flip Type I error drifted above MC tolerance: {raw_rate:.3} ({raw_p_rejections}/{replicates})"
        );
    }

    #[rstest::rstest]
    #[case::ahead(200.0, false, 12, Ahead, Inconclusive, false)]
    #[case::behind(50.0, false, 12, Behind, Inconclusive, false)]
    #[case::equivalent(100.0, false, 12, Equivalent, Inconclusive, false)]
    #[case::higher_variance(200.0, true, 18, Ahead, Inconclusive, false)]
    #[case::ready(200.0, true, 12, Ahead, Ahead, true)]
    fn immediate_verdict_requires_calibration_and_its_block_count(
        #[case] rate: f64,
        #[case] calibrated: bool,
        #[case] required: u32,
        #[case] original: StandingVerdict,
        #[case] expected: StandingVerdict,
        #[case] ready: bool,
    ) {
        let config = crate::calibration::CalibrationConfig {
            calibrated,
            blocks: required,
            aa_replicates_tested: Some(299),
            aa_false_positives: Some(0),
            aa_zero_false_positives_met: Some(true),
            variance_blocks: Some(required),
            ..load_builtin_calibration()
        };
        let trials = (0..12)
            .flat_map(|block| {
                [
                    make_single_task_block("raw", "foxhound", block, rate),
                    make_single_task_block("raw", "spider", block, 100.0),
                ]
            })
            .collect::<Vec<_>>();
        let mut results =
            compare_paired_blocks(&trials, &PairedStatsConfig::confirmatory("foxhound"));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].verdict, original);
        assert_eq!(apply_campaign_calibration(&mut results, 12, &config), ready);
        let standing = &results[0];
        assert_eq!(standing.publishable, ready);
        assert_eq!(standing.candidate_blocks_ok, 12);
        assert_eq!(standing.rival_blocks_ok, 12);
        assert_eq!(standing.exploratory, !ready);
        assert_eq!(standing.verdict, expected);
        assert_eq!(standing.adjusted_p_value.is_some(), ready);
    }

    #[test]
    fn confirmatory_floor_and_dev_isolated_exploratory_clamping() {
        assert_eq!(confirmatory_block_floor(1, 0.05), 6);
        assert_eq!(confirmatory_block_floor(100, 0.05), 12);
        assert_eq!(DEFAULT_CONFIRMATORY_BLOCKS, 12);

        // 8 blocks with m = 20 pre-registered hypotheses (floor = ceil(log2(800)) = 10 > 8):
        // dev-isolated run with 5 <= n < floor is tagged exploratory/non-publishable and clamped Inconclusive.
        let mut rows = Vec::new();
        for b in 0..8_u32 {
            rows.push(make_single_task_block("raw", "foxhound", b, 200.0));
            rows.push(make_single_task_block("raw", "spider", b, 100.0));
        }
        let dev_cfg =
            PairedStatsConfig::exploratory_dev_isolated("foxhound").with_expected_hypotheses(20);
        let dev_res = compare_paired_blocks(&rows, &dev_cfg);
        assert_eq!(dev_res.len(), 1);
        assert_eq!(dev_res[0].confirmatory_block_floor, 10);
        assert!(dev_res[0].exploratory);
        assert!(!dev_res[0].publishable);
        assert_eq!(dev_res[0].verdict, StandingVerdict::Inconclusive);

        let conf_cfg = PairedStatsConfig::confirmatory("foxhound").with_expected_hypotheses(20);
        let conf_res = compare_paired_blocks(&rows, &conf_cfg);
        assert!(!conf_res[0].exploratory);
        assert!(!conf_res[0].publishable);
        assert_eq!(conf_res[0].verdict, StandingVerdict::Inconclusive);
    }

    fn raw_claim() -> PreRegisteredClaim {
        PreRegisteredClaim {
            id: None,
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "spider".to_owned(),
            family: "raw".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 4,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: None,
            workload_digest: None,
            lifecycle: None,
            host_hard_hash: None,
            settings_profile: None,
            candidate_allocator: None,
            rival_allocator: None,
            candidate_build: None,
            rival_build: None,
        }
    }

    fn raw_pairs() -> Vec<Layer3TrialRecord> {
        (0..10)
            .flat_map(|b| {
                [
                    make_single_task_block("raw", "foxhound", b, 200.0),
                    make_single_task_block("raw", "spider", b, 100.0),
                ]
            })
            .collect()
    }

    #[rstest]
    #[case::rival_at_limit("foxhound", "spider", 2, 10, 8, Ahead, true)]
    #[case::candidate_at_limit("spider", "foxhound", 2, 8, 10, Behind, true)]
    #[case::rival_over_limit("foxhound", "spider", 3, 10, 7, Unreliable, false)]
    #[case::candidate_over_limit("spider", "foxhound", 3, 7, 10, Unreliable, false)]
    fn reliability_threshold_is_symmetric_and_strictly_over_one_fifth(
        #[case] candidate: &str,
        #[case] rival: &str,
        #[case] failures: usize,
        #[case] candidate_ok: usize,
        #[case] rival_ok: usize,
        #[case] verdict: StandingVerdict,
        #[case] tested: bool,
    ) {
        let mut rows = raw_pairs();
        for record in rows
            .iter_mut()
            .filter(|r| r.key.arm == "spider")
            .take(failures)
        {
            record.timed_out = true;
        }
        let result = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory(candidate));
        assert_eq!(result.len(), 1);
        let comparison = &result[0];
        assert_eq!(comparison.candidate_arm, candidate);
        assert_eq!(comparison.rival_arm, rival);
        assert_eq!(comparison.candidate_blocks_ok, candidate_ok);
        assert_eq!(comparison.rival_blocks_ok, rival_ok);
        assert_eq!(comparison.verdict, verdict);
        assert_eq!(comparison.adjusted_p_value.is_some(), tested);
    }

    #[test]
    fn allocator_variants_compare_separately_and_never_inflate_rates() {
        let config = PairedStatsConfig::confirmatory("foxhound");
        let mut rows = raw_pairs();
        let mut controls = Vec::new();
        for record in rows.iter_mut().filter(|r| r.key.arm == "spider") {
            record.key.allocator = Some("jemalloc".to_owned());
            let mut control = record.clone();
            control.key.allocator = Some("mimalloc".to_owned());
            control.window_ms *= 2.0;
            controls.push(control);
        }
        rows.extend(controls);
        let direct = compare_paired_blocks(&rows, &config);
        assert_eq!(direct.len(), 2);
        for (pair, expected) in direct.iter().zip([100.0, 50.0]) {
            assert!((pair.rival_absolute.expect("observed variant") - expected).abs() < 1e-9);
            assert_eq!(pair.blocks_total, 10);
        }
        let manifest = ClaimsManifest {
            claims: ["jemalloc", "mimalloc"]
                .into_iter()
                .map(|name| PreRegisteredClaim {
                    rival_allocator: Some(name.to_owned()),
                    ..raw_claim()
                })
                .collect(),
            planned_blocks: rows
                .iter()
                .filter(|record| record.key.arm == "foxhound")
                .map(Layer3TrialRecord::planned_block_join_key)
                .collect(),
        };
        let claimed = compare_campaign_claims(&rows, &manifest, &config).expect("all variants");
        for (observed, registered) in direct.iter().zip(&claimed) {
            assert_eq!(observed.rival_allocator, registered.rival_allocator);
            assert_eq!(observed.adjusted_p_value, registered.adjusted_p_value);
            assert_eq!(observed.rival_absolute, registered.rival_absolute);
        }
    }

    #[test]
    fn duplicate_tasks_never_contribute_to_views_or_absolute_rates() {
        let config = PairedStatsConfig::confirmatory("foxhound");
        let mut rows = raw_pairs();
        rows.push(rows[1].clone());
        let comparisons = compare_paired_blocks(&rows, &config);
        assert_eq!(comparisons[0].verdict, StandingVerdict::Invalidated);
        assert_eq!(comparisons[0].rival_absolute, None);
        assert_eq!(comparisons[0].candidate_absolute, None);
        assert!(matches!(
            crate::views::build_views(&rows, &config.rate_card),
            Err(crate::schema::MicroError::InvalidArgument(_))
        ));
    }

    #[test]
    fn descriptive_rows_are_visible_only_in_their_own_views() {
        let config = PairedStatsConfig::confirmatory("foxhound");
        let mut rows = raw_pairs();
        let expected = compare_paired_blocks(&rows, &config);
        let audit = crate::views::audit_trials_provenance(&rows, ExecutionClass::StrictExclusive);
        let mut diagnostic = rows[0].clone();
        diagnostic.provenance = Some(crate::types::TrialProvenance {
            descriptive_reason: Some("no compatible rival".to_owned()),
            ..Default::default()
        });
        rows.push(diagnostic);
        let mut peer = rows[1].clone();
        peer.key.settings_profile = Some("descriptive/matched".to_owned());
        rows.push(peer);
        assert_eq!(compare_paired_blocks(&rows, &config), expected);
        let manifest = ClaimsManifest {
            claims: vec![raw_claim()],
            planned_blocks: Vec::new(),
        };
        assert!(compare_campaign_claims(&rows, &manifest, &config).is_ok());
        assert_eq!(
            crate::views::audit_trials_provenance(&rows, ExecutionClass::StrictExclusive),
            audit
        );
        let views = crate::views::build_views(&rows, &config.rate_card).expect("views");
        assert_eq!(views.len(), 4);
        assert_eq!(views.iter().filter(|view| view.is_descriptive()).count(), 2);
        assert_eq!(
            views
                .iter()
                .filter(|view| view.settings_profile.as_deref() == Some("descriptive/matched"))
                .count(),
            2
        );
    }

    fn compare_collie_claim(
        family: &str,
        rival: &str,
    ) -> Result<Vec<StandingComparison>, PairingError> {
        let manifest = ClaimsManifest {
            claims: vec![PreRegisteredClaim {
                family: family.to_owned(),
                candidate_arm: "collie".to_owned(),
                rival_arm: rival.to_owned(),
                ..raw_claim()
            }],
            planned_blocks: Vec::new(),
        };
        let rows = [
            make_single_task_block(family, "collie", 0, 100.0),
            make_single_task_block(family, rival, 0, 100.0),
        ];
        compare_campaign_claims(&rows, &manifest, &PairedStatsConfig::confirmatory("collie"))
    }

    #[test]
    fn declared_ablation_pairs_two_collie_variants() {
        let standings = compare_collie_claim("ablation:adblock", "collie-guard-off").unwrap();
        assert_eq!(standings.len(), 1);
        assert_eq!(standings[0].candidate_arm, "collie");
        assert_eq!(standings[0].rival_arm, "collie-guard-off");
        assert_eq!(standings[0].blocks_total, 1);
    }

    #[rstest]
    #[case::undeclared("raw", "collie-guard-off")]
    #[case::different_product("ablation:adblock", "foxhound")]
    #[case::same_arm("ablation:adblock", "collie")]
    fn invalid_first_party_pair_is_rejected(#[case] family: &str, #[case] rival: &str) {
        assert!(matches!(
            compare_collie_claim(family, rival),
            Err(PairingError::InvalidManifest { .. })
        ));
    }

    #[rstest]
    #[case::complete("stats-unit", "0.0.0", NetworkLatencyProfile::None, false)]
    #[case::different_campaign("stats-unit-previous", "0.0.0", NetworkLatencyProfile::None, true)]
    #[case::different_release("stats-unit", "0.0.0-previous", NetworkLatencyProfile::None, true)]
    #[case::different_network("stats-unit", "0.0.0", NetworkLatencyProfile::Rtt100, true)]
    fn spider_controls_must_share_a_campaign_release_and_network(
        #[case] campaign: &str,
        #[case] version: &str,
        #[case] network: NetworkLatencyProfile,
        #[case] incomplete: bool,
    ) {
        use crate::types::ProvenanceViolationKind;

        let mut rows = ["system", "jemalloc", "mimalloc"].map(|allocator| {
            let mut row = make_single_task_block("raw", "spider", 0, 100.0);
            row.key.allocator = Some(allocator.to_owned());
            row
        });
        rows[0].key.compile_axis = CompileAxis::Base;
        campaign.clone_into(&mut rows[0].key.campaign);
        version.clone_into(&mut rows[0].key.product_version);
        rows[0].network_profile = network;
        let audit = crate::views::audit_trials_provenance(&rows, ExecutionClass::DevIsolated);
        assert_eq!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::IncompleteSpiderAllocatorSet),
            incomplete
        );
    }

    #[test]
    fn failed_zero_delivery_blocks_stay_in_the_raw_rate() {
        let mut rows = raw_pairs();
        rows[0].timed_out = true;
        let views =
            crate::views::build_views(&rows, &ComputeRateCard::default_public()).expect("views");
        let raw = &views
            .iter()
            .find(|r| r.arm == "foxhound")
            .expect("candidate")
            .view1_raw;
        assert!((raw.throughput_verified_per_sec.expect("valid cell") - 180.0).abs() < 1e-9);
        assert_eq!(raw.harmonic_mean_rate_per_sec, None);
    }

    #[test]
    fn explicit_client_without_pss_cannot_supply_a_complete_peak() {
        let mut rows = raw_pairs();
        let mut config = PairedStatsConfig::confirmatory("foxhound");
        config
            .primary_metrics
            .insert("raw".to_owned(), PrimaryMetric::PeakMemoryBytes);
        rows[0].client_usage = Some(rows[0].usage.clone());
        for row in &mut rows {
            row.usage.memory_sample.sum_pss_bytes = Metric::Measured(100);
        }
        let comparisons = compare_paired_blocks(&rows, &config);
        assert_eq!(comparisons[0].candidate_absolute, None);
        assert_eq!(comparisons[0].verdict, StandingVerdict::Inconclusive);
        let views = crate::views::build_views(&rows, &config.rate_card).expect("views");
        let metric = &views
            .iter()
            .find(|r| r.arm == "foxhound")
            .expect("candidate")
            .view2_per_verified
            .peak_sum_pss_bytes;
        assert!(!metric.is_measured());
    }

    #[test]
    fn fixed_rate_counts_both_allocator_windows() {
        let rate_card = ComputeRateCard::default_public();
        let mut first = make_single_task_block("raw", "spider", 0, 100.0);
        first.key.allocator = Some("jemalloc".to_owned());
        let mut second = first.clone();
        second.key.allocator = Some("mimalloc".to_owned());
        let work = evaluate_fixed_rate_work(&[], &[], &[first, second], &rate_card);
        assert_eq!(work.verified_results, 2_000);
        assert!((work.achieved_verified_rate_per_sec.expect("two runs") - 100.0).abs() < 1e-9);
    }

    #[test]
    fn duplicate_tasks_withhold_fixed_rate_and_resource_totals() {
        let rate_card = ComputeRateCard::default_public();
        let mut first = make_single_task_block("raw", "spider", 0, 100.0);
        first.key.allocator = Some("jemalloc".to_owned());
        let duplicate = evaluate_fixed_rate_work(&[], &[], &[first.clone(), first], &rate_card);
        assert_eq!(duplicate.achieved_verified_rate_per_sec, None);
        assert_eq!(duplicate.compute_usd_per_1k_verified, CostValue::unknown());
        assert!(!duplicate.total_cpu_seconds.is_measured());
    }

    #[rstest]
    #[case::zero(0.0)]
    #[case::negative(-0.5)]
    #[case::not_a_number(f64::NAN)]
    #[case::infinite(f64::INFINITY)]
    fn a_bad_window_on_a_failed_attempt_cannot_reduce_the_cost(#[case] duration: f64) {
        let mut config = PairedStatsConfig::confirmatory("foxhound");
        config
            .primary_metrics
            .insert("raw".to_owned(), PrimaryMetric::DedicatedUsdPer1k);
        let mut rows = raw_pairs();
        rows[0].window_ms = duration;
        rows[0].timed_out = true;
        let result = compare_paired_blocks(&rows, &config);
        assert!(!result[0].publishable);
        assert_eq!(result[0].candidate_absolute, None);
        assert!(matches!(
            crate::views::build_views(&rows, &config.rate_card),
            Err(crate::schema::MicroError::InvalidArgument(_))
        ));
    }

    fn pairs_with_partial_measurements() -> Vec<Layer3TrialRecord> {
        let mut rows = raw_pairs();
        for row in &mut rows {
            row.usage.memory_sample.sum_pss_bytes = Metric::Measured(100);
        }
        rows[0].usage.cpu = Metric::partial(
            CpuUsage {
                user_seconds: 0.1,
                system_seconds: 0.0,
            },
            "late",
        );
        rows[0].usage.ram_gb_seconds = Metric::partial(0.5, "late");
        rows[0].usage.memory_sample.sum_pss_bytes = Metric::partial(120, "unsynchronized");
        rows[0].external_service_charge_usd = Some(Metric::partial(0.5, "unpriced retry"));
        rows
    }

    #[test]
    fn partial_measurements_withhold_absolute_costs() {
        let rows = pairs_with_partial_measurements();
        let views =
            crate::views::build_views(&rows, &ComputeRateCard::default_public()).expect("views");
        let view = views
            .iter()
            .find(|r| r.arm == "foxhound")
            .expect("candidate");
        assert_eq!(
            view.view4_compute_density.usd_per_1k_verified,
            CostValue::unknown()
        );
        assert_eq!(
            view.external_service_charges.total_usd,
            CostValue::unknown()
        );
        assert_eq!(view.view2_per_verified.cpu_seconds_per_verified, None);
        assert_eq!(view.view2_per_verified.ram_gb_seconds_per_verified, None);
    }

    #[test]
    fn partial_measurements_withhold_fixed_rate_compute_cost() {
        let rows = pairs_with_partial_measurements();
        let work =
            evaluate_fixed_rate_work(&[], &[], &rows[..1], &ComputeRateCard::default_public());
        assert_eq!(work.compute_usd_per_1k_verified, CostValue::unknown());
    }

    #[rstest]
    #[case::compute_completed(PrimaryMetric::ComputeDensityUsdPer1k, false)]
    #[case::compute_timeout(PrimaryMetric::ComputeDensityUsdPer1k, true)]
    #[case::memory_completed(PrimaryMetric::PeakMemoryBytes, false)]
    #[case::memory_timeout(PrimaryMetric::PeakMemoryBytes, true)]
    fn partial_measurements_cannot_establish_a_standing(
        #[case] metric: PrimaryMetric,
        #[case] timed_out: bool,
    ) {
        let mut rows = pairs_with_partial_measurements();
        rows[0].timed_out = timed_out;
        let mut config = PairedStatsConfig::confirmatory("foxhound");
        config.primary_metrics.insert("raw".to_owned(), metric);
        let result = compare_paired_blocks(&rows, &config);
        assert_eq!(result[0].verdict, StandingVerdict::Inconclusive);
        assert_eq!(result[0].candidate_absolute, None);
        assert!(!result[0].publishable);
    }

    #[rstest]
    #[case::negative(-1.0)]
    #[case::not_a_number(f64::NAN)]
    #[case::infinite(f64::INFINITY)]
    fn malformed_client_counters_withhold_resource_totals(#[case] amount: f64) {
        let mut row = make_single_task_block("raw", "foxhound", 0, 100.0);
        let mut client = row.usage.clone();
        client.cpu = Metric::Measured(CpuUsage {
            user_seconds: amount,
            system_seconds: 10.0,
        });
        client.ram_gb_seconds = Metric::Measured(amount);
        row.client_usage = Some(client);
        let work = evaluate_fixed_rate_work(&[], &[], &[row], &ComputeRateCard::default_public());
        assert!(matches!(work.total_cpu_seconds, Metric::Missing(_)));
        assert!(matches!(work.total_ram_gb_seconds, Metric::Missing(_)));
        assert_eq!(work.cpu_seconds_per_1k_verified, None);
        assert_eq!(work.ram_gb_seconds_per_1k_verified, None);
    }

    #[test]
    fn partial_client_memory_withholds_only_the_memory_total() {
        let mut row = make_single_task_block("raw", "foxhound", 0, 100.0);
        let mut client = row.usage.clone();
        client.ram_gb_seconds = Metric::partial(0.5, "late");
        row.client_usage = Some(client);
        let work = evaluate_fixed_rate_work(&[], &[], &[row], &ComputeRateCard::default_public());
        assert!(matches!(work.total_ram_gb_seconds, Metric::Missing(_)));
        assert!(work.total_cpu_seconds.is_measured());
    }

    #[rstest::rstest]
    #[case::different_product("product")]
    #[case::different_rival("external")]
    #[case::different_invocation("run_id")]
    fn in_memory_standings_reject_misattributed_pairs(#[case] mismatch: &str) {
        let mut rows = raw_pairs();
        let config = PairedStatsConfig::confirmatory("foxhound");
        let manifest = ClaimsManifest {
            claims: vec![raw_claim()],
            planned_blocks: Vec::new(),
        };
        match mismatch {
            "product" => rows[0].product = "collie".to_owned(),
            "external" => rows[1].product = "scrapy".to_owned(),
            "run_id" => rows[1].key.run_id = "different-run".to_owned(),
            _ => unreachable!(),
        }
        assert!(matches!(
            compare_campaign_claims(&rows, &manifest, &config),
            Err(PairingError::MismatchedJoinKey { .. })
        ));
        assert_eq!(compare_paired_blocks(&rows, &config), []);
    }

    #[rstest]
    #[case::repeated_hypothesis(None, None)]
    #[case::repeated_id(Some("new name"), Some("workload-raw"))]
    fn duplicate_hypotheses_or_claim_ids_cannot_inflate_the_family(
        #[case] first_id: Option<&str>,
        #[case] repeated_digest: Option<&str>,
    ) {
        let rows = raw_pairs();
        let config = PairedStatsConfig::confirmatory("foxhound");
        let manifest = ClaimsManifest {
            claims: vec![
                PreRegisteredClaim {
                    id: first_id.map(str::to_owned),
                    ..raw_claim()
                },
                PreRegisteredClaim {
                    id: Some("new name".to_owned()),
                    workload_digest: repeated_digest.map(str::to_owned),
                    ..raw_claim()
                },
            ],
            planned_blocks: Vec::new(),
        };
        assert!(matches!(
            compare_campaign_claims(&rows, &manifest, &config),
            Err(PairingError::InvalidManifest { .. })
        ));
    }

    #[test]
    fn network_profiles_do_not_pair_even_if_a_workload_digest_is_reused() {
        let mut rows = raw_pairs();
        for row in rows.iter_mut().filter(|r| r.key.arm == "spider") {
            row.network_profile = crate::types::NetworkLatencyProfile::Rtt100;
        }
        let config = PairedStatsConfig::confirmatory("foxhound");
        assert_eq!(compare_paired_blocks(&rows, &config), Vec::new());
        let manifest = ClaimsManifest {
            claims: vec![raw_claim()],
            planned_blocks: Vec::new(),
        };
        assert!(matches!(
            compare_campaign_claims(&rows, &manifest, &config),
            Err(PairingError::MismatchedJoinKey { .. })
        ));
    }

    #[test]
    fn manifest_pairing_fails_closed_on_mismatched_host_lifecycle_workload_or_task_id() {
        let manifest = ClaimsManifest {
            claims: vec![raw_claim()],
            planned_blocks: Vec::new(),
        };
        let cfg = PairedStatsConfig::confirmatory("foxhound");

        // 1. Mismatched host_hard_hash -> never pairs in compare_paired_blocks, Err in compare_campaign_claims.
        let mut host_mismatch = Vec::new();
        for b in 0..6_u32 {
            let mut c = make_single_task_block("raw", "foxhound", b, 200.0);
            c.key.host_id = "host-a".to_owned();
            let mut r = make_single_task_block("raw", "spider", b, 100.0);
            r.key.host_id = "host-b".to_owned();
            host_mismatch.push(c);
            host_mismatch.push(r);
        }
        assert_eq!(compare_paired_blocks(&host_mismatch, &cfg), Vec::new());
        assert!(matches!(
            compare_campaign_claims(&host_mismatch, &manifest, &cfg),
            Err(PairingError::MismatchedJoinKey { .. })
        ));

        // 2. Mismatched lifecycle (Cold vs Warm) -> fail closed.
        let mut lifecycle_mismatch = Vec::new();
        for b in 0..6_u32 {
            let mut c = make_single_task_block("raw", "foxhound", b, 200.0);
            c.lifecycle = LifecycleKind::Cold;
            let r = make_single_task_block("raw", "spider", b, 100.0);
            lifecycle_mismatch.push(c);
            lifecycle_mismatch.push(r);
        }
        assert_eq!(compare_paired_blocks(&lifecycle_mismatch, &cfg), Vec::new());
        assert!(matches!(
            compare_campaign_claims(&lifecycle_mismatch, &manifest, &cfg),
            Err(PairingError::MismatchedJoinKey { .. })
        ));

        // 3. Mismatched workload_digest -> fail closed.
        let mut digest_mismatch = Vec::new();
        for b in 0..6_u32 {
            let mut c = make_single_task_block("raw", "foxhound", b, 200.0);
            c.key.workload_digest = "digest-v1".to_owned();
            let mut r = make_single_task_block("raw", "spider", b, 100.0);
            r.key.workload_digest = "digest-v2".to_owned();
            digest_mismatch.push(c);
            digest_mismatch.push(r);
        }
        assert_eq!(compare_paired_blocks(&digest_mismatch, &cfg), Vec::new());
        assert!(matches!(
            compare_campaign_claims(&digest_mismatch, &manifest, &cfg),
            Err(PairingError::MismatchedJoinKey { .. })
        ));

        // 4. Mismatched task_id inside block 0 -> fail closed (Invalidated in compare_paired_blocks, Err in manifest join).
        let mut task_mismatch = Vec::new();
        for b in 0..6_u32 {
            let mut c = make_single_task_block("raw", "foxhound", b, 200.0);
            let mut r = make_single_task_block("raw", "spider", b, 100.0);
            if b == 0 {
                c.key.task = "task-alpha".to_owned();
                r.key.task = "task-beta".to_owned();
            }
            task_mismatch.push(c);
            task_mismatch.push(r);
        }
        let res = compare_paired_blocks(&task_mismatch, &cfg);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].verdict, StandingVerdict::Invalidated);
        assert!(matches!(
            compare_campaign_claims(&task_mismatch, &manifest, &cfg),
            Err(PairingError::MismatchedJoinKey { .. })
        ));
    }

    #[test]
    fn a_complete_plan_without_enough_delivered_pairs_cannot_certify_a_standing() {
        let mut rows = raw_pairs();
        rows.retain(|r| r.key.block < 6);
        rows[0].timed_out = true;
        let result = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("foxhound"));
        let cell = &result[0];
        assert_eq!(cell.blocks_total, cell.confirmatory_block_floor);
        assert_eq!(cell.candidate_blocks_ok, 5);
        assert_eq!(cell.ci95_log_low, None);
        assert_eq!(cell.verdict, StandingVerdict::Inconclusive);
        assert!(!cell.publishable);
    }

    #[test]
    fn ordinal_only_lachin_worst_rank_preserves_completed_pair_ratio_and_reports_wilson_ci() {
        // 6 blocks: 5 completed blocks where candidate is exactly 2.0x faster, and 1 candidate failure.
        let mut rows = Vec::new();
        for b in 0..6_u32 {
            let mut c = make_single_task_block("raw", "foxhound", b, 200.0);
            if b == 5 {
                c.timed_out = true;
                c.verified_results = 0;
            }
            let r = make_single_task_block("raw", "spider", b, 100.0);
            rows.push(c);
            rows.push(r);
        }
        let res = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("foxhound"));
        assert_eq!(res.len(), 1);
        let st = &res[0];

        // Completed-pair effect ratio and Hodges-Lehmann MUST remain exact 2.0x (never distorted by synthetic penalty).
        assert!(
            (st.effect_ratio_geomean.expect("geomean") - 2.0).abs() < 1e-9,
            "failed block must never distort completed-pair geomean: got {:?}",
            st.effect_ratio_geomean
        );
        assert!(
            (st.effect_ratio_hodges_lehmann.expect("hl ratio") - 2.0).abs() < 1e-9,
            "failed block must never distort completed-pair HL ratio: got {:?}",
            st.effect_ratio_hodges_lehmann
        );

        // Unconditional completion rate + Wilson 95% CI reported beside effect ratio.
        let rate = st.candidate_completion_rate.expect("measured completion");
        assert!((rate - 5.0 / 6.0).abs() < 1e-12);
        let cand_ci = st
            .candidate_completion_ci95
            .expect("candidate Wilson 95% CI");
        let rival_ci = st.rival_completion_ci95.expect("rival Wilson 95% CI");
        assert!(cand_ci.low > 0.35 && cand_ci.low < rate);
        assert!(cand_ci.high > rate && cand_ci.high < 1.0);
        assert!(rival_ci.low > 0.55 && (rival_ci.high - 1.0).abs() < 1e-12);

        // Ordinal worst-rank p-value is strictly positive and reflects the failed block (not 2/64 = 0.03125).
        let p = st.raw_p_value.expect("raw_p");
        assert!(
            p > 0.03125,
            "ordinal worst-rank failure must weaken p-value above all-positive 2/64, got {p}"
        );
        assert_ne!(st.verdict, StandingVerdict::Ahead);
    }

    #[test]
    fn single_family_holm_across_claims_manifest_is_stricter_than_fragmented_per_arm_calls() {
        // Two candidate arms (`foxhound` on `raw` and `collie` on `browser`), 12 blocks each,
        // both with identical all-positive signal so raw_p = 2 / 4096 = 0.00048828125.
        let mut rows = Vec::new();
        for b in 0..12_u32 {
            rows.push(make_single_task_block("raw", "foxhound", b, 150.0));
            rows.push(make_single_task_block("raw", "spider", b, 100.0));
            rows.push(make_single_task_block("browser", "collie", b, 150.0));
            rows.push(make_single_task_block("browser", "playwright", b, 100.0));
        }

        // Fragmented per-arm calls (m = 1 each) produce adj_p = 1 * (2/4096).
        let frag_fox = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("foxhound"));
        let frag_col = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("collie"));
        let frag_p = frag_fox[0].adjusted_p_value.expect("frag fox adj_p");
        assert!((frag_p - 2.0 / 4096.0).abs() < 1e-15);
        assert!(
            (frag_col[0].adjusted_p_value.expect("frag col adj_p") - 2.0 / 4096.0).abs() < 1e-15
        );

        // Unified single-family Holm via ClaimsManifest (m = 2) scales by 2 -> 4/4096 > 2/4096.
        let manifest = ClaimsManifest {
            claims: vec![
                PreRegisteredClaim {
                    id: None,
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "spider".to_owned(),
                    family: "raw".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 4,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: None,
                    lifecycle: None,
                    host_hard_hash: None,
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
                PreRegisteredClaim {
                    id: None,
                    candidate_arm: "collie".to_owned(),
                    rival_arm: "playwright".to_owned(),
                    family: "browser".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 4,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: None,
                    lifecycle: None,
                    host_hard_hash: None,
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
            ],
            planned_blocks: Vec::new(),
        };
        let unified = compare_campaign_claims(
            &rows,
            &manifest,
            &PairedStatsConfig::confirmatory("foxhound"),
        )
        .expect("unified manifest comparison");
        assert_eq!(unified.len(), 2);
        for st in &unified {
            let adj = st.adjusted_p_value.expect("unified adj_p");
            assert!(
                adj > frag_p,
                "single-family Holm ({adj}) must be strictly stricter than per-arm fragmented ({frag_p})"
            );
            assert!((adj - 4.0 / 4096.0).abs() < 1e-15);
        }
    }

    type RedoBatch = Vec<Layer3TrialRecord>;

    fn variant_tasks() -> RedoBatch {
        let candidate = make_single_task_block("raw", "foxhound", 0, 100.0);
        let mut primary = make_single_task_block("raw", "spider", 0, 50.0);
        primary.key.allocator = Some("jemalloc".to_owned());
        let mut control = primary.clone();
        control.key.allocator = Some("mimalloc".to_owned());
        vec![candidate, primary, control]
    }

    fn redo_variant_tasks(
        batch: &[Layer3TrialRecord],
    ) -> Result<Vec<Layer3TrialRecord>, crate::trial_schema::TrialLedgerError> {
        use crate::trial_schema::{RedoInvalidationReason, apply_interleaved_redo};
        apply_interleaved_redo(
            &variant_tasks(),
            batch,
            "2026-12-10T00:00:00Z",
            1,
            Some(RedoInvalidationReason::InfrastructureFault),
        )
    }

    #[rstest]
    #[case::omitted_allocator(|rows: &mut RedoBatch| rows.truncate(2))]
    #[case::duplicate_task(|rows: &mut RedoBatch| rows.push(rows[0].clone()))]
    #[case::undeclared_arm(|rows: &mut RedoBatch| {
        let mut extra = rows[0].clone();
        extra.key.arm = "unknown".to_owned();
        rows.push(extra);
    })]
    #[case::different_task(|rows: &mut RedoBatch| rows[1].key.task.push('x'))]
    #[case::missing_allocator(|rows: &mut RedoBatch| rows[1].key.allocator = None)]
    #[case::different_commit(|rows: &mut RedoBatch| rows[1].key.commit.push('x'))]
    #[case::different_version(|rows: &mut RedoBatch| rows[1].key.product_version.push('x'))]
    #[case::archived_task(|rows: &mut RedoBatch| rows[1].archived = true)]
    #[case::different_block(|rows: &mut RedoBatch| {
        for row in rows {
            row.key.block += 1;
        }
    })]
    fn redo_rejects_changes_to_active_variant_tasks(#[case] change: fn(&mut RedoBatch)) {
        let mut batch = variant_tasks();
        change(&mut batch);
        assert!(matches!(
            redo_variant_tasks(&batch),
            Err(crate::trial_schema::TrialLedgerError::InvalidRedo { .. })
        ));
    }

    #[test]
    fn redo_replaces_exact_active_variant_task_sets() {
        let mut replacement = variant_tasks();
        replacement.reverse();
        for row in &mut replacement {
            row.key.run_id.push_str("-redo");
            row.key.attempt_id.push_str("-redo");
        }
        let merged = redo_variant_tasks(&replacement).expect("all variants re-interleaved");
        assert_eq!(merged.iter().filter(|r| r.is_active()).count(), 3);
    }

    #[test]
    fn typed_redo_reason_validation_and_persistence() {
        use crate::trial_schema::{
            RedoInvalidationReason, apply_interleaved_redo, parse_ndjson, serialize_ndjson,
        };
        use std::str::FromStr;

        assert_eq!(
            RedoInvalidationReason::from_str("host_invalidated").expect("host"),
            RedoInvalidationReason::HostInvalidated
        );
        assert_eq!(
            RedoInvalidationReason::from_str("network_shaper_invalidated").expect("net"),
            RedoInvalidationReason::NetworkShaperInvalidated
        );
        assert_eq!(
            RedoInvalidationReason::from_str("infrastructure_fault").expect("infra"),
            RedoInvalidationReason::InfrastructureFault
        );
        assert!(RedoInvalidationReason::from_str("just_felt_like_it").is_err());
        assert!(RedoInvalidationReason::from_str("").is_err());

        let orig = vec![
            make_single_task_block("raw", "foxhound", 0, 100.0),
            make_single_task_block("raw", "spider", 0, 100.0),
        ];
        let mut redo = vec![
            make_single_task_block("raw", "foxhound", 0, 120.0),
            make_single_task_block("raw", "spider", 0, 100.0),
        ];
        for row in &mut redo {
            row.key.run_id.push_str("-rerun");
        }
        assert!(apply_interleaved_redo(&orig, &redo, "2026-12-10T00:00:00Z", 1, None).is_err());

        let merged = apply_interleaved_redo(
            &orig,
            &redo,
            "2026-12-10T00:00:00Z",
            1,
            Some(RedoInvalidationReason::NetworkShaperInvalidated),
        )
        .expect("typed redo succeeds");
        let ndjson = serialize_ndjson(&merged).expect("serialize");
        let reparsed = parse_ndjson(&ndjson).expect("reparse");
        assert!(
            reparsed
                .iter()
                .filter(|r| r.redo_generation == 1)
                .all(|r| r.redo_reason == Some(RedoInvalidationReason::NetworkShaperInvalidated))
        );

        // Tampered NDJSON with redo_generation > 0 and missing redo_reason fails closed on parse.
        let mut tampered = reparsed;
        for rec in &mut tampered {
            if rec.redo_generation > 0 {
                rec.redo_reason = None;
            }
        }
        let tampered_ndjson = serialize_ndjson(&tampered).expect("serialize tampered");
        assert!(
            parse_ndjson(&tampered_ndjson).is_err(),
            "parse_ndjson must reject redo_generation > 0 without redo_reason"
        );
    }
}
