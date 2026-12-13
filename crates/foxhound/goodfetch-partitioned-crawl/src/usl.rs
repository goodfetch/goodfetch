//! Universal Scalability Law (USL) parameter estimation for multi-daemon
//! Partitioned crawls (Spec `#4668`, `#4681`).
//!
//! Models relative throughput capacity across `N` Partitions as
//! `C(N) = N / (1 + alpha * (N - 1) + beta * N * (N - 1))`, where `alpha >= 0`
//! captures serialization / lock contention (Amdahl) and `beta >= 0` captures
//! cross-Partition coherency / link-forwarding overhead.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// One measured throughput point at a given Partition count.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct UslObservation {
    /// Active Partition count (`>= 1`).
    pub partitions: u32,
    /// Verified sustained throughput in pages (or items) per second (`> 0`).
    pub throughput_per_sec: f64,
}

/// Qualitative scaling regime implied by fitted `(alpha, beta)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScalingRegime {
    /// Near-ideal linear scaling (`alpha ~= 0`, `beta ~= 0`).
    Linear,
    /// Sublinear Amdahl contention (`alpha > 0`, `beta ~= 0`).
    Sublinear,
    /// Retrograde coherency drop-off (`beta > 0`, finite peak concurrency).
    Retrograde,
}

/// Fitted Universal Scalability Law model and goodness-of-fit diagnostics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UslFit {
    /// Contention / serialization parameter (`alpha >= 0`).
    pub alpha: f64,
    /// Cross-Partition coherency / crosstalk parameter (`beta >= 0`).
    pub beta: f64,
    /// Fitted single-Partition baseline throughput (`lambda > 0`, units/sec).
    pub baseline_throughput: f64,
    /// Coefficient of determination (`R^2`) on observed throughput values.
    pub r_squared: f64,
    /// Root mean squared error between observed and predicted throughput.
    pub rmse: f64,
    /// Predicted concurrency peak `sqrt((1 - alpha) / beta)` when `beta > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_partitions: Option<f64>,
    /// Predicted throughput at `peak_partitions` when `beta > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_throughput: Option<f64>,
    /// Qualitative scaling classification.
    pub regime: ScalingRegime,
    /// Number of input observations used in the fit.
    pub observations: usize,
}

/// Validation or numerical error when fitting a USL curve.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum UslFitError {
    /// Fewer than three distinct Partition counts were supplied.
    #[error("USL fit requires at least {minimum} distinct partition counts, got {count}")]
    InsufficientObservations {
        /// Number of distinct partition counts supplied.
        count: usize,
        /// Minimum required for `(lambda, alpha, beta)` identifiability.
        minimum: usize,
    },
    /// A Partition count was zero.
    #[error("partition count must be >= 1, got {partitions}")]
    InvalidPartitions {
        /// Invalid partition count.
        partitions: u32,
    },
    /// Throughput was non-finite or non-positive.
    #[error("throughput for {partitions} partitions must be finite and > 0, got {throughput}")]
    NonPositiveThroughput {
        /// Partition count whose throughput was invalid.
        partitions: u32,
        /// Invalid throughput measurement.
        throughput: f64,
    },
    /// The design matrix was numerically singular.
    #[error("USL design matrix is degenerate")]
    DegenerateDesign,
}

/// Evaluates USL relative capacity `C(N)` for `partitions`, `alpha`, and `beta`.
#[must_use]
pub fn usl_capacity(partitions: f64, alpha: f64, beta: f64) -> f64 {
    let denom = 1.0 + alpha * (partitions - 1.0) + beta * partitions * (partitions - 1.0);
    partitions / denom
}

/// Evaluates predicted USL throughput `X(N) = baseline_throughput * C(N)`.
#[must_use]
pub fn usl_throughput(partitions: f64, baseline_throughput: f64, alpha: f64, beta: f64) -> f64 {
    baseline_throughput * usl_capacity(partitions, alpha, beta)
}

/// Minimum distinct Partition counts needed to identify `(lambda, alpha, beta)`.
const MIN_DISTINCT_PARTITIONS: usize = 3;

/// Numerical tolerance below which `alpha` or `beta` is treated as zero for
/// qualitative regime classification.
const REGIME_EPSILON: f64 = 1e-6;

/// Numerical tolerance below which a linear-system pivot is treated as singular.
const PIVOT_EPSILON: f64 = 1e-15;

/// Fits non-negative USL parameters `(alpha, beta)` and baseline `lambda` from
/// throughput observations across at least three distinct Partition counts.
///
/// Replicate measurements at the same Partition count are averaged prior to
/// fitting; `r_squared` and `rmse` are evaluated against all supplied points.
pub fn fit_usl(observations: &[UslObservation]) -> Result<UslFit, UslFitError> {
    let mut grouped: BTreeMap<u32, (f64, usize)> = BTreeMap::new();
    for obs in observations {
        if obs.partitions == 0 {
            return Err(UslFitError::InvalidPartitions {
                partitions: obs.partitions,
            });
        }
        if !obs.throughput_per_sec.is_finite() || obs.throughput_per_sec <= 0.0 {
            return Err(UslFitError::NonPositiveThroughput {
                partitions: obs.partitions,
                throughput: obs.throughput_per_sec,
            });
        }
        let entry = grouped.entry(obs.partitions).or_insert((0.0, 0));
        entry.0 += obs.throughput_per_sec;
        entry.1 += 1;
    }

    if grouped.len() < MIN_DISTINCT_PARTITIONS {
        return Err(UslFitError::InsufficientObservations {
            count: grouped.len(),
            minimum: MIN_DISTINCT_PARTITIONS,
        });
    }

    // Gunther's reciprocal linearization:
    //   N / X(N) = c0 + c1 * (N - 1) + c2 * N * (N - 1)
    // where c0 = 1 / lambda > 0, c1 = alpha / lambda >= 0, c2 = beta / lambda >= 0.
    let rows: Vec<([f64; 3], f64)> = grouped
        .into_iter()
        .map(|(partitions, (sum_x, count))| {
            let n = f64::from(partitions);
            let mean_x = sum_x / usize_to_f64(count);
            ([1.0, n - 1.0, n * (n - 1.0)], n / mean_x)
        })
        .collect();

    let (c0, c1, c2) = solve_non_negative_usl(&rows)?;
    let baseline_throughput = 1.0 / c0;
    let alpha = (c1 / c0).max(0.0);
    let beta = (c2 / c0).max(0.0);

    let (r_squared, rmse) = goodness_of_fit(observations, baseline_throughput, alpha, beta);
    let regime = classify_regime(alpha, beta);
    let (peak_partitions, peak_throughput) = if beta > REGIME_EPSILON {
        let peak_n = if alpha < 1.0 {
            ((1.0 - alpha) / beta).sqrt().max(1.0)
        } else {
            1.0
        };
        let peak_x = usl_throughput(peak_n, baseline_throughput, alpha, beta);
        (Some(peak_n), Some(peak_x))
    } else {
        (None, None)
    };

    Ok(UslFit {
        alpha,
        beta,
        baseline_throughput,
        r_squared,
        rmse,
        peak_partitions,
        peak_throughput,
        regime,
        observations: observations.len(),
    })
}

fn classify_regime(alpha: f64, beta: f64) -> ScalingRegime {
    if beta > REGIME_EPSILON {
        ScalingRegime::Retrograde
    } else if alpha > REGIME_EPSILON {
        ScalingRegime::Sublinear
    } else {
        ScalingRegime::Linear
    }
}

fn goodness_of_fit(
    observations: &[UslObservation],
    baseline: f64,
    alpha: f64,
    beta: f64,
) -> (f64, f64) {
    let count = usize_to_f64(observations.len());
    let mean_x: f64 = observations
        .iter()
        .map(|o| o.throughput_per_sec)
        .sum::<f64>()
        / count;
    let mut ss_res = 0.0;
    let mut ss_tot = 0.0;
    for obs in observations {
        let predicted = usl_throughput(f64::from(obs.partitions), baseline, alpha, beta);
        let residual = obs.throughput_per_sec - predicted;
        ss_res += residual * residual;
        let centered = obs.throughput_per_sec - mean_x;
        ss_tot += centered * centered;
    }
    let r_squared = if ss_tot > PIVOT_EPSILON {
        1.0 - (ss_res / ss_tot)
    } else if ss_res <= PIVOT_EPSILON {
        1.0
    } else {
        0.0
    };
    let rmse = (ss_res / count).sqrt();
    (r_squared, rmse)
}

/// Active-set non-negative least squares for `c0 > 0, c1 >= 0, c2 >= 0` across
/// the four candidate active sets of the two non-negativity constraints.
fn solve_non_negative_usl(rows: &[([f64; 3], f64)]) -> Result<(f64, f64, f64), UslFitError> {
    let mut best: Option<((f64, f64, f64), f64)> = None;
    let mut consider = |candidate: (f64, f64, f64)| {
        let (c0, c1, c2) = candidate;
        if !(c0.is_finite() && c1.is_finite() && c2.is_finite())
            || c0 <= 0.0
            || c1 < 0.0
            || c2 < 0.0
        {
            return;
        }
        let sse: f64 = rows
            .iter()
            .map(|(x, y)| {
                let err = y - (c0 * x[0] + c1 * x[1] + c2 * x[2]);
                err * err
            })
            .sum();
        if best.is_none_or(|(_, best_sse)| sse < best_sse) {
            best = Some((candidate, sse));
        }
    };

    // 1. Unconstrained 3x3 normal equations.
    if let Some([c0, c1, c2]) = solve_normal_3x3(rows) {
        consider((c0, c1, c2));
    }
    // 2. Boundary c2 = 0 (Amdahl contention only).
    if let Some([c0, c1]) = solve_normal_2x2(rows, 0, 1) {
        consider((c0, c1, 0.0));
    }
    // 3. Boundary c1 = 0 (pure coherency).
    if let Some([c0, c2]) = solve_normal_2x2(rows, 0, 2) {
        consider((c0, 0.0, c2));
    }
    // 4. Boundary c1 = 0, c2 = 0 (ideal linear scaling).
    let mean_z = rows.iter().map(|(_, y)| *y).sum::<f64>() / usize_to_f64(rows.len());
    consider((mean_z, 0.0, 0.0));

    best.map(|(params, _)| params)
        .ok_or(UslFitError::DegenerateDesign)
}

fn solve_normal_3x3(rows: &[([f64; 3], f64)]) -> Option<[f64; 3]> {
    let mut a = [[0.0_f64; 3]; 3];
    let mut b = [0.0_f64; 3];
    for (x, y) in rows {
        for r in 0..3 {
            b[r] += x[r] * y;
            for c in 0..3 {
                a[r][c] += x[r] * x[c];
            }
        }
    }
    gaussian_eliminate_3x3(a, b)
}

fn solve_normal_2x2(rows: &[([f64; 3], f64)], col_a: usize, col_b: usize) -> Option<[f64; 2]> {
    let mut s00 = 0.0_f64;
    let mut s01 = 0.0_f64;
    let mut s11 = 0.0_f64;
    let mut b0 = 0.0_f64;
    let mut b1 = 0.0_f64;
    for (x, y) in rows {
        let xa = x[col_a];
        let xb = x[col_b];
        s00 += xa * xa;
        s01 += xa * xb;
        s11 += xb * xb;
        b0 += xa * y;
        b1 += xb * y;
    }
    let det = s00 * s11 - s01 * s01;
    if det.abs() <= PIVOT_EPSILON {
        return None;
    }
    Some([(b0 * s11 - b1 * s01) / det, (s00 * b1 - s01 * b0) / det])
}

fn gaussian_eliminate_3x3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> Option<[f64; 3]> {
    for pivot_col in 0..3 {
        let mut max_row = pivot_col;
        let mut max_abs = a[pivot_col][pivot_col].abs();
        for (row, a_row) in a.iter().enumerate().skip(pivot_col + 1) {
            let candidate = a_row[pivot_col].abs();
            if candidate > max_abs {
                max_abs = candidate;
                max_row = row;
            }
        }
        if max_abs <= PIVOT_EPSILON {
            return None;
        }
        if max_row != pivot_col {
            a.swap(pivot_col, max_row);
            b.swap(pivot_col, max_row);
        }
        let pivot_row = a[pivot_col];
        let pivot = pivot_row[pivot_col];
        for row in (pivot_col + 1)..3 {
            let factor = a[row][pivot_col] / pivot;
            for (cell, &pivot_val) in a[row][pivot_col..].iter_mut().zip(&pivot_row[pivot_col..]) {
                *cell -= factor * pivot_val;
            }
            b[row] -= factor * b[pivot_col];
        }
    }
    let mut x = [0.0_f64; 3];
    for row in (0..3).rev() {
        let mut sum = b[row];
        for col in (row + 1)..3 {
            sum -= a[row][col] * x[col];
        }
        x[row] = sum / a[row][row];
    }
    Some(x)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "USL observation counts are small partition-sweep sample sizes well within 52-bit f64 precision"
)]
const fn usize_to_f64(value: usize) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use super::{ScalingRegime, UslFitError, UslObservation, fit_usl, usl_throughput};

    fn synthetic_curve(
        partitions: &[u32],
        baseline: f64,
        alpha: f64,
        beta: f64,
    ) -> Vec<UslObservation> {
        partitions
            .iter()
            .map(|&n| UslObservation {
                partitions: n,
                throughput_per_sec: usl_throughput(f64::from(n), baseline, alpha, beta),
            })
            .collect()
    }

    #[test]
    fn fits_synthetic_linear_scaling_curve_across_1_2_4_8_partitions() {
        let obs = synthetic_curve(&[1, 2, 4, 8], 120.0, 0.0, 0.0);
        let fit = fit_usl(&obs).expect("linear curve fits");
        assert_eq!(fit.regime, ScalingRegime::Linear);
        assert!(fit.alpha < 1e-9, "expected alpha ~= 0, got {}", fit.alpha);
        assert!(fit.beta < 1e-9, "expected beta ~= 0, got {}", fit.beta);
        assert!((fit.baseline_throughput - 120.0).abs() < 1e-6);
        assert!((fit.r_squared - 1.0).abs() < 1e-9);
        assert!(fit.rmse < 1e-9);
        assert!(fit.peak_partitions.is_none());
        assert_eq!(fit.observations, 4);
    }

    #[test]
    fn fits_synthetic_sublinear_contention_curve_across_1_2_4_8_partitions() {
        let obs = synthetic_curve(&[1, 2, 4, 8], 100.0, 0.15, 0.0);
        let fit = fit_usl(&obs).expect("sublinear curve fits");
        assert_eq!(fit.regime, ScalingRegime::Sublinear);
        assert!(
            (fit.alpha - 0.15).abs() < 1e-9,
            "expected alpha ~= 0.15, got {}",
            fit.alpha
        );
        assert!(fit.beta < 1e-9, "expected beta ~= 0, got {}", fit.beta);
        assert!((fit.baseline_throughput - 100.0).abs() < 1e-6);
        assert!((fit.r_squared - 1.0).abs() < 1e-9);
        assert!(fit.peak_partitions.is_none());
    }

    #[test]
    fn fits_synthetic_retrograde_coherency_curve_across_1_2_4_8_partitions() {
        let obs = synthetic_curve(&[1, 2, 4, 8], 100.0, 0.08, 0.05);
        // Throughput at N=8 must actually drop below N=4 (retrograde).
        assert!(obs[3].throughput_per_sec < obs[2].throughput_per_sec);

        let fit = fit_usl(&obs).expect("retrograde curve fits");
        assert_eq!(fit.regime, ScalingRegime::Retrograde);
        assert!(
            (fit.alpha - 0.08).abs() < 1e-9,
            "expected alpha ~= 0.08, got {}",
            fit.alpha
        );
        assert!(
            (fit.beta - 0.05).abs() < 1e-9,
            "expected beta ~= 0.05, got {}",
            fit.beta
        );
        assert!((fit.baseline_throughput - 100.0).abs() < 1e-6);
        assert!((fit.r_squared - 1.0).abs() < 1e-9);
        let expected_peak = ((1.0 - 0.08_f64) / 0.05_f64).sqrt();
        let peak = fit
            .peak_partitions
            .expect("retrograde curve has finite peak");
        assert!((peak - expected_peak).abs() < 1e-6);
        assert!(fit.peak_throughput.unwrap() > obs[3].throughput_per_sec);
    }

    #[test]
    fn clamps_slight_superlinear_jitter_to_non_negative_parameters() {
        let obs = [
            UslObservation {
                partitions: 1,
                throughput_per_sec: 100.0,
            },
            UslObservation {
                partitions: 2,
                throughput_per_sec: 205.0,
            },
            UslObservation {
                partitions: 4,
                throughput_per_sec: 410.0,
            },
            UslObservation {
                partitions: 8,
                throughput_per_sec: 815.0,
            },
        ];
        let fit = fit_usl(&obs).expect("superlinear jitter still produces valid non-negative fit");
        assert!(fit.alpha >= 0.0);
        assert!(fit.beta >= 0.0);
        assert!(fit.baseline_throughput > 0.0);
        assert!(fit.r_squared > 0.99);
    }

    #[test]
    fn rejects_invalid_and_insufficient_observations() {
        assert_eq!(
            fit_usl(&[
                UslObservation {
                    partitions: 1,
                    throughput_per_sec: 10.0,
                },
                UslObservation {
                    partitions: 2,
                    throughput_per_sec: 18.0,
                },
            ]),
            Err(UslFitError::InsufficientObservations {
                count: 2,
                minimum: 3,
            })
        );
        assert_eq!(
            fit_usl(&[
                UslObservation {
                    partitions: 0,
                    throughput_per_sec: 10.0,
                },
                UslObservation {
                    partitions: 1,
                    throughput_per_sec: 10.0,
                },
                UslObservation {
                    partitions: 2,
                    throughput_per_sec: 18.0,
                },
            ]),
            Err(UslFitError::InvalidPartitions { partitions: 0 })
        );
        assert!(matches!(
            fit_usl(&[
                UslObservation {
                    partitions: 1,
                    throughput_per_sec: 0.0,
                },
                UslObservation {
                    partitions: 2,
                    throughput_per_sec: 18.0,
                },
                UslObservation {
                    partitions: 4,
                    throughput_per_sec: 30.0,
                },
            ]),
            Err(UslFitError::NonPositiveThroughput { partitions: 1, .. })
        ));
    }
}
