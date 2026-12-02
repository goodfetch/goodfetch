//! Persistent calibration configuration (`goodfetch-bench/calibration.toml`)
//! supplying default `(B, rope_delta, alpha)` parameters to `stats`, `compare`,
//! and `release_gate` (Spec #4145, #4178).
//!
//! Keeps safe pre-Baseline-0 defaults (`B = 5`, `rope_delta = 0.05`,
//! `alpha = 0.05`) until an empirical `just bench calibrate-aa` run updates
//! `calibration.toml`.

use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Current schema version for `calibration.toml`.
pub const CALIBRATION_SCHEMA_VERSION: u32 = 1;

/// Minimum paired block count `B` enforced by ADR 0025 and Spec #4145.
pub const MIN_CALIBRATED_BLOCKS: u32 = 5;

/// Embedded default `calibration.toml` compiled into `goodfetch-bench`.
const BUILTIN_CALIBRATION_TOML: &str = include_str!("../calibration.toml");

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
    /// Region of Practical Equivalence half-width `±Δ` on the log-ratio scale.
    pub rope_delta: f64,
    /// Confirmatory family-wise significance level `α` in `(0, 1)`.
    pub alpha: f64,
    /// Deterministic hierarchical block bootstrap resample count.
    pub bootstrap_resamples: usize,
    /// Calibrated `adblock` median-of-3 Callgrind tolerance percentage.
    pub adblock_callgrind_tolerance_pct: f64,
}

impl CalibrationConfig {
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
        if !self.rope_delta.is_finite() || self.rope_delta <= 0.0 || self.rope_delta >= 1.0 {
            return Err(CalibrationConfigError::Invalid(format!(
                "rope_delta ({}) must be finite and in (0.0, 1.0)",
                self.rope_delta
            )));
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
}

/// Parses and validates the built-in `goodfetch-bench/calibration.toml`.
#[must_use]
pub fn load_builtin_calibration() -> CalibrationConfig {
    parse_calibration_toml(BUILTIN_CALIBRATION_TOML)
        .expect("invariant: built-in calibration.toml is valid")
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

/// Derives `(blocks, rope_delta)` from empirical A/A variance components
/// `(sigma_exec, sigma_build, sigma_env)` on the log-ratio scale.
///
/// Enforces `B >= 5` (`MIN_CALIBRATED_BLOCKS`) and computes a conservative
/// practical equivalence margin `Δ = max(0.02, 2.0 * sigma_total)` clamped to
/// `[0.02, 0.25]`, and paired block count `B` achieving ≥80% power at two-sided
/// `α` for detecting a shift of `Δ` under `sigma_exec`.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "derived block count is clamped to [5, 50] before casting to u32"
)]
pub fn derive_calibration_params(
    sigma_exec: f64,
    sigma_build: f64,
    sigma_env: f64,
    alpha: f64,
) -> (u32, f64) {
    let s_exec = if sigma_exec.is_finite() && sigma_exec >= 0.0 {
        sigma_exec
    } else {
        0.0
    };
    let s_build = if sigma_build.is_finite() && sigma_build >= 0.0 {
        sigma_build
    } else {
        0.0
    };
    let s_env = if sigma_env.is_finite() && sigma_env >= 0.0 {
        sigma_env
    } else {
        0.0
    };
    let sigma_total = s_exec
        .mul_add(s_exec, s_build.mul_add(s_build, s_env * s_env))
        .sqrt();
    let rope_delta = (2.0 * sigma_total).clamp(0.02, 0.25);

    // Two-sided paired normal approximation: B = ceil(((z_{1-a/2} + z_0.8) * sigma_pair / delta)^2).
    // For paired blocks, paired difference std is sqrt(2) * sigma_exec.
    let z_alpha = if alpha <= 0.01 { 2.576 } else { 1.96 };
    let z_beta = 0.842;
    let sigma_pair = 2.0_f64.sqrt() * s_exec.max(0.005);
    let raw_b = (((z_alpha + z_beta) * sigma_pair) / rope_delta)
        .powi(2)
        .ceil();
    let blocks = (raw_b as u32).clamp(MIN_CALIBRATED_BLOCKS, 50);
    let rounded_delta = (rope_delta * 1000.0).round() / 1000.0;
    (blocks, rounded_delta)
}
