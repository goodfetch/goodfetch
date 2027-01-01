//! Empirical A/A variance-component calibration (`just bench calibrate-aa`,
//! Spec #4145, ticket #4178, amended by Spec #4659 / ticket #4455).
//!
//! Captures the complete host platform pre-check record (`cgroup v2`,
//! `AllowedCPUs`, PSI `cpu`/`memory`/`io`, `tc netem`, THP, `valgrind`,
//! `samply`, `perf_event_paranoid`, disjoint Proving ground vs tool core plan,
//! and recorded server CPU headroom) under the exclusive host lock, runs
//! intra-binary A/A (`B = 15`, `0/299` target through the production exact
//! sign-flip `Standing` evaluator including Holm-Bonferroni and `TOST`/`ROPE`),
//! decomposes `(sigma_exec, sigma_build, sigma_env)` across distinct rebuild
//! binaries (`--compare-binary`) and `envp` padding (`0`, `1 KiB`, `8 KiB`),
//! compares `strict-exclusive` vs `dev-isolated` (4-core quiet share), sizes
//! `B` and minimum detectable effect (MDE) under fixed ADR 0025 (`D1`)
//! `SESOI`/`ROPE` margins (`±5%` / `±2%` / `±1%`), and runs automated
//! calibration artifact self-checks.

//! Size: one cohesive concern — empirical A/A variance-component calibration
//! (`just bench calibrate-aa`: platform pre-check, probe execution, Standing A/A
//! evaluation, variance decomposition, self-checks, and gated config persistence).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::backend::HostBackend;
use crate::bricks::resolve_target;
use crate::calibration::{
    CALIBRATION_SCHEMA_VERSION, CalibrationConfig, DEFAULT_PLANNED_HYPOTHESES,
    DerivedCalibrationParams, LiteralMarginBounds, MIN_CALIBRATED_BLOCKS, MarginConvention,
    ROPE_DELTA_CHROMIUM_CONTROL, ROPE_DELTA_COUNTED_WORK, ROPE_DELTA_THROUGHPUT_MEMORY_COST,
    RopeMarginClass, confirmatory_block_floor, derive_calibration_params, load_builtin_calibration,
    save_calibration_to_path,
};
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::identity::HostIdentity;
use crate::schema::{MicroError, WorkerFileOutput};
use crate::session::{
    ActiveHostSession, HostSessionParams, native_backend, open_host_session, write_pretty_json,
};
use crate::stats::{
    CorrectionMode, MIN_EXPLORATORY_BLOCKS, PairedStatsConfig, PrimaryMetric, StandingVerdict,
    check_inference_resolution, compare_paired_blocks, exact_inversion_target, exact_sign_flip_p,
};
use crate::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
};
use crate::types::{
    CommandSpec, CoreAssignment, CpuUsage, ExecutionClass, MemorySample, Metric, MissingReason,
    NetworkShaperMode, OptionalCapabilityState, PageCacheMode, ProcessTreeUsage, RunTermination,
    TransparentHugePagesState,
};

/// Schema version stamped on every `calibrate-aa` JSON report.
pub const CALIBRATE_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.calibrate-aa.v1";

/// Default number of interleaved paired blocks for intra-binary A/A calibration.
pub const DEFAULT_AA_BLOCKS: u32 = 15;

/// Number of sign-flip A/A replicates evaluated through the production
/// `Standing` evaluator (`0/299` calibration target, `#4455`).
pub use crate::calibration::AA_CALIBRATION_REPLICATES;

/// Minimum confirmatory paired-block floor enforced for `#4178` / `#4179` plans (`B >= 12`).
pub use crate::calibration::MIN_CONFIRMATORY_CALIBRATION_BLOCKS;

/// Fail-closed plan verification errors for `#4178` strict A/A calibration (`#4791`).
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum CalibrationPlanError {
    /// Fewer than `299` A/A evaluations were executed.
    #[error("strict calibration requires >= {required} A/A evaluations (got {tested})")]
    InsufficientReplicates {
        /// Number of A/A replicates actually evaluated.
        tested: usize,
        /// Minimum required replicates (`299`).
        required: usize,
    },
    /// One or more false positives occurred in the A/A calibration evaluations.
    #[error(
        "strict calibration requires 0/{tested} false positives (got {false_positives}/{tested})"
    )]
    NonZeroFalsePositives {
        /// Observed false positives.
        false_positives: usize,
        /// Total A/A replicates evaluated.
        tested: usize,
    },
    /// Observed unflipped A/A Standing was a directional false positive (`Ahead` or `Behind`).
    #[error("observed A/A Standing was directional false positive `{standing:?}`")]
    ObservedStandingFalsePositive {
        /// Observed directional Standing verdict.
        standing: StandingVerdict,
    },
    /// Strict-exclusive A/A data contained `invalidated_host` blocks.
    #[error("strict calibration recorded {count} invalidated_host block(s) (must be 0)")]
    InvalidatedHostBlocks {
        /// Count of host-invalidated blocks.
        count: usize,
    },
    /// Planned paired block count `B` falls short of `max(12, confirmatory_block_floor(m, alpha), variance_blocks)`.
    #[error(
        "planned paired blocks B={planned} < required {required} (min=12, claims_floor={claims_floor}, variance_blocks={variance_blocks})"
    )]
    InsufficientPairedBlocks {
        /// Configured paired block count.
        planned: u32,
        /// Required effective block floor.
        required: u32,
        /// Floor from `ceil(log2(2m / alpha))` for the planned claims.
        claims_floor: u32,
        /// Variance-sized paired block requirement.
        variance_blocks: u32,
    },
    /// Underlying [`CalibrationConfig`] validation failed.
    #[error("invalid calibration config: {detail}")]
    InvalidConfig {
        /// Validation failure detail.
        detail: String,
    },
}

/// Verifies strict `#4178` A/A calibration and paired-block plan requirements (`#4791`):
/// - zero false positives across at least `299` evaluations (`0/299`)
/// - zero observed directional false positives and zero `invalidated_host` blocks
/// - paired block count `B >= max(12, ceil(log2(2m / alpha)), derived_params.blocks)`
///
/// Returns the required effective paired-block floor on success.
///
/// # Errors
///
/// Returns [`CalibrationPlanError`] if any strict calibration or block-floor invariant fails.
pub fn verify_strict_calibration_plan(
    aa: &IntraBinaryAaResult,
    derived_params: &DerivedCalibrationParams,
    config: &CalibrationConfig,
    planned_claims: usize,
) -> Result<u32, CalibrationPlanError> {
    verify_aa_zero_of_299(aa)?;
    verify_calibration_parameters(aa, derived_params, config)?;
    let claims_floor =
        u32::try_from(confirmatory_block_floor(planned_claims, config.alpha)).unwrap_or(u32::MAX);
    let variance_blocks = derived_params.blocks;
    let required = MIN_CONFIRMATORY_CALIBRATION_BLOCKS
        .max(claims_floor)
        .max(variance_blocks);
    if config.blocks < required {
        return Err(CalibrationPlanError::InsufficientPairedBlocks {
            planned: config.blocks,
            required,
            claims_floor,
            variance_blocks,
        });
    }
    check_inference_resolution(config.blocks as usize, planned_claims, config.alpha)
        .map_err(|detail| CalibrationPlanError::InvalidConfig { detail })?;
    Ok(required)
}

fn verify_calibration_parameters(
    aa: &IntraBinaryAaResult,
    derived: &DerivedCalibrationParams,
    config: &CalibrationConfig,
) -> Result<(), CalibrationPlanError> {
    config
        .validate()
        .and_then(|()| config.require_confirmatory_parameters())
        .map_err(|err| CalibrationPlanError::InvalidConfig {
            detail: err.to_string(),
        })?;
    verify_aa_parameters(aa, config, derived.margin_class)?;
    if derived.rope_delta.to_bits() != config.rope_delta_for(derived.margin_class).to_bits()
        || derived.margin_convention != MarginConvention::current()
    {
        return Err(CalibrationPlanError::InvalidConfig {
            detail: "block sizing must use the confirmatory plan's fixed margin".to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn verify_aa_parameters(
    aa: &IntraBinaryAaResult,
    config: &CalibrationConfig,
    class: RopeMarginClass,
) -> Result<(), CalibrationPlanError> {
    if aa.alpha.to_bits() != config.alpha.to_bits()
        || aa.rope_delta.to_bits() != config.rope_delta_for(class).to_bits()
        || aa.margin_convention != MarginConvention::current()
    {
        return Err(CalibrationPlanError::InvalidConfig {
            detail: "A/A test must use the confirmatory plan's fixed margin and alpha".to_owned(),
        });
    }
    Ok(())
}

/// Validates the strict `0/299` A/A evaluation requirement shared by `#4178` and `#4179`.
///
/// # Errors
///
/// Returns [`CalibrationPlanError`] if fewer than `299` evaluations ran, any false positive
/// occurred, any host-invalidated block was retained or the counts and
/// recorded observations cannot support the claimed result.
pub fn verify_aa_zero_of_299(aa: &IntraBinaryAaResult) -> Result<(), CalibrationPlanError> {
    if aa.replicates_tested < AA_CALIBRATION_REPLICATES {
        return Err(CalibrationPlanError::InsufficientReplicates {
            tested: aa.replicates_tested,
            required: AA_CALIBRATION_REPLICATES,
        });
    }
    if matches!(
        aa.observed_standing,
        StandingVerdict::Ahead | StandingVerdict::Behind
    ) {
        return Err(CalibrationPlanError::ObservedStandingFalsePositive {
            standing: aa.observed_standing,
        });
    }
    if aa.false_positives > 0 || !aa.zero_false_positives_target_met {
        return Err(CalibrationPlanError::NonZeroFalsePositives {
            false_positives: aa.false_positives,
            tested: aa.replicates_tested,
        });
    }
    if aa.invalidated_host_blocks > 0 {
        return Err(CalibrationPlanError::InvalidatedHostBlocks {
            count: aa.invalidated_host_blocks,
        });
    }
    let blocks = aa.pair_log_ratios.len();
    check_inference_resolution(blocks, 1, aa.alpha)
        .map_err(|detail| CalibrationPlanError::InvalidConfig { detail })?;
    if !matches!(
        aa.observed_standing,
        StandingVerdict::Equivalent | StandingVerdict::Inconclusive
    ) || !aa.false_positive_rate_within_alpha
        || aa.empirical_false_positive_rate != 0.0
        || aa
            .equivalent_replicates
            .checked_add(aa.inconclusive_replicates)
            != Some(aa.replicates_tested)
        || blocks != aa.blocks as usize
        || blocks < confirmatory_block_floor(1, aa.alpha).max(MIN_EXPLORATORY_BLOCKS)
        || aa.pair_log_ratios.iter().any(|ratio| !ratio.is_finite())
    {
        return Err(CalibrationPlanError::InvalidConfig {
            detail: "A/A observations and replicate counts do not support the recorded pass"
                .to_owned(),
        });
    }
    Ok(())
}

/// Default deterministic Layer 1 brick executed by live `calibrate-aa` probes.
pub const DEFAULT_AA_PROBE_BRICK: &str = "parse-extract/dom-query-tree";

/// Default scale passed to [`DEFAULT_AA_PROBE_BRICK`] during live `calibrate-aa`
/// probes so each release-mode probe performs ~20–30 ms of pure CPU work
/// (avoiding sub-5 ms timer/page-fault jitter while keeping the full ~69-probe
/// calibration sweep under a few seconds).
pub const DEFAULT_AA_PROBE_SCALE: u64 = 300;

/// Deterministic `envp` padding sizes (bytes) used to isolate `sigma_env`
/// (`0`, `1 KiB`, `8 KiB`).
pub const ENVP_PADDING_SIZES_BYTES: [usize; 3] = [0, 1024, 8192];

/// Default 4-core quiet share used for `strict-exclusive` vs `dev-isolated` comparison.
pub const DEFAULT_DEV_QUIET_CORES: [u32; 4] = [0, 1, 2, 3];

/// Complete platform pre-check record captured under exclusive host lock
/// (`#4178` acceptance criterion 1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlatformPreCheckRecord {
    /// Rootless `cgroup v2` delegation availability.
    pub cgroup_v2: OptionalCapabilityState,
    /// Planned disjoint Proving ground vs tool `AllowedCPUs` core assignment.
    pub allowed_cpus: Option<CoreAssignment>,
    /// Linux CPU PSI `some avg10` stall percentage.
    pub psi_cpu_some_avg10: Option<f64>,
    /// Linux memory PSI `some avg10` stall percentage.
    pub psi_memory_some_avg10: Option<f64>,
    /// Linux I/O PSI `some avg10` stall percentage.
    pub psi_io_some_avg10: Option<f64>,
    /// Kernel `tc netem` availability.
    pub tc_netem: OptionalCapabilityState,
    /// Transparent Huge Pages (THP) state.
    pub thp_state: TransparentHugePagesState,
    /// Valgrind availability.
    pub valgrind: OptionalCapabilityState,
    /// `samply` profiler availability.
    pub samply: OptionalCapabilityState,
    /// Linux `perf_event_paranoid` availability.
    pub perf_event_paranoid: OptionalCapabilityState,
    /// Recorded server CPU headroom percentage (`cpu_idle_percent` at pre-check).
    pub server_cpu_headroom_percent: Option<f64>,
    /// Complete [`HostIdentity`] card for this pre-check.
    pub host_identity: HostIdentity,
}

/// Intra-binary A/A empirical false-positive rate and execution noise summary
/// evaluated through the production exact sign-flip `Standing` pipeline (`#4455`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IntraBinaryAaResult {
    /// Paired block count `B` executed (default: `15`).
    pub blocks: u32,
    /// Target two-sided significance threshold `alpha`.
    pub alpha: f64,
    /// Fixed `D1` literal relative margin used by the `Standing` evaluator.
    pub rope_delta: f64,
    /// Margin convention applied (`literal_reference_relative` for current runs).
    #[serde(default = "MarginConvention::legacy")]
    pub margin_convention: MarginConvention,
    /// Paired intra-block log-ratios `ln(arm_b / arm_a)`.
    pub pair_log_ratios: Vec<f64>,
    /// Production `Standing` verdict on the unflipped observed A/A pairs.
    pub observed_standing: StandingVerdict,
    /// Number of A/A null sign-flip replicates evaluated through `Standing` (`299`).
    pub replicates_tested: usize,
    /// Number of false-positive `Standing` calls (`Ahead` or `Behind`).
    pub false_positives: usize,
    /// Number of replicates classified `StandingVerdict::Equivalent`.
    pub equivalent_replicates: usize,
    /// Number of replicates classified `StandingVerdict::Inconclusive`.
    pub inconclusive_replicates: usize,
    /// Empirical false-positive rate (`false_positives / replicates_tested`).
    pub empirical_false_positive_rate: f64,
    /// Whether observed A/A had no false positive and `empirical_false_positive_rate <= alpha`.
    pub false_positive_rate_within_alpha: bool,
    /// Whether the `0/299` calibration target was met (zero replicate and observed false positives).
    pub zero_false_positives_target_met: bool,
    /// Estimated execution noise `sigma_exec` on the log-ratio scale.
    pub sigma_exec: f64,
    /// Number of blocks invalidated by host noise.
    pub invalidated_host_blocks: usize,
}

/// Empirical variance decomposition across execution, rebuilds, and `envp`
/// padding (`0`, `1 KiB`, `8 KiB`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VarianceDecomposition {
    /// Execution noise standard deviation `sigma_exec` (log-ratio scale).
    pub sigma_exec: f64,
    /// Inter-build variance component `sigma_build` (log-ratio scale), tagged
    /// [`Metric::Missing`] whenever fewer than two distinct `--compare-binary`
    /// executables were measured (never silently recorded as `0.0`).
    pub sigma_build: Metric<f64>,
    /// Environment-padding variance component `sigma_env` (log-ratio scale).
    pub sigma_env: f64,
    /// Combined root-sum-of-squares noise over measured variance components.
    pub sigma_total: f64,
    /// Tested `envp` padding sizes in bytes (`[0, 1024, 8192]`).
    pub envp_padding_bytes: Vec<usize>,
    /// Number of distinct build binaries compared for `sigma_build`.
    pub builds_compared: usize,
}

/// Noise-envelope comparison between `strict-exclusive` and `dev-isolated`
/// (4-core quiet share).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClassNoiseComparison {
    /// Measured execution standard deviation under `strict-exclusive`.
    pub strict_exclusive_sigma: f64,
    /// Measured execution standard deviation under `dev-isolated` (4-core quiet share).
    pub dev_isolated_sigma: f64,
    /// Ratio `dev_isolated_sigma / strict_exclusive_sigma` (`>= 1.0` when dev slot is noisier).
    pub dev_to_strict_ratio: f64,
    /// Reserved quiet-share core indices evaluated for `dev-isolated`.
    pub dev_isolated_quiet_cores: Vec<u32>,
    /// `invalidated_host` block count under `strict-exclusive`.
    pub strict_invalidated_blocks: usize,
    /// `invalidated_host` block count under `dev-isolated`.
    pub dev_invalidated_blocks: usize,
}

/// Automated calibration artifact self-check verdict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "serialized calibration self-check report exposes independent boolean audit predicates"
)]
pub struct CalibrationSelfCheck {
    /// `true` iff every automated calibration invariant passed.
    pub passed: bool,
    /// Empirical A/A false-positive rate `<= alpha` and `0/299` `Standing` target met.
    pub false_positive_rate_ok: bool,
    /// Zero `invalidated_host` blocks in retained `strict-exclusive` data.
    pub zero_strict_invalidated_host: bool,
    /// Derived paired block count `B` meets confirmatory and minimum floor.
    pub derived_blocks_ge_floor: bool,
    /// All required variance components are finite, non-negative, and measured.
    pub variance_components_finite: bool,
    /// Disjoint Proving ground vs tool cores planned when core isolation is supported.
    pub disjoint_cores_planned: bool,
    /// Human-readable descriptions of any failed checks.
    pub failures: Vec<String>,
}

/// Request parameters for [`run_calibrate_aa`] / [`run_calibrate_aa_with_backend`].
#[derive(Clone, Debug)]
pub struct CalibrateAaRequest {
    /// Paired block count `B` for intra-binary A/A (default: `15`).
    pub blocks: u32,
    /// Significance level `alpha` (default from `calibration.toml`: `0.05`).
    pub alpha: f64,
    /// Deterministic PRNG seed for interleaving and dry-run synthesis.
    pub seed: u64,
    /// Layer 1 brick `<family>/<case>` executed by live A/A probes (default: `parse-extract/dom-query-tree`).
    pub probe_brick: String,
    /// Distinct rebuild binary paths compared to measure `sigma_build`
    /// (at least two distinct paths are required for publishable `strict-exclusive`
    /// runs; single-binary `dev-isolated` runs record `sigma_build` as `Metric::Missing`).
    pub compare_binaries: Vec<PathBuf>,
    /// Run full platform pre-check, lock, and mathematical calibration pipeline
    /// using deterministic synthetic A/A samples without spawning timed binaries.
    pub dry_run: bool,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    pub allow_dev_slot: bool,
    /// Allow `dev-isolated` runs to emit an `invalidated_host` artifact on quiet-host breach.
    pub allow_invalidated_artifact: bool,
    /// Reserved 4-core quiet share for `dev-isolated` class comparison.
    pub quiet_cores: Vec<u32>,
    /// Optional explicit lock path override (used by parallel tests).
    pub lock_path: Option<PathBuf>,
    /// Optional path to persist the derived [`CalibrationConfig`] TOML.
    pub write_config: Option<PathBuf>,
    /// Optional path to persist the JSON [`CalibrateAaReport`].
    pub json_out: Option<PathBuf>,
    /// Exact reproduction command line stamped into `HostIdentity`.
    pub reproduction_command: String,
}

impl Default for CalibrateAaRequest {
    fn default() -> Self {
        let cal = load_builtin_calibration();
        Self {
            blocks: DEFAULT_AA_BLOCKS,
            alpha: cal.alpha,
            seed: 4178,
            probe_brick: DEFAULT_AA_PROBE_BRICK.to_owned(),
            compare_binaries: Vec::new(),
            dry_run: false,
            allow_dev_slot: false,
            allow_invalidated_artifact: false,
            quiet_cores: DEFAULT_DEV_QUIET_CORES.to_vec(),
            lock_path: None,
            write_config: None,
            json_out: None,
            reproduction_command: "just bench calibrate-aa".to_owned(),
        }
    }
}

/// Complete JSON report emitted by `just bench calibrate-aa`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalibrateAaReport {
    /// Schema version (`goodfetch-bench.calibrate-aa.v1`).
    pub schema_version: String,
    /// Whether this report was produced in `--dry-run` mode.
    pub dry_run: bool,
    /// Active execution class (`strict-exclusive` or `dev-isolated`).
    pub execution_class: ExecutionClass,
    /// Publishability (`true` only under valid `strict-exclusive` non-dry-run
    /// with measured `sigma_build` and passing self-checks).
    pub publishable: bool,
    /// Complete host platform pre-check record.
    pub precheck: PlatformPreCheckRecord,
    /// Intra-binary A/A result (`B = 15`, `0/299` `Standing` target).
    pub intra_binary_aa: IntraBinaryAaResult,
    /// Variance decomposition `(sigma_exec, sigma_build, sigma_env)`.
    pub variance: VarianceDecomposition,
    /// `strict-exclusive` vs `dev-isolated` noise envelope comparison.
    pub class_comparison: ClassNoiseComparison,
    /// Derived paired-block sizing and minimum detectable effect under fixed `D1` `ROPE`.
    pub derived_params: DerivedCalibrationParams,
    /// Derived `(B, fixed D1 ROPE margins, alpha)` calibration configuration.
    pub derived_config: CalibrationConfig,
    /// Automated calibration artifact self-checks.
    pub self_check: CalibrationSelfCheck,
}

/// Runs `just bench calibrate-aa` on the native [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on lock contention, host gate refusal, invalid
/// arguments, or I/O failure.
pub fn run_calibrate_aa(req: &CalibrateAaRequest) -> Result<CalibrateAaReport, MicroError> {
    let backend = native_backend();
    run_calibrate_aa_with_backend(req, backend.as_ref())
}

/// Runs `just bench calibrate-aa` using an injected [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on invalid arguments, missing distinct
/// `--compare-binary` paths for publishable calibration, lock contention,
/// quiet-host breach, or I/O failure.
#[expect(
    clippy::too_many_lines,
    reason = "calibrate-aa orchestrator keeps host session, pre-check, A/A evaluation, variance decomposition, config derivation, and self-checks cohesive"
)]
pub fn run_calibrate_aa_with_backend(
    req: &CalibrateAaRequest,
    backend: &dyn HostBackend,
) -> Result<CalibrateAaReport, MicroError> {
    if !req.alpha.is_finite() || req.alpha <= 0.0 || req.alpha >= 1.0 {
        return Err(MicroError::InvalidArgument(format!(
            "--alpha ({}) must be finite and in (0.0, 1.0)",
            req.alpha
        )));
    }
    let min_blocks = u32::try_from(confirmatory_block_floor(1, req.alpha))
        .unwrap_or(u32::MAX)
        .max(MIN_CALIBRATED_BLOCKS);
    if req.blocks < min_blocks {
        return Err(MicroError::InvalidArgument(format!(
            "--blocks ({}) must be >= {min_blocks} (confirmatory A/A floor for alpha = {})",
            req.blocks, req.alpha
        )));
    }
    check_inference_resolution(req.blocks as usize, 1, req.alpha)
        .map_err(MicroError::InvalidArgument)?;
    match resolve_target(&req.probe_brick) {
        Ok(list) if list.len() == 1 => {}
        Ok(_) => {
            return Err(MicroError::InvalidArgument(format!(
                "--probe-brick must resolve to a single `<family>/<case>`, got `{}`",
                req.probe_brick
            )));
        }
        Err(err) => return Err(err),
    }

    let execution_class = if req.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };
    if req.write_config.is_some()
        && (req.dry_run || execution_class != ExecutionClass::StrictExclusive)
    {
        return Err(MicroError::InvalidArgument(format!(
            "refusing --write-config: persisting calibration.toml requires a non-dry-run strict-exclusive calibrate-aa run (dry_run={}, execution_class={})",
            req.dry_run,
            execution_class.label()
        )));
    }
    let distinct_binaries = distinct_compare_binaries(&req.compare_binaries);
    if !req.dry_run
        && execution_class == ExecutionClass::StrictExclusive
        && distinct_binaries.len() < 2
    {
        return Err(MicroError::InvalidArgument(format!(
            "publishable strict-exclusive calibrate-aa requires at least two distinct --compare-binary executables to measure sigma_build (got {}; pass --allow-dev-slot for a non-publishable single-binary run with unmeasured sigma_build)",
            distinct_binaries.len()
        )));
    }

    let quiet_cores = if req.quiet_cores.is_empty() {
        DEFAULT_DEV_QUIET_CORES.to_vec()
    } else {
        req.quiet_cores.clone()
    };

    let session = open_host_session(
        &HostSessionParams {
            lock_label: "calibrate-aa",
            execution_class,
            allow_invalidated_artifact: req.allow_invalidated_artifact,
            requires_timed_gate: true,
            lock_already_held: false,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: NetworkShaperMode::None,
            quiet_cores: &quiet_cores,
            lock_path: req.lock_path.as_deref(),
            build_profile: "auto",
            reproduction_command: &req.reproduction_command,
        },
        backend,
    )?;

    let precheck = collect_platform_precheck(backend, &session)?;
    let strict_invalidated = usize::from(!session.host_warnings.is_empty());

    let samples = if req.dry_run {
        synthesize_dry_run_aa_samples(req.blocks, req.seed)
    } else {
        measure_live_aa_samples(req, &distinct_binaries, backend, &session, &quiet_cores)?
    };

    let fixed_rope_delta = ROPE_DELTA_THROUGHPUT_MEMORY_COST;
    let intra_binary_aa = evaluate_intra_binary_aa(
        &samples.pair_log_ratios,
        fixed_rope_delta,
        req.alpha,
        req.seed,
        strict_invalidated,
    );
    let variance = decompose_variance(
        &samples.pair_log_ratios,
        &samples.build_means,
        &samples.env_means,
    );

    let dev_to_strict_ratio = if variance.sigma_exec > 1e-9 {
        samples.dev_sigma / variance.sigma_exec
    } else {
        1.0
    };
    let class_comparison = ClassNoiseComparison {
        strict_exclusive_sigma: variance.sigma_exec,
        dev_isolated_sigma: samples.dev_sigma,
        dev_to_strict_ratio,
        dev_isolated_quiet_cores: quiet_cores,
        strict_invalidated_blocks: strict_invalidated,
        dev_invalidated_blocks: 0,
    };

    let derived_params = derive_calibration_params(
        variance.sigma_exec,
        variance.sigma_build.copied_value(),
        variance.sigma_env,
        req.alpha,
        DEFAULT_PLANNED_HYPOTHESES,
        RopeMarginClass::ThroughputMemoryCost,
    );
    let adblock_tol = ((3.0 * variance.sigma_exec * 100.0).clamp(0.5, 5.0) * 100.0).round() / 100.0;
    let mut derived_config = CalibrationConfig {
        schema_version: CALIBRATION_SCHEMA_VERSION,
        calibrated: false,
        source: if req.dry_run {
            "calibrate-aa-dry-run".to_owned()
        } else {
            format!("calibrate-aa:{}", precheck.host_identity.soft.hardware)
        },
        blocks: derived_params.blocks,
        rope_delta: ROPE_DELTA_THROUGHPUT_MEMORY_COST,
        chromium_control_rope_delta: ROPE_DELTA_CHROMIUM_CONTROL,
        counted_work_rope_delta: ROPE_DELTA_COUNTED_WORK,
        alpha: req.alpha,
        adblock_callgrind_tolerance_pct: adblock_tol,
        aa_replicates_tested: Some(intra_binary_aa.replicates_tested),
        aa_false_positives: Some(intra_binary_aa.false_positives),
        aa_zero_false_positives_met: Some(intra_binary_aa.zero_false_positives_target_met),
        variance_blocks: Some(derived_params.blocks),
    };

    let self_check = run_calibration_self_checks(
        &precheck,
        &intra_binary_aa,
        &variance,
        &derived_params,
        &derived_config,
        execution_class,
    );

    let can_calibrate = !req.dry_run
        && execution_class == ExecutionClass::StrictExclusive
        && session.host_warnings.is_empty()
        && variance.sigma_build.is_measured()
        && self_check.passed;
    derived_config.calibrated = can_calibrate;

    let report = CalibrateAaReport {
        schema_version: CALIBRATE_REPORT_SCHEMA_VERSION.to_owned(),
        dry_run: req.dry_run,
        execution_class,
        publishable: can_calibrate && execution_class.publishable(),
        precheck,
        intra_binary_aa,
        variance,
        class_comparison,
        derived_params,
        derived_config,
        self_check,
    };

    write_pretty_json(req.json_out.as_deref(), &report, "CalibrateAaReport")?;
    if let Some(config_path) = req.write_config.as_deref() {
        if !can_calibrate {
            return Err(MicroError::InvalidArgument(format!(
                "refusing --write-config `{}`: calibration config can only be persisted as calibrated=true for non-dry-run strict-exclusive runs with passing self-checks (failures: {})",
                config_path.display(),
                report.self_check.failures.join("; ")
            )));
        }
        save_calibration_to_path(config_path, &report.derived_config)
            .map_err(|err| MicroError::InvalidArgument(err.to_string()))?;
    }

    Ok(report)
}

/// Deduplicates `--compare-binary` paths by canonical filesystem identity
/// (falling back to the lexical path when the path does not yet exist, as in
/// mock-backend tests).
fn distinct_compare_binaries(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut distinct = Vec::new();
    for path in paths {
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            distinct.push(path.clone());
        }
    }
    distinct
}

/// Collects the complete platform pre-check record from `backend` and `session`.
///
/// # Errors
///
/// Returns [`MicroError`] if host probing fails.
pub fn collect_platform_precheck(
    backend: &dyn HostBackend,
    session: &ActiveHostSession,
) -> Result<PlatformPreCheckRecord, MicroError> {
    let caps = backend.capabilities();
    let probe = backend.probe()?;
    Ok(PlatformPreCheckRecord {
        cgroup_v2: caps.optional.cgroup_v2,
        allowed_cpus: session.core_assignment.clone(),
        psi_cpu_some_avg10: probe.cpu_psi_some_avg10,
        psi_memory_some_avg10: probe.memory_psi_some_avg10,
        psi_io_some_avg10: probe.io_psi_some_avg10,
        tc_netem: caps.optional.tc_netem,
        thp_state: probe.thp_state,
        valgrind: caps.optional.valgrind,
        samply: caps.optional.samply,
        perf_event_paranoid: caps.optional.perf_event_paranoid,
        server_cpu_headroom_percent: probe.cpu_idle_percent,
        host_identity: session.host_identity.clone(),
    })
}

/// Decomposes empirical variance into `(sigma_exec, sigma_build, sigma_env)`
/// on the log-ratio scale using one-way random-effects variance components.
///
/// When `build_group_means.len() < 2`, `sigma_build` is tagged
/// [`Metric::Missing`] rather than silently recorded as `0.0`.
#[must_use]
pub fn decompose_variance(
    intra_pair_log_ratios: &[f64],
    build_group_means: &[f64],
    env_group_means: &[f64],
) -> VarianceDecomposition {
    // For paired log-ratios d_i = ln(b_i) - ln(a_i), Var(d) = 2 * sigma_exec^2.
    let pair_sd = sample_std_dev(intra_pair_log_ratios);
    let sigma_exec = pair_sd / 2.0_f64.sqrt();

    let (sigma_build, build_component) = if build_group_means.len() >= 2 {
        let build_between = sample_std_dev(build_group_means).max(0.0);
        (Metric::Measured(build_between), build_between)
    } else {
        (
            Metric::Missing(MissingReason::SourceUnavailable {
                detail: "fewer than two distinct --compare-binary executables supplied".to_owned(),
            }),
            0.0,
        )
    };

    let env_between = sample_std_dev(env_group_means);
    let sigma_env = env_between.max(0.0);

    let sigma_total = sigma_exec
        .mul_add(
            sigma_exec,
            build_component.mul_add(build_component, sigma_env * sigma_env),
        )
        .sqrt();

    VarianceDecomposition {
        sigma_exec,
        sigma_build,
        sigma_env,
        sigma_total,
        envp_padding_bytes: ENVP_PADDING_SIZES_BYTES.to_vec(),
        builds_compared: build_group_means.len().max(1),
    }
}

/// Evaluates intra-binary A/A paired log-ratios through the production exact
/// sign-flip `Standing` evaluator (including Holm-Bonferroni and literal
/// reference-relative `TOST`/`ROPE`) over [`AA_CALIBRATION_REPLICATES`] (`299`)
/// deterministic sign-flip replicates plus the unflipped observed A/A series (`#4455`, `#4788`).
#[must_use]
pub fn evaluate_intra_binary_aa(
    pair_log_ratios: &[f64],
    rope_delta: f64,
    alpha: f64,
    seed: u64,
    invalidated_host_blocks: usize,
) -> IntraBinaryAaResult {
    evaluate_intra_binary_aa_with_metric(
        pair_log_ratios,
        PrimaryMetric::ThroughputVerifiedPerSec,
        rope_delta,
        alpha,
        seed,
        invalidated_host_blocks,
    )
}

/// Evaluates intra-binary A/A paired favorable log-ratios for a specific [`PrimaryMetric`]
/// (supporting both higher-is-better and lower-is-better literal margin directions)
/// through the exact production [`compare_paired_blocks`] evaluator (`#4788`).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "replicate counts and block counts fit exactly in f64"
)]
pub fn evaluate_intra_binary_aa_with_metric(
    pair_log_ratios: &[f64],
    metric: PrimaryMetric,
    rope_delta: f64,
    alpha: f64,
    seed: u64,
    invalidated_host_blocks: usize,
) -> IntraBinaryAaResult {
    let pair_sd = sample_std_dev(pair_log_ratios);
    let sigma_exec = pair_sd / 2.0_f64.sqrt();
    let replicates = AA_CALIBRATION_REPLICATES;
    let mut seed_bytes = [0u8; 32];
    seed_bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let mut rng = ChaCha20Rng::from_seed(seed_bytes);

    let stats_cfg = aa_stats_config(metric, rope_delta, alpha);
    let observed = evaluate_aa_standing_series_with_metric(
        "calibrate-aa-observed",
        pair_log_ratios,
        metric,
        &stats_cfg,
    );
    let mut resolved = observed.is_some();
    let observed_standing = observed.unwrap_or(StandingVerdict::Inconclusive);

    let confirmatory_floor = confirmatory_block_floor(1, alpha);
    let has_confirmatory_floor = pair_log_ratios.len() >= confirmatory_floor;
    let mut exact_eval = ExactAaReplicateEvaluator::new(
        pair_log_ratios,
        metric,
        rope_delta,
        alpha,
        confirmatory_floor,
        AaRateCardRates::from_stats_cfg(&stats_cfg),
    );

    let mut false_positives = 0usize;
    let mut equivalent_replicates = 0usize;
    let mut inconclusive_replicates = 0usize;
    let mut flipped = Vec::with_capacity(pair_log_ratios.len());
    let mut realized = Vec::with_capacity(pair_log_ratios.len());

    for rep in 0..replicates {
        flipped.clear();
        realized.clear();
        for (idx, &d) in pair_log_ratios.iter().enumerate() {
            let flip = rng.next_u64() & 1 != 0;
            flipped.push(if flip { -d } else { d });
            if let Some(eval) = exact_eval.as_ref() {
                realized.push(if flip {
                    eval.neg_lr[idx]
                } else {
                    eval.pos_lr[idx]
                });
            }
        }
        let verdict = exact_eval
            .as_mut()
            .and_then(|eval| eval.evaluate_realized(&realized))
            .or_else(|| {
                evaluate_aa_standing_series_with_metric(
                    &format!("calibrate-aa-rep-{rep}"),
                    &flipped,
                    metric,
                    &stats_cfg,
                )
            });
        resolved &= verdict.is_some();
        match verdict.unwrap_or(StandingVerdict::Inconclusive) {
            StandingVerdict::Ahead | StandingVerdict::Behind => false_positives += 1,
            StandingVerdict::Equivalent => equivalent_replicates += 1,
            StandingVerdict::Inconclusive
            | StandingVerdict::Unreliable
            | StandingVerdict::Invalidated => inconclusive_replicates += 1,
        }
    }

    let empirical_false_positive_rate = false_positives as f64 / replicates as f64;
    let observed_ok = resolved
        && !matches!(
            observed_standing,
            StandingVerdict::Ahead | StandingVerdict::Behind
        );

    IntraBinaryAaResult {
        blocks: u32::try_from(pair_log_ratios.len()).unwrap_or(u32::MAX),
        alpha,
        rope_delta,
        margin_convention: MarginConvention::current(),
        pair_log_ratios: pair_log_ratios.to_vec(),
        observed_standing,
        replicates_tested: replicates,
        false_positives,
        equivalent_replicates,
        inconclusive_replicates,
        empirical_false_positive_rate,
        false_positive_rate_within_alpha: has_confirmatory_floor
            && observed_ok
            && empirical_false_positive_rate <= alpha,
        zero_false_positives_target_met: has_confirmatory_floor
            && observed_ok
            && false_positives == 0,
        sigma_exec,
        invalidated_host_blocks,
    }
}

/// Builds the confirmatory single-family Holm-Bonferroni [`PairedStatsConfig`]
/// used by intra-binary A/A and direct `Standing` log-ratio evaluations.
fn aa_stats_config(metric: PrimaryMetric, rope_delta: f64, alpha: f64) -> PairedStatsConfig {
    let mut stats_cfg = PairedStatsConfig::confirmatory("aa-arm-b").with_rope_delta(rope_delta);
    stats_cfg.alpha = alpha;
    stats_cfg.correction = CorrectionMode::HolmBonferroni;
    stats_cfg
        .primary_metrics
        .insert("calibrate-aa".to_owned(), metric);
    stats_cfg
}

/// Evaluates the production [`StandingVerdict`] for one paired favorable log-ratio
/// series under fixed literal reference-relative `ROPE` and Holm-Bonferroni (`m = 1`).
#[must_use]
pub fn evaluate_standing_from_log_ratios(
    pair_log_ratios: &[f64],
    metric: PrimaryMetric,
    rope_delta: f64,
    alpha: f64,
) -> StandingVerdict {
    let stats_cfg = aa_stats_config(metric, rope_delta, alpha);
    evaluate_aa_standing_series_with_metric(
        "calibrate-aa-observed",
        pair_log_ratios,
        metric,
        &stats_cfg,
    )
    .unwrap_or(StandingVerdict::Inconclusive)
}

/// Safety margin around exact ROPE thresholds for single-step subset-sum bound
/// comparisons. Any replicate whose exact sign-flip CI endpoint lands within this
/// band falls back to the full [`compare_paired_blocks`] binary-search evaluator.
const EXACT_BOUND_FALLBACK_EPS: f64 = 1e-6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoundCmp {
    StrictlyLess,
    StrictlyGreater,
    Ambiguous,
}

/// Exact fast-path verdict evaluator for clean single-cell A/A sign-flip replicates.
///
/// Check the exact shifted subset counts at the literal ROPE boundaries.
/// Evaluate direction only when `exact_sign_flip_p < alpha`. Monte Carlo
/// samples and boundaries within `±EXACT_BOUND_FALLBACK_EPS` use the full
/// [`evaluate_aa_standing_series_with_metric`] evaluator.
struct ExactAaReplicateEvaluator {
    bounds: LiteralMarginBounds,
    alpha: f64,
    below_floor: bool,
    all_within_rope: bool,
    exact_targets: Option<(u64, u64)>,
    pos_lr: Vec<f64>,
    neg_lr: Vec<f64>,
    neg_buf: Vec<f64>,
    left_buf: Vec<f64>,
    right_buf: Vec<f64>,
    merge_buf: Vec<f64>,
}

#[derive(Clone, Copy)]
struct AaRateCardRates {
    dedicated_host_usd_per_hour: Option<f64>,
    usd_per_cpu_second: Option<f64>,
    usd_per_ram_gb_second: Option<f64>,
}

impl AaRateCardRates {
    const fn from_stats_cfg(cfg: &PairedStatsConfig) -> Self {
        Self {
            dedicated_host_usd_per_hour: cfg.rate_card.dedicated_host_usd_per_hour,
            usd_per_cpu_second: cfg.rate_card.usd_per_cpu_second,
            usd_per_ram_gb_second: cfg.rate_card.usd_per_ram_gb_second,
        }
    }
}

impl ExactAaReplicateEvaluator {
    fn new(
        pair_log_ratios: &[f64],
        metric: PrimaryMetric,
        rope_delta: f64,
        alpha: f64,
        confirmatory_floor: usize,
        rate_card: AaRateCardRates,
    ) -> Option<Self> {
        if pair_log_ratios.is_empty()
            || !alpha.is_finite()
            || alpha <= 0.0
            || alpha >= 1.0
            || !rope_delta.is_finite()
            || rope_delta <= 0.0
            || rope_delta >= 1.0
            || !pair_log_ratios.iter().all(|d| d.is_finite())
        {
            return None;
        }
        let mut pos_lr = Vec::with_capacity(pair_log_ratios.len());
        let mut neg_lr = Vec::with_capacity(pair_log_ratios.len());
        for &lr in pair_log_ratios {
            pos_lr.push(realized_aa_log_ratio(lr, metric, rate_card)?);
            neg_lr.push(realized_aa_log_ratio(-lr, metric, rate_card)?);
        }

        let n = pair_log_ratios.len();
        let bounds =
            LiteralMarginBounds::from_relative_margin(rope_delta, metric.higher_is_better());
        let below_floor = n < MIN_EXPLORATORY_BLOCKS || n < confirmatory_floor;

        let exact_targets =
            exact_inversion_target(n, alpha).zip(exact_inversion_target(n, alpha / 2.0));
        if !below_floor && exact_targets.is_none() {
            return None;
        }
        let all_within_rope = !below_floor
            && pos_lr.iter().chain(neg_lr.iter()).all(|&v| {
                v >= bounds.favorable_log_low + EXACT_BOUND_FALLBACK_EPS
                    && v <= bounds.favorable_log_high - EXACT_BOUND_FALLBACK_EPS
            });

        let (left_cap, right_cap) = if !below_floor && !all_within_rope {
            let mid = n / 2;
            (1usize << mid, 1usize << (n - mid))
        } else {
            (0, 0)
        };

        Some(Self {
            bounds,
            alpha,
            below_floor,
            all_within_rope,
            exact_targets,
            pos_lr,
            neg_lr,
            neg_buf: Vec::with_capacity(n),
            left_buf: Vec::with_capacity(left_cap),
            right_buf: Vec::with_capacity(right_cap),
            merge_buf: Vec::with_capacity(right_cap),
        })
    }

    fn evaluate_realized(&mut self, diffs: &[f64]) -> Option<StandingVerdict> {
        if self.below_floor {
            return Some(StandingVerdict::Inconclusive);
        }
        if self.all_within_rope {
            return Some(StandingVerdict::Equivalent);
        }
        let (tost_target, direction_target) = self.exact_targets?;

        let low_bound = self.bounds.favorable_log_low;
        let high_bound = self.bounds.favorable_log_high;

        // 1. TOST equivalence: tost_lo >= low_bound && tost_hi <= high_bound.
        let tost_lo_ge_low = match self.compare_lower_bound(diffs, tost_target, low_bound) {
            BoundCmp::StrictlyGreater => true,
            BoundCmp::StrictlyLess => false,
            BoundCmp::Ambiguous => return None,
        };
        if tost_lo_ge_low {
            self.fill_negated(diffs);
            match self.compare_lower_bound_neg(tost_target, -high_bound) {
                BoundCmp::StrictlyGreater => return Some(StandingVerdict::Equivalent),
                BoundCmp::StrictlyLess => {}
                BoundCmp::Ambiguous => return None,
            }
        }

        // 2. Directional Standing requires adjusted p-value (m = 1 => raw p-value) < alpha.
        let raw_p = exact_sign_flip_p(diffs, 1, self.alpha, 0)?;
        if raw_p >= self.alpha {
            return Some(StandingVerdict::Inconclusive);
        }

        // 3. Ahead: ci_lo > high_bound && raw_p < alpha.
        match self.compare_lower_bound(diffs, direction_target, high_bound) {
            BoundCmp::StrictlyGreater => return Some(StandingVerdict::Ahead),
            BoundCmp::StrictlyLess => {}
            BoundCmp::Ambiguous => return None,
        }

        // 4. Behind: ci_hi < low_bound (<=> lower_bound(-diffs) > -low_bound) && raw_p < alpha.
        self.fill_negated(diffs);
        match self.compare_lower_bound_neg(direction_target, -low_bound) {
            BoundCmp::StrictlyGreater => Some(StandingVerdict::Behind),
            BoundCmp::StrictlyLess => Some(StandingVerdict::Inconclusive),
            BoundCmp::Ambiguous => None,
        }
    }

    fn fill_negated(&mut self, diffs: &[f64]) {
        self.neg_buf.clear();
        self.neg_buf.extend(diffs.iter().map(|&d| -d));
    }

    fn compare_lower_bound(&mut self, diffs: &[f64], target: u64, threshold: f64) -> BoundCmp {
        compare_shifted_lower_bound(
            diffs,
            target,
            threshold,
            &mut self.left_buf,
            &mut self.right_buf,
            &mut self.merge_buf,
        )
    }

    fn compare_lower_bound_neg(&mut self, target: u64, threshold: f64) -> BoundCmp {
        compare_shifted_lower_bound(
            &self.neg_buf,
            target,
            threshold,
            &mut self.left_buf,
            &mut self.right_buf,
            &mut self.merge_buf,
        )
    }
}

fn compare_shifted_lower_bound(
    diffs: &[f64],
    target: u64,
    threshold: f64,
    left: &mut Vec<f64>,
    right: &mut Vec<f64>,
    merge_buf: &mut Vec<f64>,
) -> BoundCmp {
    let min_d = diffs.iter().copied().fold(f64::INFINITY, f64::min);
    let max_d = diffs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if min_d > threshold + EXACT_BOUND_FALLBACK_EPS {
        return BoundCmp::StrictlyGreater;
    }
    if max_d < threshold - EXACT_BOUND_FALLBACK_EPS {
        return BoundCmp::StrictlyLess;
    }
    if subset_sums_le_reaches_target(
        diffs,
        threshold - EXACT_BOUND_FALLBACK_EPS,
        target,
        left,
        right,
        merge_buf,
    ) {
        return BoundCmp::StrictlyLess;
    }
    if !subset_sums_le_reaches_target(
        diffs,
        threshold + EXACT_BOUND_FALLBACK_EPS,
        target,
        left,
        right,
        merge_buf,
    ) {
        return BoundCmp::StrictlyGreater;
    }
    BoundCmp::Ambiguous
}

/// Returns `true` iff at least `target` subsets `S` of `diffs` satisfy
/// `sum_{i in S} (diffs[i] - theta) <= eps`, short-circuiting as soon as
/// `target` is reached.
fn subset_sums_le_reaches_target(
    diffs: &[f64],
    theta: f64,
    target: u64,
    left: &mut Vec<f64>,
    right: &mut Vec<f64>,
    merge_buf: &mut Vec<f64>,
) -> bool {
    let (lhs, rhs) = diffs.split_at(diffs.len() / 2);
    build_sorted_shifted_subsets(lhs, theta, left, merge_buf);
    build_sorted_shifted_subsets(rhs, theta, right, merge_buf);

    let abs_sum: f64 = diffs.iter().map(|&d| (d - theta).abs()).sum();
    let tol = 64.0 * f64::EPSILON * abs_sum.max(1.0);

    let mut matched = 0u64;
    let mut r_end = right.len();
    for &l_val in left.iter() {
        while r_end > 0 && l_val + right[r_end - 1] > tol {
            r_end -= 1;
        }
        if r_end == 0 {
            break;
        }
        matched += r_end as u64;
        if matched >= target {
            return true;
        }
    }
    false
}

/// Populates `out` with all `2^slice.len()` shifted subset sums in ascending
/// order via repeated linear merges of two already-sorted halves.
fn build_sorted_shifted_subsets(
    slice: &[f64],
    theta: f64,
    out: &mut Vec<f64>,
    scratch: &mut Vec<f64>,
) {
    out.clear();
    out.push(0.0);
    for &value in slice {
        let delta = value - theta;
        scratch.clear();
        let (mut orig_idx, mut shifted_idx) = (0usize, 0usize);
        let prev_len = out.len();
        while orig_idx < prev_len && shifted_idx < prev_len {
            let orig_val = out[orig_idx];
            let shifted_val = out[shifted_idx] + delta;
            if orig_val.total_cmp(&shifted_val).is_le() {
                scratch.push(orig_val);
                orig_idx += 1;
            } else {
                scratch.push(shifted_val);
                shifted_idx += 1;
            }
        }
        scratch.extend_from_slice(&out[orig_idx..prev_len]);
        while shifted_idx < prev_len {
            scratch.push(out[shifted_idx] + delta);
            shifted_idx += 1;
        }
        std::mem::swap(out, scratch);
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "synthetic peak memory scales around 100 MiB well within u64 and f64 exact range"
)]
fn realized_aa_log_ratio(
    lr: f64,
    metric: PrimaryMetric,
    rate_card: AaRateCardRates,
) -> Option<f64> {
    let scale = (-lr.clamp(-10.0, 10.0)).exp();
    let base_window_ms = 100.0_f64;
    let cand_window_ms = (100.0_f64 * scale).max(1e-6);
    let (cand_val, rival_val) = match metric {
        PrimaryMetric::ThroughputVerifiedPerSec => (
            100.0_f64 / (cand_window_ms / 1000.0_f64),
            100.0_f64 / (base_window_ms / 1000.0_f64),
        ),
        PrimaryMetric::WallMsPerVerified => {
            (cand_window_ms / 100.0_f64, base_window_ms / 100.0_f64)
        }
        PrimaryMetric::DedicatedUsdPer1k => {
            let hr = rate_card.dedicated_host_usd_per_hour?;
            if hr <= 0.0 {
                return None;
            }
            let calc = |w: f64| ((((w / 1000.0_f64) / 3600.0_f64) * hr) / 100.0_f64) * 1000.0_f64;
            (calc(cand_window_ms), calc(base_window_ms))
        }
        PrimaryMetric::ComputeDensityUsdPer1k => {
            let cpu_r = rate_card.usd_per_cpu_second?;
            let ram_r = rate_card.usd_per_ram_gb_second?;
            let calc = |w: f64| {
                let wall_s = w / 1000.0_f64;
                let cpu = wall_s * 0.8 + wall_s * 0.1;
                let ram = 0.032 * wall_s;
                ((cpu * cpu_r + ram * ram_r) / 100.0_f64) * 1000.0_f64
            };
            (calc(cand_window_ms), calc(base_window_ms))
        }
        PrimaryMetric::PeakMemoryBytes => {
            let cand_peak = ((100_000_000.0_f64 * scale).round().max(1.0)) as u64;
            (cand_peak as f64, 100_000_000.0_f64)
        }
    };
    if !cand_val.is_finite() || !rival_val.is_finite() || cand_val <= 0.0 || rival_val <= 0.0 {
        return None;
    }
    let ratio = if metric.higher_is_better() {
        (cand_val / rival_val).ln()
    } else {
        (rival_val / cand_val).ln()
    };
    ratio.is_finite().then_some(ratio)
}

/// Evaluates one paired A/A favorable log-ratio series for `metric` through
/// the production [`compare_paired_blocks`] `Standing` evaluator.
fn evaluate_aa_standing_series_with_metric(
    campaign: &str,
    pair_log_ratios: &[f64],
    metric: PrimaryMetric,
    stats_cfg: &PairedStatsConfig,
) -> Option<StandingVerdict> {
    if pair_log_ratios.is_empty() {
        return None;
    }
    let mut records = Vec::with_capacity(pair_log_ratios.len() * 2);
    for (idx, &lr) in pair_log_ratios.iter().enumerate() {
        let block = u32::try_from(idx).unwrap_or(u32::MAX);
        // `lr` is the favorable log-ratio:
        // - For higher-is-better (Throughput): `lr = ln(arm_b / arm_a) => window_b = window_a * exp(-lr)`.
        // - For lower-is-better (WallMs/Cost/PSS): `lr = ln(arm_a / arm_b) => metric_b = metric_a * exp(-lr)`.
        // In both cases scaling arm_b's time/CPU/RAM/memory by `exp(-lr)` yields exact favorable log-ratio `lr`.
        let scale = (-lr.clamp(-10.0, 10.0)).exp();
        let baseline_window_ms = 100.0;
        let candidate_window_ms = (100.0 * scale).max(1e-6);
        let mut arm_a = aa_trial_record(campaign, block, "aa-arm-a", baseline_window_ms);
        let mut arm_b = aa_trial_record(campaign, block, "aa-arm-b", candidate_window_ms);
        if matches!(metric, PrimaryMetric::PeakMemoryBytes) {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "synthetic peak memory scales around 100 MiB well within u64"
            )]
            let cand_peak = ((100_000_000.0_f64 * scale).round().max(1.0)) as u64;
            arm_a.usage.peak_memory_bytes = Metric::Measured(100_000_000);
            arm_b.usage.peak_memory_bytes = Metric::Measured(cand_peak);
            arm_a.usage.memory_sample.sum_pss_bytes = Metric::Measured(100_000_000);
            arm_b.usage.memory_sample.sum_pss_bytes = Metric::Measured(cand_peak);
        }
        records.push(arm_a);
        records.push(arm_b);
    }
    compare_paired_blocks(&records, stats_cfg)
        .into_iter()
        .next()
        .filter(|comp| comp.publishable)
        .map(|comp| comp.verdict)
}

fn aa_trial_record(campaign: &str, block: u32, arm: &str, window_ms: f64) -> Layer3TrialRecord {
    let wall_seconds = window_ms / 1000.0;
    Layer3TrialRecord {
        schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
        key: PairingKey {
            campaign: campaign.to_owned(),
            product_version: "calibrate-aa".to_owned(),
            commit: "calibrate-aa".to_owned(),
            run_id: campaign.to_owned(),
            host_id: "calibrate-aa-host".to_owned(),
            workload_digest: "calibrate-aa-workload".to_owned(),
            workload_size: Some(100),
            allocator: None,
            settings_profile: None,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Default,
            concurrency: 1,
            block,
            task: "aa-probe".to_owned(),
            arm: arm.to_owned(),
            attempt_id: format!("{campaign}-b{block}-{arm}"),
        },
        family: "calibrate-aa".to_owned(),
        product: arm.to_owned(),
        lifecycle: LifecycleKind::Warm,
        network_profile: crate::types::NetworkLatencyProfile::None,
        window_ms,
        wall_ms: window_ms,
        verified_results: 100,
        false_success_count: 0,
        same_work_ok: true,
        oracle_ok: true,
        timed_out: false,
        failed_reason: None,
        usage: ProcessTreeUsage {
            cpu: Metric::Measured(CpuUsage {
                user_seconds: wall_seconds * 0.8,
                system_seconds: wall_seconds * 0.1,
            }),
            peak_memory_bytes: Metric::Measured(32 * 1024 * 1024),
            ram_gb_seconds: Metric::Measured(0.032 * wall_seconds),
            memory_samples: 1,
            memory_sample: MemorySample::not_applicable(),
            processes_observed: 1,
            wall_seconds,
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

/// Evaluates automated calibration artifact self-checks.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "calibration self-check keeps A/A false-positive, host invalidation, block floor, variance, and core-isolation checks cohesive"
)]
pub fn run_calibration_self_checks(
    precheck: &PlatformPreCheckRecord,
    aa: &IntraBinaryAaResult,
    variance: &VarianceDecomposition,
    derived_params: &DerivedCalibrationParams,
    derived: &CalibrationConfig,
    execution_class: ExecutionClass,
) -> CalibrationSelfCheck {
    let mut failures = Vec::new();
    if execution_class == ExecutionClass::StrictExclusive
        && let Err(error) = verify_calibration_parameters(aa, derived_params, derived)
    {
        failures.push(error.to_string());
    }

    let false_positive_rate_ok = aa.replicates_tested >= AA_CALIBRATION_REPLICATES
        && aa.false_positives == 0
        && !matches!(
            aa.observed_standing,
            StandingVerdict::Ahead | StandingVerdict::Behind
        )
        && aa.false_positive_rate_within_alpha
        && aa.zero_false_positives_target_met;
    if !false_positive_rate_ok {
        let before_len = failures.len();
        if aa.replicates_tested < AA_CALIBRATION_REPLICATES {
            failures.push(format!(
                "Standing A/A calibration evaluated {} replicate(s) (< {} minimum for 0/299 target)",
                aa.replicates_tested, AA_CALIBRATION_REPLICATES
            ));
        }
        if matches!(
            aa.observed_standing,
            StandingVerdict::Ahead | StandingVerdict::Behind
        ) {
            failures.push(format!(
                "observed A/A Standing verdict was {:?} (expected equivalent or inconclusive)",
                aa.observed_standing
            ));
        }
        if aa.false_positives > 0 {
            failures.push(format!(
                "Standing A/A calibration recorded {}/{} false positive(s) (rate {:.4}, alpha {:.4}, target 0/{})",
                aa.false_positives,
                aa.replicates_tested,
                aa.empirical_false_positive_rate,
                aa.alpha,
                aa.replicates_tested
            ));
        }
        if !aa.false_positive_rate_within_alpha {
            failures.push(format!(
                "Standing A/A false-positive rate check did not pass within alpha {:.4} (observed rate {:.4}, blocks={})",
                aa.alpha, aa.empirical_false_positive_rate, aa.blocks
            ));
        }
        if !aa.zero_false_positives_target_met {
            failures.push(format!(
                "Standing A/A calibration did not satisfy strict 0/{AA_CALIBRATION_REPLICATES} target (tested={}, fp={}, blocks={})",
                aa.replicates_tested, aa.false_positives, aa.blocks
            ));
        }
        if failures.len() == before_len {
            failures.push("Standing A/A false-positive calibration check failed".to_owned());
        }
    }

    let zero_strict_invalidated_host =
        execution_class != ExecutionClass::StrictExclusive || aa.invalidated_host_blocks == 0;
    if !zero_strict_invalidated_host {
        failures.push(format!(
            "strict-exclusive calibration recorded {} invalidated_host block(s)",
            aa.invalidated_host_blocks
        ));
    }

    let required_floor = MIN_CONFIRMATORY_CALIBRATION_BLOCKS
        .max(derived_params.confirmatory_block_floor)
        .max(derived_params.blocks)
        .max(MIN_CALIBRATED_BLOCKS);
    let derived_blocks_ge_floor = derived.blocks >= required_floor;
    if !derived_blocks_ge_floor {
        failures.push(format!(
            "derived blocks ({}) < floor ({required_floor})",
            derived.blocks
        ));
    }

    let sigma_build_valid = match &variance.sigma_build {
        Metric::Measured(v) | Metric::Partial { value: v, .. } => v.is_finite() && *v >= 0.0,
        Metric::Missing(_) => execution_class != ExecutionClass::StrictExclusive,
        Metric::Denied | Metric::Unsupported | Metric::NotApplicable => false,
    };
    let variance_components_finite = variance.sigma_exec.is_finite()
        && variance.sigma_exec >= 0.0
        && sigma_build_valid
        && variance.sigma_env.is_finite()
        && variance.sigma_env >= 0.0;
    if !variance_components_finite {
        failures.push(
            "one or more variance components are missing (for strict-exclusive), non-finite, or negative"
                .to_owned(),
        );
    }

    let disjoint_cores_planned = precheck
        .allowed_cpus
        .as_ref()
        .is_some_and(|plan| !plan.tool_cores.is_empty() && !plan.proving_ground_cores.is_empty());
    if !disjoint_cores_planned
        && precheck.host_identity.capabilities.core_isolation
            != crate::types::CoreIsolationMode::Unsupported
    {
        failures.push(
            "core isolation is supported but disjoint Proving ground vs tool cores were not planned"
                .to_owned(),
        );
    }

    CalibrationSelfCheck {
        passed: failures.is_empty()
            && false_positive_rate_ok
            && zero_strict_invalidated_host
            && derived_blocks_ge_floor
            && variance_components_finite,
        false_positive_rate_ok,
        zero_strict_invalidated_host,
        derived_blocks_ge_floor,
        variance_components_finite,
        disjoint_cores_planned,
        failures,
    }
}

struct RawAaSamples {
    pair_log_ratios: Vec<f64>,
    build_means: Vec<f64>,
    env_means: Vec<f64>,
    dev_sigma: f64,
}

fn synthesize_dry_run_aa_samples(blocks: u32, seed: u64) -> RawAaSamples {
    let mut seed_bytes = [0u8; 32];
    seed_bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let mut rng = ChaCha20Rng::from_seed(seed_bytes);

    let mut pair_log_ratios = Vec::with_capacity(blocks as usize);
    for _ in 0..blocks {
        // Box-Muller approximate Gaussian with sigma_pair ~= 0.012 (sigma_exec ~= 0.0085).
        let z = next_standard_normal(&mut rng);
        pair_log_ratios.push(z * 0.012);
    }
    let build_means = vec![-0.003, 0.002, 0.001];
    let env_means = vec![-0.0015, 0.0005, 0.001];
    let dev_sigma = 0.018;
    RawAaSamples {
        pair_log_ratios,
        build_means,
        env_means,
        dev_sigma,
    }
}

fn measure_live_aa_samples(
    req: &CalibrateAaRequest,
    distinct_binaries: &[PathBuf],
    backend: &dyn HostBackend,
    session: &ActiveHostSession,
    quiet_cores: &[u32],
) -> Result<RawAaSamples, MicroError> {
    let exe = std::env::current_exe().map_err(|source| MicroError::Io {
        context: "resolving goodfetch-bench executable for calibrate-aa".to_owned(),
        source,
    })?;
    let tool_cores = session
        .core_assignment
        .as_ref()
        .map_or_else(Vec::new, |c| c.tool_cores.clone());
    let workdir = tempfile::tempdir().map_err(|source| MicroError::Io {
        context: "creating temporary directory for calibrate-aa worker outputs".to_owned(),
        source,
    })?;
    let worker_out = workdir.path().join("aa-worker-out.json");

    let mut pair_log_ratios = Vec::with_capacity(req.blocks as usize);
    for _ in 0..req.blocks {
        let a = run_aa_probe(backend, &exe, &req.probe_brick, &worker_out, &tool_cores, 0)?;
        let b = run_aa_probe(backend, &exe, &req.probe_brick, &worker_out, &tool_cores, 0)?;
        pair_log_ratios.push((b / a.max(1e-9)).ln());
    }

    let mut env_means = Vec::with_capacity(ENVP_PADDING_SIZES_BYTES.len());
    for &pad in &ENVP_PADDING_SIZES_BYTES {
        let mut samples = Vec::with_capacity(3);
        for _ in 0..3 {
            samples.push(
                run_aa_probe(
                    backend,
                    &exe,
                    &req.probe_brick,
                    &worker_out,
                    &tool_cores,
                    pad,
                )?
                .max(1e-9)
                .ln(),
            );
        }
        let mean = samples.iter().sum::<f64>() / 3.0;
        env_means.push(mean);
    }

    // Inter-build variance component: compares genuinely distinct binaries supplied
    // via `--compare-binary`; when fewer than 2 distinct binaries are provided
    // (permitted only in non-publishable `dev-isolated` runs), `build_means` stays
    // empty so `decompose_variance` tags `sigma_build` as `Metric::Missing`.
    let mut build_means = Vec::new();
    if distinct_binaries.len() >= 2 {
        for bin in distinct_binaries {
            let mut samples = Vec::with_capacity(3);
            for _ in 0..3 {
                samples.push(
                    run_aa_probe(backend, bin, &req.probe_brick, &worker_out, &tool_cores, 0)?
                        .max(1e-9)
                        .ln(),
                );
            }
            build_means.push(samples.iter().sum::<f64>() / 3.0);
        }
    }

    // Dev-isolated 4-core noise envelope comparison.
    let mut dev_pairs = Vec::with_capacity(MIN_CALIBRATED_BLOCKS as usize);
    for _ in 0..MIN_CALIBRATED_BLOCKS {
        let a = run_aa_probe(backend, &exe, &req.probe_brick, &worker_out, quiet_cores, 0)?;
        let b = run_aa_probe(backend, &exe, &req.probe_brick, &worker_out, quiet_cores, 0)?;
        dev_pairs.push((b / a.max(1e-9)).ln());
    }
    let dev_sigma = sample_std_dev(&dev_pairs) / 2.0_f64.sqrt();

    Ok(RawAaSamples {
        pair_log_ratios,
        build_means,
        env_means,
        dev_sigma,
    })
}

fn run_aa_probe(
    backend: &dyn HostBackend,
    exe: &Path,
    probe_brick: &str,
    worker_out: &Path,
    cores: &[u32],
    envp_pad_bytes: usize,
) -> Result<f64, MicroError> {
    // Clear any output written by an earlier probe so a probe whose worker
    // fails to write `worker_out` never silently reads stale timing.
    #[expect(
        clippy::disallowed_methods,
        reason = "goodfetch-bench is a synchronous host harness managing temp worker output files (STYLE.md)"
    )]
    match std::fs::remove_file(worker_out) {
        Ok(()) => {}
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(MicroError::Io {
                context: format!(
                    "removing stale calibrate-aa worker output `{}`",
                    worker_out.display()
                ),
                source,
            });
        }
    }
    let mut env = BTreeMap::new();
    if envp_pad_bytes > 0 {
        env.insert(
            "GOODFETCH_AA_ENVP_PAD".to_owned(),
            "x".repeat(envp_pad_bytes),
        );
    }
    let mut args = vec![
        "__worker".to_owned(),
        "--brick".to_owned(),
        probe_brick.to_owned(),
        "--mode".to_owned(),
        "wall".to_owned(),
    ];
    if probe_brick == DEFAULT_AA_PROBE_BRICK {
        args.push("--scale".to_owned());
        args.push(DEFAULT_AA_PROBE_SCALE.to_string());
    }
    args.push("--out".to_owned());
    args.push(worker_out.display().to_string());
    let spec = CommandSpec {
        program: exe.to_path_buf(),
        args,
        cwd: None,
        env,
        timeout: Duration::from_secs(60),
        pinned_cores: cores.to_vec(),
        page_cache: PageCacheMode::Unchanged,
        sample_interval: Duration::from_millis(50),
    };
    let run = backend.run_workload(&spec)?;
    match run.termination {
        RunTermination::Exited { code: Some(0) } => {}
        RunTermination::Exited { code: Some(code) } => {
            return Err(MicroError::WorkerFailed {
                brick: probe_brick.to_owned(),
                detail: format!(
                    "calibrate-aa worker `{}` exited with non-zero status code {code}",
                    exe.display()
                ),
            });
        }
        RunTermination::Exited { code: None } => {
            return Err(MicroError::WorkerFailed {
                brick: probe_brick.to_owned(),
                detail: format!(
                    "calibrate-aa worker `{}` terminated by signal",
                    exe.display()
                ),
            });
        }
        RunTermination::TimedOut => {
            return Err(MicroError::WorkerFailed {
                brick: probe_brick.to_owned(),
                detail: format!("calibrate-aa worker `{}` timed out", exe.display()),
            });
        }
        RunTermination::Cancelled => {
            return Err(MicroError::WorkerFailed {
                brick: probe_brick.to_owned(),
                detail: format!("calibrate-aa worker `{}` was cancelled", exe.display()),
            });
        }
    }
    if run.surviving_children > 0 {
        return Err(MicroError::WorkerFailed {
            brick: probe_brick.to_owned(),
            detail: format!(
                "calibrate-aa worker `{}` left {} surviving child process(es)",
                exe.display(),
                run.surviving_children
            ),
        });
    }
    read_aa_probe_wall_seconds(probe_brick, worker_out)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond probe wall durations stay well within f64's 53-bit significand"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness reading temp worker output files (STYLE.md)"
)]
fn read_aa_probe_wall_seconds(probe_brick: &str, worker_out: &Path) -> Result<f64, MicroError> {
    let raw = std::fs::read_to_string(worker_out).map_err(|source| MicroError::WorkerFailed {
        brick: probe_brick.to_owned(),
        detail: format!(
            "reading calibrate-aa worker output `{}`: {source}",
            worker_out.display()
        ),
    })?;
    let payload: WorkerFileOutput =
        serde_json::from_str(&raw).map_err(|source| MicroError::WorkerFailed {
            brick: probe_brick.to_owned(),
            detail: format!(
                "parsing calibrate-aa worker output `{}`: {source}",
                worker_out.display()
            ),
        })?;
    if payload.wall_ns == 0 {
        return Err(MicroError::WorkerFailed {
            brick: probe_brick.to_owned(),
            detail: format!(
                "calibrate-aa worker output `{}` reported wall_ns = 0",
                worker_out.display()
            ),
        });
    }
    Ok((payload.wall_ns as f64) / 1_000_000_000.0)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "sample counts fit cleanly in f64"
)]
fn sample_std_dev(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
    var.max(0.0).sqrt()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "uniform [0, 1) conversion from 53-bit integer mantissa"
)]
fn next_standard_normal(rng: &mut ChaCha20Rng) -> f64 {
    let u1 = (((rng.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)).max(1e-12);
    let u2 = ((rng.next_u64() >> 11) as f64) / ((1u64 << 53) as f64);
    (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aa_replicates_use_the_requested_significance_level_at_the_literal_margin() {
        // The three subsets containing only the two nonzero shifts exceed
        // ln(1.05) when both signs are positive. A 1% TOST tail permits two
        // extreme events out of 256. At seed 4178, 72 of 299 draws preserve
        // both signs. The other draws fall inside both literal margins.
        let pairs = [0.05, 0.05, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let aa = evaluate_intra_binary_aa(&pairs, 0.05, 0.01, 4178, 0);
        assert_eq!(aa.observed_standing, StandingVerdict::Inconclusive);
        assert_eq!(aa.inconclusive_replicates, 72);
        assert_eq!(aa.equivalent_replicates, 227);
        assert_eq!(aa.false_positives, 0);
    }

    #[test]
    fn aa_cannot_pass_by_counting_non_invertible_monte_carlo_samples_as_quiet() {
        let aa = evaluate_intra_binary_aa(&[0.0; 28], 0.05, 1e-8, 4178, 0);
        assert_eq!(aa.observed_standing, StandingVerdict::Inconclusive);
        assert_eq!(aa.equivalent_replicates, 0);
        assert!(!aa.zero_false_positives_target_met);
        assert!(!aa.false_positive_rate_within_alpha);
    }

    fn quiet_plan(claims: usize) -> DerivedCalibrationParams {
        derive_calibration_params(
            0.0,
            Some(0.0),
            0.0,
            0.05,
            claims,
            RopeMarginClass::ThroughputMemoryCost,
        )
    }

    #[test]
    fn strict_plan_accepts_the_largest_supported_family() {
        let aa = evaluate_intra_binary_aa(&[0.0; 12], 0.05, 0.05, 4178, 0);
        let derived = quiet_plan(26_214);
        let mut config = load_builtin_calibration();
        config.blocks = 21;
        // At 5%, 26,214 claims need 1,048,560 of the 1,048,576 available draws.
        assert_eq!(
            verify_strict_calibration_plan(&aa, &derived, &config, 26_214),
            Ok(20)
        );
    }

    #[test]
    fn strict_plan_checks_the_monte_carlo_budget_for_the_full_family() {
        let aa = evaluate_intra_binary_aa(&[0.0; 12], 0.05, 0.05, 4178, 0);
        let derived = quiet_plan(26_215);
        let mut config = load_builtin_calibration();
        config.blocks = 21;
        assert_eq!(derived.confirmatory_block_floor, 21);
        assert_eq!(
            crate::stats::monte_carlo_resamples_for(26_215, 0.05),
            1_048_600
        );
        assert!(matches!(
            verify_strict_calibration_plan(&aa, &derived, &config, 26_215),
            Err(CalibrationPlanError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn strict_plan_accepts_the_fixed_parameters_used_by_the_statistical_test() {
        let mut cfg = load_builtin_calibration();
        cfg.blocks = 12;
        let observed = evaluate_intra_binary_aa(&[0.0; 12], 0.05, 0.05, 4178, 0);
        assert_eq!(
            verify_strict_calibration_plan(&observed, &quiet_plan(1), &cfg, 1),
            Ok(12)
        );
    }

    #[rstest::rstest]
    #[case::alpha(0.01, 0.05)]
    #[case::margin(0.05, 0.10)]
    fn strict_plan_checks_the_actual_parameters_used_by_the_statistical_test(
        #[case] alpha: f64,
        #[case] margin: f64,
    ) {
        let mut cfg = load_builtin_calibration();
        cfg.blocks = 12;
        let mut observed = evaluate_intra_binary_aa(&[0.0; 12], 0.05, 0.05, 4178, 0);
        observed.alpha = alpha;
        observed.rope_delta = margin;
        assert!(matches!(
            verify_strict_calibration_plan(&observed, &quiet_plan(1), &cfg, 1),
            Err(CalibrationPlanError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn six_percent_regression_under_elevated_variance_is_never_equivalent() {
        // Elevated simulated host noise (`sigma_exec = 0.08`, where legacy `2 * sigma_total`
        // would have widened ROPE to ~0.16 and falsely classified a 6% regression as `equivalent`).
        let derived = derive_calibration_params(
            0.08,
            Some(0.02),
            0.01,
            0.05,
            1,
            RopeMarginClass::ThroughputMemoryCost,
        );
        assert!((derived.rope_delta - ROPE_DELTA_THROUGHPUT_MEMORY_COST).abs() < 1e-12);

        // True 6% regression (`ln(0.94) ~= -0.06188`) with elevated symmetric per-block noise.
        let base_shift = 0.94_f64.ln();
        let noisy_regression: Vec<f64> = [
            0.075, -0.068, 0.052, -0.049, 0.081, -0.072, 0.044, -0.039, 0.061, -0.058, 0.035,
            -0.041, 0.064, -0.055, 0.028,
        ]
        .iter()
        .map(|&noise| base_shift + noise)
        .collect();
        let verdict_noisy = evaluate_standing_from_log_ratios(
            &noisy_regression,
            PrimaryMetric::ThroughputVerifiedPerSec,
            derived.rope_delta,
            0.05,
        );
        assert!(
            matches!(
                verdict_noisy,
                StandingVerdict::Inconclusive | StandingVerdict::Behind
            ),
            "6% regression under elevated host variance must resolve to Inconclusive or Behind, got {verdict_noisy:?}"
        );

        // With moderate noise and enough blocks, the same 6% regression resolves to Behind (never Equivalent).
        let moderate_regression: Vec<f64> = [
            0.008, -0.006, 0.005, -0.007, 0.004, -0.005, 0.006, -0.004, 0.007, -0.006, 0.005,
            -0.003, 0.004, -0.005, 0.003,
        ]
        .iter()
        .map(|&noise| base_shift + noise)
        .collect();
        let verdict_moderate = evaluate_standing_from_log_ratios(
            &moderate_regression,
            PrimaryMetric::ThroughputVerifiedPerSec,
            derived.rope_delta,
            0.05,
        );
        assert_eq!(
            verdict_moderate,
            StandingVerdict::Behind,
            "clear 6% regression must resolve to Behind under fixed ±5% D1 ROPE"
        );
    }

    #[test]
    fn evaluate_intra_binary_aa_passes_zero_of_299_on_quiet_pairs() {
        let quiet_pairs = vec![
            0.008, -0.007, 0.005, -0.006, 0.009, -0.004, 0.003, -0.008, 0.006, -0.005, 0.004,
            -0.003, 0.007, -0.006, 0.002,
        ];
        let quiet = evaluate_intra_binary_aa(
            &quiet_pairs,
            ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            0.05,
            4178,
            0,
        );
        assert_eq!(quiet.replicates_tested, AA_CALIBRATION_REPLICATES);
        assert_eq!(quiet.observed_standing, StandingVerdict::Equivalent);
        assert_eq!(quiet.false_positives, 0);
        assert!(quiet.false_positive_rate_within_alpha);
        assert!(quiet.zero_false_positives_target_met);
    }

    #[test]
    fn evaluate_intra_binary_aa_catches_systematic_bias_and_excess_noise() {
        // Systematic 10% A/A bias must fail via production Standing evaluator.
        let biased_pairs = vec![0.10; 12];
        let biased = evaluate_intra_binary_aa(
            &biased_pairs,
            ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            0.05,
            4178,
            0,
        );
        assert_eq!(biased.observed_standing, StandingVerdict::Ahead);
        assert!(!biased.false_positive_rate_within_alpha);
        assert!(!biased.zero_false_positives_target_met);

        // Extreme host noise well outside fixed ±5% ROPE must produce Standing
        // false positives across the 299 sign-flip replicates and fail the 0/299 target.
        let extreme_noise_pairs = vec![
            0.35, -0.32, 0.28, -0.30, 0.40, -0.25, 0.31, -0.36, 0.29, -0.27, 0.33, -0.34,
        ];
        let noisy = evaluate_intra_binary_aa(
            &extreme_noise_pairs,
            ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            0.05,
            4178,
            0,
        );
        assert!(
            noisy.false_positives > 0,
            "extreme noise >> ±5% ROPE must produce Standing false positives across 299 replicates"
        );
        assert!(!noisy.zero_false_positives_target_met);
    }

    #[test]
    fn decompose_variance_tags_sigma_build_missing_without_two_builds() {
        let intra = vec![0.01, -0.01, 0.015, -0.015, 0.005, -0.005];
        let envs = vec![0.0, 0.002, -0.002];

        let unmeasured = decompose_variance(&intra, &[], &envs);
        assert_eq!(unmeasured.builds_compared, 1);
        assert!(
            matches!(
                unmeasured.sigma_build,
                Metric::Missing(MissingReason::SourceUnavailable { .. })
            ),
            "single-binary variance decomposition must mark sigma_build Missing, got {:?}",
            unmeasured.sigma_build
        );

        let measured = decompose_variance(&intra, &[0.0, 0.02, -0.02], &envs);
        assert_eq!(measured.builds_compared, 3);
        assert!(
            matches!(measured.sigma_build, Metric::Measured(v) if v > 0.0),
            "multi-binary variance decomposition must measure sigma_build, got {:?}",
            measured.sigma_build
        );
    }

    #[test]
    fn evaluate_intra_binary_aa_fails_closed_below_confirmatory_block_floor() {
        // B = 5 at alpha = 0.05 (floor = 6): even extreme systematic bias clamps to
        // Inconclusive in Standing, so evaluate_intra_binary_aa must fail closed.
        let biased_b5 = vec![0.50; 5];
        let res_b5 =
            evaluate_intra_binary_aa(&biased_b5, ROPE_DELTA_THROUGHPUT_MEMORY_COST, 0.05, 4178, 0);
        assert_eq!(res_b5.observed_standing, StandingVerdict::Inconclusive);
        assert!(!res_b5.false_positive_rate_within_alpha);
        assert!(!res_b5.zero_false_positives_target_met);

        // B = 6 at alpha = 0.01 (floor = ceil(log2(200)) = 8) must also fail closed.
        let biased_b6_a01 = vec![0.50; 6];
        let res_b6 = evaluate_intra_binary_aa(
            &biased_b6_a01,
            ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            0.01,
            4178,
            0,
        );
        assert!(!res_b6.false_positive_rate_within_alpha);
        assert!(!res_b6.zero_false_positives_target_met);
    }

    #[test]
    fn run_calibrate_aa_rejects_blocks_below_confirmatory_floor_for_alpha() {
        let backend = native_backend();
        let req_b5 = CalibrateAaRequest {
            blocks: 5,
            alpha: 0.05,
            dry_run: true,
            ..CalibrateAaRequest::default()
        };
        let err_b5 = run_calibrate_aa_with_backend(&req_b5, backend.as_ref())
            .expect_err("B = 5 at alpha = 0.05 must be rejected below floor 6");
        assert!(
            err_b5.to_string().contains(">= 6"),
            "unexpected error for B=5, alpha=0.05: {err_b5}"
        );

        let req_b6_a01 = CalibrateAaRequest {
            blocks: 6,
            alpha: 0.01,
            dry_run: true,
            ..CalibrateAaRequest::default()
        };
        let err_b6 = run_calibrate_aa_with_backend(&req_b6_a01, backend.as_ref())
            .expect_err("B = 6 at alpha = 0.01 must be rejected below floor 8");
        assert!(
            err_b6.to_string().contains(">= 8"),
            "unexpected error for B=6, alpha=0.01: {err_b6}"
        );
    }

    #[test]
    fn exact_aa_replicate_evaluator_matches_compare_paired_blocks_across_metrics_and_regimes() {
        let cases: &[(&str, PrimaryMetric, &[f64], f64, f64)] = &[
            (
                "quiet_throughput_b8",
                PrimaryMetric::ThroughputVerifiedPerSec,
                &[0.008, -0.007, 0.005, -0.006, 0.009, -0.004, 0.003, -0.008],
                ROPE_DELTA_THROUGHPUT_MEMORY_COST,
                0.05,
            ),
            (
                "noisy_throughput_b8",
                PrimaryMetric::ThroughputVerifiedPerSec,
                &[0.35, -0.32, 0.28, -0.30, 0.40, -0.25, 0.31, -0.36],
                ROPE_DELTA_THROUGHPUT_MEMORY_COST,
                0.05,
            ),
            (
                "boundary_cost_b8",
                PrimaryMetric::ComputeDensityUsdPer1k,
                &[0.052, 0.049, -0.051, 0.048, -0.047, 0.053, -0.050, 0.046],
                ROPE_DELTA_THROUGHPUT_MEMORY_COST,
                0.05,
            ),
            (
                "boundary_peak_mem_b8",
                PrimaryMetric::PeakMemoryBytes,
                &[0.08, -0.05, 0.06, -0.04, 0.07, -0.06, 0.05, -0.07],
                ROPE_DELTA_THROUGHPUT_MEMORY_COST,
                0.05,
            ),
            (
                "biased_wall_b8",
                PrimaryMetric::WallMsPerVerified,
                &[0.10; 8],
                ROPE_DELTA_THROUGHPUT_MEMORY_COST,
                0.05,
            ),
            (
                "below_floor_b6_a01",
                PrimaryMetric::DedicatedUsdPer1k,
                &[0.50; 6],
                ROPE_DELTA_THROUGHPUT_MEMORY_COST,
                0.01,
            ),
        ];

        for &(label, metric, pairs, rope_delta, alpha) in cases {
            let stats_cfg = aa_stats_config(metric, rope_delta, alpha);
            let floor = confirmatory_block_floor(1, alpha);
            let mut exact_eval = ExactAaReplicateEvaluator::new(
                pairs,
                metric,
                rope_delta,
                alpha,
                floor,
                AaRateCardRates::from_stats_cfg(&stats_cfg),
            )
            .expect("finite B <= 20 case must build ExactAaReplicateEvaluator");

            let mut seed_bytes = [0u8; 32];
            seed_bytes[..8].copy_from_slice(&4178u64.to_le_bytes());
            let mut rng = ChaCha20Rng::from_seed(seed_bytes);
            let mut flipped = Vec::with_capacity(pairs.len());
            let mut realized = Vec::with_capacity(pairs.len());

            for rep in 0..40 {
                flipped.clear();
                realized.clear();
                for (idx, &d) in pairs.iter().enumerate() {
                    let flip = rng.next_u64() & 1 != 0;
                    flipped.push(if flip { -d } else { d });
                    realized.push(if flip {
                        exact_eval.neg_lr[idx]
                    } else {
                        exact_eval.pos_lr[idx]
                    });
                }
                let expected = evaluate_aa_standing_series_with_metric(
                    &format!("parity-{label}-{rep}"),
                    &flipped,
                    metric,
                    &stats_cfg,
                )
                .unwrap_or(StandingVerdict::Inconclusive);
                let actual = exact_eval.evaluate_realized(&realized).unwrap_or(expected);
                assert_eq!(
                    actual, expected,
                    "fast A/A replicate evaluator diverged on {label} rep {rep}"
                );
            }
        }
    }
}
