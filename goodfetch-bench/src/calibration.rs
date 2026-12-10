//! Persistent calibration configuration (`goodfetch-bench/calibration.toml`)
//! supplying default `(B, rope_delta, alpha)` parameters and fixed ADR 0025
//! (`D1`) practical equivalence (`SESOI`/`ROPE`) margins to `stats`, `compare`,
//! and `release_gate` (Spec #4145, #4178, #4659 / #4455).
//!
//! Keeps safe pre-Baseline-0 defaults (`B = 5`, fixed `D1` margins
//! `±5% / ±2% / ±1%`, `alpha = 0.05`) until an empirical `just bench calibrate-aa`
//! run updates `calibration.toml`.

use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Current schema version for `calibration.toml`.
pub const CALIBRATION_SCHEMA_VERSION: u32 = 1;

/// Minimum paired block count `B` enforced for exploratory runs and config floor.
pub const MIN_CALIBRATED_BLOCKS: u32 = 5;

/// Maximum paired block count `B` returned by calibration sizing.
pub const MAX_CALIBRATED_BLOCKS: u32 = 100;

/// Default planned campaign hypothesis count `m` for confirmatory block sizing (`ceil(log2(2 * 100 / 0.05)) = 12`).
pub const DEFAULT_PLANNED_HYPOTHESES: usize = 100;

/// Fixed ADR 0025 (`D1`) practical equivalence margin (`±5%`) for verified throughput,
/// peak `sum(PSS)`, and normalized cost.
pub const ROPE_DELTA_THROUGHPUT_MEMORY_COST: f64 = 0.05;

/// Fixed ADR 0025 (`D1`) practical equivalence margin (`±2%`) for `Goodfetch Chromium`
/// vs `Control build` latency delta.
pub const ROPE_DELTA_CHROMIUM_CONTROL: f64 = 0.02;

/// Fixed ADR 0025 (`D1`) practical equivalence margin (`±1%`) for deterministic
/// `Counted work`.
pub const ROPE_DELTA_COUNTED_WORK: f64 = 0.01;

/// Embedded default `calibration.toml` compiled into `goodfetch-bench`.
const BUILTIN_CALIBRATION_TOML: &str = include_str!("../calibration.toml");

const fn default_chromium_control_rope_delta() -> f64 {
    ROPE_DELTA_CHROMIUM_CONTROL
}

const fn default_counted_work_rope_delta() -> f64 {
    ROPE_DELTA_COUNTED_WORK
}

/// Fixed ADR 0025 (`D1`) practical equivalence (`SESOI`/`ROPE`) margin classes.
///
/// Margins are fixed by product decision and never widened by measured host noise `sigma`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RopeMarginClass {
    /// Verified throughput, peak `sum(PSS)`, and normalized cost (`±5%`).
    #[default]
    ThroughputMemoryCost,
    /// `Goodfetch Chromium` vs `Control build` latency delta (`±2%`).
    ChromiumVsControl,
    /// Deterministic `Counted work` (`±1%`).
    CountedWork,
}

impl RopeMarginClass {
    /// Fixed log-ratio `ROPE` half-width `±Δ` for this product class (`D1`).
    #[must_use]
    pub const fn rope_delta(self) -> f64 {
        match self {
            Self::ThroughputMemoryCost => ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            Self::ChromiumVsControl => ROPE_DELTA_CHROMIUM_CONTROL,
            Self::CountedWork => ROPE_DELTA_COUNTED_WORK,
        }
    }
}

/// Computes the confirmatory paired-block floor `ceil(log2(2m / alpha))`.
///
/// Yields `6` for `m = 1, alpha = 0.05` (`2 / 2^6 = 0.03125 < 0.05`) and `12`
/// for `m <= 100, alpha = 0.05`.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "hypothesis counts are small and log2(2m/alpha) fits cleanly in usize"
)]
pub fn confirmatory_block_floor(hypotheses: usize, alpha: f64) -> usize {
    let m = hypotheses.max(1) as f64;
    let a = if alpha.is_finite() && alpha > 0.0 && alpha < 1.0 {
        alpha
    } else {
        0.05
    };
    ((2.0 * m) / a).log2().ceil().max(1.0) as usize
}

/// Errors produced when loading, validating, or saving [`CalibrationConfig`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CalibrationConfigError {
    /// Filesystem I/O error.
    #[error("calibration config I/O error ({context}): {source}")]
    Io {
        /// Human-readable operation description.
        context: String,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// TOML deserialization or serialization error.
    #[error("calibration config TOML error ({context}): {detail}")]
    Toml {
        /// Human-readable operation description.
        context: String,
        /// Underlying parser/serializer detail.
        detail: String,
    },
    /// Domain invariant violation (for example `blocks < 5` or non-finite `rope_delta`).
    #[error("invalid calibration config: {0}")]
    Invalid(String),
    /// Configuration has `calibrated = false` where an empirically calibrated config is required.
    #[error(
        "calibration config (source `{provenance}`) is not calibrated (`calibrated = false`); run `just bench calibrate-aa --write-config ...` on a quiet strict-exclusive host before release-gate or publish"
    )]
    Uncalibrated {
        /// Provenance label recorded on the rejected config (`CalibrationConfig::source`).
        provenance: String,
    },
}

/// Persistent A/A-calibrated statistical parameters for `goodfetch-bench`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationConfig {
    /// Schema version (must equal [`CALIBRATION_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// `false` for pre-Baseline-0 safe defaults; `true` once empirically calibrated on CCX53.
    pub calibrated: bool,
    /// Provenance label (for example `"pre-baseline-0-default"` or `"ccx53-baseline-0"`).
    pub source: String,
    /// Default paired block count `B` (always `>= 5`).
    pub blocks: u32,
    /// Fixed `D1` Region of Practical Equivalence half-width `±Δ` (`±5%`) for
    /// verified throughput, peak `sum(PSS)`, and normalized cost.
    pub rope_delta: f64,
    /// Fixed `D1` Region of Practical Equivalence half-width `±Δ` (`±2%`) for
    /// `Goodfetch Chromium` vs `Control build` latency delta.
    #[serde(default = "default_chromium_control_rope_delta")]
    pub chromium_control_rope_delta: f64,
    /// Fixed `D1` Region of Practical Equivalence half-width `±Δ` (`±1%`) for
    /// deterministic `Counted work`.
    #[serde(default = "default_counted_work_rope_delta")]
    pub counted_work_rope_delta: f64,
    /// Confirmatory family-wise significance level `α` in `(0, 1)`.
    pub alpha: f64,
    /// Deterministic hierarchical block bootstrap resample count.
    pub bootstrap_resamples: usize,
    /// Calibrated `adblock` median-of-3 Callgrind tolerance percentage.
    pub adblock_callgrind_tolerance_pct: f64,
}

impl CalibrationConfig {
    /// Returns the configured `D1` practical equivalence margin for `class`.
    #[must_use]
    pub const fn rope_delta_for(&self, class: RopeMarginClass) -> f64 {
        match class {
            RopeMarginClass::ThroughputMemoryCost => self.rope_delta,
            RopeMarginClass::ChromiumVsControl => self.chromium_control_rope_delta,
            RopeMarginClass::CountedWork => self.counted_work_rope_delta,
        }
    }

    /// Validates every domain invariant at the deserialization boundary.
    ///
    /// # Errors
    ///
    /// Returns [`CalibrationConfigError::Invalid`] if any parameter is out of range.
    pub fn validate(&self) -> Result<(), CalibrationConfigError> {
        if self.schema_version != CALIBRATION_SCHEMA_VERSION {
            return Err(CalibrationConfigError::Invalid(format!(
                "unsupported schema_version {} (expected {CALIBRATION_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if self.source.trim().is_empty() {
            return Err(CalibrationConfigError::Invalid(
                "source must not be empty".to_owned(),
            ));
        }
        if self.blocks < MIN_CALIBRATED_BLOCKS {
            return Err(CalibrationConfigError::Invalid(format!(
                "blocks ({}) must be >= {MIN_CALIBRATED_BLOCKS}",
                self.blocks
            )));
        }
        for (name, delta) in [
            ("rope_delta", self.rope_delta),
            (
                "chromium_control_rope_delta",
                self.chromium_control_rope_delta,
            ),
            ("counted_work_rope_delta", self.counted_work_rope_delta),
        ] {
            if !delta.is_finite() || delta <= 0.0 || delta >= 1.0 {
                return Err(CalibrationConfigError::Invalid(format!(
                    "{name} ({delta}) must be finite and in (0.0, 1.0)"
                )));
            }
        }
        if !self.alpha.is_finite() || self.alpha <= 0.0 || self.alpha >= 1.0 {
            return Err(CalibrationConfigError::Invalid(format!(
                "alpha ({}) must be finite and in (0.0, 1.0)",
                self.alpha
            )));
        }
        if self.bootstrap_resamples < 100 {
            return Err(CalibrationConfigError::Invalid(format!(
                "bootstrap_resamples ({}) must be >= 100",
                self.bootstrap_resamples
            )));
        }
        if !self.adblock_callgrind_tolerance_pct.is_finite()
            || self.adblock_callgrind_tolerance_pct < 0.0
        {
            return Err(CalibrationConfigError::Invalid(format!(
                "adblock_callgrind_tolerance_pct ({}) must be finite and >= 0.0",
                self.adblock_callgrind_tolerance_pct
            )));
        }
        Ok(())
    }

    /// Validates every domain invariant and requires `self.calibrated == true`.
    ///
    /// Consumed by fail-closed publishable and release-gate flows so pre-Baseline-0
    /// defaults or dry-run/dev-isolated configs are rejected automatically (`#4456`).
    ///
    /// # Errors
    ///
    /// Returns [`CalibrationConfigError::Invalid`] if any parameter is out of range,
    /// or [`CalibrationConfigError::Uncalibrated`] if `self.calibrated` is `false`.
    pub fn require_calibrated(&self) -> Result<(), CalibrationConfigError> {
        self.validate()?;
        if !self.calibrated {
            return Err(CalibrationConfigError::Uncalibrated {
                provenance: self.source.clone(),
            });
        }
        Ok(())
    }
}

/// Parses and validates the built-in `goodfetch-bench/calibration.toml`.
#[must_use]
pub fn load_builtin_calibration() -> CalibrationConfig {
    parse_calibration_toml(BUILTIN_CALIBRATION_TOML)
        .expect("invariant: built-in calibration.toml is valid")
}

/// Loads the built-in `goodfetch-bench/calibration.toml` and fails closed unless
/// `calibrated == true`.
///
/// # Errors
///
/// Returns [`CalibrationConfigError::Uncalibrated`] while pre-Baseline-0 defaults
/// remain active.
pub fn load_builtin_calibrated() -> Result<CalibrationConfig, CalibrationConfigError> {
    let config = load_builtin_calibration();
    config.require_calibrated()?;
    Ok(config)
}

/// Parses and validates a [`CalibrationConfig`] from TOML text.
///
/// # Errors
///
/// Returns [`CalibrationConfigError`] on parse or validation failure.
pub fn parse_calibration_toml(raw: &str) -> Result<CalibrationConfig, CalibrationConfigError> {
    let parsed: CalibrationConfig =
        toml::from_str(raw).map_err(|err| CalibrationConfigError::Toml {
            context: "parsing calibration.toml".to_owned(),
            detail: err.to_string(),
        })?;
    parsed.validate()?;
    Ok(parsed)
}

/// Parses and validates a [`CalibrationConfig`] from TOML text and fails closed
/// unless `calibrated == true`.
///
/// # Errors
///
/// Returns [`CalibrationConfigError`] on parse, validation, or uncalibrated failure.
pub fn parse_calibrated_toml(raw: &str) -> Result<CalibrationConfig, CalibrationConfigError> {
    let config = parse_calibration_toml(raw)?;
    config.require_calibrated()?;
    Ok(config)
}

/// Reads, parses, and validates a [`CalibrationConfig`] from `path`.
///
/// # Errors
///
/// Returns [`CalibrationConfigError`] on I/O, parse, or validation failure.
#[expect(
    clippy::disallowed_methods,
    reason = "reads calibration.toml synchronously at benchmark harness startup"
)]
pub fn load_calibration_from_path(
    path: &Path,
) -> Result<CalibrationConfig, CalibrationConfigError> {
    let raw = std::fs::read_to_string(path).map_err(|source| CalibrationConfigError::Io {
        context: format!("reading `{}`", path.display()),
        source,
    })?;
    parse_calibration_toml(&raw)
}

/// Reads, parses, and validates a [`CalibrationConfig`] from `path`, failing closed
/// unless `calibrated == true`.
///
/// # Errors
///
/// Returns [`CalibrationConfigError`] on I/O, parse, validation, or uncalibrated failure.
pub fn load_calibrated_from_path(path: &Path) -> Result<CalibrationConfig, CalibrationConfigError> {
    let config = load_calibration_from_path(path)?;
    config.require_calibrated()?;
    Ok(config)
}

/// Validates and writes a [`CalibrationConfig`] as TOML to `path`.
///
/// # Errors
///
/// Returns [`CalibrationConfigError`] on validation, serialization, or I/O failure.
#[expect(
    clippy::disallowed_methods,
    reason = "writes calibration.toml synchronously from calibrate-aa"
)]
pub fn save_calibration_to_path(
    path: &Path,
    config: &CalibrationConfig,
) -> Result<(), CalibrationConfigError> {
    config.validate()?;
    let encoded = toml::to_string_pretty(config).map_err(|err| CalibrationConfigError::Toml {
        context: format!("serializing `{}`", path.display()),
        detail: err.to_string(),
    })?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| CalibrationConfigError::Io {
            context: format!("creating `{}`", parent.display()),
            source,
        })?;
    }
    std::fs::write(path, encoded).map_err(|source| CalibrationConfigError::Io {
        context: format!("writing `{}`", path.display()),
        source,
    })
}

/// Derived paired-block sizing and minimum detectable effect (MDE) under fixed
/// `D1` `SESOI`/`ROPE` margins (`#4455`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DerivedCalibrationParams {
    /// Required paired block count `B` sized from measured host variance and confirmatory floor.
    pub blocks: u32,
    /// Fixed `D1` practical equivalence half-width `±Δ` on the log-ratio scale
    /// (independent of measured host noise `sigma`).
    pub rope_delta: f64,
    /// Product margin class whose fixed `D1` `ROPE` was applied.
    pub margin_class: RopeMarginClass,
    /// Confirmatory paired-block floor `ceil(log2(2m / alpha))` enforced for `hypotheses`.
    pub confirmatory_block_floor: u32,
    /// Minimum detectable effect (MDE) on the log-ratio scale at 80% power,
    /// two-sided `alpha`, and derived `blocks`.
    pub minimum_detectable_effect_log: f64,
    /// Minimum detectable effect as a relative percentage (`(exp(mde_log) - 1) * 100`).
    pub minimum_detectable_effect_pct: f64,
}

/// Derives required paired block count `B` and minimum detectable effect (MDE)
/// from empirical A/A variance components `(sigma_exec, sigma_build, sigma_env)`
/// on the log-ratio scale under fixed ADR 0025 (`D1`) `SESOI`/`ROPE` margins.
///
/// Measured variance is used strictly to size `B` (respecting the confirmatory
/// floor `ceil(log2(2m / alpha))`) and report MDE; it never widens `rope_delta`.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "derived block count and floor are clamped to small positive ranges before casting to u32"
)]
pub fn derive_calibration_params(
    sigma_exec: f64,
    sigma_build: Option<f64>,
    sigma_env: f64,
    alpha: f64,
    hypotheses: usize,
    margin_class: RopeMarginClass,
) -> DerivedCalibrationParams {
    let s_exec = if sigma_exec.is_finite() && sigma_exec >= 0.0 {
        sigma_exec
    } else {
        0.0
    };
    let s_build = sigma_build
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let s_env = if sigma_env.is_finite() && sigma_env >= 0.0 {
        sigma_env
    } else {
        0.0
    };
    let sigma_total = s_exec
        .mul_add(s_exec, s_build.mul_add(s_build, s_env * s_env))
        .sqrt();

    let rope_delta = margin_class.rope_delta();
    let clamped_alpha = if alpha.is_finite() && alpha > 0.0 && alpha < 1.0 {
        alpha
    } else {
        0.05
    };
    let floor = confirmatory_block_floor(hypotheses, clamped_alpha)
        .max(MIN_CALIBRATED_BLOCKS as usize)
        .min(MAX_CALIBRATED_BLOCKS as usize) as u32;

    // Two-sided paired power sizing at 80% power (`z_0.80 = 0.841621...`):
    // B = ceil(((z_{1 - alpha/2} + z_0.80) * sigma_pair / rope_delta)^2).
    // Paired difference std across blocks scales with sqrt(2) * sigma_total.
    let z_alpha = inverse_standard_normal(1.0 - clamped_alpha.clamp(1e-6, 0.999) / 2.0);
    let z_beta = 0.841_621_233_572_914_3;
    let sigma_pair = 2.0_f64.sqrt() * sigma_total.max(0.005);
    let raw_b = (((z_alpha + z_beta) * sigma_pair) / rope_delta)
        .powi(2)
        .ceil();
    let blocks = if raw_b.is_finite() && raw_b >= f64::from(floor) {
        (raw_b as u32).clamp(floor, MAX_CALIBRATED_BLOCKS)
    } else {
        floor
    };

    let mde_log = (z_alpha + z_beta) * sigma_pair / f64::from(blocks).sqrt();
    let mde_pct = (mde_log.exp() - 1.0) * 100.0;

    DerivedCalibrationParams {
        blocks,
        rope_delta,
        margin_class,
        confirmatory_block_floor: floor,
        minimum_detectable_effect_log: mde_log,
        minimum_detectable_effect_pct: mde_pct,
    }
}

/// Rational approximation for the standard normal inverse CDF `Phi^{-1}(p)`
/// (Abramowitz & Stegun 26.2.23, max absolute error `< 4.5e-4`).
fn inverse_standard_normal(p: f64) -> f64 {
    let q = if p > 0.5 { 1.0 - p } else { p };
    let t = (-2.0 * q.max(1e-12).ln()).sqrt();
    let num = 0.010_328_f64.mul_add(t, 0.802_853).mul_add(t, 2.515_517);
    let den = 0.001_308_f64
        .mul_add(t, 0.189_269)
        .mul_add(t, 1.432_788)
        .mul_add(t, 1.0);
    let z = t - num / den;
    if p > 0.5 { z } else { -z }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_host_variance_does_not_widen_fixed_d1_rope_margins() {
        for (class, expected_delta) in [
            (
                RopeMarginClass::ThroughputMemoryCost,
                ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            ),
            (
                RopeMarginClass::ChromiumVsControl,
                ROPE_DELTA_CHROMIUM_CONTROL,
            ),
            (RopeMarginClass::CountedWork, ROPE_DELTA_COUNTED_WORK),
        ] {
            let low_noise = derive_calibration_params(0.005, Some(0.002), 0.001, 0.05, 100, class);
            let high_noise = derive_calibration_params(0.08, Some(0.03), 0.02, 0.05, 100, class);

            assert!(
                (low_noise.rope_delta - expected_delta).abs() < 1e-12,
                "low-noise {class:?} ROPE must equal fixed D1 {expected_delta}, got {}",
                low_noise.rope_delta
            );
            assert!(
                (high_noise.rope_delta - expected_delta).abs() < 1e-12,
                "high-noise {class:?} ROPE must remain fixed D1 {expected_delta}, got {}",
                high_noise.rope_delta
            );
            assert!(
                high_noise.blocks >= low_noise.blocks,
                "higher variance must increase or maintain required blocks ({} < {})",
                high_noise.blocks,
                low_noise.blocks
            );
            assert!(
                high_noise.minimum_detectable_effect_log > low_noise.minimum_detectable_effect_log,
                "higher variance must report larger MDE ({} <= {})",
                high_noise.minimum_detectable_effect_log,
                low_noise.minimum_detectable_effect_log
            );
        }
    }

    #[test]
    fn derive_calibration_params_enforces_confirmatory_block_floor() {
        let m1 = derive_calibration_params(
            0.004,
            Some(0.001),
            0.001,
            0.05,
            1,
            RopeMarginClass::ThroughputMemoryCost,
        );
        assert_eq!(m1.confirmatory_block_floor, 6);
        assert_eq!(m1.blocks, 6);

        let m100 = derive_calibration_params(
            0.004,
            Some(0.001),
            0.001,
            0.05,
            100,
            RopeMarginClass::ThroughputMemoryCost,
        );
        assert_eq!(m100.confirmatory_block_floor, 12);
        assert_eq!(m100.blocks, 12);
    }

    #[test]
    fn builtin_calibration_exposes_all_three_fixed_d1_margins() {
        let cfg = load_builtin_calibration();
        assert!((cfg.rope_delta_for(RopeMarginClass::ThroughputMemoryCost) - 0.05).abs() < 1e-12);
        assert!((cfg.rope_delta_for(RopeMarginClass::ChromiumVsControl) - 0.02).abs() < 1e-12);
        assert!((cfg.rope_delta_for(RopeMarginClass::CountedWork) - 0.01).abs() < 1e-12);
    }

    #[test]
    fn calibrated_readers_reject_uncalibrated_and_accept_calibrated_configs() {
        let err = load_builtin_calibrated()
            .expect_err("built-in pre-Baseline-0 calibration.toml must fail closed");
        assert!(
            matches!(err, CalibrationConfigError::Uncalibrated { ref provenance } if provenance == "pre-baseline-0-default"),
            "expected Uncalibrated for built-in default, got: {err:?}"
        );

        let mut cfg = load_builtin_calibration();
        assert!(matches!(
            cfg.require_calibrated(),
            Err(CalibrationConfigError::Uncalibrated { .. })
        ));

        let uncalibrated_toml = toml::to_string_pretty(&cfg).expect("serialize uncalibrated");
        assert!(matches!(
            parse_calibrated_toml(&uncalibrated_toml),
            Err(CalibrationConfigError::Uncalibrated { .. })
        ));

        cfg.calibrated = true;
        "ccx53-baseline-0".clone_into(&mut cfg.source);
        cfg.require_calibrated()
            .expect("calibrated config must pass require_calibrated");
        let calibrated_toml = toml::to_string_pretty(&cfg).expect("serialize calibrated");
        let parsed = parse_calibrated_toml(&calibrated_toml)
            .expect("calibrated TOML must pass parse_calibrated_toml");
        assert_eq!(parsed, cfg);

        let mut uncal_cfg = load_builtin_calibration();
        uncal_cfg.calibrated = false;
        let dir = tempfile::tempdir().expect("tempdir");
        let uncal_path = dir.path().join("uncal.toml");
        let cal_path = dir.path().join("cal.toml");
        save_calibration_to_path(&uncal_path, &uncal_cfg).expect("write uncal");
        save_calibration_to_path(&cal_path, &cfg).expect("write cal");

        assert!(matches!(
            load_calibrated_from_path(&uncal_path),
            Err(CalibrationConfigError::Uncalibrated { .. })
        ));
        let loaded = load_calibrated_from_path(&cal_path).expect("load calibrated file");
        assert_eq!(loaded, cfg);
    }
}
