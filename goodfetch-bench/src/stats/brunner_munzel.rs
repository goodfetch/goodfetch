//! Deterministic two-sample studentized permutation Brunner-Munzel test
//! (Brunner & Munzel 2000; Neubert & Brunner 2007) for unpaired contrasts
//! under heteroscedasticity, arbitrary ties, and complete separation.

use chacha20::ChaCha20Rng;
use chacha20::rand_core::Rng;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::beta::student_t_two_sided_p;
use super::rng_from_u64;

/// Default Monte Carlo permutation resample count (`R = 9_999`), yielding a
/// Phipson-Smyth minimum p-value of `1 / (1 + R) = 1e-4`.
pub const DEFAULT_BM_PERMUTATION_RESAMPLES: usize = 9_999;

/// Default exhaustive combination enumeration limit (`C(n_x + n_y, n_x) <= 15_000`),
/// covering every equal-size contrast up to `8 vs 8` (`C(16, 8) = 12_870`) exactly.
pub const DEFAULT_BM_EXACT_COMBINATION_LIMIT: usize = 15_000;

/// Default deterministic seed for Monte Carlo Brunner-Munzel permutations.
pub const DEFAULT_BM_SEED: u64 = 0xB401_4693_5A17_9C2D;

/// Validation errors returned by [`brunner_munzel_permutation`].
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum BrunnerMunzelError {
    /// Each group needs at least 2 finite observations for unbiased placement variance.
    #[error("brunner-munzel requires at least 2 observations per group (got n_x={n_x}, n_y={n_y})")]
    InsufficientSamples {
        /// Number of observations in group `x`.
        n_x: usize,
        /// Number of observations in group `y`.
        n_y: usize,
    },
    /// Input sample contained `NaN` or `±infinity`.
    #[error("brunner-munzel input `{group}` contains non-finite value at index {index}")]
    NonFiniteValue {
        /// Input group label (`"x"` or `"y"`).
        group: &'static str,
        /// Zero-based index of the first non-finite element.
        index: usize,
    },
    /// Configuration parameter fell outside valid mathematical bounds.
    #[error("invalid brunner-munzel configuration: {detail}")]
    InvalidConfig {
        /// Human-readable validation failure detail.
        detail: String,
    },
}

/// Configuration for [`brunner_munzel_permutation`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrunnerMunzelConfig {
    /// Deterministic `ChaCha20Rng` seed for Monte Carlo permutations.
    pub seed: u64,
    /// Number of Monte Carlo permutations `R` when exact combinations exceed
    /// `exact_combination_limit`.
    pub resamples: usize,
    /// Maximum `C(n_x + n_y, n_x)` enumerated exhaustively; set to `0` to force
    /// Phipson-Smyth Monte Carlo.
    pub exact_combination_limit: usize,
    /// Significance level `alpha` in `(0, 1)` for the `(1 - alpha)` relative-effect CI.
    pub alpha: f64,
}

impl Default for BrunnerMunzelConfig {
    fn default() -> Self {
        Self {
            seed: DEFAULT_BM_SEED,
            resamples: DEFAULT_BM_PERMUTATION_RESAMPLES,
            exact_combination_limit: DEFAULT_BM_EXACT_COMBINATION_LIMIT,
            alpha: 0.05,
        }
    }
}

impl BrunnerMunzelConfig {
    /// Creates a default configuration with an explicit deterministic seed.
    #[must_use]
    pub fn with_seed(seed: u64) -> Self {
        Self {
            seed,
            ..Self::default()
        }
    }

    /// Overrides the Monte Carlo permutation count `R`.
    #[must_use]
    pub const fn with_resamples(mut self, resamples: usize) -> Self {
        self.resamples = resamples;
        self
    }

    /// Overrides the exhaustive combination enumeration ceiling.
    #[must_use]
    pub const fn with_exact_combination_limit(mut self, limit: usize) -> Self {
        self.exact_combination_limit = limit;
        self
    }

    /// Overrides the significance level `alpha` used for the relative-effect CI.
    #[must_use]
    pub const fn with_alpha(mut self, alpha: f64) -> Self {
        self.alpha = alpha;
        self
    }
}

/// Value of the studentized Brunner-Munzel test statistic `W_BM`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum BrunnerMunzelStatistic {
    /// Finite studentized statistic `(relative_effect - 0.5) / standard_error`.
    Finite(f64),
    /// Complete separation with every `y > x` (`relative_effect == 1.0`, `standard_error == 0.0`).
    CompleteSeparationUpper,
    /// Complete separation with every `x > y` (`relative_effect == 0.0`, `standard_error == 0.0`).
    CompleteSeparationLower,
}

impl BrunnerMunzelStatistic {
    /// Returns the numeric value (`+inf` / `-inf` on complete separation).
    #[must_use]
    pub const fn as_f64(self) -> f64 {
        match self {
            Self::Finite(v) => v,
            Self::CompleteSeparationUpper => f64::INFINITY,
            Self::CompleteSeparationLower => f64::NEG_INFINITY,
        }
    }

    /// Returns `true` when the two groups are completely separated (`standard_error == 0`).
    #[must_use]
    pub const fn is_complete_separation(self) -> bool {
        !matches!(self, Self::Finite(_))
    }
}

/// Whether the permutation p-value was computed exhaustively or via Monte Carlo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PermutationMode {
    /// Exhaustive enumeration over all `C(n_x + n_y, n_x)` two-sample partitions.
    Exact {
        /// Total number of partitions evaluated.
        combinations: usize,
    },
    /// Deterministic Phipson-Smyth `(1 + extreme) / (1 + resamples)` Monte Carlo.
    MonteCarlo {
        /// Number of random partitions drawn (`R`).
        resamples: usize,
        /// Deterministic `ChaCha20Rng` seed used.
        seed: u64,
    },
}

/// Output of the deterministic studentized permutation Brunner-Munzel test.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrunnerMunzelResult {
    /// Sample size of baseline group `x`.
    pub n_x: usize,
    /// Sample size of candidate group `y`.
    pub n_y: usize,
    /// Stochastic superiority `theta_hat = P(Y > X) + 0.5 * P(Y = X)` (Vargha-Delaney `A_12`).
    pub relative_effect: f64,
    /// Cliff's delta `2 * relative_effect - 1` in `[-1.0, 1.0]`.
    pub cliffs_delta: f64,
    /// Placement standard error `sqrt(s1^2 / n_x + s2^2 / n_y)`.
    pub standard_error: f64,
    /// Studentized Brunner-Munzel statistic `W_BM`.
    pub statistic: BrunnerMunzelStatistic,
    /// Welch-Satterthwaite degrees of freedom `df_BM`.
    pub degrees_of_freedom: f64,
    /// Two-sided studentized permutation p-value, strictly in `(0.0, 1.0]`.
    pub p_value: f64,
    /// Asymptotic Brunner-Munzel two-sided Student-t reference p-value in `[0.0, 1.0]`.
    pub asymptotic_p_value: f64,
    /// Lower bound of `(1 - alpha)` studentized permutation CI for `relative_effect`.
    pub relative_effect_ci_low: f64,
    /// Upper bound of `(1 - alpha)` studentized permutation CI for `relative_effect`.
    pub relative_effect_ci_high: f64,
    /// Configured significance level `alpha` for the CI.
    pub alpha: f64,
    /// Exact vs Phipson-Smyth Monte Carlo permutation mode.
    pub mode: PermutationMode,
}

#[derive(Clone, Copy, Debug)]
struct TieRun {
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, Debug)]
struct ObservedBm {
    relative_effect: f64,
    standard_error: f64,
    statistic: BrunnerMunzelStatistic,
    degrees_of_freedom: f64,
}

/// Runs a deterministic two-sample studentized permutation Brunner-Munzel test
/// comparing baseline `x` against candidate `y` (`theta_hat = P(Y > X) + 0.5 P(Y = X)`).
///
/// Uses exact integer placement variance algebra (`u128`) so tie midranks and
/// zero-variance / complete-separation boundaries are exact without floating-point
/// cancellation. Enumerates all `C(n_x + n_y, n_x)` partitions exhaustively when
/// within `config.exact_combination_limit`, and otherwise draws deterministic
/// `ChaCha20Rng` permutations with Phipson-Smyth `(1 + extreme) / (1 + R)` smoothing.
///
/// # Errors
///
/// Returns [`BrunnerMunzelError::InsufficientSamples`] if either sample has fewer
/// than 2 elements, [`BrunnerMunzelError::NonFiniteValue`] if any observation is
/// `NaN` or infinite, or [`BrunnerMunzelError::InvalidConfig`] if `config.alpha`
/// is outside `(0, 1)` or Monte Carlo `resamples == 0`.
pub fn brunner_munzel_permutation(
    x: &[f64],
    y: &[f64],
    config: &BrunnerMunzelConfig,
) -> Result<BrunnerMunzelResult, BrunnerMunzelError> {
    validate_inputs(x, y, config)?;

    let n_x = x.len();
    let n_y = y.len();
    let n = n_x + n_y;

    // Canonical sorted pool guarantees invariance to element ordering inside `x` and `y`.
    let mut pooled: Vec<(f64, bool)> = Vec::with_capacity(n);
    for &v in x {
        pooled.push((v, true));
    }
    for &v in y {
        pooled.push((v, false));
    }
    pooled.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let runs = build_tie_runs(&pooled);
    let obs_mask: Vec<bool> = pooled.iter().map(|&(_, is_x)| is_x).collect();
    let obs = evaluate_partition(&runs, &obs_mask, n_x, n_y);

    let asymptotic_p = match obs.statistic {
        BrunnerMunzelStatistic::Finite(w) => student_t_two_sided_p(w, obs.degrees_of_freedom),
        BrunnerMunzelStatistic::CompleteSeparationUpper
        | BrunnerMunzelStatistic::CompleteSeparationLower => 0.0,
    };

    let exact_total = checked_combinations_within(n, n_x, config.exact_combination_limit);
    let (p_value, c_star, mode) = if let Some(combinations) = exact_total {
        let (p, crit) = run_exact_permutations(&runs, n, n_x, n_y, obs.statistic, config.alpha);
        (p, crit, PermutationMode::Exact { combinations })
    } else {
        if config.resamples == 0 {
            return Err(BrunnerMunzelError::InvalidConfig {
                detail: "Monte Carlo resamples must be >= 1 when combinations exceed exact limit"
                    .to_owned(),
            });
        }
        let (p, crit) = run_monte_carlo_permutations(
            &runs,
            n,
            n_x,
            n_y,
            obs.statistic,
            config.resamples,
            config.seed,
            config.alpha,
        );
        (
            p,
            crit,
            PermutationMode::MonteCarlo {
                resamples: config.resamples,
                seed: config.seed,
            },
        )
    };

    let (ci_low, ci_high) = if c_star.is_finite() {
        let half = c_star * obs.standard_error;
        (
            (obs.relative_effect - half).clamp(0.0, 1.0),
            (obs.relative_effect + half).clamp(0.0, 1.0),
        )
    } else {
        (0.0, 1.0)
    };

    Ok(BrunnerMunzelResult {
        n_x,
        n_y,
        relative_effect: obs.relative_effect,
        cliffs_delta: (2.0 * obs.relative_effect - 1.0).clamp(-1.0, 1.0),
        standard_error: obs.standard_error,
        statistic: obs.statistic,
        degrees_of_freedom: obs.degrees_of_freedom,
        p_value,
        asymptotic_p_value: asymptotic_p,
        relative_effect_ci_low: ci_low,
        relative_effect_ci_high: ci_high,
        alpha: config.alpha,
        mode,
    })
}

fn validate_inputs(
    x: &[f64],
    y: &[f64],
    config: &BrunnerMunzelConfig,
) -> Result<(), BrunnerMunzelError> {
    if x.len() < 2 || y.len() < 2 {
        return Err(BrunnerMunzelError::InsufficientSamples {
            n_x: x.len(),
            n_y: y.len(),
        });
    }
    for (index, &v) in x.iter().enumerate() {
        if !v.is_finite() {
            return Err(BrunnerMunzelError::NonFiniteValue { group: "x", index });
        }
    }
    for (index, &v) in y.iter().enumerate() {
        if !v.is_finite() {
            return Err(BrunnerMunzelError::NonFiniteValue { group: "y", index });
        }
    }
    if !config.alpha.is_finite() || config.alpha <= 0.0 || config.alpha >= 1.0 {
        return Err(BrunnerMunzelError::InvalidConfig {
            detail: format!("alpha must lie strictly in (0, 1), got {}", config.alpha),
        });
    }
    Ok(())
}

#[expect(
    clippy::float_cmp,
    reason = "exact rank tie detection groups identical finite values including -0.0 and +0.0"
)]
fn build_tie_runs(pooled: &[(f64, bool)]) -> Vec<TieRun> {
    let mut runs = Vec::with_capacity(pooled.len());
    let mut start = 0;
    while start < pooled.len() {
        let mut end = start + 1;
        while end < pooled.len() && pooled[end].0 == pooled[start].0 {
            end += 1;
        }
        runs.push(TieRun { start, end });
        start = end;
    }
    runs
}

#[derive(Clone, Copy)]
struct PlacementSums {
    baseline_sum: u128,
    baseline_sum_sq: u128,
    candidate_sum: u128,
    candidate_sum_sq: u128,
}

#[inline]
fn accumulate_placements(runs: &[TieRun], in_x: &[bool]) -> PlacementSums {
    let mut seen_baseline: u128 = 0;
    let mut seen_candidate: u128 = 0;
    let mut baseline_sum: u128 = 0;
    let mut baseline_sum_sq: u128 = 0;
    let mut candidate_sum: u128 = 0;
    let mut candidate_sum_sq: u128 = 0;

    for run in runs {
        let mut count_baseline: u128 = 0;
        let mut count_candidate: u128 = 0;
        for &is_x in &in_x[run.start..run.end] {
            if is_x {
                count_baseline += 1;
            } else {
                count_candidate += 1;
            }
        }
        if count_baseline > 0 {
            let raw_baseline = 2 * seen_candidate + count_candidate;
            baseline_sum += count_baseline * raw_baseline;
            baseline_sum_sq += count_baseline * raw_baseline * raw_baseline;
        }
        if count_candidate > 0 {
            let raw_candidate = 2 * seen_baseline + count_baseline;
            candidate_sum += count_candidate * raw_candidate;
            candidate_sum_sq += count_candidate * raw_candidate * raw_candidate;
        }
        seen_baseline += count_baseline;
        seen_candidate += count_candidate;
    }

    PlacementSums {
        baseline_sum,
        baseline_sum_sq,
        candidate_sum,
        candidate_sum_sq,
    }
}

/// Evaluates Brunner-Munzel placements, exact `u128` variances, Satterthwaite
/// degrees of freedom, and studentized statistic `W_BM` for one partition mask.
#[expect(
    clippy::cast_precision_loss,
    reason = "sample sizes and exact u128 placement variance numerators convert cleanly for floating-point statistics"
)]
fn evaluate_partition(runs: &[TieRun], in_x: &[bool], n_x: usize, n_y: usize) -> ObservedBm {
    let sums = accumulate_placements(runs, in_x);
    let baseline_n = n_x as u128;
    let candidate_n = n_y as u128;
    let mid = baseline_n * candidate_n;
    let theta_hat = (sums.candidate_sum as f64) / ((2 * mid) as f64);

    // Exact integer variance numerators: n_g * sum(a_i^2) - (sum(a_i))^2 >= 0.
    let num_var_baseline =
        baseline_n * sums.baseline_sum_sq - sums.baseline_sum * sums.baseline_sum;
    let num_var_candidate =
        candidate_n * sums.candidate_sum_sq - sums.candidate_sum * sums.candidate_sum;

    if num_var_baseline == 0 && num_var_candidate == 0 {
        let df = (n_x + n_y - 2) as f64;
        let statistic = match sums.candidate_sum.cmp(&mid) {
            std::cmp::Ordering::Equal => BrunnerMunzelStatistic::Finite(0.0),
            std::cmp::Ordering::Greater => BrunnerMunzelStatistic::CompleteSeparationUpper,
            std::cmp::Ordering::Less => BrunnerMunzelStatistic::CompleteSeparationLower,
        };
        return ObservedBm {
            relative_effect: theta_hat,
            standard_error: 0.0,
            statistic,
            degrees_of_freedom: df,
        };
    }

    let baseline_f = n_x as f64;
    let candidate_f = n_y as f64;
    let denom_baseline = 4.0 * baseline_f * (baseline_f - 1.0) * candidate_f * candidate_f;
    let denom_candidate = 4.0 * candidate_f * (candidate_f - 1.0) * baseline_f * baseline_f;
    let s1_sq = (num_var_baseline as f64) / denom_baseline;
    let s2_sq = (num_var_candidate as f64) / denom_candidate;
    let v1 = s1_sq / baseline_f;
    let v2 = s2_sq / candidate_f;
    let se2 = v1 + v2;
    let se = se2.sqrt();
    let df = (se2 * se2) / ((v1 * v1) / (baseline_f - 1.0) + (v2 * v2) / (candidate_f - 1.0));
    let w = if sums.candidate_sum == mid {
        0.0
    } else {
        (theta_hat - 0.5) / se
    };

    ObservedBm {
        relative_effect: theta_hat,
        standard_error: se,
        statistic: BrunnerMunzelStatistic::Finite(w),
        degrees_of_freedom: df,
    }
}

/// Fast permutation-loop evaluation returning only `|W_BM|` (`+inf` on complete separation).
#[expect(
    clippy::cast_precision_loss,
    reason = "sample sizes and u128 variance numerators convert cleanly to f64"
)]
fn evaluate_partition_abs_stat(runs: &[TieRun], in_x: &[bool], n_x: usize, n_y: usize) -> f64 {
    let sums = accumulate_placements(runs, in_x);
    let baseline_n = n_x as u128;
    let candidate_n = n_y as u128;
    let mid = baseline_n * candidate_n;
    if sums.candidate_sum == mid {
        return 0.0;
    }

    let num_var_baseline =
        baseline_n * sums.baseline_sum_sq - sums.baseline_sum * sums.baseline_sum;
    let num_var_candidate =
        candidate_n * sums.candidate_sum_sq - sums.candidate_sum * sums.candidate_sum;
    if num_var_baseline == 0 && num_var_candidate == 0 {
        return f64::INFINITY;
    }

    let baseline_f = n_x as f64;
    let candidate_f = n_y as f64;
    let diff = (sums.candidate_sum.abs_diff(mid) as f64) / ((2 * mid) as f64);
    let v1 = (num_var_baseline as f64)
        / (4.0 * baseline_f * baseline_f * (baseline_f - 1.0) * candidate_f * candidate_f);
    let v2 = (num_var_candidate as f64)
        / (4.0 * candidate_f * candidate_f * (candidate_f - 1.0) * baseline_f * baseline_f);
    diff / (v1 + v2).sqrt()
}

fn is_as_extreme(perm_abs: f64, obs: BrunnerMunzelStatistic, threshold: f64) -> bool {
    match obs {
        BrunnerMunzelStatistic::CompleteSeparationUpper
        | BrunnerMunzelStatistic::CompleteSeparationLower => perm_abs.is_infinite(),
        BrunnerMunzelStatistic::Finite(_) => perm_abs.is_infinite() || perm_abs >= threshold,
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "combination counts stay within exact_combination_limit"
)]
fn run_exact_permutations(
    runs: &[TieRun],
    n: usize,
    n_x: usize,
    n_y: usize,
    obs: BrunnerMunzelStatistic,
    alpha: f64,
) -> (f64, f64) {
    let obs_abs = obs.as_f64().abs();
    let eps = if obs_abs.is_finite() {
        1.0e-12 * obs_abs.max(1.0)
    } else {
        0.0
    };
    let threshold = (obs_abs - eps).max(0.0);

    let mut indices: Vec<usize> = (0..n_x).collect();
    let mut in_x = vec![false; n];
    for &idx in &indices {
        in_x[idx] = true;
    }

    let mut total: usize = 0;
    let mut extreme: usize = 0;
    let mut abs_stats = Vec::new();

    loop {
        let abs_w = evaluate_partition_abs_stat(runs, &in_x, n_x, n_y);
        abs_stats.push(abs_w);
        total += 1;
        if is_as_extreme(abs_w, obs, threshold) {
            extreme += 1;
        }
        if !next_combination(&mut indices, n, &mut in_x) {
            break;
        }
    }

    let p_value = if matches!(obs, BrunnerMunzelStatistic::Finite(w) if w == 0.0) {
        1.0
    } else {
        (extreme.max(1) as f64 / total as f64).clamp(0.0, 1.0)
    };

    abs_stats.sort_unstable_by(f64::total_cmp);
    let crit_idx = (((1.0 - alpha) * total as f64).ceil() as usize)
        .saturating_sub(1)
        .min(total - 1);
    (p_value, abs_stats[crit_idx])
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal permutation helper receives precomputed tie runs and group sizes"
)]
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Monte Carlo resample counts fit cleanly in f64 and usize"
)]
fn run_monte_carlo_permutations(
    runs: &[TieRun],
    n: usize,
    n_x: usize,
    n_y: usize,
    obs: BrunnerMunzelStatistic,
    resamples: usize,
    seed: u64,
    alpha: f64,
) -> (f64, f64) {
    let obs_abs = obs.as_f64().abs();
    let eps = if obs_abs.is_finite() {
        1.0e-12 * obs_abs.max(1.0)
    } else {
        0.0
    };
    let threshold = (obs_abs - eps).max(0.0);

    let mut rng = rng_from_u64(seed);
    let mut perm: Vec<usize> = (0..n).collect();
    let mut in_x = vec![false; n];
    let mut extreme: usize = 0;
    let mut abs_stats = Vec::with_capacity(resamples + 1);
    abs_stats.push(obs_abs);

    for _ in 0..resamples {
        for i in 0..n_x {
            let j = i + unbiased_index(&mut rng, n - i);
            perm.swap(i, j);
            in_x[perm[i]] = true;
        }
        let abs_w = evaluate_partition_abs_stat(runs, &in_x, n_x, n_y);
        abs_stats.push(abs_w);
        if is_as_extreme(abs_w, obs, threshold) {
            extreme += 1;
        }
        for &idx in &perm[..n_x] {
            in_x[idx] = false;
        }
    }

    let p_value = if matches!(obs, BrunnerMunzelStatistic::Finite(w) if w == 0.0) {
        1.0
    } else {
        // Phipson-Smyth (2010) plus-one smoothing guarantees strictly positive p-values.
        ((1 + extreme) as f64 / (1 + resamples) as f64).clamp(0.0, 1.0)
    };

    abs_stats.sort_unstable_by(f64::total_cmp);
    let len = abs_stats.len();
    let crit_idx = (((1.0 - alpha) * len as f64).ceil() as usize)
        .saturating_sub(1)
        .min(len - 1);
    (p_value, abs_stats[crit_idx])
}

fn next_combination(indices: &mut [usize], n: usize, in_x: &mut [bool]) -> bool {
    let k = indices.len();
    let mut pos = k;
    while pos > 0 {
        pos -= 1;
        if indices[pos] < n - k + pos {
            for &old in &indices[pos..k] {
                in_x[old] = false;
            }
            indices[pos] += 1;
            for j in (pos + 1)..k {
                indices[j] = indices[j - 1] + 1;
            }
            for &new in &indices[pos..k] {
                in_x[new] = true;
            }
            return true;
        }
    }
    false
}

/// Computes `C(n, k)` if it does not exceed `limit`; otherwise returns `None`.
fn checked_combinations_within(n: usize, k: usize, limit: usize) -> Option<usize> {
    if limit == 0 {
        return None;
    }
    let r = k.min(n - k);
    let mut acc: u128 = 1;
    let limit_u128 = limit as u128;
    for i in 1..=r {
        acc = acc.checked_mul((n - r + i) as u128)? / (i as u128);
        if acc > limit_u128 {
            return None;
        }
    }
    usize::try_from(acc).ok()
}

/// Unbiased uniform integer in `0..bound` via rejection sampling (zero modulo bias).
#[expect(
    clippy::cast_possible_truncation,
    reason = "bound is a usize slice length, so remainder fits in usize"
)]
pub(super) fn unbiased_index(rng: &mut ChaCha20Rng, bound: usize) -> usize {
    let bound_u64 = bound as u64;
    let zone = u64::MAX - (u64::MAX % bound_u64);
    loop {
        let draw = rng.next_u64();
        if draw < zone {
            return (draw % bound_u64) as usize;
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[expect(
        clippy::cast_precision_loss,
        reason = "53-bit uniform mantissa conversion is exact in f64"
    )]
    fn next_standard_normal(rng: &mut ChaCha20Rng) -> f64 {
        let u1 = ((rng.next_u64() >> 11).max(1)) as f64 / ((1_u64 << 53) as f64);
        let u2 = ((rng.next_u64() >> 11).max(1)) as f64 / ((1_u64 << 53) as f64);
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }

    #[test]
    fn brunner_munzel_matches_exact_reference_placement_df_and_tied_permutation_oracles() {
        // Oracle 1 (W3-F10): exact relative effect = 189/200 and Satterthwaite df = 6244578/596921.
        let lat_a: Vec<f64> = (0..10).map(|i| f64::from(101 + i) / 10.0).collect();
        let lat_b = [10.5, 11.2, 11.8, 12.1, 12.9, 13.4, 14.0, 15.2, 16.5, 18.0];
        let cfg = BrunnerMunzelConfig::with_seed(42).with_resamples(9_999);
        let res_a = brunner_munzel_permutation(&lat_a, &lat_b, &cfg).expect("lat_a vs lat_b");
        assert_eq!(res_a.n_x, 10);
        assert_eq!(res_a.n_y, 10);
        assert_eq!(
            res_a.mode,
            PermutationMode::MonteCarlo {
                resamples: 9_999,
                seed: 42,
            }
        );
        assert!(
            (res_a.relative_effect - 189.0 / 200.0).abs() < 1e-12,
            "expected theta = 189/200 = 0.945, got {}",
            res_a.relative_effect
        );
        assert!(
            (res_a.cliffs_delta - (2.0 * 189.0 / 200.0 - 1.0)).abs() < 1e-12,
            "cliffs_delta mismatch: {}",
            res_a.cliffs_delta
        );
        let expected_df = 6_244_578.0 / 596_921.0;
        assert!(
            (res_a.degrees_of_freedom - expected_df).abs() < 1e-10,
            "expected exact Satterthwaite df = {expected_df}, got {}",
            res_a.degrees_of_freedom
        );
        assert!(res_a.p_value > 0.0 && res_a.p_value < 0.005);
        assert!(res_a.asymptotic_p_value > 0.0 && res_a.asymptotic_p_value < 0.001);
        assert!(
            res_a.relative_effect_ci_low > 0.5
                && res_a.relative_effect_ci_low <= res_a.relative_effect
                && res_a.relative_effect <= res_a.relative_effect_ci_high
                && res_a.relative_effect_ci_high <= 1.0
        );

        // Oracle 2 (W5-F01): tied studentized permutation [0, 1, 1] vs [1, 1, 2].
        // Exact theta = 7/9, W_BM = 5 / (2 * sqrt(2)), exact permutation p = 12/20 = 0.60.
        let xt = [0.0, 1.0, 1.0];
        let yt = [1.0, 1.0, 2.0];
        let res_t = brunner_munzel_permutation(&xt, &yt, &BrunnerMunzelConfig::default())
            .expect("tied oracle");
        assert_eq!(res_t.mode, PermutationMode::Exact { combinations: 20 });
        assert!(
            (res_t.relative_effect - 7.0 / 9.0).abs() < 1e-12,
            "expected 7/9, got {}",
            res_t.relative_effect
        );
        let expected_w = 5.0 / (2.0 * std::f64::consts::SQRT_2);
        match res_t.statistic {
            BrunnerMunzelStatistic::Finite(w) => assert!(
                (w - expected_w).abs() < 1e-12,
                "expected W_BM = {expected_w}, got {w}"
            ),
            other => panic!("expected finite statistic, got {other:?}"),
        }
        assert!(
            (res_t.p_value - 12.0 / 20.0).abs() < 1e-12,
            "expected exact studentized permutation p = 12/20 = 0.60, got {}",
            res_t.p_value
        );
    }

    #[test]
    fn brunner_munzel_handles_complete_separation_zero_variance_and_invalid_inputs() {
        let cfg = BrunnerMunzelConfig::default();

        // 1. Complete separation (3 vs 3): theta = 1.0, SE = 0.0, exact p = 2/20 = 0.10.
        let sep_up = brunner_munzel_permutation(&[1.0, 2.0, 3.0], &[10.0, 11.0, 12.0], &cfg)
            .expect("complete separation upper");
        assert!((sep_up.relative_effect - 1.0).abs() < 1e-15);
        assert!((sep_up.cliffs_delta - 1.0).abs() < 1e-15);
        assert_eq!(sep_up.standard_error, 0.0);
        assert_eq!(
            sep_up.statistic,
            BrunnerMunzelStatistic::CompleteSeparationUpper
        );
        assert!(sep_up.statistic.is_complete_separation());
        assert_eq!(sep_up.asymptotic_p_value, 0.0);
        assert!((sep_up.p_value - 0.10).abs() < 1e-12);
        assert_eq!(sep_up.relative_effect_ci_low, 0.0);
        assert_eq!(sep_up.relative_effect_ci_high, 1.0);

        // 2. Reversed complete separation (3 vs 3): theta = 0.0, CompleteSeparationLower.
        let sep_lo = brunner_munzel_permutation(&[10.0, 11.0, 12.0], &[1.0, 2.0, 3.0], &cfg)
            .expect("complete separation lower");
        assert!((sep_lo.relative_effect - 0.0).abs() < 1e-15);
        assert!((sep_lo.cliffs_delta + 1.0).abs() < 1e-15);
        assert_eq!(
            sep_lo.statistic,
            BrunnerMunzelStatistic::CompleteSeparationLower
        );
        assert!((sep_lo.p_value - 0.10).abs() < 1e-12);

        // 3. Complete separation (5 vs 5, C(10,5) = 252): exact p = 2/252 < 0.05, CI excludes 0.5.
        let sep5 = brunner_munzel_permutation(
            &[1.0, 2.0, 3.0, 4.0, 5.0],
            &[10.0, 11.0, 12.0, 13.0, 14.0],
            &cfg,
        )
        .expect("complete separation 5v5");
        assert_eq!(sep5.mode, PermutationMode::Exact { combinations: 252 });
        assert!((sep5.p_value - 2.0 / 252.0).abs() < 1e-12);
        assert!((sep5.relative_effect_ci_low - 1.0).abs() < 1e-12);
        assert!((sep5.relative_effect_ci_high - 1.0).abs() < 1e-12);

        // 4. All-identical zero variance: theta = 0.5, W = 0.0, p = 1.0.
        let all_eq = brunner_munzel_permutation(&[5.0; 4], &[5.0; 4], &cfg).expect("all equal");
        assert!((all_eq.relative_effect - 0.5).abs() < 1e-15);
        assert!((all_eq.cliffs_delta - 0.0).abs() < 1e-15);
        assert_eq!(all_eq.standard_error, 0.0);
        assert_eq!(all_eq.statistic, BrunnerMunzelStatistic::Finite(0.0));
        assert!((all_eq.p_value - 1.0).abs() < 1e-15);
        assert!((all_eq.asymptotic_p_value - 1.0).abs() < 1e-15);

        // 5. One constant group + one varying group: s1^2 = 0, s2^2 > 0 -> exact df = n_y - 1.
        let one_const =
            brunner_munzel_permutation(&[0.0, 0.0, 0.0, 0.0], &[-1.0, 1.0, 1.0, 1.0], &cfg)
                .expect("one constant group");
        assert!((one_const.degrees_of_freedom - 3.0).abs() < 1e-12);
        assert!(one_const.standard_error > 0.0);
        assert!(one_const.p_value > 0.0 && one_const.p_value <= 1.0);

        // 6. Fail-closed validation errors.
        assert_eq!(
            brunner_munzel_permutation(&[1.0], &[1.0, 2.0], &cfg),
            Err(BrunnerMunzelError::InsufficientSamples { n_x: 1, n_y: 2 })
        );
        assert_eq!(
            brunner_munzel_permutation(&[1.0, 2.0], &[1.0], &cfg),
            Err(BrunnerMunzelError::InsufficientSamples { n_x: 2, n_y: 1 })
        );
        assert_eq!(
            brunner_munzel_permutation(&[1.0, f64::NAN], &[1.0, 2.0], &cfg),
            Err(BrunnerMunzelError::NonFiniteValue {
                group: "x",
                index: 1
            })
        );
        assert_eq!(
            brunner_munzel_permutation(&[1.0, 2.0], &[f64::INFINITY, 2.0], &cfg),
            Err(BrunnerMunzelError::NonFiniteValue {
                group: "y",
                index: 0
            })
        );
        assert!(matches!(
            brunner_munzel_permutation(&[1.0, 2.0], &[3.0, 4.0], &cfg.with_alpha(0.0)),
            Err(BrunnerMunzelError::InvalidConfig { .. })
        ));
        assert!(matches!(
            brunner_munzel_permutation(&[1.0, 2.0], &[3.0, 4.0], &cfg.with_alpha(1.0)),
            Err(BrunnerMunzelError::InvalidConfig { .. })
        ));
        assert!(matches!(
            brunner_munzel_permutation(
                &[1.0, 2.0, 3.0],
                &[4.0, 5.0, 6.0],
                &cfg.with_exact_combination_limit(0).with_resamples(0),
            ),
            Err(BrunnerMunzelError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn brunner_munzel_monte_carlo_is_deterministic_order_invariant_and_matches_exact() {
        let x = [10.0, 12.0, 11.5, 13.0, 10.8, 12.4];
        let y = [12.0, 14.5, 13.2, 16.0, 11.8, 15.1];

        let exact =
            brunner_munzel_permutation(&x, &y, &BrunnerMunzelConfig::default()).expect("exact 6v6");
        assert_eq!(exact.mode, PermutationMode::Exact { combinations: 924 });

        let mc_cfg = BrunnerMunzelConfig::with_seed(0xCAFE_4693)
            .with_exact_combination_limit(0)
            .with_resamples(9_999);
        let mc_1 = brunner_munzel_permutation(&x, &y, &mc_cfg).expect("mc 1");
        let mc_2 = brunner_munzel_permutation(&x, &y, &mc_cfg).expect("mc 2");
        assert_eq!(mc_1, mc_2, "same seed must yield bit-identical result");

        let mut x_rev = x;
        let mut y_rev = y;
        x_rev.reverse();
        y_rev.reverse();
        let mc_rev = brunner_munzel_permutation(&x_rev, &y_rev, &mc_cfg).expect("mc rev");
        assert_eq!(
            mc_1, mc_rev,
            "Monte Carlo Brunner-Munzel must be invariant to element order within x and y"
        );
        assert!(
            (mc_1.p_value - exact.p_value).abs() < 0.025,
            "MC p ({}) drifted from exact p ({})",
            mc_1.p_value,
            exact.p_value
        );

        // Phipson-Smyth lower bound on complete separation (10 vs 10): p >= 1 / (1 + R) > 0.
        let sep_x: Vec<f64> = (1..=10).map(f64::from).collect();
        let sep_y: Vec<f64> = (101..=110).map(f64::from).collect();
        let sep_mc = brunner_munzel_permutation(
            &sep_x,
            &sep_y,
            &BrunnerMunzelConfig::with_seed(7).with_resamples(1_999),
        )
        .expect("sep mc");
        assert!(
            sep_mc.p_value >= 1.0 / 2_000.0 - 1e-15,
            "Phipson-Smyth p must stay >= 1/(1+R), got {}",
            sep_mc.p_value
        );
    }

    #[test]
    fn brunner_munzel_controls_type_i_error_under_heteroscedastic_weak_null_and_detects_shift() {
        let mut rng = rng_from_u64(0x4693_BE4E_0001);
        let replicates = 120_u32;
        let n = 12_usize;
        let mut null_rejections = 0_u32;
        let mut alt_detections = 0_u32;

        for rep in 0..replicates {
            let cfg = BrunnerMunzelConfig::with_seed(0x9000 + u64::from(rep)).with_resamples(299);

            // Weak null (Behrens-Fisher): identical median 0, theta = 0.5, 6x SD ratio.
            let x_null: Vec<f64> = (0..n).map(|_| next_standard_normal(&mut rng)).collect();
            let y_null: Vec<f64> = (0..n)
                .map(|_| 6.0 * next_standard_normal(&mut rng))
                .collect();
            let res_null = brunner_munzel_permutation(&x_null, &y_null, &cfg).expect("weak null");
            if res_null.p_value < 0.05 {
                null_rejections += 1;
            }

            // Shifted heteroscedastic alternative: +2.5 shift with 2x SD ratio (ncp ~= 3.87).
            let x_alt: Vec<f64> = (0..n).map(|_| next_standard_normal(&mut rng)).collect();
            let y_alt: Vec<f64> = (0..n)
                .map(|_| 2.5 + 2.0 * next_standard_normal(&mut rng))
                .collect();
            let res_alt = brunner_munzel_permutation(&x_alt, &y_alt, &cfg).expect("alt");
            if res_alt.p_value < 0.05 && res_alt.relative_effect > 0.5 {
                alt_detections += 1;
            }
        }

        let false_positive_rate = f64::from(null_rejections) / f64::from(replicates);
        let power = f64::from(alt_detections) / f64::from(replicates);
        assert!(
            false_positive_rate <= 0.10,
            "studentized permutation BM Type-I error drifted under 6x heteroscedastic weak null: {false_positive_rate:.3} ({null_rejections}/{replicates})"
        );
        assert!(
            power >= 0.80,
            "studentized permutation BM power fell below 0.80: {power:.3} ({alt_detections}/{replicates})"
        );
    }

    proptest! {
        #![proptest_config(goodfetch_test_support::proptest_config())]

        #[test]
        fn brunner_munzel_invariants_antisymmetry_monotonic_scale_and_bounds(
            x in prop::collection::vec(-1_000.0_f64..1_000.0_f64, 3..=6),
            y in prop::collection::vec(-1_000.0_f64..1_000.0_f64, 3..=6),
            scale in 0.05_f64..100.0_f64,
            offset in -500.0_f64..500.0_f64,
        ) {
            let cfg = BrunnerMunzelConfig::default();
            let fwd = brunner_munzel_permutation(&x, &y, &cfg).expect("fwd");
            let rev = brunner_munzel_permutation(&y, &x, &cfg).expect("rev");

            let x_aff: Vec<f64> = x.iter().map(|&v| scale * v + offset).collect();
            let y_aff: Vec<f64> = y.iter().map(|&v| scale * v + offset).collect();
            let aff = brunner_munzel_permutation(&x_aff, &y_aff, &cfg).expect("aff");

            // Bounds.
            prop_assert!((0.0..=1.0).contains(&fwd.relative_effect));
            prop_assert!((-1.0..=1.0).contains(&fwd.cliffs_delta));
            prop_assert!(fwd.p_value > 0.0 && fwd.p_value <= 1.0);
            prop_assert!((0.0..=1.0).contains(&fwd.asymptotic_p_value));
            prop_assert!(
                fwd.relative_effect_ci_low <= fwd.relative_effect + 1e-12
                    && fwd.relative_effect <= fwd.relative_effect_ci_high + 1e-12
                    && fwd.relative_effect_ci_low >= 0.0
                    && fwd.relative_effect_ci_high <= 1.0
            );

            // Antisymmetry under (x, y) swap.
            prop_assert!((fwd.relative_effect + rev.relative_effect - 1.0).abs() < 1e-12);
            prop_assert!((fwd.cliffs_delta + rev.cliffs_delta).abs() < 1e-12);
            prop_assert!((fwd.degrees_of_freedom - rev.degrees_of_freedom).abs() < 1e-10);
            prop_assert!((fwd.p_value - rev.p_value).abs() < 1e-12);
            match (fwd.statistic, rev.statistic) {
                (BrunnerMunzelStatistic::Finite(a), BrunnerMunzelStatistic::Finite(b)) => {
                    prop_assert!((a + b).abs() < 1e-11);
                }
                (
                    BrunnerMunzelStatistic::CompleteSeparationUpper,
                    BrunnerMunzelStatistic::CompleteSeparationLower,
                )
                | (
                    BrunnerMunzelStatistic::CompleteSeparationLower,
                    BrunnerMunzelStatistic::CompleteSeparationUpper,
                ) => {}
                other => prop_assert!(false, "statistic antisymmetry violated: {other:?}"),
            }

            // Positive affine invariance (exact rank preservation).
            prop_assert!((fwd.relative_effect - aff.relative_effect).abs() < 1e-12);
            prop_assert!((fwd.p_value - aff.p_value).abs() < 1e-12);
        }
    }
}
