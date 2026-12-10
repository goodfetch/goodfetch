//! Empirical A/A variance-component calibration (`just bench calibrate-aa`,
//! Spec #4145, ticket #4178).
//!
//! Captures the complete host platform pre-check record (`cgroup v2`,
//! `AllowedCPUs`, PSI `cpu`/`memory`/`io`, `tc netem`, THP, `valgrind`,
//! `samply`, `perf_event_paranoid`, disjoint Proving ground vs tool core plan,
//! and recorded server CPU headroom) under the exclusive host lock, runs
//! intra-binary A/A (`B = 15`, verifying empirical false-positive rate
//! `<= alpha`), decomposes `(sigma_exec, sigma_build, sigma_env)` across
//! distinct rebuild binaries and `envp` padding (`0`, `1 KiB`, `8 KiB`),
//! compares `strict-exclusive` vs `dev-isolated` (4-core quiet share), derives
//! `(B, rope_delta)` with `B >= 5`, and runs automated calibration artifact
//! self-checks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};

use crate::backend::HostBackend;
use crate::calibration::{
    CALIBRATION_SCHEMA_VERSION, CalibrationConfig, MIN_CALIBRATED_BLOCKS,
    derive_calibration_params, load_builtin_calibration, save_calibration_to_path,
};
use crate::identity::HostIdentity;
use crate::schema::MicroError;
use crate::session::{
    ActiveHostSession, HostSessionParams, native_backend, open_host_session, write_pretty_json,
};
use crate::types::{
    CommandSpec, CoreAssignment, ExecutionClass, NetworkShaperMode, OptionalCapabilityState,
    PageCacheMode, TransparentHugePagesState,
};

/// Schema version stamped on every `calibrate-aa` JSON report.
pub const CALIBRATE_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.calibrate-aa.v1";

/// Default number of interleaved paired blocks for intra-binary A/A calibration.
pub const DEFAULT_AA_BLOCKS: u32 = 15;

/// Default deterministic Layer 1 brick executed by live `calibrate-aa` probes.
pub const DEFAULT_AA_PROBE_BRICK: &str = "html/dom-parse";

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

/// Intra-binary A/A empirical false-positive rate and execution noise summary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IntraBinaryAaResult {
    /// Paired block count `B` executed (default: `15`).
    pub blocks: u32,
    /// Target two-sided significance threshold `alpha`.
    pub alpha: f64,
    /// Student-t critical value computed for `df = B - 1` at two-sided `alpha`.
    pub t_critical: f64,
    /// Paired intra-block log-ratios `ln(arm_b / arm_a)`.
    pub pair_log_ratios: Vec<f64>,
    /// Number of A/A null sign-flip replicates evaluated.
    pub replicates_tested: usize,
    /// Number of false-positive rejections (`|t| > t_critical`) at level `alpha`.
    pub false_positives: usize,
    /// Empirical false-positive rate (`false_positives / replicates_tested`).
    pub empirical_false_positive_rate: f64,
    /// Whether `empirical_false_positive_rate <= alpha`.
    pub false_positive_rate_within_alpha: bool,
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
    /// Inter-build variance component `sigma_build` (log-ratio scale).
    pub sigma_build: f64,
    /// Environment-padding variance component `sigma_env` (log-ratio scale).
    pub sigma_env: f64,
    /// Combined root-sum-of-squares noise `sqrt(sigma_exec^2 + sigma_build^2 + sigma_env^2)`.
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
    /// Empirical A/A false-positive rate `<= alpha`.
    pub false_positive_rate_ok: bool,
    /// Zero `invalidated_host` blocks in retained `strict-exclusive` data.
    pub zero_strict_invalidated_host: bool,
    /// Derived paired block count `B >= 5`.
    pub derived_blocks_ge_floor: bool,
    /// All variance components `(sigma_exec, sigma_build, sigma_env)` are finite and `>= 0.0`.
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
    /// Layer 1 brick `<family>/<case>` executed by live A/A probes (default: `html/dom-parse`).
    pub probe_brick: String,
    /// Optional distinct rebuild binary paths compared to measure `sigma_build`
    /// (when fewer than 2 paths are supplied, `builds_compared = 1` and `sigma_build = 0.0`).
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
    /// Publishability (`true` only under valid `strict-exclusive` non-dry-run).
    pub publishable: bool,
    /// Complete host platform pre-check record.
    pub precheck: PlatformPreCheckRecord,
    /// Intra-binary A/A result (`B = 15`, false-positive rate `<= alpha`).
    pub intra_binary_aa: IntraBinaryAaResult,
    /// Variance decomposition `(sigma_exec, sigma_build, sigma_env)`.
    pub variance: VarianceDecomposition,
    /// `strict-exclusive` vs `dev-isolated` noise envelope comparison.
    pub class_comparison: ClassNoiseComparison,
    /// Derived `(B, rope_delta, alpha)` calibration configuration.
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
/// Returns [`MicroError`] on invalid arguments, lock contention, quiet-host
/// breach, or I/O failure.
#[expect(
    clippy::too_many_lines,
    reason = "calibrate-aa orchestrator keeps host session, pre-check, A/A evaluation, variance decomposition, config derivation, and self-checks cohesive"
)]
pub fn run_calibrate_aa_with_backend(
    req: &CalibrateAaRequest,
    backend: &dyn HostBackend,
) -> Result<CalibrateAaReport, MicroError> {
    if req.blocks < MIN_CALIBRATED_BLOCKS {
        return Err(MicroError::InvalidArgument(format!(
            "--blocks ({}) must be >= {MIN_CALIBRATED_BLOCKS}",
            req.blocks
        )));
    }
    if !req.alpha.is_finite() || req.alpha <= 0.0 || req.alpha >= 1.0 {
        return Err(MicroError::InvalidArgument(format!(
            "--alpha ({}) must be finite and in (0.0, 1.0)",
            req.alpha
        )));
    }

    let execution_class = if req.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };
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
            build_profile: "release",
            reproduction_command: &req.reproduction_command,
        },
        backend,
    )?;

    let precheck = collect_platform_precheck(backend, &session)?;
    let strict_invalidated = usize::from(!session.host_warnings.is_empty());

    let samples = if req.dry_run {
        synthesize_dry_run_aa_samples(req.blocks, req.seed)
    } else {
        measure_live_aa_samples(req, backend, &session, &quiet_cores)?
    };

    let intra_binary_aa = evaluate_intra_binary_aa(
        &samples.pair_log_ratios,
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

    let builtin = load_builtin_calibration();
    let (derived_blocks, derived_rope_delta) = derive_calibration_params(
        variance.sigma_exec,
        variance.sigma_build,
        variance.sigma_env,
        req.alpha,
    );
    let adblock_tol = ((3.0 * variance.sigma_exec * 100.0).clamp(0.5, 5.0) * 100.0).round() / 100.0;
    let derived_config = CalibrationConfig {
        schema_version: CALIBRATION_SCHEMA_VERSION,
        calibrated: !req.dry_run && execution_class == ExecutionClass::StrictExclusive,
        source: if req.dry_run {
            "calibrate-aa-dry-run".to_owned()
        } else {
            format!("calibrate-aa:{}", precheck.host_identity.soft.hardware)
        },
        blocks: derived_blocks,
        rope_delta: derived_rope_delta,
        alpha: req.alpha,
        bootstrap_resamples: builtin.bootstrap_resamples,
        adblock_callgrind_tolerance_pct: adblock_tol,
    };

    let self_check = run_calibration_self_checks(
        &precheck,
        &intra_binary_aa,
        &variance,
        &derived_config,
        execution_class,
    );

    if let Some(config_path) = req.write_config.as_deref() {
        save_calibration_to_path(config_path, &derived_config)
            .map_err(|err| MicroError::InvalidArgument(err.to_string()))?;
    }

    let report = CalibrateAaReport {
        schema_version: CALIBRATE_REPORT_SCHEMA_VERSION.to_owned(),
        dry_run: req.dry_run,
        execution_class,
        publishable: !req.dry_run
            && execution_class.publishable()
            && session.host_warnings.is_empty()
            && self_check.passed,
        precheck,
        intra_binary_aa,
        variance,
        class_comparison,
        derived_config,
        self_check,
    };

    write_pretty_json(req.json_out.as_deref(), &report, "CalibrateAaReport")?;
    Ok(report)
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
#[must_use]
pub fn decompose_variance(
    intra_pair_log_ratios: &[f64],
    build_group_means: &[f64],
    env_group_means: &[f64],
) -> VarianceDecomposition {
    // For paired log-ratios d_i = ln(b_i) - ln(a_i), Var(d) = 2 * sigma_exec^2.
    let pair_sd = sample_std_dev(intra_pair_log_ratios);
    let sigma_exec = pair_sd / 2.0_f64.sqrt();

    let build_between = sample_std_dev(build_group_means);
    let sigma_build = build_between.max(0.0);

    let env_between = sample_std_dev(env_group_means);
    let sigma_env = env_between.max(0.0);

    let sigma_total = sigma_exec
        .mul_add(
            sigma_exec,
            sigma_build.mul_add(sigma_build, sigma_env * sigma_env),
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

/// Computes the two-sided Student-t critical value `t_{1 - alpha/2, df}` for
/// arbitrary degrees of freedom `df >= 1` and significance level `alpha` in
/// `(0, 1)` via Abramowitz & Stegun 26.2.23 normal quantile + Cornish-Fisher
/// expansion.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "degrees of freedom fit cleanly in f64"
)]
pub fn student_t_critical(df: usize, alpha: f64) -> f64 {
    let clamped_alpha = alpha.clamp(1e-6, 0.999);
    let z = inverse_standard_normal(1.0 - clamped_alpha / 2.0);
    let v = df.max(1) as f64;
    let z2 = z * z;
    let z3 = z2 * z;
    let z5 = z3 * z2;
    let z7 = z5 * z2;
    let c1 = (z3 + z) / (4.0 * v);
    let c2 = (5.0 * z5 + 16.0 * z3 + 3.0 * z) / (96.0 * v * v);
    let c3 = (3.0 * z7 + 19.0 * z5 + 17.0 * z3 - 15.0 * z) / (384.0 * v * v * v);
    z + c1 + c2 + c3
}

/// Evaluates intra-binary A/A paired log-ratios and verifies pure statistical
/// empirical false-positive rate `<= alpha` via deterministic sign-flip
/// permutation replicates under the true A/A null (`mean = 0`, zero ROPE masking).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "replicate counts and block counts fit exactly in f64"
)]
pub fn evaluate_intra_binary_aa(
    pair_log_ratios: &[f64],
    alpha: f64,
    seed: u64,
    invalidated_host_blocks: usize,
) -> IntraBinaryAaResult {
    let pair_sd = sample_std_dev(pair_log_ratios);
    let sigma_exec = pair_sd / 2.0_f64.sqrt();
    let replicates = 2_000usize;
    let mut seed_bytes = [0u8; 32];
    seed_bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let mut rng = ChaCha20Rng::from_seed(seed_bytes);

    let count = pair_log_ratios.len().max(1);
    let df = count.saturating_sub(1).max(1);
    let n = count as f64;
    let t_critical = student_t_critical(df, alpha);
    let mut false_positives = 0usize;

    for _ in 0..replicates {
        let flipped: Vec<f64> = pair_log_ratios
            .iter()
            .map(|&d| if rng.next_u64() & 1 == 0 { d } else { -d })
            .collect();
        let mean = flipped.iter().sum::<f64>() / n;
        let sd = sample_std_dev(&flipped);
        let se = sd / n.sqrt();
        if se > 1e-12 && (mean / se).abs() > t_critical {
            false_positives += 1;
        }
    }

    let empirical_false_positive_rate = false_positives as f64 / replicates as f64;
    IntraBinaryAaResult {
        blocks: u32::try_from(pair_log_ratios.len()).unwrap_or(u32::MAX),
        alpha,
        t_critical,
        pair_log_ratios: pair_log_ratios.to_vec(),
        replicates_tested: replicates,
        false_positives,
        empirical_false_positive_rate,
        false_positive_rate_within_alpha: empirical_false_positive_rate <= alpha,
        sigma_exec,
        invalidated_host_blocks,
    }
}

/// Evaluates automated calibration artifact self-checks.
#[must_use]
pub fn run_calibration_self_checks(
    precheck: &PlatformPreCheckRecord,
    aa: &IntraBinaryAaResult,
    variance: &VarianceDecomposition,
    derived: &CalibrationConfig,
    execution_class: ExecutionClass,
) -> CalibrationSelfCheck {
    let mut failures = Vec::new();

    let false_positive_rate_ok = aa.false_positive_rate_within_alpha;
    if !false_positive_rate_ok {
        failures.push(format!(
            "empirical A/A false-positive rate ({:.4}) exceeded alpha ({:.4})",
            aa.empirical_false_positive_rate, aa.alpha
        ));
    }

    let zero_strict_invalidated_host =
        execution_class != ExecutionClass::StrictExclusive || aa.invalidated_host_blocks == 0;
    if !zero_strict_invalidated_host {
        failures.push(format!(
            "strict-exclusive calibration recorded {} invalidated_host block(s)",
            aa.invalidated_host_blocks
        ));
    }

    let derived_blocks_ge_floor = derived.blocks >= MIN_CALIBRATED_BLOCKS;
    if !derived_blocks_ge_floor {
        failures.push(format!(
            "derived blocks ({}) < floor ({MIN_CALIBRATED_BLOCKS})",
            derived.blocks
        ));
    }

    let variance_components_finite = variance.sigma_exec.is_finite()
        && variance.sigma_exec >= 0.0
        && variance.sigma_build.is_finite()
        && variance.sigma_build >= 0.0
        && variance.sigma_env.is_finite()
        && variance.sigma_env >= 0.0;
    if !variance_components_finite {
        failures.push("one or more variance components are non-finite or negative".to_owned());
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
        passed: failures.is_empty(),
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

    // Inter-build variance component: only compares genuinely distinct binaries supplied
    // via `--compare-binary`; when fewer than 2 distinct binaries are provided, reports
    // `builds_compared = 1` and `sigma_build = 0.0` rather than re-running the same binary.
    let mut build_means = Vec::new();
    if req.compare_binaries.len() >= 2 {
        for bin in &req.compare_binaries {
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
    let mut env = BTreeMap::new();
    if envp_pad_bytes > 0 {
        env.insert(
            "GOODFETCH_AA_ENVP_PAD".to_owned(),
            "x".repeat(envp_pad_bytes),
        );
    }
    let spec = CommandSpec {
        program: exe.to_path_buf(),
        args: vec![
            "__worker".to_owned(),
            "--brick".to_owned(),
            probe_brick.to_owned(),
            "--mode".to_owned(),
            "wall".to_owned(),
            "--out".to_owned(),
            worker_out.display().to_string(),
        ],
        cwd: None,
        env,
        timeout: Duration::from_secs(60),
        pinned_cores: cores.to_vec(),
        page_cache: PageCacheMode::Unchanged,
        sample_interval: Duration::from_millis(50),
    };
    let run = backend.run_workload(&spec)?;
    Ok(run.usage.wall_seconds.max(1e-6))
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

#[expect(
    clippy::cast_precision_loss,
    reason = "uniform [0, 1) conversion from 53-bit integer mantissa"
)]
fn next_standard_normal(rng: &mut ChaCha20Rng) -> f64 {
    let u1 = (((rng.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)).max(1e-12);
    let u2 = ((rng.next_u64() >> 11) as f64) / ((1u64 << 53) as f64);
    (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
}
