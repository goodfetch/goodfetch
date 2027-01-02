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

/// Minimum confirmatory paired block count `B` enforced for calibrated configs (`#4791`).
pub const MIN_CONFIRMATORY_CALIBRATION_BLOCKS: u32 = 12;

/// Minimum null A/A sign-flip replicates required for the strict `0/299` target (`#4455`, `#4791`).
pub const AA_CALIBRATION_REPLICATES: usize = 299;

/// Maximum paired block count `B` returned by calibration sizing.
pub const MAX_CALIBRATED_BLOCKS: u32 = 100;

/// Default planned campaign hypothesis count `m` for confirmatory block sizing (`ceil(log2(2 * 100 / 0.05)) = 12`).
pub const DEFAULT_PLANNED_HYPOTHESES: usize = 100;

/// Two-sided family-wise error rate for 95% superiority and 90% TOST intervals.
pub const CONFIRMATORY_ALPHA: f64 = 0.05;

/// Fixed ADR 0025 (`D1`) practical equivalence margin (`±5%`) for verified throughput,
/// peak `sum(PSS)`, and normalized cost.
pub const ROPE_DELTA_THROUGHPUT_MEMORY_COST: f64 = 0.05;

/// Fixed ADR 0025 (`D1`) practical equivalence margin (`±2%`) for `Goodfetch Chromium`
/// vs `Control build` latency delta.
pub const ROPE_DELTA_CHROMIUM_CONTROL: f64 = 0.02;

/// Fixed ADR 0025 (`D1`) practical equivalence margin (`±1%`) for deterministic
/// `Counted work`.
pub const ROPE_DELTA_COUNTED_WORK: f64 = 0.01;

/// Floating-point boundary tolerance used for literal reference-relative comparisons
/// so exact equality (`candidate == (1 ± m) * reference`) is insensitive to IEEE-754 ULP noise.
pub const LITERAL_MARGIN_BOUNDARY_EPS: f64 = 1e-12;

/// Margin convention distinguishing current literal reference-relative margins
/// from historical symmetric log-ratio `±Δ` reports (Spec #4749, #4788).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarginConvention {
    /// Literal reference-relative margins:
    /// - Higher-is-better: `[ln(1 - m), ln(1 + m)]` (at ref 100 and 5%: `[95, 105]`).
    /// - Lower-is-better: `[-ln(1 + m), -ln(1 - m)]` (at ref 100 and 5%: `[105, 95]`).
    LiteralReferenceRelative,
    /// Historical symmetric log-ratio `±Δ` (`[exp(-Δ), exp(+Δ)]`) used prior to #4788.
    /// Preserved for reading and disclosing historical reports without rewriting them.
    LegacySymmetricLogDelta,
}

impl MarginConvention {
    /// Current active convention (`LiteralReferenceRelative`).
    #[must_use]
    pub const fn current() -> Self {
        Self::LiteralReferenceRelative
    }

    /// Prior convention (`LegacySymmetricLogDelta`) used as `#[serde(default)]` when
    /// deserializing historical report artifacts that predate `margin_convention`.
    #[must_use]
    pub const fn legacy() -> Self {
        Self::LegacySymmetricLogDelta
    }

    /// Stable `snake_case` wire label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::LiteralReferenceRelative => "literal_reference_relative",
            Self::LegacySymmetricLogDelta => "legacy_symmetric_log_delta",
        }
    }

    /// Human-readable convention disclosure contrasting literal reference-relative
    /// margins with historical symmetric log-ratio reports.
    #[must_use]
    pub const fn disclosure(self) -> &'static str {
        match self {
            Self::LiteralReferenceRelative => {
                "literal reference-relative margins [1 - m, 1 + m] (reversed on lower-is-better metrics); historical reports predating this convention remain unmodified under `legacy_symmetric_log_delta` (±Δ on log-ratio scale)"
            }
            Self::LegacySymmetricLogDelta => {
                "historical symmetric log-ratio ±Δ ([exp(-Δ), exp(+Δ)]); preserved unmodified from prior convention"
            }
        }
    }
}

/// Literal reference-relative ROPE bounds projected onto the favorable log-ratio scale.
///
/// On the favorable log-ratio scale (`ln(C/R)` for higher-is-better, `ln(R/C)` for
/// lower-is-better), positive values always favor the candidate and negative values
/// always favor the reference/rival:
/// - Higher-is-better: `favorable_log_low = ln(1 - m)`, `favorable_log_high = ln(1 + m)`.
/// - Lower-is-better: `favorable_log_low = -ln(1 + m)`, `favorable_log_high = -ln(1 - m)`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LiteralMarginBounds {
    /// Declared relative margin `m` in `(0, 1)` (for example `0.05`, `0.02`, `0.01`).
    pub margin: f64,
    /// Whether higher numerical values are better (`true` for throughput, `false` for PSS/cost/latency).
    pub higher_is_better: bool,
    /// Adverse (lower) boundary on the favorable log-ratio scale.
    pub favorable_log_low: f64,
    /// Favorable (upper) boundary on the favorable log-ratio scale.
    pub favorable_log_high: f64,
}

impl LiteralMarginBounds {
    /// Constructs literal reference-relative bounds for relative margin `margin` in `(0, 1)`.
    #[must_use]
    pub fn from_relative_margin(margin: f64, higher_is_better: bool) -> Self {
        let m = margin.abs().clamp(0.0, 1.0 - 1e-12);
        let (favorable_log_low, favorable_log_high) = if higher_is_better {
            ((1.0 - m).ln(), (1.0 + m).ln())
        } else {
            (-(1.0 + m).ln(), -(1.0 - m).ln())
        };
        Self {
            margin: m,
            higher_is_better,
            favorable_log_low,
            favorable_log_high,
        }
    }

    /// Constructs literal reference-relative bounds for a product [`RopeMarginClass`].
    #[must_use]
    pub fn from_class(class: RopeMarginClass, higher_is_better: bool) -> Self {
        Self::from_relative_margin(class.rope_delta(), higher_is_better)
    }

    /// Returns `true` when `[low, high]` lies entirely within the closed literal ROPE
    /// (inclusive of exact reference-relative equality at `1 - m` and `1 + m`).
    #[must_use]
    pub fn is_within_rope(&self, low: f64, high: f64) -> bool {
        low >= self.favorable_log_low - LITERAL_MARGIN_BOUNDARY_EPS
            && high <= self.favorable_log_high + LITERAL_MARGIN_BOUNDARY_EPS
    }

    /// Returns `true` when the lower CI endpoint is strictly beyond the favorable margin (`Ahead`).
    #[must_use]
    pub fn exceeds_ahead_margin(&self, ci_low: f64) -> bool {
        ci_low > self.favorable_log_high + LITERAL_MARGIN_BOUNDARY_EPS
    }

    /// Returns `true` when the upper CI endpoint is strictly beyond the adverse margin (`Behind`).
    #[must_use]
    pub fn exceeds_behind_margin(&self, ci_high: f64) -> bool {
        ci_high < self.favorable_log_low - LITERAL_MARGIN_BOUNDARY_EPS
    }

    /// Returns `true` when the adverse (lower) 95% CI endpoint admits a loss strictly
    /// beyond the declared margin (for example throughput `< 95` or cost `> 105` at ref 100, 5%).
    #[must_use]
    pub fn adverse_endpoint_exceeds_loss_margin(&self, ci_low: f64) -> bool {
        ci_low < self.favorable_log_low - LITERAL_MARGIN_BOUNDARY_EPS
    }
}

/// Embedded default `calibration.toml` compiled into `goodfetch-bench`.
const BUILTIN_CALIBRATION_TOML: &str = include_str!("../calibration.toml");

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
    /// Fixed literal relative margin `m` (`0.05` / `0.02` / `0.01`) for this product class (`D1`).
    #[must_use]
    pub const fn rope_delta(self) -> f64 {
        match self {
            Self::ThroughputMemoryCost => ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            Self::ChromiumVsControl => ROPE_DELTA_CHROMIUM_CONTROL,
            Self::CountedWork => ROPE_DELTA_COUNTED_WORK,
        }
    }

    /// Literal reference-relative ROPE bounds projected onto the favorable log-ratio scale.
    #[must_use]
    pub fn literal_bounds(self, higher_is_better: bool) -> LiteralMarginBounds {
        LiteralMarginBounds::from_class(self, higher_is_better)
    }
}

/// Use the same allocation for paired-test resolution, practical decisions,
/// power sizing and the detectable effect reported at the supported size.
#[expect(
    clippy::cast_precision_loss,
    reason = "campaign hypothesis counts are small and checked against the inference budget"
)]
pub(crate) fn per_comparison_alpha(hypotheses: usize, alpha: f64) -> f64 {
    let family_alpha = if 0.0 < alpha && alpha < 1.0 {
        alpha
    } else {
        CONFIRMATORY_ALPHA
    };
    family_alpha / hypotheses.max(1) as f64
}

/// Computes the confirmatory paired-block floor `ceil(log2(2m / alpha))`.
///
/// At `alpha = 0.05` the resolution floor is `6` for one claim and `12` for
/// 100 claims. A strict calibration plan also requires at least 12 blocks.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the positive floor saturates for unrepresentable sample sizes"
)]
pub fn confirmatory_block_floor(hypotheses: usize, alpha: f64) -> usize {
    (2.0 / per_comparison_alpha(hypotheses, alpha))
        .log2()
        .ceil()
        .max(1.0) as usize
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
    pub chromium_control_rope_delta: f64,
    /// Fixed `D1` Region of Practical Equivalence half-width `±Δ` (`±1%`) for
    /// deterministic `Counted work`.
    pub counted_work_rope_delta: f64,
    /// Family-wise significance level. Confirmatory reports require [`CONFIRMATORY_ALPHA`].
    pub alpha: f64,
    /// Calibrated `adblock` median-of-3 Callgrind tolerance percentage.
    pub adblock_callgrind_tolerance_pct: f64,
    /// Number of A/A sign-flip replicates evaluated during calibration (required `>= 299` for strict Baseline 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_replicates_tested: Option<usize>,
    /// False positives observed across the A/A calibration replicates (required `== 0` for strict Baseline 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_false_positives: Option<usize>,
    /// Whether strict `0/299` A/A calibration passed on the quiet host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_zero_false_positives_met: Option<bool>,
    /// Variance-derived paired block floor recorded during calibration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variance_blocks: Option<u32>,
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

    /// Fixed decision thresholds apply to publication and strict calibration.
    /// Exploratory analyses can still use other valid settings.
    pub(crate) fn require_confirmatory_parameters(&self) -> Result<(), CalibrationConfigError> {
        for (name, value, required) in [
            (
                "rope_delta",
                self.rope_delta,
                ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            ),
            (
                "chromium_control_rope_delta",
                self.chromium_control_rope_delta,
                ROPE_DELTA_CHROMIUM_CONTROL,
            ),
            (
                "counted_work_rope_delta",
                self.counted_work_rope_delta,
                ROPE_DELTA_COUNTED_WORK,
            ),
            ("alpha", self.alpha, CONFIRMATORY_ALPHA),
        ] {
            // These are predeclared settings, never rounded measurements.
            if value.to_bits() != required.to_bits() {
                return Err(CalibrationConfigError::Invalid(format!(
                    "confirmatory {name} must be {required}, got {value}"
                )));
            }
        }
        if let Some(variance_blocks) = self.variance_blocks
            && self.blocks < variance_blocks
        {
            return Err(CalibrationConfigError::Invalid(format!(
                "calibrated blocks ({}) must be >= variance_blocks ({variance_blocks})",
                self.blocks
            )));
        }
        Ok(())
    }

    /// Validates fixed margins, alpha and variance floor, and requires `self.calibrated == true`,
    /// `self.blocks >= MIN_CONFIRMATORY_CALIBRATION_BLOCKS` (`12`), and strict
    /// `0/299` A/A calibration evidence (`#4456`, `#4791`).
    ///
    /// Consumed by fail-closed publishable and release-gate flows so pre-Baseline-0
    /// defaults or dry-run/dev-isolated/unverified configs are rejected automatically.
    ///
    /// # Errors
    ///
    /// Returns [`CalibrationConfigError::Invalid`] if any parameter is out of range
    /// or lacks `B >= 12` / `0/299` A/A proof, or [`CalibrationConfigError::Uncalibrated`]
    /// if `self.calibrated` is `false`.
    pub fn require_calibrated(&self) -> Result<(), CalibrationConfigError> {
        self.validate()?;
        if !self.calibrated {
            return Err(CalibrationConfigError::Uncalibrated {
                provenance: self.source.clone(),
            });
        }
        self.require_confirmatory_parameters()?;
        if self.blocks < MIN_CONFIRMATORY_CALIBRATION_BLOCKS {
            return Err(CalibrationConfigError::Invalid(format!(
                "calibrated blocks ({}) must be >= {MIN_CONFIRMATORY_CALIBRATION_BLOCKS} confirmatory floor",
                self.blocks
            )));
        }
        let tested = self.aa_replicates_tested.unwrap_or(0);
        if tested < AA_CALIBRATION_REPLICATES {
            return Err(CalibrationConfigError::Invalid(format!(
                "calibrated config recorded {tested} A/A replicate(s) (< {AA_CALIBRATION_REPLICATES} required for 0/{AA_CALIBRATION_REPLICATES} target)"
            )));
        }
        let fp = self.aa_false_positives.unwrap_or(usize::MAX);
        if fp > 0 {
            return Err(CalibrationConfigError::Invalid(format!(
                "calibrated config recorded {fp}/{tested} A/A false positive(s) (must be 0/{AA_CALIBRATION_REPLICATES})"
            )));
        }
        if self.aa_zero_false_positives_met != Some(true) {
            return Err(CalibrationConfigError::Invalid(
                "calibrated config lacks strict 0/299 A/A pass flag (`aa_zero_false_positives_met = true`)".to_owned(),
            ));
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

/// Validate the calibration beside a run, including any independently supplied copy.
pub(crate) fn load_matching_calibration(
    path: &Path,
    copy: Option<&CalibrationConfig>,
) -> Result<CalibrationConfig, CalibrationConfigError> {
    let config = load_calibrated_from_path(path)?;
    if copy.is_some_and(|other| other != &config) {
        return Err(CalibrationConfigError::Invalid(format!(
            "conflicting calibration supplied for `{}`",
            path.display()
        )));
    }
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
    /// Fixed `D1` practical equivalence margin relative to the reference
    /// (independent of measured host noise `sigma`).
    pub rope_delta: f64,
    /// Product margin class whose fixed `D1` `ROPE` was applied.
    pub margin_class: RopeMarginClass,
    /// Margin convention applied (`literal_reference_relative` for current runs).
    #[serde(default = "MarginConvention::legacy")]
    pub margin_convention: MarginConvention,
    /// Confirmatory paired-block floor `ceil(log2(2m / alpha))` enforced for `hypotheses`.
    pub confirmatory_block_floor: u32,
    /// Minimum detectable effect (MDE) on the log-ratio scale at 80% power,
    /// two-sided `alpha/m`, and the actual capped `blocks`. The achievable
    /// MDE can exceed the fixed margin when variance is high.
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
    let floor = confirmatory_block_floor(hypotheses, alpha)
        .max(MIN_CALIBRATED_BLOCKS as usize)
        .min(MAX_CALIBRATED_BLOCKS as usize) as u32;

    // Two-sided paired power sizing at 80% power (`z_0.80 = 0.841621...`):
    // B = ceil(((z_{1 - alpha/(2m)} + z_0.80) * sigma_pair / ln(1 + rope_delta))^2).
    // Evaluate the lower tail by symmetry to avoid rounding 1 - p to 1.
    let z_alpha = -inverse_standard_normal(per_comparison_alpha(hypotheses, alpha) / 2.0);
    let z_beta = 0.841_621_233_572_914_3;
    let sigma_pair = 2.0_f64.sqrt() * sigma_total.max(0.005);
    let tight_log_margin = (1.0 + rope_delta).ln();
    let raw_b = (((z_alpha + z_beta) * sigma_pair) / tight_log_margin)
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
        margin_convention: MarginConvention::current(),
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
    fn power_sizing_spends_the_campaign_alpha_across_all_planned_claims() {
        // For m = 100 and alpha = .05, z(1 - alpha/(2m)) = 3.48076.
        // At sigma = .05, the 80% power approximation requires 39.24 pairs.
        let derived = derive_calibration_params(
            0.05,
            Some(0.0),
            0.0,
            0.05,
            100,
            RopeMarginClass::ThroughputMemoryCost,
        );
        assert_eq!(derived.blocks, 40);
        assert_eq!(derived.confirmatory_block_floor, 12);
        assert!((derived.minimum_detectable_effect_pct - 4.9512).abs() < 0.002);
    }

    #[test]
    fn capped_campaign_reports_the_detectable_effect_at_the_supported_block_count() {
        let derived = derive_calibration_params(
            0.10,
            Some(0.0),
            0.0,
            0.05,
            100,
            RopeMarginClass::ThroughputMemoryCost,
        );
        assert_eq!(derived.blocks, 100);
        assert!((derived.minimum_detectable_effect_pct - 6.3035).abs() < 0.002);
        assert!((derived.rope_delta - 0.05).abs() < f64::EPSILON);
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

    fn calibrated_config() -> CalibrationConfig {
        CalibrationConfig {
            calibrated: true,
            blocks: 12,
            aa_replicates_tested: Some(299),
            aa_false_positives: Some(0),
            aa_zero_false_positives_met: Some(true),
            source: "ccx53-baseline-0".to_owned(),
            ..load_builtin_calibration()
        }
    }

    #[test]
    fn calibrated_readers_reject_uncalibrated_configs() {
        let err = load_builtin_calibrated()
            .expect_err("built-in pre-Baseline-0 calibration.toml must fail closed");
        assert!(
            matches!(err, CalibrationConfigError::Uncalibrated { ref provenance } if provenance == "pre-baseline-0-default"),
            "expected Uncalibrated for built-in default, got: {err:?}"
        );

        let cfg = load_builtin_calibration();
        assert!(matches!(
            cfg.require_calibrated(),
            Err(CalibrationConfigError::Uncalibrated { .. })
        ));

        let uncalibrated_toml = toml::to_string_pretty(&cfg).expect("serialize uncalibrated");
        assert!(matches!(
            parse_calibrated_toml(&uncalibrated_toml),
            Err(CalibrationConfigError::Uncalibrated { .. })
        ));

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("uncal.toml");
        save_calibration_to_path(&path, &cfg).expect("write uncalibrated config");
        assert!(matches!(
            load_calibrated_from_path(&path),
            Err(CalibrationConfigError::Uncalibrated { .. })
        ));
    }

    #[test]
    fn calibrated_readers_accept_calibrated_configs() {
        let cfg = calibrated_config();
        cfg.require_calibrated()
            .expect("calibrated config must pass require_calibrated");
        let calibrated_toml = toml::to_string_pretty(&cfg).expect("serialize calibrated");
        let parsed = parse_calibrated_toml(&calibrated_toml)
            .expect("calibrated TOML must pass parse_calibrated_toml");
        assert_eq!(parsed, cfg);

        let dir = tempfile::tempdir().expect("tempdir");
        let cal_path = dir.path().join("cal.toml");
        save_calibration_to_path(&cal_path, &cfg).expect("write cal");
        let loaded = load_calibrated_from_path(&cal_path).expect("load calibrated file");
        assert_eq!(loaded, cfg);
    }

    #[rstest::rstest]
    #[case::low_throughput_margin(|c: &mut CalibrationConfig| c.rope_delta = 0.001)]
    #[case::high_throughput_margin(|c: &mut CalibrationConfig| c.rope_delta = 0.25)]
    #[case::low_browser_margin(|c: &mut CalibrationConfig| c.chromium_control_rope_delta = 0.001)]
    #[case::high_browser_margin(|c: &mut CalibrationConfig| c.chromium_control_rope_delta = 0.25)]
    #[case::low_counted_work_margin(|c: &mut CalibrationConfig| c.counted_work_rope_delta = 0.001)]
    #[case::high_counted_work_margin(|c: &mut CalibrationConfig| c.counted_work_rope_delta = 0.25)]
    #[case::low_alpha(|c: &mut CalibrationConfig| c.alpha = 0.001)]
    #[case::high_alpha(|c: &mut CalibrationConfig| c.alpha = 0.25)]
    #[case::variance_exceeds_blocks(|c: &mut CalibrationConfig| c.variance_blocks = Some(13))]
    fn calibrated_readers_reject_custom_parameters(#[case] change: fn(&mut CalibrationConfig)) {
        let mut cfg = calibrated_config();
        change(&mut cfg);
        let raw = toml::to_string_pretty(&cfg).expect("serialize custom settings");
        assert_eq!(
            parse_calibration_toml(&raw).expect("exploratory settings"),
            cfg
        );
        assert!(matches!(
            cfg.require_calibrated(),
            Err(CalibrationConfigError::Invalid(_))
        ));
        assert!(matches!(
            parse_calibrated_toml(&raw),
            Err(CalibrationConfigError::Invalid(_))
        ));
    }
}
