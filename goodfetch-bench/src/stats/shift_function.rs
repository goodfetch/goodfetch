//! Harrell-Davis quantile estimator (Harrell & Davis 1982) and Shift Function
//! decile comparison helper (Wilcox 1995/2017; Rousselet, Pernet & Wilcox 2017)
//! with simultaneous family-wise bootstrap confidence intervals and
//! Holm-Bonferroni adjusted p-values across deciles `0.1..=0.9`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::beta::regularized_incomplete_beta;
use super::brunner_munzel::unbiased_index;
use super::rng_from_u64;

/// Canonical nine deciles evaluated by [`shift_function_deciles`].
pub const DEFAULT_SHIFT_DECILES: [f64; 9] = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9];

/// Default bootstrap resample count (`B = 3_999`), giving Phipson-Smyth minimum
/// raw p-value `1 / 4_000 = 0.00025` (9-decile Holm floor `0.00225 << 0.05`)
/// and 11 tail order statistics per side for simultaneous 95% decile CIs.
pub const DEFAULT_SHIFT_BOOTSTRAP_RESAMPLES: usize = 3_999;

/// Default deterministic seed for Shift Function bootstrap resampling.
pub const DEFAULT_SHIFT_SEED: u64 = 0x541F_4693_DEC1_1E50;

/// Validation errors returned by [`harrell_davis_quantile`], [`shift_function_deciles`],
/// and [`shift_function`].
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShiftFunctionError {
    /// Sample lacked the minimum number of finite observations.
    #[error(
        "shift function requires at least {min_required} observation(s) in `{group}` (got {actual})"
    )]
    InsufficientSamples {
        /// Input group label (`"sample"`, `"x"`, or `"y"`).
        group: &'static str,
        /// Minimum observations required.
        min_required: usize,
        /// Actual observations supplied.
        actual: usize,
    },
    /// Input sample contained `NaN` or `±infinity`.
    #[error("shift function input `{group}` contains non-finite value at index {index}")]
    NonFiniteValue {
        /// Input group label (`"sample"`, `"x"`, or `"y"`).
        group: &'static str,
        /// Zero-based index of the first non-finite value.
        index: usize,
    },
    /// Quantile probability fell outside the open interval `(0.0, 1.0)`.
    #[error("quantile probability must lie strictly in (0, 1), got {quantile}")]
    InvalidQuantile {
        /// Formatted invalid quantile value.
        quantile: String,
    },
    /// Configuration parameter fell outside valid mathematical bounds.
    #[error("invalid shift function configuration: {detail}")]
    InvalidConfig {
        /// Human-readable validation failure detail.
        detail: String,
    },
}

/// Configuration for [`shift_function_deciles`] and [`shift_function`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShiftFunctionConfig {
    /// Deterministic `ChaCha20Rng` seed for bootstrap resampling.
    pub seed: u64,
    /// Number of independent bootstrap resamples `B`.
    pub resamples: usize,
    /// Family-wise significance level `alpha` in `(0, 1)` across all evaluated quantiles.
    pub alpha: f64,
}

impl Default for ShiftFunctionConfig {
    fn default() -> Self {
        Self {
            seed: DEFAULT_SHIFT_SEED,
            resamples: DEFAULT_SHIFT_BOOTSTRAP_RESAMPLES,
            alpha: 0.05,
        }
    }
}

impl ShiftFunctionConfig {
    /// Creates a default configuration with an explicit deterministic seed.
    #[must_use]
    pub fn with_seed(seed: u64) -> Self {
        Self {
            seed,
            ..Self::default()
        }
    }

    /// Overrides the bootstrap resample count `B`.
    #[must_use]
    pub const fn with_resamples(mut self, resamples: usize) -> Self {
        self.resamples = resamples;
        self
    }

    /// Overrides the family-wise significance level `alpha`.
    #[must_use]
    pub const fn with_alpha(mut self, alpha: f64) -> Self {
        self.alpha = alpha;
        self
    }
}

/// Harrell-Davis Shift Function estimate and confidence intervals at one quantile `q`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShiftDecileComparison {
    /// Evaluated quantile probability `q in (0, 1)`.
    pub quantile: f64,
    /// Harrell-Davis quantile estimate `Q_HD(x, q)` for baseline group `x`.
    pub x_quantile: f64,
    /// Harrell-Davis quantile estimate `Q_HD(y, q)` for candidate group `y`.
    pub y_quantile: f64,
    /// Estimated quantile shift `Delta(q) = Q_HD(y, q) - Q_HD(x, q)`.
    pub shift: f64,
    /// Bootstrap standard error of `Delta*(q)` across `B` resamples.
    pub standard_error: f64,
    /// Simultaneous family-wise `(1 - alpha)` CI lower bound (Bonferroni-adjusted across quantiles).
    pub ci_low: f64,
    /// Simultaneous family-wise `(1 - alpha)` CI upper bound (Bonferroni-adjusted across quantiles).
    pub ci_high: f64,
    /// Unadjusted pointwise `(1 - alpha)` bootstrap CI lower bound.
    pub pointwise_ci_low: f64,
    /// Unadjusted pointwise `(1 - alpha)` bootstrap CI upper bound.
    pub pointwise_ci_high: f64,
    /// Two-sided Phipson-Smyth bootstrap p-value, strictly in `(0.0, 1.0]`.
    pub raw_p_value: f64,
    /// Holm-Bonferroni FWER-adjusted p-value across all evaluated quantiles, in `(0.0, 1.0]`.
    pub adjusted_p_value: f64,
    /// `true` when the simultaneous `(1 - alpha)` CI excludes `0.0`.
    pub significant: bool,
}

/// Complete Harrell-Davis Shift Function comparison across a grid of quantiles.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShiftFunctionResult {
    /// Sample size of baseline group `x`.
    pub n_x: usize,
    /// Sample size of candidate group `y`.
    pub n_y: usize,
    /// Family-wise significance level `alpha`.
    pub alpha: f64,
    /// Number of bootstrap resamples `B`.
    pub resamples: usize,
    /// Deterministic `ChaCha20Rng` seed used.
    pub seed: u64,
    /// Per-quantile shifts, simultaneous CIs, and Holm-adjusted p-values sorted by `quantile`.
    pub deciles: Vec<ShiftDecileComparison>,
}

impl ShiftFunctionResult {
    /// Looks up the comparison entry for `quantile` (within `1e-9` tolerance).
    #[must_use]
    pub fn decile(&self, quantile: f64) -> Option<&ShiftDecileComparison> {
        self.deciles
            .iter()
            .find(|d| (d.quantile - quantile).abs() <= 1e-9)
    }

    /// Returns `true` if any evaluated quantile has a simultaneous CI excluding `0.0`.
    #[must_use]
    pub fn any_significant(&self) -> bool {
        self.deciles.iter().any(|d| d.significant)
    }
}

/// Computes the Harrell-Davis (1982) quantile estimator `Q_HD(sample, quantile)`
/// using Beta `((n + 1) * q, (n + 1) * (1 - q))` order-statistic weights.
///
/// # Errors
///
/// Returns [`ShiftFunctionError::InsufficientSamples`] if `sample` is empty,
/// [`ShiftFunctionError::NonFiniteValue`] if any observation is `NaN` or infinite,
/// or [`ShiftFunctionError::InvalidQuantile`] if `quantile` is outside `(0.0, 1.0)`.
pub fn harrell_davis_quantile(sample: &[f64], quantile: f64) -> Result<f64, ShiftFunctionError> {
    if sample.is_empty() {
        return Err(ShiftFunctionError::InsufficientSamples {
            group: "sample",
            min_required: 1,
            actual: 0,
        });
    }
    validate_finite("sample", sample)?;
    validate_quantile(quantile)?;

    let mut sorted = sample.to_vec();
    sorted.sort_unstable_by(f64::total_cmp);
    let weights = harrell_davis_weights(sorted.len(), quantile);
    Ok(weighted_dot(&sorted, &weights))
}

/// Computes the Harrell-Davis Shift Function `Delta(q) = Q_HD(y, q) - Q_HD(x, q)`
/// across all nine canonical deciles `0.1..=0.9` with simultaneous family-wise
/// bootstrap confidence intervals and Holm-Bonferroni adjusted p-values.
///
/// Sign convention: positive `shift` means candidate `y` has a larger quantile
/// than baseline `x` (matching [`super::brunner_munzel_permutation`] where
/// `relative_effect > 0.5` means `y > x`).
///
/// # Errors
///
/// Returns [`ShiftFunctionError`] on insufficient samples (`< 2` per group),
/// non-finite observations, or invalid configuration.
pub fn shift_function_deciles(
    x: &[f64],
    y: &[f64],
    config: &ShiftFunctionConfig,
) -> Result<ShiftFunctionResult, ShiftFunctionError> {
    shift_function(x, y, &DEFAULT_SHIFT_DECILES, config)
}

/// Computes the Harrell-Davis Shift Function `Delta(q) = Q_HD(y, q) - Q_HD(x, q)`
/// across a caller-supplied slice of quantiles in `(0.0, 1.0)` with simultaneous
/// family-wise bootstrap confidence intervals and Holm-Bonferroni adjusted p-values.
///
/// # Errors
///
/// Returns [`ShiftFunctionError`] on insufficient samples (`< 2` per group),
/// non-finite observations, empty or out-of-range quantiles, or invalid configuration.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "sample counts, quantile counts, and bootstrap counts fit cleanly in f64 and usize"
)]
pub fn shift_function(
    x: &[f64],
    y: &[f64],
    quantiles: &[f64],
    config: &ShiftFunctionConfig,
) -> Result<ShiftFunctionResult, ShiftFunctionError> {
    validate_shift_inputs(x, y, quantiles, config)?;

    // Canonical sorting guarantees invariance to input element ordering in x, y, and quantiles.
    let mut x_sorted = x.to_vec();
    x_sorted.sort_unstable_by(f64::total_cmp);
    let mut y_sorted = y.to_vec();
    y_sorted.sort_unstable_by(f64::total_cmp);
    let mut q_sorted = quantiles.to_vec();
    q_sorted.sort_unstable_by(f64::total_cmp);

    let n_x = x_sorted.len();
    let n_y = y_sorted.len();
    let quantile_count = q_sorted.len();
    let resamples = config.resamples;

    let weights_x: Vec<Vec<f64>> = q_sorted
        .iter()
        .map(|&quantile| harrell_davis_weights(n_x, quantile))
        .collect();
    let weights_y: Vec<Vec<f64>> = q_sorted
        .iter()
        .map(|&quantile| harrell_davis_weights(n_y, quantile))
        .collect();

    let mut boot_shifts: Vec<Vec<f64>> = (0..quantile_count)
        .map(|_| Vec::with_capacity(resamples))
        .collect();
    let mut rng = rng_from_u64(config.seed);
    let mut boot_x = vec![0.0_f64; n_x];
    let mut boot_y = vec![0.0_f64; n_y];

    for _ in 0..resamples {
        for slot in &mut boot_x {
            *slot = x_sorted[unbiased_index(&mut rng, n_x)];
        }
        for slot in &mut boot_y {
            *slot = y_sorted[unbiased_index(&mut rng, n_y)];
        }
        boot_x.sort_unstable_by(f64::total_cmp);
        boot_y.sort_unstable_by(f64::total_cmp);

        for idx in 0..quantile_count {
            let qx = weighted_dot(&boot_x, &weights_x[idx]);
            let qy = weighted_dot(&boot_y, &weights_y[idx]);
            boot_shifts[idx].push(qy - qx);
        }
    }

    let max_tail_k = resamples.div_ceil(2);
    let pt_tail_k =
        ((config.alpha * 0.5 * (resamples + 1) as f64).floor() as usize).clamp(1, max_tail_k);
    let sim_tail_k = ((config.alpha / (2.0 * quantile_count as f64) * (resamples + 1) as f64)
        .floor() as usize)
        .clamp(1, max_tail_k);

    let mut deciles = Vec::with_capacity(quantile_count);
    for idx in 0..quantile_count {
        let x_q = weighted_dot(&x_sorted, &weights_x[idx]);
        let y_q = weighted_dot(&y_sorted, &weights_y[idx]);
        deciles.push(summarize_quantile_draws(
            q_sorted[idx],
            x_q,
            y_q,
            &mut boot_shifts[idx],
            pt_tail_k,
            sim_tail_k,
        ));
    }

    apply_holm_bonferroni(&mut deciles);

    Ok(ShiftFunctionResult {
        n_x,
        n_y,
        alpha: config.alpha,
        resamples,
        seed: config.seed,
        deciles,
    })
}

fn validate_shift_inputs(
    x: &[f64],
    y: &[f64],
    quantiles: &[f64],
    config: &ShiftFunctionConfig,
) -> Result<(), ShiftFunctionError> {
    if x.len() < 2 {
        return Err(ShiftFunctionError::InsufficientSamples {
            group: "x",
            min_required: 2,
            actual: x.len(),
        });
    }
    if y.len() < 2 {
        return Err(ShiftFunctionError::InsufficientSamples {
            group: "y",
            min_required: 2,
            actual: y.len(),
        });
    }
    validate_finite("x", x)?;
    validate_finite("y", y)?;
    if quantiles.is_empty() {
        return Err(ShiftFunctionError::InvalidConfig {
            detail: "quantiles slice must contain at least one probability in (0, 1)".to_owned(),
        });
    }
    for &quantile in quantiles {
        validate_quantile(quantile)?;
    }
    if !config.alpha.is_finite() || config.alpha <= 0.0 || config.alpha >= 1.0 {
        return Err(ShiftFunctionError::InvalidConfig {
            detail: format!("alpha must lie strictly in (0, 1), got {}", config.alpha),
        });
    }
    if config.resamples == 0 {
        return Err(ShiftFunctionError::InvalidConfig {
            detail: "bootstrap resamples must be >= 1".to_owned(),
        });
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "bootstrap resample counts fit cleanly in f64"
)]
fn summarize_quantile_draws(
    quantile: f64,
    x_quantile: f64,
    y_quantile: f64,
    draws: &mut [f64],
    pt_tail_k: usize,
    sim_tail_k: usize,
) -> ShiftDecileComparison {
    let resamples = draws.len();
    let shift = y_quantile - x_quantile;
    let standard_error = sample_std_dev(draws);
    draws.sort_unstable_by(f64::total_cmp);

    let pt_lo = draws[pt_tail_k - 1];
    let pt_hi = draws[resamples - pt_tail_k];
    let sim_lo = draws[sim_tail_k - 1];
    let sim_hi = draws[resamples - sim_tail_k];
    let ci_low = sim_lo.min(sim_hi);
    let ci_high = sim_lo.max(sim_hi);

    let scale = shift
        .abs()
        .max(x_quantile.abs())
        .max(y_quantile.abs())
        .max(1.0);
    let zero_eps = 1.0e-12 * scale;
    let mut neg_count = 0usize;
    let mut pos_count = 0usize;
    for &draw in draws.iter() {
        if draw < -zero_eps {
            neg_count += 1;
        } else if draw > zero_eps {
            pos_count += 1;
        }
    }
    let zero_count = resamples - neg_count - pos_count;
    let c_neg = neg_count as f64 + 0.5 * zero_count as f64;
    let c_pos = pos_count as f64 + 0.5 * zero_count as f64;
    let min_tail = c_neg.min(c_pos);
    let min_p = 1.0 / (resamples + 1) as f64;
    let raw_p = ((2.0 * min_tail + 1.0) / (resamples + 1) as f64).clamp(min_p, 1.0);

    ShiftDecileComparison {
        quantile,
        x_quantile,
        y_quantile,
        shift,
        standard_error,
        ci_low,
        ci_high,
        pointwise_ci_low: pt_lo.min(pt_hi),
        pointwise_ci_high: pt_lo.max(pt_hi),
        raw_p_value: raw_p,
        adjusted_p_value: raw_p,
        significant: ci_low > 0.0 || ci_high < 0.0,
    }
}

fn validate_finite(group: &'static str, values: &[f64]) -> Result<(), ShiftFunctionError> {
    for (index, &v) in values.iter().enumerate() {
        if !v.is_finite() {
            return Err(ShiftFunctionError::NonFiniteValue { group, index });
        }
    }
    Ok(())
}

fn validate_quantile(quantile: f64) -> Result<(), ShiftFunctionError> {
    if !quantile.is_finite() || quantile <= 0.0 || quantile >= 1.0 {
        return Err(ShiftFunctionError::InvalidQuantile {
            quantile: quantile.to_string(),
        });
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "sample sizes convert cleanly to f64 for Beta shape parameters"
)]
fn harrell_davis_weights(sample_len: usize, quantile: f64) -> Vec<f64> {
    let len_f = sample_len as f64;
    let alpha_shape = (len_f + 1.0) * quantile;
    let beta_shape = (len_f + 1.0) * (1.0 - quantile);
    let mut weights = Vec::with_capacity(sample_len);
    let mut prev_cdf = 0.0_f64;
    let mut sum = 0.0_f64;

    for idx in 1..=sample_len {
        let cdf = if idx == sample_len {
            1.0
        } else {
            regularized_incomplete_beta(idx as f64 / len_f, alpha_shape, beta_shape)
        };
        let weight = (cdf - prev_cdf).max(0.0);
        weights.push(weight);
        sum += weight;
        prev_cdf = cdf;
    }

    if sum > 0.0 {
        for weight in &mut weights {
            *weight /= sum;
        }
    }
    weights
}

fn weighted_dot(sorted: &[f64], weights: &[f64]) -> f64 {
    sorted.iter().zip(weights).map(|(&x, &w)| x * w).sum()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "bootstrap resample counts fit cleanly in f64"
)]
fn sample_std_dev(values: &[f64]) -> f64 {
    if values.len() <= 1 {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let ss: f64 = values
        .iter()
        .map(|&v| {
            let d = v - mean;
            d * d
        })
        .sum();
    (ss / (values.len() - 1) as f64).max(0.0).sqrt()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "number of evaluated quantiles is small"
)]
fn apply_holm_bonferroni(deciles: &mut [ShiftDecileComparison]) {
    let m = deciles.len();
    let mut order: Vec<usize> = (0..m).collect();
    order.sort_by(|&a, &b| {
        deciles[a]
            .raw_p_value
            .total_cmp(&deciles[b].raw_p_value)
            .then_with(|| a.cmp(&b))
    });
    let mut running_max = 0.0_f64;
    for (rank, &idx) in order.iter().enumerate() {
        let factor = (m - rank) as f64;
        let adj = (deciles[idx].raw_p_value * factor)
            .min(1.0)
            .max(running_max);
        running_max = adj;
        deciles[idx].adjusted_p_value = adj;
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::stats::brunner_munzel::{BrunnerMunzelConfig, brunner_munzel_permutation};

    #[test]
    fn harrell_davis_quantile_matches_exact_closed_form_beta_weight_oracles() {
        // n = 1: Q_HD([42.0], q) = 42.0 for any q in (0, 1).
        for q in [0.1, 0.5, 0.9] {
            let got = harrell_davis_quantile(&[42.0], q).expect("n=1");
            assert!((got - 42.0).abs() < 1e-14);
        }

        // n = 2, q = 0.5: Beta(1.5, 1.5) symmetry -> w = [0.5, 0.5].
        let q2 = harrell_davis_quantile(&[10.0, 20.0], 0.5).expect("n=2");
        assert!((q2 - 15.0).abs() < 1e-13, "expected 15.0, got {q2}");

        // n = 3, q = 0.5: Beta(2, 2) CDF = 3t^2 - 2t^3 -> exact weights [7/27, 13/27, 7/27].
        // Unsorted input [10.0, 1.0, 2.0] -> (7*1 + 13*2 + 7*10) / 27 = 103/27.
        let q3 = harrell_davis_quantile(&[10.0, 1.0, 2.0], 0.5).expect("n=3");
        let expected_q3 = 103.0 / 27.0;
        assert!(
            (q3 - expected_q3).abs() < 1e-13,
            "expected 103/27 = {expected_q3}, got {q3}"
        );

        // n = 4, q = 0.2: Beta(1, 4) CDF = 1 - (1 - t)^4 -> exact weights [175, 65, 15, 1] / 256.
        let q4 = harrell_davis_quantile(&[40.0, 10.0, 30.0, 20.0], 0.2).expect("n=4");
        let expected_q4 = (175.0 * 10.0 + 65.0 * 20.0 + 15.0 * 30.0 + 1.0 * 40.0) / 256.0;
        assert!(
            (q4 - expected_q4).abs() < 1e-13,
            "expected {expected_q4}, got {q4}"
        );
    }

    #[test]
    fn shift_function_deciles_detects_pure_upper_tail_shift_when_medians_match() {
        // 50 observations each: identical lower 70% (including median = 100.0),
        // while candidate's top 30% suffers a +35..+80 ms tail-latency regression.
        let mut baseline = Vec::with_capacity(50);
        let mut candidate = Vec::with_capacity(50);
        for i in 0..50_u32 {
            let base = 95.0 + f64::from(i) * (10.0 / 49.0);
            baseline.push(base);
            if i < 35 {
                candidate.push(base);
            } else {
                let tail_step = f64::from(i - 35);
                candidate.push(base + 35.0 + tail_step * 3.0);
            }
        }

        let cfg = ShiftFunctionConfig::with_seed(0x4693_0001).with_resamples(3_999);
        let res = shift_function_deciles(&baseline, &candidate, &cfg).expect("tail shift");
        assert_eq!(res.deciles.len(), 9);
        assert!(res.any_significant());

        // Lower deciles and median match closely and remain non-significant.
        let d10 = res.decile(0.1).expect("d10");
        let d50 = res.decile(0.5).expect("d50");
        assert!(
            !d10.significant && d10.ci_low <= 0.0 && d10.ci_high >= 0.0,
            "d10 should not show shift: {d10:?}"
        );
        assert!(
            !d50.significant && d50.ci_low <= 0.0 && d50.ci_high >= 0.0,
            "median must match without false positive: {d50:?}"
        );

        // Upper-tail deciles (0.8, 0.9) unambiguously detect the positive tail regression.
        for q in [0.8, 0.9] {
            let dq = res.decile(q).expect("upper decile");
            assert!(
                dq.shift > 25.0 && dq.ci_low > 0.0 && dq.significant && dq.adjusted_p_value < 0.05,
                "expected significant upper-tail shift at q={q}, got {dq:?}"
            );
        }
    }

    #[test]
    fn shift_function_deciles_detects_crossing_cdf_spread_shift_invisible_to_brunner_munzel() {
        // Symmetric crossing-CDF distributions centered identically at 100.0:
        // Brunner-Munzel reports exact stochastic equality (theta = 0.5),
        // while Shift Function detects both negative lower-tail and positive upper-tail shifts.
        let mut tight = Vec::with_capacity(40);
        let mut wide = Vec::with_capacity(40);
        for i in 0..40_u32 {
            let u = (f64::from(i) + 0.5) / 40.0 - 0.5; // symmetric in (-0.5, +0.5)
            tight.push(100.0 + 4.0 * u);
            wide.push(100.0 + 80.0 * u);
        }

        let bm = brunner_munzel_permutation(&tight, &wide, &BrunnerMunzelConfig::with_seed(99))
            .expect("bm crossing cdf");
        assert!(
            (bm.relative_effect - 0.5).abs() < 1e-12 && bm.p_value > 0.5,
            "crossing CDF must have exact stochastic equality theta=0.5, got {bm:?}"
        );

        let sf = shift_function_deciles(&tight, &wide, &ShiftFunctionConfig::with_seed(99))
            .expect("shift crossing cdf");
        let d10 = sf.decile(0.1).expect("d10");
        let d20 = sf.decile(0.2).expect("d20");
        let d50 = sf.decile(0.5).expect("d50");
        let d80 = sf.decile(0.8).expect("d80");
        let d90 = sf.decile(0.9).expect("d90");

        assert!(
            d10.ci_high < 0.0 && d10.significant && d20.ci_high < 0.0 && d20.significant,
            "lower deciles must detect negative shift: d10={d10:?}, d20={d20:?}"
        );
        assert!(
            d50.shift.abs() < 1e-9 && !d50.significant,
            "median must stay 0.0 and non-significant: {d50:?}"
        );
        assert!(
            d80.ci_low > 0.0 && d80.significant && d90.ci_low > 0.0 && d90.significant,
            "upper deciles must detect positive shift: d80={d80:?}, d90={d90:?}"
        );
    }

    #[test]
    fn shift_function_determinism_order_invariance_zero_variance_and_validation() {
        let x = [10.0, 12.0, 11.0, 13.0, 14.0, 15.0, 16.0, 17.0];
        let y = [10.0, 11.5, 12.5, 13.5, 15.0, 22.0, 30.0, 45.0];
        let cfg = ShiftFunctionConfig::with_seed(0xDEC1_0001).with_resamples(999);

        let r1 = shift_function_deciles(&x, &y, &cfg).expect("r1");
        let r2 = shift_function_deciles(&x, &y, &cfg).expect("r2");
        assert_eq!(r1, r2, "same seed must yield bit-identical shift function");

        let mut x_rev = x;
        let mut y_rev = y;
        x_rev.reverse();
        y_rev.reverse();
        let r_rev = shift_function_deciles(&x_rev, &y_rev, &cfg).expect("r_rev");
        assert_eq!(
            r1, r_rev,
            "shift function must be invariant to element order within x and y"
        );

        // Zero-variance identical samples -> shift = 0, p = 1.0, not significant.
        let same = shift_function_deciles(&[5.0; 10], &[5.0; 10], &cfg).expect("same");
        assert!(!same.any_significant());
        for d in &same.deciles {
            assert!((d.shift - 0.0).abs() < 1e-14);
            assert!((d.ci_low - 0.0).abs() < 1e-14);
            assert!((d.ci_high - 0.0).abs() < 1e-14);
            assert!((d.raw_p_value - 1.0).abs() < 1e-14);
            assert!((d.adjusted_p_value - 1.0).abs() < 1e-14);
        }

        // Zero-variance separated constant samples -> exact shift = +7.0, strictly positive Phipson-Smyth p.
        let shifted = shift_function_deciles(&[5.0; 10], &[12.0; 10], &cfg).expect("shifted");
        assert!(shifted.any_significant());
        for d in &shifted.deciles {
            assert!((d.shift - 7.0).abs() < 1e-13);
            assert!((d.ci_low - 7.0).abs() < 1e-13);
            assert!((d.ci_high - 7.0).abs() < 1e-13);
            assert!(d.significant);
            assert!(d.raw_p_value >= 1.0 / 1_000.0 - 1e-15);
            assert!(d.adjusted_p_value < 0.05);
        }

        // Validation errors.
        assert_eq!(
            harrell_davis_quantile(&[], 0.5),
            Err(ShiftFunctionError::InsufficientSamples {
                group: "sample",
                min_required: 1,
                actual: 0,
            })
        );
        assert!(matches!(
            harrell_davis_quantile(&[1.0, 2.0], 0.0),
            Err(ShiftFunctionError::InvalidQuantile { .. })
        ));
        assert!(matches!(
            harrell_davis_quantile(&[1.0, 2.0], 1.0),
            Err(ShiftFunctionError::InvalidQuantile { .. })
        ));
        assert_eq!(
            shift_function_deciles(&[1.0], &[1.0, 2.0], &cfg),
            Err(ShiftFunctionError::InsufficientSamples {
                group: "x",
                min_required: 2,
                actual: 1,
            })
        );
        assert_eq!(
            shift_function_deciles(&[1.0, f64::NAN], &[1.0, 2.0], &cfg),
            Err(ShiftFunctionError::NonFiniteValue {
                group: "x",
                index: 1,
            })
        );
        assert!(matches!(
            shift_function(&[1.0, 2.0], &[3.0, 4.0], &[], &cfg),
            Err(ShiftFunctionError::InvalidConfig { .. })
        ));
        assert!(matches!(
            shift_function_deciles(&[1.0, 2.0], &[3.0, 4.0], &cfg.with_resamples(0)),
            Err(ShiftFunctionError::InvalidConfig { .. })
        ));
        assert!(matches!(
            shift_function_deciles(&[1.0, 2.0], &[3.0, 4.0], &cfg.with_alpha(1.0)),
            Err(ShiftFunctionError::InvalidConfig { .. })
        ));
    }

    proptest! {
        #![proptest_config(goodfetch_test_support::proptest_config())]

        #[test]
        fn harrell_davis_and_shift_function_invariants_monotonicity_equivariance_and_nesting(
            x in prop::collection::vec(-500.0_f64..500.0_f64, 4..=16),
            y in prop::collection::vec(-500.0_f64..500.0_f64, 4..=16),
            scale in 0.1_f64..50.0_f64,
            offset in -200.0_f64..200.0_f64,
        ) {
            // 1. Harrell-Davis range, monotonicity, affine equivariance, and negation symmetry.
            let q2 = harrell_davis_quantile(&x, 0.2).expect("q2");
            let q5 = harrell_davis_quantile(&x, 0.5).expect("q5");
            let q8 = harrell_davis_quantile(&x, 0.8).expect("q8");
            let min_x = x.iter().copied().fold(f64::INFINITY, f64::min);
            let max_x = x.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            prop_assert!(min_x - 1e-11 <= q2 && q2 <= q5 + 1e-11 && q5 <= q8 + 1e-11 && q8 <= max_x + 1e-11);

            let x_aff: Vec<f64> = x.iter().map(|&v| scale * v + offset).collect();
            let q5_aff = harrell_davis_quantile(&x_aff, 0.5).expect("q5_aff");
            prop_assert!((q5_aff - (scale * q5 + offset)).abs() < 1e-8);

            let x_neg: Vec<f64> = x.iter().map(|&v| -v).collect();
            let q8_neg = harrell_davis_quantile(&x_neg, 0.8).expect("q8_neg");
            prop_assert!((q8_neg + q2).abs() < 1e-9);

            // 2. Shift Function simultaneous-vs-pointwise nesting, Holm monotonicity, and antisymmetry.
            let cfg = ShiftFunctionConfig::with_seed(12345).with_resamples(299);
            let fwd = shift_function_deciles(&x, &y, &cfg).expect("fwd");
            let rev = shift_function_deciles(&y, &x, &cfg).expect("rev");
            prop_assert_eq!(fwd.deciles.len(), 9);
            for (df, dr) in fwd.deciles.iter().zip(&rev.deciles) {
                prop_assert!((df.shift + dr.shift).abs() < 1e-10);
                prop_assert!(df.ci_low <= df.pointwise_ci_low + 1e-12);
                prop_assert!(df.pointwise_ci_low <= df.pointwise_ci_high + 1e-12);
                prop_assert!(df.pointwise_ci_high <= df.ci_high + 1e-12);
                prop_assert!(df.raw_p_value > 0.0 && df.raw_p_value <= 1.0);
                prop_assert!(df.adjusted_p_value >= df.raw_p_value - 1e-15 && df.adjusted_p_value <= 1.0);
            }
        }
    }
}
