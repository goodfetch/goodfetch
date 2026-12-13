//! Dual leak-slope trend evaluator and process-tree telemetry for on-demand
//! Collie and Foxhound soaks (Spec `#4668`, `#4677`, `#4678`).
//!
//! Combines ordinary least squares (OLS) two-sided 99% confidence intervals
//! with nonparametric Theil–Sen median slope and Mann–Kendall monotonic trend
//! tests over steady-state `sum(PSS)` and open-handle time series after
//! discarding initial warmup windows. Single-point allocator or GC spikes can
//! skew naive OLS, whereas pairing Theil–Sen magnitude with Mann–Kendall
//! significance rejects real steady-state leaks without false alarms on
//! stationary spiked series.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::resident::private_resident_bytes_of;

/// One telemetry sample recorded during a soak run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoakSample {
    /// Elapsed wall time since the soak started, in seconds.
    pub elapsed_seconds: f64,
    /// Full process-tree proportional set size (`sum(PSS)`), in bytes.
    pub sum_pss_bytes: u64,
    /// Total open file descriptors / handles across the process tree.
    pub open_handles: u64,
    /// Optional SQLite allocator / live-heap accounting, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqlite_alloc_bytes: Option<u64>,
    /// Optional SQLite WAL total size on disk, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wal_bytes: Option<u64>,
}

/// A child or helper process still alive after soak teardown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurvivingProcess {
    /// Operating-system process identifier.
    pub pid: u32,
    /// Executable or command name for diagnostics.
    pub name: String,
}

/// Dual OLS + nonparametric trend metrics for one steady-state series,
/// expressed per minute (`units / min`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrendMetrics {
    /// Number of steady-state points evaluated after warmup discard.
    pub samples: usize,
    /// OLS fitted slope in units per minute.
    pub ols_slope_per_min: f64,
    /// Lower bound of the two-sided 99% OLS slope confidence interval.
    pub ols_ci99_low_per_min: f64,
    /// Upper bound of the two-sided 99% OLS slope confidence interval.
    pub ols_ci99_high_per_min: f64,
    /// Nonparametric Theil–Sen median pairwise slope in units per minute.
    pub theil_sen_slope_per_min: f64,
    /// Mann–Kendall score `S`.
    pub mann_kendall_s: i64,
    /// Continuity-corrected Mann–Kendall `Z` statistic.
    pub mann_kendall_z: f64,
    /// Kendall's `tau` rank correlation in `[-1.0, 1.0]`.
    pub mann_kendall_tau: f64,
    /// Two-sided Mann–Kendall `p`-value.
    pub mann_kendall_p_two_sided: f64,
    /// One-sided upper-tail Mann–Kendall `p`-value (testing upward drift).
    pub mann_kendall_p_increasing: f64,
}

/// Steady-state stability ceilings for [`evaluate_soak`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeakThresholds {
    /// Initial samples to discard as warmup before computing steady-state trends.
    pub warmup_samples: usize,
    /// Maximum allowed steady-state memory leak slope in bytes per minute.
    pub max_pss_slope_bytes_per_min: f64,
    /// Maximum allowed steady-state open-handle leak slope in handles per minute.
    pub max_handle_slope_per_min: f64,
    /// One-sided Mann–Kendall significance level (e.g. `0.01`).
    pub trend_alpha: f64,
    /// Optional absolute peak `sum(PSS)` ceiling in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_peak_pss_bytes: Option<u64>,
    /// Optional absolute peak WAL size ceiling in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wal_bytes: Option<u64>,
}

impl LeakThresholds {
    /// Conservative defaults for browser and disk soaks: discard `warmup_samples`,
    /// fail if robust memory drift exceeds `256 KiB/min` or handles climb above
    /// `2.0 handles/min` at `alpha = 0.01`.
    #[must_use]
    pub const fn default_with_warmup(warmup_samples: usize) -> Self {
        Self {
            warmup_samples,
            max_pss_slope_bytes_per_min: 256.0 * 1024.0,
            max_handle_slope_per_min: 2.0,
            trend_alpha: 0.01,
            max_peak_pss_bytes: None,
            max_wal_bytes: None,
        }
    }
}

/// Full structured report returned by [`evaluate_soak`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoakEvaluation {
    /// Total samples collected before warmup discard.
    pub total_samples: usize,
    /// Number of warmup samples discarded.
    pub warmup_discarded: usize,
    /// Number of steady-state samples evaluated.
    pub steady_state_samples: usize,
    /// Peak `sum(PSS)` across steady-state samples, in bytes.
    pub peak_pss_bytes: u64,
    /// Peak open handles across steady-state samples.
    pub peak_open_handles: u64,
    /// Peak SQLite allocator bytes across steady-state samples, if sampled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_sqlite_alloc_bytes: Option<u64>,
    /// Peak WAL bytes across steady-state samples, if sampled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_wal_bytes: Option<u64>,
    /// Trend statistics for `sum(PSS)` in bytes per minute.
    pub pss_trend: TrendMetrics,
    /// Trend statistics for open handles in handles per minute.
    pub handle_trend: TrendMetrics,
    /// Any surviving child processes detected at teardown.
    pub surviving_children: Vec<SurvivingProcess>,
    /// `true` iff every steady-state trend, ceiling, and teardown check passed.
    pub passed: bool,
    /// Human-readable reasons when `passed` is `false`.
    pub failure_reasons: Vec<String>,
}

/// Why a soak series could not be evaluated.
#[derive(Clone, Debug, PartialEq, Error)]
#[non_exhaustive]
pub enum SoakEvaluationError {
    /// Fewer than 3 steady-state samples remain after warmup discard.
    #[error(
        "need at least 3 steady-state samples after discarding {warmup} warmup samples, got {remaining}"
    )]
    TooFewSamples {
        /// Discarded warmup count.
        warmup: usize,
        /// Remaining steady-state sample count.
        remaining: usize,
    },
    /// Every steady-state sample shares the same timestamp (`S_xx == 0`).
    #[error("steady-state samples have zero elapsed time span")]
    ZeroTimeSpan,
    /// A sample contained a non-finite floating-point value.
    #[error("non-finite value encountered in soak series")]
    NonFiniteInput,
    /// Too few steady-state samples remain for Mann–Kendall significance to be
    /// reachable at the configured `trend_alpha`.
    #[error(
        "steady-state sample count {remaining} cannot reach Mann-Kendall p < {trend_alpha} (minimum achievable p = {min_achievable_p:.4}); collect more steady-state samples or raise trend_alpha"
    )]
    InsufficientPowerForAlpha {
        /// Remaining steady-state sample count.
        remaining: usize,
        /// Configured one-sided Mann–Kendall significance level.
        trend_alpha: f64,
        /// Minimum continuity-corrected `p_increasing` achievable for `remaining` samples.
        min_achievable_p: f64,
    },
}

/// Evaluates OLS 99% CI, Theil–Sen median slope, and Mann–Kendall monotonic
/// trend on `(elapsed_minutes, value)` pairs.
///
/// # Errors
///
/// Returns [`SoakEvaluationError`] if fewer than 3 points are supplied, any
/// coordinate is non-finite, or all `x` values are identical.
pub fn evaluate_series(points: &[(f64, f64)]) -> Result<TrendMetrics, SoakEvaluationError> {
    let n = points.len();
    if n < 3 {
        return Err(SoakEvaluationError::TooFewSamples {
            warmup: 0,
            remaining: n,
        });
    }
    if points.iter().any(|(x, y)| !x.is_finite() || !y.is_finite()) {
        return Err(SoakEvaluationError::NonFiniteInput);
    }

    let n_f = usize_to_f64(n);
    let mean_x = points.iter().map(|(x, _)| *x).sum::<f64>() / n_f;
    let mean_y = points.iter().map(|(_, y)| *y).sum::<f64>() / n_f;

    let mut sum_sq_x = 0.0_f64;
    let mut sum_cross_xy = 0.0_f64;
    for &(x, y) in points {
        let dx = x - mean_x;
        let dy = y - mean_y;
        sum_sq_x += dx * dx;
        sum_cross_xy += dx * dy;
    }
    if sum_sq_x <= 0.0 {
        return Err(SoakEvaluationError::ZeroTimeSpan);
    }

    let ols_slope = sum_cross_xy / sum_sq_x;
    let intercept = mean_y - ols_slope * mean_x;

    let rss: f64 = points
        .iter()
        .map(|&(x, y)| {
            let resid = y - (intercept + ols_slope * x);
            resid * resid
        })
        .sum();
    let df = n - 2;
    let s_e = (rss / usize_to_f64(df)).sqrt();
    let se_slope = s_e / sum_sq_x.sqrt();
    let t_crit = student_t_99_two_sided(df);
    let half_width = t_crit * se_slope;

    let theil_sen_slope = theil_sen(points)?;
    let (mk_s, mk_z, mk_tau, mk_p_two, mk_p_inc) = mann_kendall(points);

    Ok(TrendMetrics {
        samples: n,
        ols_slope_per_min: ols_slope,
        ols_ci99_low_per_min: ols_slope - half_width,
        ols_ci99_high_per_min: ols_slope + half_width,
        theil_sen_slope_per_min: theil_sen_slope,
        mann_kendall_s: mk_s,
        mann_kendall_z: mk_z,
        mann_kendall_tau: mk_tau,
        mann_kendall_p_two_sided: mk_p_two,
        mann_kendall_p_increasing: mk_p_inc,
    })
}

/// Evaluates a full soak time series after discarding `thresholds.warmup_samples`
/// and checks trend ceilings, absolute caps, and zero surviving children.
///
/// # Errors
///
/// Returns [`SoakEvaluationError`] if fewer than 3 steady-state samples remain,
/// the remaining sample count cannot mathematically reach `p < thresholds.trend_alpha`
/// under continuity-corrected Mann–Kendall, any input or threshold is non-finite,
/// or the steady-state time span is zero.
pub fn evaluate_soak(
    samples: &[SoakSample],
    thresholds: &LeakThresholds,
    surviving_children: &[SurvivingProcess],
) -> Result<SoakEvaluation, SoakEvaluationError> {
    let total_samples = samples.len();
    let warmup = thresholds.warmup_samples.min(total_samples);
    let steady = &samples[warmup..];
    if steady.len() < 3 {
        return Err(SoakEvaluationError::TooFewSamples {
            warmup: thresholds.warmup_samples,
            remaining: steady.len(),
        });
    }
    if !thresholds.trend_alpha.is_finite()
        || !thresholds.max_pss_slope_bytes_per_min.is_finite()
        || !thresholds.max_handle_slope_per_min.is_finite()
    {
        return Err(SoakEvaluationError::NonFiniteInput);
    }
    let min_achievable_p = min_achievable_mann_kendall_p(steady.len());
    if thresholds.trend_alpha <= 0.0 || min_achievable_p >= thresholds.trend_alpha {
        return Err(SoakEvaluationError::InsufficientPowerForAlpha {
            remaining: steady.len(),
            trend_alpha: thresholds.trend_alpha,
            min_achievable_p,
        });
    }

    let pss_points: Vec<(f64, f64)> = steady
        .iter()
        .map(|sample| {
            (
                sample.elapsed_seconds / 60.0,
                u64_to_f64(sample.sum_pss_bytes),
            )
        })
        .collect();
    let handle_points: Vec<(f64, f64)> = steady
        .iter()
        .map(|sample| {
            (
                sample.elapsed_seconds / 60.0,
                u64_to_f64(sample.open_handles),
            )
        })
        .collect();

    let pss_trend = evaluate_series(&pss_points)?;
    let handle_trend = evaluate_series(&handle_points)?;

    let peak_pss_bytes = steady
        .iter()
        .map(|sample| sample.sum_pss_bytes)
        .max()
        .unwrap_or(0);
    let peak_open_handles = steady
        .iter()
        .map(|sample| sample.open_handles)
        .max()
        .unwrap_or(0);
    let peak_sqlite_alloc_bytes = steady.iter().filter_map(|s| s.sqlite_alloc_bytes).max();
    let peak_wal_bytes = steady.iter().filter_map(|s| s.wal_bytes).max();

    let failure_reasons = collect_failure_reasons(
        thresholds,
        &pss_trend,
        &handle_trend,
        peak_pss_bytes,
        peak_wal_bytes,
        surviving_children,
    );

    Ok(SoakEvaluation {
        total_samples,
        warmup_discarded: warmup,
        steady_state_samples: steady.len(),
        peak_pss_bytes,
        peak_open_handles,
        peak_sqlite_alloc_bytes,
        peak_wal_bytes,
        pss_trend,
        handle_trend,
        surviving_children: surviving_children.to_vec(),
        passed: failure_reasons.is_empty(),
        failure_reasons,
    })
}

fn collect_failure_reasons(
    thresholds: &LeakThresholds,
    pss_trend: &TrendMetrics,
    handle_trend: &TrendMetrics,
    peak_pss_bytes: u64,
    peak_wal_bytes: Option<u64>,
    surviving_children: &[SurvivingProcess],
) -> Vec<String> {
    let mut failure_reasons = Vec::new();

    if pss_trend.theil_sen_slope_per_min > thresholds.max_pss_slope_bytes_per_min
        && pss_trend.mann_kendall_z > 0.0
        && pss_trend.mann_kendall_p_increasing < thresholds.trend_alpha
    {
        failure_reasons.push(format!(
            "steady-state sum(PSS) leak detected: Theil-Sen slope {:.1} B/min exceeds ceiling {:.1} B/min (Mann-Kendall Z={:.3}, p={:.4}, OLS 99% CI=[{:.1}, {:.1}] B/min)",
            pss_trend.theil_sen_slope_per_min,
            thresholds.max_pss_slope_bytes_per_min,
            pss_trend.mann_kendall_z,
            pss_trend.mann_kendall_p_increasing,
            pss_trend.ols_ci99_low_per_min,
            pss_trend.ols_ci99_high_per_min,
        ));
    }

    if handle_trend.theil_sen_slope_per_min > thresholds.max_handle_slope_per_min
        && handle_trend.mann_kendall_z > 0.0
        && handle_trend.mann_kendall_p_increasing < thresholds.trend_alpha
    {
        failure_reasons.push(format!(
            "steady-state open-handle leak detected: Theil-Sen slope {:.3} handles/min exceeds ceiling {:.3} handles/min (Mann-Kendall Z={:.3}, p={:.4}, OLS 99% CI=[{:.3}, {:.3}])",
            handle_trend.theil_sen_slope_per_min,
            thresholds.max_handle_slope_per_min,
            handle_trend.mann_kendall_z,
            handle_trend.mann_kendall_p_increasing,
            handle_trend.ols_ci99_low_per_min,
            handle_trend.ols_ci99_high_per_min,
        ));
    }

    if let Some(ceiling) = thresholds.max_peak_pss_bytes
        && peak_pss_bytes > ceiling
    {
        failure_reasons.push(format!(
            "steady-state peak sum(PSS) {peak_pss_bytes} bytes exceeded ceiling {ceiling} bytes"
        ));
    }

    if let (Some(ceiling), Some(peak_wal)) = (thresholds.max_wal_bytes, peak_wal_bytes)
        && peak_wal > ceiling
    {
        failure_reasons.push(format!(
            "steady-state peak WAL size {peak_wal} bytes exceeded ceiling {ceiling} bytes"
        ));
    }

    if !surviving_children.is_empty() {
        let names: Vec<String> = surviving_children
            .iter()
            .map(|proc| format!("{}({})", proc.name, proc.pid))
            .collect();
        failure_reasons.push(format!(
            "non-zero surviving child processes after teardown ({}): {}",
            surviving_children.len(),
            names.join(", ")
        ));
    }

    failure_reasons
}

/// Computes the nonparametric Theil–Sen median pairwise slope.
fn theil_sen(points: &[(f64, f64)]) -> Result<f64, SoakEvaluationError> {
    let mut slopes = Vec::with_capacity(points.len() * (points.len() - 1) / 2);
    for (i, &(xi, yi)) in points.iter().enumerate() {
        for &(xj, yj) in &points[(i + 1)..] {
            let dx = xj - xi;
            if dx.abs() > f64::EPSILON {
                slopes.push((yj - yi) / dx);
            }
        }
    }
    if slopes.is_empty() {
        return Err(SoakEvaluationError::ZeroTimeSpan);
    }
    slopes.sort_by(f64::total_cmp);
    let mid = slopes.len() / 2;
    if slopes.len().is_multiple_of(2) {
        Ok(f64::midpoint(slopes[mid - 1], slopes[mid]))
    } else {
        Ok(slopes[mid])
    }
}

/// Minimum achievable one-sided continuity-corrected Mann–Kendall `p_increasing`
/// for `n` steady-state samples (strictly increasing with zero ties).
fn min_achievable_mann_kendall_p(n: usize) -> f64 {
    if n < 2 {
        return 1.0;
    }
    let n_f = usize_to_f64(n);
    let max_s = n_f * (n_f - 1.0) / 2.0;
    let var_s = n_f * (n_f - 1.0) * (2.0 * n_f + 5.0) / 18.0;
    if var_s <= 0.0 || max_s <= 1.0 {
        return 0.5;
    }
    let max_z = (max_s - 1.0) / var_s.sqrt();
    (0.5 * erfc(max_z / std::f64::consts::SQRT_2)).clamp(0.0, 1.0)
}

/// Computes Mann–Kendall `(S, Z, tau, p_two_sided, p_increasing)` with tie correction.
fn mann_kendall(points: &[(f64, f64)]) -> (i64, f64, f64, f64, f64) {
    let n = points.len();
    let mut s: i64 = 0;
    for (i, &(_, yi)) in points.iter().enumerate() {
        for &(_, yj) in &points[(i + 1)..] {
            let diff = yj - yi;
            if diff > 0.0 {
                s += 1;
            } else if diff < 0.0 {
                s -= 1;
            }
        }
    }

    let pairs = usize_to_f64(n * (n - 1) / 2);
    let tau = i64_to_f64(s) / pairs;

    // Tie correction term: sum over tied value groups of t * (t - 1) * (2t + 5).
    let mut sorted_y: Vec<f64> = points.iter().map(|&(_, y)| y).collect();
    sorted_y.sort_by(f64::total_cmp);
    let mut tie_correction = 0.0_f64;
    let mut run_len: usize = 1;
    for window in sorted_y.windows(2) {
        #[expect(
            clippy::float_cmp,
            reason = "non-finite inputs are rejected before Mann-Kendall and -0.0 == +0.0 must be treated as a tie"
        )]
        let tied = window[0] == window[1];
        if tied {
            run_len += 1;
        } else {
            if run_len > 1 {
                let t = usize_to_f64(run_len);
                tie_correction += t * (t - 1.0) * (2.0 * t + 5.0);
            }
            run_len = 1;
        }
    }
    if run_len > 1 {
        let t = usize_to_f64(run_len);
        tie_correction += t * (t - 1.0) * (2.0 * t + 5.0);
    }

    let n_f = usize_to_f64(n);
    let var_s = (n_f * (n_f - 1.0) * (2.0 * n_f + 5.0) - tie_correction) / 18.0;
    let z = if var_s <= 0.0 || s == 0 {
        0.0
    } else if s > 0 {
        (i64_to_f64(s) - 1.0) / var_s.sqrt()
    } else {
        (i64_to_f64(s) + 1.0) / var_s.sqrt()
    };

    let p_two_sided = erfc(z.abs() / std::f64::consts::SQRT_2).clamp(0.0, 1.0);
    let p_increasing = (0.5 * erfc(z / std::f64::consts::SQRT_2)).clamp(0.0, 1.0);
    (s, z, tau, p_two_sided, p_increasing)
}

/// Two-sided 99% (`p = 0.995`) Student's `t` critical value for `df >= 1`.
fn student_t_99_two_sided(df: usize) -> f64 {
    // Exact values for df = 1..=30 (`alpha = 0.01`, two-sided, i.e., t_{0.995, df}).
    const TABLE: [f64; 30] = [
        63.656_741, 9.924_843, 5.840_909, 4.604_095, 4.032_143, 3.707_428, 3.499_483, 3.355_387,
        3.249_836, 3.169_273, 3.105_807, 3.054_540, 3.012_276, 2.976_843, 2.946_713, 2.920_782,
        2.898_231, 2.878_440, 2.860_935, 2.845_340, 2.831_360, 2.818_756, 2.807_336, 2.796_940,
        2.787_436, 2.778_715, 2.770_683, 2.763_262, 2.756_386, 2.749_996,
    ];
    if let Some(&val) = df.checked_sub(1).and_then(|idx| TABLE.get(idx)) {
        return val;
    }
    // Cornish–Fisher expansion for df > 30 around z_{0.995} = 2.5758293035489004.
    let z = 2.575_829_303_548_900_4_f64;
    let v = usize_to_f64(df);
    let z2 = z * z;
    let z3 = z2 * z;
    let z5 = z3 * z2;
    let z7 = z5 * z2;
    z + (z3 + z) / (4.0 * v)
        + (5.0 * z5 + 16.0 * z3 + 3.0 * z) / (96.0 * v * v)
        + (3.0 * z7 + 19.0 * z5 + 17.0 * z3 - 15.0 * z) / (384.0 * v * v * v)
}

/// Complementary error function `erfc(x)` using Abramowitz & Stegun 7.1.26
/// (max absolute error `< 1.5e-7`).
fn erfc(x: f64) -> f64 {
    let neg = x < 0.0;
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * ax);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let r = poly * (-ax * ax).exp();
    if neg { 2.0 - r } else { r }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "statistical sample counts and byte metrics are evaluated in f64 (53-bit significand)"
)]
const fn usize_to_f64(value: usize) -> f64 {
    value as f64
}

#[expect(
    clippy::cast_precision_loss,
    reason = "byte and handle counts are evaluated in f64 (53-bit significand)"
)]
const fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Mann-Kendall S score is evaluated in f64 for Z and tau"
)]
const fn i64_to_f64(value: i64) -> f64 {
    value as f64
}

/// Parses the `Pss:` line from Linux `/proc/<pid>/smaps_rollup` (or sums `Pss:`
/// lines from `/proc/<pid>/smaps`), returning bytes.
#[must_use]
pub fn parse_smaps_pss_bytes(text: &str) -> Option<u64> {
    let mut total_kib = 0_u64;
    let mut found = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pss:")
            && let Some(kib_str) = rest.trim().strip_suffix("kB")
            && let Ok(kib) = kib_str.trim().parse::<u64>()
        {
            total_kib = total_kib.saturating_add(kib);
            found = true;
        }
    }
    found.then(|| total_kib.saturating_mul(1024))
}

/// Parses `(ppid, state)` from a Linux `/proc/<pid>/stat` line, handling
/// executable names containing spaces or parentheses.
#[must_use]
pub fn parse_proc_stat_ppid_and_state(text: &str) -> Option<(u32, char)> {
    let close_paren = text.rfind(')')?;
    let after = text.get((close_paren + 1)..)?.trim_start();
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    Some((ppid, state))
}

/// Collects `root_pid` and all live non-zombie descendant PIDs in its process tree.
#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "test-support process-tree telemetry reads `/proc` synchronously outside async workers"
)]
#[must_use]
pub fn process_tree_pids(root_pid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut children_by_ppid: std::collections::HashMap<u32, Vec<u32>> =
        std::collections::HashMap::new();
    let mut root_alive = false;

    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((parent_pid, state)) = parse_proc_stat_ppid_and_state(&stat) else {
            continue;
        };
        if state == 'Z' {
            continue;
        }
        if pid == root_pid {
            root_alive = true;
        }
        children_by_ppid.entry(parent_pid).or_default().push(pid);
    }

    let mut result = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    if root_alive {
        queue.push_back(root_pid);
    } else if let Some(direct) = children_by_ppid.get(&root_pid) {
        for &child in direct {
            queue.push_back(child);
        }
    }
    let mut seen = std::collections::HashSet::new();
    while let Some(pid) = queue.pop_front() {
        if !seen.insert(pid) {
            continue;
        }
        result.push(pid);
        if let Some(children) = children_by_ppid.get(&pid) {
            for &child in children {
                queue.push_back(child);
            }
        }
    }
    result.sort_unstable();
    result
}

/// Collects `root_pid` on non-Linux platforms where `/proc` is unavailable.
#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn process_tree_pids(root_pid: u32) -> Vec<u32> {
    vec![root_pid]
}

/// Computes `sum(PSS)` in bytes across `root_pid` and every live descendant
/// (capturing SQLite C allocations and Chromium browser/renderer processes).
///
/// # Errors
///
/// Returns an I/O error if `root_pid` cannot be inspected.
#[cfg(target_os = "linux")]
pub fn process_tree_sum_pss_bytes(root_pid: u32) -> io::Result<u64> {
    let pids = process_tree_pids(root_pid);
    if !pids.contains(&root_pid) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("root process {root_pid} is no longer running"),
        ));
    }
    let mut total = 0_u64;
    for pid in pids {
        let pss = read_pid_pss_bytes(pid);
        match pss {
            Ok(bytes) => total = total.saturating_add(bytes),
            Err(error) if pid == root_pid => return Err(error),
            Err(_) => {
                // Short-lived child exited concurrently while sampling.
            }
        }
    }
    Ok(total)
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "test-support process-tree telemetry reads `/proc` synchronously outside async workers"
)]
fn read_pid_pss_bytes(pid: u32) -> io::Result<u64> {
    if let Ok(rollup) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
        && let Some(bytes) = parse_smaps_pss_bytes(&rollup)
    {
        return Ok(bytes);
    }
    if let Ok(smaps) = std::fs::read_to_string(format!("/proc/{pid}/smaps"))
        && let Some(bytes) = parse_smaps_pss_bytes(&smaps)
    {
        return Ok(bytes);
    }
    private_resident_bytes_of(pid)
}

/// Computes resident memory in bytes for `root_pid` on non-Linux platforms.
///
/// # Errors
///
/// Returns an I/O error if `root_pid` cannot be inspected.
#[cfg(not(target_os = "linux"))]
pub fn process_tree_sum_pss_bytes(root_pid: u32) -> io::Result<u64> {
    private_resident_bytes_of(root_pid)
}

/// Counts total open file descriptors across `root_pid` and all live descendants.
///
/// # Errors
///
/// Returns an I/O error if `root_pid`'s descriptor directory cannot be read.
#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "test-support process-tree telemetry reads `/proc` synchronously outside async workers"
)]
pub fn process_tree_open_fds(root_pid: u32) -> io::Result<u64> {
    let pids = process_tree_pids(root_pid);
    if !pids.contains(&root_pid) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("root process {root_pid} is no longer running"),
        ));
    }
    let mut total = 0_u64;
    for pid in pids {
        match std::fs::read_dir(format!("/proc/{pid}/fd")) {
            Ok(entries) => {
                let count = u64::try_from(entries.count()).map_err(io::Error::other)?;
                total = total.saturating_add(count);
            }
            Err(error) if pid == root_pid => return Err(error),
            Err(error) => {
                tracing::debug!(
                    pid,
                    %error,
                    "skipping child process fd directory that vanished during sampling"
                );
            }
        }
    }
    Ok(total)
}

/// Counts open handles on non-Linux platforms (returns `0` when `/proc` is absent).
///
/// # Errors
///
/// Never errors on non-Linux targets.
#[cfg(not(target_os = "linux"))]
pub fn process_tree_open_fds(_root_pid: u32) -> io::Result<u64> {
    Ok(0)
}

/// Lists any processes still alive after soak teardown: either descendants of
/// `root_pid` or (on Linux, when `home` is provided) any live process whose
/// `exe`, `cwd`, or `cmdline` references `home` (catching detached Chromium
/// renderers or helper processes).
#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "test-support teardown check reads `/proc` synchronously outside async workers"
)]
#[must_use]
pub fn surviving_descendants(root_pid: u32, home: Option<&Path>) -> Vec<SurvivingProcess> {
    let mut found = std::collections::BTreeMap::new();
    let own_pid = std::process::id();

    for pid in process_tree_pids(root_pid) {
        if pid != own_pid {
            let name = proc_name(pid);
            found.insert(pid, name);
        }
    }

    if let Some(home) = home {
        let canonical = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
        let canonical_str = canonical.to_string_lossy();
        let raw_str = home.to_string_lossy();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok())
                else {
                    continue;
                };
                if pid == own_pid || found.contains_key(&pid) {
                    continue;
                }
                let path = entry.path();
                let Ok(stat) = std::fs::read_to_string(path.join("stat")) else {
                    continue;
                };
                if parse_proc_stat_ppid_and_state(&stat).is_none_or(|(_, st)| st == 'Z') {
                    continue;
                }
                let matches_exe = std::fs::read_link(path.join("exe"))
                    .is_ok_and(|exe| exe.starts_with(&canonical) || exe.starts_with(home));
                let matches_workdir = std::fs::read_link(path.join("cwd"))
                    .is_ok_and(|cwd| cwd.starts_with(&canonical) || cwd.starts_with(home));
                let matches_cmdline = std::fs::read(path.join("cmdline")).is_ok_and(|bytes| {
                    let cmd = String::from_utf8_lossy(&bytes);
                    cmd.contains(canonical_str.as_ref()) || cmd.contains(raw_str.as_ref())
                });
                if matches_exe || matches_workdir || matches_cmdline {
                    found.insert(pid, proc_name(pid));
                }
            }
        }
    }

    found
        .into_iter()
        .map(|(pid, name)| SurvivingProcess { pid, name })
        .collect()
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "test-support reads `/proc/<pid>/comm` synchronously outside async workers"
)]
fn proc_name(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map_or_else(|_| "unknown".to_owned(), |s| s.trim().to_owned())
}

/// Lists surviving descendants on non-Linux platforms (empty when `/proc` is absent).
#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn surviving_descendants(_root_pid: u32, _home: Option<&Path>) -> Vec<SurvivingProcess> {
    Vec::new()
}

/// Sums the sizes in bytes of all SQLite WAL files (`*-wal`) recursively under `root`.
#[expect(
    clippy::disallowed_methods,
    reason = "test-support inspects WAL sizes synchronously outside async workers"
)]
#[must_use]
pub fn sqlite_wal_bytes(root: &Path) -> u64 {
    let mut total = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("-wal"))
                && let Ok(meta) = entry.metadata()
            {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn sample(minute: usize, pss_bytes: u64, open_handles: u64) -> SoakSample {
        #[expect(clippy::cast_precision_loss, reason = "small test index")]
        let elapsed_seconds = (minute as f64) * 60.0;
        SoakSample {
            elapsed_seconds,
            sum_pss_bytes: pss_bytes,
            open_handles,
            sqlite_alloc_bytes: None,
            wal_bytes: None,
        }
    }

    #[test]
    fn rejects_synthetic_linear_memory_leak_of_one_mib_per_minute() {
        // 5 warmup samples + 30 steady-state samples growing at exactly +1 MiB/min.
        let mut samples = Vec::new();
        for minute in 0..35 {
            let base = 100 * MIB;
            let pss = base + u64::try_from(minute).unwrap() * MIB;
            samples.push(sample(minute, pss, 64));
        }

        let thresholds = LeakThresholds {
            warmup_samples: 5,
            max_pss_slope_bytes_per_min: 256.0 * 1024.0,
            max_handle_slope_per_min: 1.0,
            trend_alpha: 0.01,
            max_peak_pss_bytes: None,
            max_wal_bytes: None,
        };

        let report = evaluate_soak(&samples, &thresholds, &[]).unwrap();
        assert!(
            !report.passed,
            "expected +1 MiB/min leak to fail: {report:?}"
        );
        assert_eq!(report.warmup_discarded, 5);
        assert_eq!(report.steady_state_samples, 30);
        let one_mib = 1_048_576.0_f64;
        assert!(
            (report.pss_trend.ols_slope_per_min - one_mib).abs() < 1.0,
            "OLS slope should match +1 MiB/min, got {}",
            report.pss_trend.ols_slope_per_min
        );
        assert!(
            report.pss_trend.ols_ci99_low_per_min > thresholds.max_pss_slope_bytes_per_min,
            "OLS 99% CI lower bound should exceed leak ceiling: {:?}",
            report.pss_trend
        );
        assert!(
            (report.pss_trend.theil_sen_slope_per_min - one_mib).abs() < 1.0,
            "Theil-Sen slope should match +1 MiB/min, got {}",
            report.pss_trend.theil_sen_slope_per_min
        );
        assert!(
            report.pss_trend.mann_kendall_p_increasing < 0.001,
            "Mann-Kendall should detect upward trend, got p={}",
            report.pss_trend.mann_kendall_p_increasing
        );
        assert!(
            report
                .failure_reasons
                .iter()
                .any(|reason| reason.contains("sum(PSS) leak")),
            "expected sum(PSS) leak failure reason: {:?}",
            report.failure_reasons
        );
    }

    #[test]
    fn stays_clean_on_stationary_series_with_single_large_gc_spike_that_skews_ols() {
        // 5 warmup samples + 30 stationary steady-state samples around 100 MiB,
        // with one huge +300 MiB allocator/GC spike at the final sample that
        // pulls naive OLS slope way above +1 MiB/min.
        let mut samples = Vec::new();
        for minute in 0..35 {
            let jitter: u64 = if minute % 2 == 0 { 0 } else { 4096 };
            let spike = if minute == 34 { 300 * MIB } else { 0 };
            samples.push(sample(minute, 100 * MIB + jitter + spike, 64));
        }

        let thresholds = LeakThresholds {
            warmup_samples: 5,
            max_pss_slope_bytes_per_min: 256.0 * 1024.0,
            max_handle_slope_per_min: 1.0,
            trend_alpha: 0.01,
            max_peak_pss_bytes: None,
            max_wal_bytes: None,
        };

        let report = evaluate_soak(&samples, &thresholds, &[]).unwrap();
        assert!(
            report.pss_trend.ols_slope_per_min > 1_000_000.0,
            "test fixture must actually skew naive OLS above +1 MiB/min, got {}",
            report.pss_trend.ols_slope_per_min
        );
        assert!(
            report.pss_trend.theil_sen_slope_per_min.abs() < 10_000.0,
            "Theil-Sen median slope must resist single-point GC leverage, got {}",
            report.pss_trend.theil_sen_slope_per_min
        );
        assert!(
            report.passed,
            "stationary series with one GC spike must stay clean: {report:?}"
        );
    }

    #[test]
    fn discards_warmup_growth_before_steady_state_evaluation() {
        let mut samples = Vec::new();
        // Warmup ramps steeply from 20 MiB to 100 MiB over first 8 samples.
        for minute in 0..8 {
            let pss = (20 + u64::try_from(minute).unwrap() * 10) * MIB;
            samples.push(sample(minute, pss, 20 + u64::try_from(minute).unwrap() * 5));
        }
        // Steady state is completely flat at 100 MiB and 60 handles.
        for minute in 8..28 {
            samples.push(sample(minute, 100 * MIB, 60));
        }

        let thresholds = LeakThresholds::default_with_warmup(8);
        let report = evaluate_soak(&samples, &thresholds, &[]).unwrap();
        assert!(
            report.passed,
            "flat steady state after warmup must pass: {report:?}"
        );
        assert_eq!(report.warmup_discarded, 8);
        assert_eq!(report.steady_state_samples, 20);
        assert!(report.pss_trend.theil_sen_slope_per_min.abs() < 1e-6);
    }

    #[test]
    fn fails_when_surviving_child_processes_are_nonzero_on_teardown() {
        let samples: Vec<SoakSample> = (0..15).map(|minute| sample(minute, 80 * MIB, 48)).collect();
        let thresholds = LeakThresholds::default_with_warmup(3);
        let survivors = vec![SurvivingProcess {
            pid: 42_424,
            name: "chrome".to_owned(),
        }];

        let report = evaluate_soak(&samples, &thresholds, &survivors).unwrap();
        assert!(
            !report.passed,
            "surviving child process must fail soak evaluation"
        );
        assert_eq!(report.surviving_children, survivors);
        assert!(
            report
                .failure_reasons
                .iter()
                .any(|reason| reason.contains("surviving child processes")),
            "expected surviving child failure reason: {:?}",
            report.failure_reasons
        );
    }

    #[test]
    fn rejects_steady_state_open_handle_leak() {
        let samples: Vec<SoakSample> = (0..25)
            .map(|minute| sample(minute, 90 * MIB, 32 + u64::try_from(minute).unwrap() * 4))
            .collect();
        let thresholds = LeakThresholds {
            warmup_samples: 5,
            max_pss_slope_bytes_per_min: 256.0 * 1024.0,
            max_handle_slope_per_min: 1.0,
            trend_alpha: 0.01,
            max_peak_pss_bytes: None,
            max_wal_bytes: None,
        };

        let report = evaluate_soak(&samples, &thresholds, &[]).unwrap();
        assert!(!report.passed, "handle leak must fail: {report:?}");
        assert!(
            (report.handle_trend.theil_sen_slope_per_min - 4.0).abs() < 1e-6,
            "expected +4 handles/min, got {}",
            report.handle_trend.theil_sen_slope_per_min
        );
    }

    #[test]
    fn rejects_peak_pss_and_wal_ceiling_breaches() {
        let mut samples: Vec<SoakSample> = (0..12)
            .map(|minute| sample(minute, 150 * MIB, 40))
            .collect();
        samples[8].wal_bytes = Some(64 * MIB);
        let thresholds = LeakThresholds {
            warmup_samples: 2,
            max_pss_slope_bytes_per_min: 256.0 * 1024.0,
            max_handle_slope_per_min: 2.0,
            trend_alpha: 0.01,
            max_peak_pss_bytes: Some(128 * MIB),
            max_wal_bytes: Some(32 * MIB),
        };

        let report = evaluate_soak(&samples, &thresholds, &[]).unwrap();
        assert!(!report.passed);
        assert_eq!(
            report.failure_reasons.len(),
            2,
            "{:?}",
            report.failure_reasons
        );
    }

    #[test]
    fn parses_smaps_rollup_pss_and_proc_stat_with_parens_in_comm() {
        let rollup = "\
555555554000-7ffffffff000 ---p 00000000 00:00 0                          [rollup]
Rss:               12345 kB
Pss:                8192 kB
Pss_Anon:           6000 kB
";
        assert_eq!(parse_smaps_pss_bytes(rollup), Some(8192 * 1024));

        let stat = "12345 (Web Content (1)) S 9876 12345 12345 0 -1 4194304";
        assert_eq!(parse_proc_stat_ppid_and_state(stat), Some((9876, 'S')));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_live_process_tree_pss_and_open_fds_for_current_process() {
        let pid = std::process::id();
        let pss = process_tree_sum_pss_bytes(pid).unwrap();
        let fds = process_tree_open_fds(pid).unwrap();
        assert!(pss > 0, "expected non-zero PSS for current process");
        assert!(fds > 0, "expected non-zero open FDs for current process");
    }

    #[test]
    fn rejects_steady_state_sample_count_too_small_for_mann_kendall_alpha() {
        // Catastrophic +300 MiB/min leak across 6 samples with warmup=2 (steady=4)
        // must fail explicitly with InsufficientPowerForAlpha at trend_alpha=0.01
        // instead of silently returning passed=true.
        let leak_samples = |total: usize| -> Vec<SoakSample> {
            (0..total)
                .map(|minute| {
                    sample(
                        minute,
                        (100 + u64::try_from(minute).unwrap() * 300) * MIB,
                        40,
                    )
                })
                .collect()
        };
        let thresholds = LeakThresholds::default_with_warmup(2);

        let err_4 = evaluate_soak(&leak_samples(6), &thresholds, &[])
            .expect_err("steady=4 cannot reach Mann-Kendall p < 0.01");
        assert!(
            matches!(
                err_4,
                SoakEvaluationError::InsufficientPowerForAlpha {
                    remaining: 4,
                    trend_alpha,
                    min_achievable_p,
                } if (trend_alpha - 0.01).abs() < 1e-12 && min_achievable_p > 0.01
            ),
            "unexpected error for steady=4: {err_4:?}"
        );

        let err_5 = evaluate_soak(&leak_samples(7), &thresholds, &[])
            .expect_err("steady=5 cannot reach Mann-Kendall p < 0.01");
        assert!(
            matches!(
                err_5,
                SoakEvaluationError::InsufficientPowerForAlpha { remaining: 5, .. }
            ),
            "unexpected error for steady=5: {err_5:?}"
        );

        let report_6 = evaluate_soak(&leak_samples(8), &thresholds, &[])
            .expect("steady=6 can reach Mann-Kendall p < 0.01");
        assert!(
            !report_6.passed,
            "steady=6 catastrophic leak must fail: {report_6:?}"
        );
        assert!(
            report_6.pss_trend.mann_kendall_p_increasing < 0.01,
            "expected p < 0.01 at steady=6, got {}",
            report_6.pss_trend.mann_kendall_p_increasing
        );
    }

    #[test]
    fn treats_negative_and_positive_zero_as_ties_in_mann_kendall() {
        let with_neg_zero = [
            (0.0, -0.0),
            (1.0, 0.0),
            (2.0, 1.0),
            (3.0, 2.0),
            (4.0, 3.0),
            (5.0, 4.0),
        ];
        let with_pos_zero = [
            (0.0, 0.0),
            (1.0, 0.0),
            (2.0, 1.0),
            (3.0, 2.0),
            (4.0, 3.0),
            (5.0, 4.0),
        ];
        let a = evaluate_series(&with_neg_zero).unwrap();
        let b = evaluate_series(&with_pos_zero).unwrap();
        assert_eq!(a.mann_kendall_s, b.mann_kendall_s);
        assert!((a.mann_kendall_z - b.mann_kendall_z).abs() < 1e-12);
        assert!((a.mann_kendall_p_increasing - b.mann_kendall_p_increasing).abs() < 1e-12);
    }
}
