//! Special-function primitives (Lanczos log-gamma and Lentz regularized
//! incomplete beta function) shared by Harrell-Davis quantile weights and
//! Brunner-Munzel asymptotic Student-t reference p-values.

use std::f64::consts::{PI, TAU};

const LANCZOS_G: f64 = 7.0;
const LANCZOS_COEFFS: [f64; 9] = [
    0.999_999_999_999_809_9,
    676.520_368_121_885_1,
    -1_259.139_216_722_402_8,
    771.323_428_777_653_1,
    -176.615_029_162_140_6,
    12.507_343_278_686_905,
    -0.138_571_095_265_720_12,
    9.984_369_578_019_572e-6,
    1.505_632_735_149_311_6e-7,
];

/// Computes `ln(Gamma(z))` for positive real `z` using the 9-term Lanczos
/// approximation (double-precision accuracy across `(0, +inf)`).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "Lanczos table index is 1..=8, exact in f64"
)]
fn ln_gamma(z: f64) -> f64 {
    if z < 0.5 {
        return (PI / (PI * z).sin()).ln() - ln_gamma(1.0 - z);
    }
    let zm1 = z - 1.0;
    let mut sum = LANCZOS_COEFFS[0];
    for (idx, &coeff) in LANCZOS_COEFFS.iter().enumerate().skip(1) {
        sum += coeff / (zm1 + idx as f64);
    }
    let t = zm1 + LANCZOS_G + 0.5;
    0.5 * TAU.ln() + (zm1 + 0.5) * t.ln() - t + sum.ln()
}

/// Evaluates the regularized incomplete beta function `I_x(a, b)` via modified
/// Lentz continued fraction in the convergent regime `x <= (a + 1) / (a + b + 2)`.
#[must_use]
fn regularized_incomplete_beta_cf(x: f64, a: f64, b: f64) -> f64 {
    const MAX_ITER: u32 = 2_000;
    const EPS: f64 = 3.0e-15;
    const TINY: f64 = 1.0e-300;

    let log_front =
        ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * x.ln() + b * (-x).ln_1p() - a.ln();

    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;

    let mut cf_c = 1.0;
    let mut cf_d = 1.0 - qab * x / qap;
    if cf_d.abs() < TINY {
        cf_d = TINY;
    }
    cf_d = 1.0 / cf_d;
    let mut cf_h = cf_d;

    for step in 1..=MAX_ITER {
        let step_f = f64::from(step);
        let two_step = 2.0 * step_f;

        // Even step of the continued fraction.
        let aa_even = step_f * (b - step_f) * x / ((qam + two_step) * (a + two_step));
        cf_d = 1.0 + aa_even * cf_d;
        if cf_d.abs() < TINY {
            cf_d = TINY;
        }
        cf_c = 1.0 + aa_even / cf_c;
        if cf_c.abs() < TINY {
            cf_c = TINY;
        }
        cf_d = 1.0 / cf_d;
        cf_h *= cf_d * cf_c;

        // Odd step of the continued fraction.
        let aa_odd = -(a + step_f) * (qab + step_f) * x / ((a + two_step) * (qap + two_step));
        cf_d = 1.0 + aa_odd * cf_d;
        if cf_d.abs() < TINY {
            cf_d = TINY;
        }
        cf_c = 1.0 + aa_odd / cf_c;
        if cf_c.abs() < TINY {
            cf_c = TINY;
        }
        cf_d = 1.0 / cf_d;
        let delta = cf_d * cf_c;
        cf_h *= delta;

        if (delta - 1.0).abs() <= EPS {
            break;
        }
    }

    (log_front.exp() * cf_h).clamp(0.0, 1.0)
}

/// Computes the regularized incomplete beta function `I_x(a, b)` for
/// `x in [0, 1]` and `a > 0, b > 0`.
#[must_use]
pub(super) fn regularized_incomplete_beta(x: f64, a: f64, b: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    if x > (a + 1.0) / (a + b + 2.0) {
        (1.0 - regularized_incomplete_beta_cf(1.0 - x, b, a)).clamp(0.0, 1.0)
    } else {
        regularized_incomplete_beta_cf(x, a, b)
    }
}

/// Computes the two-sided Student-t tail probability `P(|T_df| >= |t|)` for
/// positive degrees of freedom `df`.
#[must_use]
pub(super) fn student_t_two_sided_p(t: f64, df: f64) -> f64 {
    if !t.is_finite() {
        return 0.0;
    }
    if t == 0.0 {
        return 1.0;
    }
    let x = df / (df + t * t);
    regularized_incomplete_beta(x, 0.5 * df, 0.5).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regularized_incomplete_beta_matches_closed_form_polynomial_and_symmetry_oracles() {
        // I_t(1, 1) = t (Uniform(0, 1) CDF).
        for t in [0.0, 0.1, 0.25, 0.5, 0.75, 0.9, 1.0] {
            let got = regularized_incomplete_beta(t, 1.0, 1.0);
            assert!(
                (got - t).abs() < 1e-14,
                "I_{t}(1, 1) expected {t}, got {got}"
            );
        }

        // I_t(2, 2) = 3 t^2 - 2 t^3.
        for (t, expected) in [(1.0 / 3.0, 7.0 / 27.0), (2.0 / 3.0, 20.0 / 27.0)] {
            let got = regularized_incomplete_beta(t, 2.0, 2.0);
            assert!(
                (got - expected).abs() < 1e-14,
                "I_{t}(2, 2) expected {expected}, got {got}"
            );
        }

        // I_t(1, 4) = 1 - (1 - t)^4.
        for (t, expected) in [
            (0.25, 175.0 / 256.0),
            (0.5, 240.0 / 256.0),
            (0.75, 255.0 / 256.0),
        ] {
            let got = regularized_incomplete_beta(t, 1.0, 4.0);
            assert!(
                (got - expected).abs() < 1e-14,
                "I_{t}(1, 4) expected {expected}, got {got}"
            );
        }

        // Symmetry I_0.5(a, a) = 0.5 across small and large shape parameters.
        for a in [0.5, 1.5, 10.0, 500.0, 5_000.0] {
            let got = regularized_incomplete_beta(0.5, a, a);
            assert!(
                (got - 0.5).abs() < 1e-10,
                "I_0.5({a}, {a}) expected 0.5, got {got}"
            );
        }
    }

    #[test]
    fn student_t_two_sided_p_matches_known_critical_values() {
        // df = 1 (Cauchy): P(|T_1| >= 1) = 0.5, P(|T_1| >= tan(0.475 * pi)) = 0.05.
        let p_cauchy_1 = student_t_two_sided_p(1.0, 1.0);
        assert!(
            (p_cauchy_1 - 0.5).abs() < 1e-12,
            "t=1, df=1 expected 0.5, got {p_cauchy_1}"
        );
        let t_cauchy_05 = (0.475 * PI).tan();
        let p_cauchy_05 = student_t_two_sided_p(t_cauchy_05, 1.0);
        assert!(
            (p_cauchy_05 - 0.05).abs() < 1e-12,
            "t_1,0.975 expected 0.05, got {p_cauchy_05}"
        );

        // df = 2: exact closed form P(|T_2| >= t) = 1 - t / sqrt(2 + t^2).
        let t_df2_05 = 0.95 * std::f64::consts::SQRT_2 / (1.0 - 0.95_f64 * 0.95_f64).sqrt();
        let p_df2 = student_t_two_sided_p(t_df2_05, 2.0);
        assert!(
            (p_df2 - 0.05).abs() < 1e-12,
            "t_2,0.975 expected 0.05, got {p_df2}"
        );

        // df = 10: t_{10, 0.975} = 2.228138851986273 -> two-sided p = 0.05.
        let p_df10 = student_t_two_sided_p(2.228_138_851_986_273, 10.0);
        assert!(
            (p_df10 - 0.05).abs() < 1e-12,
            "t_10,0.975 expected 0.05, got {p_df10}"
        );

        // df = 10.461313976221309 (fractional Satterthwaite df) at t = 0 gives p = 1.0.
        assert!((student_t_two_sided_p(0.0, 10.461_313_976_221_309) - 1.0).abs() < 1e-15);
    }
}
