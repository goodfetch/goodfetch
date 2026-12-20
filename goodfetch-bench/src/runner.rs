//! Dual-mode (`counted` / `wall` / `both`) Layer 1 microbenchmark runner
//! orchestrating `HostBackend`, `HostLockManager`, `gate::evaluate_block_start`,
//! Valgrind Callgrind/DHAT, and optional `--profile` Flame Graphs (spec #4142).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness spawning worker processes and reading temp files (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::backend::{HostBackend, IdentityContext};
use crate::bricks::{BrickSpec, resolve_target};
use crate::gate::{
    GateDecision, GateRequest, QuietThresholds, evaluate_block_start, evaluate_probe,
    plan_disjoint_cores,
};
use crate::identity::{BuildMetadata, HostIdentity};
use crate::lock::HostLockManager;
use crate::profiler::{VpmuSession, capture_profile};
use crate::schema::{
    BenchmarkLayer, BrickTrialRecord, CountedMetrics, MeasurementMode, MicroError,
    TRIAL_SCHEMA_VERSION, TrialArtifact, TrialMode, WorkerFileOutput, WorkerOutput,
};
use crate::telemetry::build_wall_metrics;
use crate::types::{
    CommandSpec, CoreAssignment, ExecutionClass, HostError, HostFailureStatus, NetworkShaperMode,
    PageCacheMode, RunTermination, WorkloadKind,
};
use crate::valgrind::{
    DHAT_WORKER_BIN_NAME, ValgrindConfig, ValgrindPolicy, resolve_dhat_worker_sibling,
    run_callgrind_and_dhat, run_callgrind_and_dhat_with_dhat_worker,
};
pub use crate::worker_freshness::{
    COUNTED_WORKER_PROFILE, CountedWorkerFreshnessInputs, CountedWorkerFreshnessStamp,
    WORKER_FRESHNESS_SCHEMA_VERSION, WorkerFreshnessStatus, WorkerRebuildPolicy, WorkerStaleReason,
    capture_counted_worker_freshness_inputs, ensure_fresh_counted_worker_with,
    sha256_file_prefixed, verify_counted_worker_freshness, worker_freshness_stamp_path,
    write_counted_worker_freshness_stamp,
};

/// Complete invocation request for `goodfetch-bench micro`.
#[derive(Clone, Debug)]
pub struct MicroRunRequest {
    /// Target selector (`<family>` or `<family>/<case>`).
    pub target: String,
    /// Measurement mode (`counted`, `wall`, or `both`).
    pub mode: MeasurementMode,
    /// Opt-in `dev-isolated` execution class (`publishable = false`).
    pub allow_dev_slot: bool,
    /// Allow a `dev-isolated` wall run to continue with `invalidated_host` when
    /// quiet-host gates fail (never allowed to mark `publishable = true`).
    pub allow_invalidated_artifact: bool,
    /// Requested OS page-cache conditioning mode.
    pub page_cache: PageCacheMode,
    /// Policy governing Valgrind Callgrind/DHAT execution on counted runs.
    pub valgrind_policy: ValgrindPolicy,
    /// Capture an on-demand Flame Graph (`samply` or platform profiler) in `wall` mode.
    pub profile: bool,
    /// Optional path to write the structured JSON [`TrialArtifact`].
    pub json_out: Option<PathBuf>,
    /// Optional scale parameter override (for example `10000000` for Frontier 10M).
    pub scale_override: Option<u64>,
    /// Explicit reserved quiet-share core indices for `dev-isolated` wall runs.
    pub quiet_cores: Vec<u32>,
    /// Optional override for the exclusive host lock file path (defaults to OS temp dir).
    pub lock_path: Option<PathBuf>,
    /// Optional override for the worker executable used in `counted` mode (defaults to isolated `bench` profile build).
    pub counted_worker_bin: Option<PathBuf>,
    /// Optional override for the dedicated `System`-allocated DHAT worker executable
    /// (defaults to the sibling `goodfetch-bench-dhat-worker` binary, #4717).
    pub dhat_worker_bin: Option<PathBuf>,
    /// Policy governing automatic rebuilding of the isolated `[profile.bench]`
    /// counted worker binary when missing, corrupt, or stale (`--no-worker-rebuild`).
    pub worker_rebuild_policy: WorkerRebuildPolicy,
    /// Optional override for the worker executable used in `wall` mode (defaults to `current_exe`).
    pub wall_worker_bin: Option<PathBuf>,
    /// Optional override for the `valgrind` executable path.
    pub valgrind_bin: Option<PathBuf>,
    /// Optional Linux container image for transparent off-Linux Valgrind routing.
    pub valgrind_container_image: Option<String>,
    /// Explicit build profile label (for example `bench` or `release`).
    pub build_profile: Option<String>,
    /// Exact reproduction command line stamped into `HostIdentity`.
    pub reproduction_command: String,
}

/// Runs `request` against the active OS's native [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on unknown targets, unsupported OS capabilities,
/// lock contention, quiet-host breaches, or worker failures.
pub fn run_micro(request: &MicroRunRequest) -> Result<TrialArtifact, MicroError> {
    #[cfg(target_os = "linux")]
    let backend = crate::platform::linux::LinuxHostBackend::new();
    #[cfg(target_os = "macos")]
    let backend = crate::platform::macos::MacOsHostBackend::new();
    #[cfg(target_os = "windows")]
    let backend = crate::platform::windows::WindowsHostBackend::new();

    run_micro_with_backend(request, &backend)
}

/// Runs `request` against an injected [`HostBackend`] (also used by unit tests).
///
/// # Errors
///
/// Returns [`MicroError`] on target, host-gate, Valgrind, or worker failure.
pub fn run_micro_with_backend(
    request: &MicroRunRequest,
    backend: &dyn HostBackend,
) -> Result<TrialArtifact, MicroError> {
    run_micro_with_backend_locked(request, backend, false)
}

pub(crate) fn run_micro_with_backend_locked(
    request: &MicroRunRequest,
    backend: &dyn HostBackend,
    lock_already_held: bool,
) -> Result<TrialArtifact, MicroError> {
    let bricks = resolve_target(&request.target)?;
    let execution_class = if request.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };

    let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let caps = backend.capabilities();

    let needs_wall = matches!(request.mode, MeasurementMode::Wall | MeasurementMode::Both);
    let needs_counted = matches!(
        request.mode,
        MeasurementMode::Counted | MeasurementMode::Both
    );

    // Per `docs/testing/benchmarking-host-contract.md`, the exclusive host lock is
    // required for timed wall runs in BOTH `strict-exclusive` and `dev-isolated`,
    // and skipped on deterministic counted-only runs.
    let _host_lock = if needs_wall && !lock_already_held {
        let lock_path = request
            .lock_path
            .clone()
            .unwrap_or_else(HostLockManager::default_lock_path);
        Some(HostLockManager::acquire(
            &lock_path,
            &format!("micro:{}", request.target),
        )?)
    } else {
        None
    };

    let (core_assignment, mut host_warnings, mut invalidated) = evaluate_gate_for_run(
        backend,
        &caps,
        request,
        execution_class,
        logical_cpus,
        &request.quiet_cores,
        needs_wall,
    )?;

    let build_profile = default_build_profile(request);
    let mut host_identity = build_run_identity(
        backend,
        &build_profile,
        execution_class,
        core_assignment.clone(),
        request.page_cache,
        &request.reproduction_command,
    )?;

    if needs_wall {
        backend.refresh_mid_block_baseline();
    }
    #[cfg(target_os = "linux")]
    let before_proc_stat = needs_wall
        .then(|| std::fs::read_to_string("/proc/stat").ok())
        .flatten();

    let trials = execute_brick_trials(
        &bricks,
        backend,
        request,
        &build_profile,
        core_assignment.as_ref(),
        needs_counted,
        needs_wall,
    )?;

    if needs_wall {
        #[cfg(target_os = "linux")]
        let after_proc_stat = std::fs::read_to_string("/proc/stat").ok();
        let mut post_reasons = evaluate_post_trial_contention(
            backend,
            request,
            execution_class,
            logical_cpus,
            &request.quiet_cores,
        )?;
        #[cfg(target_os = "linux")]
        if let Some(steal_reason) = detect_linux_trial_cpu_steal(
            before_proc_stat.as_deref(),
            after_proc_stat.as_deref(),
            &request.quiet_cores,
        ) {
            post_reasons.push(steal_reason);
        }
        if !post_reasons.is_empty() {
            let allow_invalidated = execution_class == ExecutionClass::DevIsolated
                && request.allow_invalidated_artifact;
            if !allow_invalidated {
                return Err(MicroError::Host(HostError::InvalidatedHost {
                    reasons: post_reasons,
                }));
            }
            invalidated = true;
            for reason in post_reasons {
                if !host_warnings.contains(&reason) {
                    host_warnings.push(reason);
                }
            }
        }
    }

    if invalidated {
        host_identity = host_identity.invalidated(HostFailureStatus::InvalidatedHost);
    }

    let workload = describe_bricks(&bricks, request.scale_override);
    let artifact = TrialArtifact {
        schema_version: TRIAL_SCHEMA_VERSION.to_owned(),
        layer: BenchmarkLayer::Layer1Micro,
        mode: request.mode,
        target: request.target.clone(),
        publishable: host_identity.is_publishable(),
        host_identity,
        execution_class,
        host_warnings,
        workload,
        trials,
    };
    artifact.validate()?;
    if let Some(path) = request.json_out.as_ref() {
        write_artifact_json(path, &artifact)?;
    }

    Ok(artifact)
}

fn default_build_profile(request: &MicroRunRequest) -> String {
    request.build_profile.clone().unwrap_or_else(|| {
        if cfg!(debug_assertions) {
            "dev".to_owned()
        } else if request.mode == MeasurementMode::Counted {
            "bench".to_owned()
        } else {
            "release".to_owned()
        }
    })
}

fn execute_brick_trials(
    bricks: &[&BrickSpec],
    backend: &dyn HostBackend,
    request: &MicroRunRequest,
    build_profile: &str,
    core_assignment: Option<&CoreAssignment>,
    needs_counted: bool,
    needs_wall: bool,
) -> Result<Vec<BrickTrialRecord>, MicroError> {
    let current_exe = std::env::current_exe().map_err(|source| MicroError::Io {
        context: "resolving current goodfetch-bench executable path".to_owned(),
        source,
    })?;
    let (counted_bin, counted_profile) = if needs_counted {
        resolve_counted_worker(&current_exe, request)?
    } else {
        (current_exe.clone(), build_profile.to_owned())
    };
    let dhat_bin = request
        .dhat_worker_bin
        .clone()
        .or_else(|| resolve_dhat_worker_sibling(&counted_bin));
    let wall_bin = request.wall_worker_bin.clone().unwrap_or(current_exe);
    let pinned_cores = core_assignment
        .map(|a| a.tool_cores.clone())
        .unwrap_or_default();

    let mut trials = Vec::new();
    for spec in bricks {
        if needs_counted {
            trials.push(run_counted_brick(
                spec,
                &counted_bin,
                dhat_bin.as_deref(),
                request,
                &counted_profile,
            )?);
        }
        if needs_wall {
            trials.push(run_wall_brick(
                spec,
                &wall_bin,
                backend,
                request,
                &pinned_cores,
            )?);
        }
    }
    Ok(trials)
}

fn describe_bricks(
    bricks: &[&BrickSpec],
    scale_override: Option<u64>,
) -> crate::schema::WorkloadDescriptor {
    if bricks.len() == 1 {
        bricks[0].workload_descriptor(scale_override)
    } else {
        let mut params = BTreeMap::new();
        params.insert("cases".to_owned(), bricks.len().to_string());
        crate::workloads::dev_descriptor(
            bricks[0].family,
            "all",
            scale_override.unwrap_or(bricks[0].default_scale),
            params,
        )
    }
}

fn write_artifact_json(path: &Path, artifact: &TrialArtifact) -> Result<(), MicroError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| MicroError::Io {
            context: format!("creating JSON output directory `{}`", parent.display()),
            source,
        })?;
    }
    let encoded = serde_json::to_string_pretty(artifact).map_err(|source| MicroError::Json {
        context: "serializing TrialArtifact JSON".to_owned(),
        source,
    })?;
    std::fs::write(path, encoded).map_err(|source| MicroError::Io {
        context: format!("writing TrialArtifact JSON to `{}`", path.display()),
        source,
    })
}

fn evaluate_gate_for_run(
    backend: &dyn HostBackend,
    caps: &crate::types::HostCapabilities,
    request: &MicroRunRequest,
    execution_class: ExecutionClass,
    logical_cpus: usize,
    reserved_quiet_cores: &[u32],
    needs_wall: bool,
) -> Result<(Option<CoreAssignment>, Vec<String>, bool), MicroError> {
    if !needs_wall {
        crate::gate::validate_capabilities(caps, request.page_cache, NetworkShaperMode::None)?;
        let cores = plan_disjoint_cores(
            logical_cpus,
            caps.core_isolation,
            execution_class,
            reserved_quiet_cores,
        );
        return Ok((cores, Vec::new(), false));
    }

    let gate_req = GateRequest {
        execution_class,
        workload_kind: WorkloadKind::TimedWall,
        page_cache: request.page_cache,
        network_shaper: NetworkShaperMode::None,
        logical_cpus,
        reserved_quiet_cores: reserved_quiet_cores.to_vec(),
        allow_invalidated_artifact: execution_class == ExecutionClass::DevIsolated
            && request.allow_invalidated_artifact,
    };

    let mut thresholds = QuietThresholds::default();
    if execution_class == ExecutionClass::DevIsolated {
        // Rapid dev-slot iteration never stalls 60 s waiting for other slots.
        thresholds.max_wait_seconds = 0;
    }

    let started = Instant::now();
    let decision = evaluate_block_start(
        caps,
        &gate_req,
        &thresholds,
        || {
            if execution_class == ExecutionClass::DevIsolated {
                backend.probe_reserved_cores(reserved_quiet_cores)
            } else {
                backend.probe()
            }
        },
        |secs| std::thread::sleep(Duration::from_secs(secs)),
        || started.elapsed().as_secs(),
    )?;

    match decision {
        GateDecision::Proceed {
            core_assignment, ..
        } => Ok((core_assignment, Vec::new(), false)),
        GateDecision::Invalidated { reasons, .. } => {
            let cores = plan_disjoint_cores(
                logical_cpus,
                caps.core_isolation,
                execution_class,
                reserved_quiet_cores,
            );
            Ok((cores, reasons, true))
        }
    }
}

fn evaluate_post_trial_contention(
    backend: &dyn HostBackend,
    request: &MicroRunRequest,
    execution_class: ExecutionClass,
    logical_cpus: usize,
    reserved_quiet_cores: &[u32],
) -> Result<Vec<String>, MicroError> {
    let gate_req = GateRequest {
        execution_class,
        workload_kind: WorkloadKind::TimedWall,
        page_cache: request.page_cache,
        network_shaper: NetworkShaperMode::None,
        logical_cpus,
        reserved_quiet_cores: reserved_quiet_cores.to_vec(),
        allow_invalidated_artifact: execution_class == ExecutionClass::DevIsolated
            && request.allow_invalidated_artifact,
    };
    let thresholds = QuietThresholds::default();
    let post_probe = if execution_class == ExecutionClass::DevIsolated {
        backend.probe_mid_block(reserved_quiet_cores)?
    } else {
        backend.probe_mid_block(&[])?
    };
    Ok(evaluate_probe(&post_probe, &gate_req, &thresholds))
}

#[cfg(target_os = "linux")]
const MAX_TRIAL_CPU_STEAL_PERCENT: f64 = 2.0;

#[cfg(target_os = "linux")]
fn detect_linux_trial_cpu_steal(
    before_raw: Option<&str>,
    after_raw: Option<&str>,
    reserved_cores: &[u32],
) -> Option<String> {
    let (before_raw, after_raw) = (before_raw?, after_raw?);
    let steal_pct = if reserved_cores.is_empty() {
        let before = crate::platform::linux::parse_proc_stat_cpu(before_raw)?;
        let after = crate::platform::linux::parse_proc_stat_cpu(after_raw)?;
        crate::platform::linux::compute_cpu_steal_percent(before, after)?
    } else {
        let before = crate::platform::linux::parse_proc_stat_per_cpu(before_raw);
        let after = crate::platform::linux::parse_proc_stat_per_cpu(after_raw);
        crate::platform::linux::compute_reserved_cores_steal_percent(
            &before,
            &after,
            reserved_cores,
        )?
    };
    (steal_pct > MAX_TRIAL_CPU_STEAL_PERCENT).then(|| {
        format!(
            "hypervisor CPU steal {steal_pct:.1}% > {MAX_TRIAL_CPU_STEAL_PERCENT:.1}% during trial"
        )
    })
}

fn build_run_identity(
    backend: &dyn HostBackend,
    build_profile: &str,
    execution_class: ExecutionClass,
    core_assignment: Option<CoreAssignment>,
    page_cache_mode: PageCacheMode,
    reproduction_command: &str,
) -> Result<HostIdentity, MicroError> {
    let build_metadata = BuildMetadata::current_with_profile_override(Some(build_profile));
    let mut pinned_versions = BTreeMap::new();
    pinned_versions.insert(
        "goodfetch-bench".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let ctx = IdentityContext {
        allocator: build_metadata.allocator,
        build_profile: build_metadata.build_profile,
        pgo: build_metadata.pgo,
        symbol_ordering: build_metadata.symbol_ordering,
        pinned_versions,
        execution_class,
        core_assignment,
        page_cache_mode,
        network_shaper_mode: NetworkShaperMode::None,
        reproduction_command: reproduction_command.to_owned(),
    };
    Ok(backend.build_identity(&ctx)?)
}

fn worker_cli_args_without_out(
    brick_id: &str,
    mode: TrialMode,
    scale_override: Option<u64>,
) -> Vec<String> {
    let mode_label = match mode {
        TrialMode::Counted => "counted",
        TrialMode::Wall => "wall",
    };
    let mut args = vec![
        "__worker".to_owned(),
        "--brick".to_owned(),
        brick_id.to_owned(),
        "--mode".to_owned(),
        mode_label.to_owned(),
    ];
    if let Some(scale) = scale_override {
        args.push("--scale".to_owned());
        args.push(scale.to_string());
    }
    args
}

fn worker_cli_args(
    brick_id: &str,
    mode: TrialMode,
    out_file: &Path,
    scale_override: Option<u64>,
) -> Vec<String> {
    let mut args = worker_cli_args_without_out(brick_id, mode, scale_override);
    args.push("--out".to_owned());
    args.push(out_file.display().to_string());
    args
}

fn run_counted_brick(
    spec: &BrickSpec,
    worker_bin: &Path,
    dhat_worker_bin: Option<&Path>,
    request: &MicroRunRequest,
    build_profile: &str,
) -> Result<BrickTrialRecord, MicroError> {
    let brick_id = spec.id();
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp dir for counted worker `{brick_id}`"),
        source,
    })?;
    let out_file = tmp.path().join("worker-counted.json");
    let args = worker_cli_args(
        &brick_id,
        TrialMode::Counted,
        &out_file,
        request.scale_override,
    );

    let output = Command::new(worker_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| MicroError::Io {
            context: format!("spawning counted worker `{brick_id}`"),
            source,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MicroError::WorkerFailed {
            brick: brick_id,
            detail: format!("exited with {}: {}", output.status, stderr.trim()),
        });
    }
    let worker = read_worker_output(&brick_id, &out_file)?;

    let valgrind_worker_args =
        worker_cli_args_without_out(&brick_id, TrialMode::Counted, request.scale_override);
    let valgrind_config = ValgrindConfig {
        policy: request.valgrind_policy,
        valgrind_bin: request.valgrind_bin.clone(),
        container_image: request.valgrind_container_image.clone(),
        build_profile: build_profile.to_owned(),
        adblock_seeded: spec.adblock_seeded,
        trace_children: false,
    };
    let valgrind_outcome = match dhat_worker_bin {
        Some(dhat_bin) => run_callgrind_and_dhat_with_dhat_worker(
            &brick_id,
            worker_bin,
            dhat_bin,
            &valgrind_worker_args,
            worker.units_completed,
            &valgrind_config,
        )?,
        None => run_callgrind_and_dhat(
            &brick_id,
            worker_bin,
            &valgrind_worker_args,
            worker.units_completed,
            &valgrind_config,
        )?,
    };

    Ok(BrickTrialRecord {
        family: worker.family,
        case: worker.case,
        mode: TrialMode::Counted,
        units_completed: worker.units_completed,
        unit_label: worker.unit_label,
        counted: Some(CountedMetrics {
            quiet_wait_seconds: 0,
            counted_work: worker.counted_work,
            counting_vfs: worker.counting_vfs,
            callgrind: valgrind_outcome.callgrind,
            dhat: valgrind_outcome.dhat,
            valgrind_status: valgrind_outcome.status,
        }),
        wall: None,
        workspace_target: spec.workspace_target.map(ToOwned::to_owned),
        extra: worker.extra,
    })
}

fn persistent_profile_dir(json_out: Option<&Path>) -> Result<PathBuf, MicroError> {
    if let Some(parent) = json_out
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return Ok(parent.to_path_buf());
    }
    let cwd = std::env::current_dir().map_err(|source| MicroError::Io {
        context: "resolving current working directory for persistent --profile output".to_owned(),
        source,
    })?;
    Ok(cwd.join("target").join("bench-profiles"))
}

fn run_wall_brick(
    spec: &BrickSpec,
    worker_bin: &Path,
    backend: &dyn HostBackend,
    request: &MicroRunRequest,
    pinned_cores: &[u32],
) -> Result<BrickTrialRecord, MicroError> {
    let brick_id = spec.id();
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp dir for wall worker `{brick_id}`"),
        source,
    })?;
    let out_file = tmp.path().join("worker-wall.json");
    let args = worker_cli_args(
        &brick_id,
        TrialMode::Wall,
        &out_file,
        request.scale_override,
    );

    let cmd = CommandSpec {
        program: worker_bin.to_path_buf(),
        args: args.clone(),
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(120),
        page_cache: request.page_cache,
        pinned_cores: pinned_cores.to_vec(),
        sample_interval: Duration::from_millis(25),
    };
    let vpmu_session = VpmuSession::start();
    let run = backend.run_workload(&cmd)?;
    let vpmu_metrics = vpmu_session.finish();
    match run.termination {
        RunTermination::Exited { code: Some(0) } => {}
        other => {
            return Err(MicroError::WorkerFailed {
                brick: brick_id,
                detail: format!("wall worker did not exit cleanly: {other:?}"),
            });
        }
    }

    let worker = read_worker_output(&brick_id, &out_file)?;
    let mut wall_metrics = build_wall_metrics(run.usage, worker.tokio_runtime);
    wall_metrics.vpmu = Some(vpmu_metrics);

    if request.profile {
        let profile_dir = persistent_profile_dir(request.json_out.as_deref())?;
        let profile_out = tmp.path().join("worker-profile.json");
        let profile_args = worker_cli_args(
            &brick_id,
            TrialMode::Wall,
            &profile_out,
            request.scale_override,
        );
        wall_metrics.profile_artifact = Some(capture_profile(
            &brick_id,
            worker_bin,
            &profile_args,
            &profile_dir,
        ));
    }

    Ok(BrickTrialRecord {
        family: worker.family,
        case: worker.case,
        mode: TrialMode::Wall,
        units_completed: worker.units_completed,
        unit_label: worker.unit_label,
        counted: None,
        wall: Some(wall_metrics),
        workspace_target: spec.workspace_target.map(ToOwned::to_owned),
        extra: worker.extra,
    })
}

/// Resolves the isolated `[profile.bench]` worker binary for counted/Valgrind
/// runs. Cargo writes `--profile bench` outputs into `<target-dir>/release/`,
/// so we build into an isolated `<target-dir>/bench-worker` directory and read
/// `<target-dir>/bench-worker/release/<exe>` to avoid overwriting the running
/// `target/release/goodfetch-bench` executable (Windows locking & `--mode both`).
///
/// Reusing an existing binary requires a matching `<bench_exe>.freshness.json`
/// sidecar stamp verified against the current Git `HEAD`, worktree digest,
/// invoking binary SHA-256, and on-disk worker SHA-256 (`#4450`).
fn resolve_counted_worker(
    current_exe: &Path,
    request: &MicroRunRequest,
) -> Result<(PathBuf, String), MicroError> {
    if let Some(explicit) = request.counted_worker_bin.as_ref() {
        let profile = request
            .build_profile
            .clone()
            .unwrap_or_else(|| COUNTED_WORKER_PROFILE.to_owned());
        return Ok((explicit.clone(), profile));
    }
    if cfg!(debug_assertions) {
        let profile = request
            .build_profile
            .clone()
            .unwrap_or_else(|| "dev".to_owned());
        return Ok((current_exe.to_path_buf(), profile));
    }

    let workspace_root = resolve_workspace_root(current_exe);
    resolve_isolated_counted_worker_with(
        current_exe,
        request,
        &workspace_root,
        |bench_target_dir, bench_exe| {
            build_counted_worker(
                &workspace_root,
                bench_target_dir,
                bench_exe,
                &request.target,
            )
        },
    )
}

fn resolve_isolated_counted_worker_with<F>(
    current_exe: &Path,
    request: &MicroRunRequest,
    workspace_root: &Path,
    mut rebuild: F,
) -> Result<(PathBuf, String), MicroError>
where
    F: FnMut(&Path, &Path) -> Result<(), MicroError>,
{
    let profile_dir = current_exe
        .parent()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: request.target.clone(),
            detail: format!(
                "cannot resolve target dir from executable `{}`",
                current_exe.display()
            ),
        })?;
    let target_dir = profile_dir
        .parent()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: request.target.clone(),
            detail: format!(
                "cannot resolve parent target dir from `{}`",
                profile_dir.display()
            ),
        })?;
    let exe_name = current_exe
        .file_name()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: request.target.clone(),
            detail: format!(
                "cannot resolve executable name from `{}`",
                current_exe.display()
            ),
        })?;

    let bench_target_dir = target_dir.join("bench-worker");
    let bench_exe = bench_target_dir.join("release").join(exe_name);
    let dhat_exe = bench_target_dir.join("release").join(format!(
        "{DHAT_WORKER_BIN_NAME}{}",
        std::env::consts::EXE_SUFFIX
    ));
    let expected = capture_counted_worker_freshness_inputs(
        workspace_root,
        current_exe,
        COUNTED_WORKER_PROFILE,
    )?;
    if bench_exe.is_file() && !dhat_exe.is_file() {
        match request.worker_rebuild_policy {
            WorkerRebuildPolicy::FailClosed => {
                return Err(MicroError::WorkerFailed {
                    brick: request.target.clone(),
                    detail: format!(
                        "dedicated DHAT worker `{}` is missing alongside `{}` and `--no-worker-rebuild` disabled auto-rebuild",
                        dhat_exe.display(),
                        bench_exe.display()
                    ),
                });
            }
            WorkerRebuildPolicy::AutoRebuild => {
                let _ = std::fs::remove_file(worker_freshness_stamp_path(&bench_exe));
            }
        }
    }
    ensure_fresh_counted_worker_with(
        &bench_exe,
        &expected,
        request.worker_rebuild_policy,
        &request.target,
        || rebuild(&bench_target_dir, &bench_exe),
    )?;
    if !dhat_exe.is_file() {
        return Err(MicroError::WorkerFailed {
            brick: request.target.clone(),
            detail: format!(
                "dedicated DHAT worker `{}` is missing alongside `{}` after rebuild",
                dhat_exe.display(),
                bench_exe.display()
            ),
        });
    }

    Ok((bench_exe, COUNTED_WORKER_PROFILE.to_owned()))
}

fn resolve_workspace_root(start: &Path) -> PathBuf {
    for ancestor in start.ancestors() {
        if ancestor.join("Cargo.toml").is_file()
            && ancestor
                .join("goodfetch-bench")
                .join("Cargo.toml")
                .is_file()
        {
            return ancestor.to_path_buf();
        }
    }
    if let Some(parent) = Path::new(env!("CARGO_MANIFEST_DIR")).parent()
        && parent.join("Cargo.toml").is_file()
        && parent.join("goodfetch-bench").join("Cargo.toml").is_file()
    {
        return parent.to_path_buf();
    }
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors() {
            if ancestor.join("Cargo.toml").is_file()
                && ancestor
                    .join("goodfetch-bench")
                    .join("Cargo.toml")
                    .is_file()
            {
                return ancestor.to_path_buf();
            }
        }
        return cwd;
    }
    PathBuf::from(".")
}

fn build_counted_worker(
    workspace_root: &Path,
    bench_target_dir: &Path,
    bench_exe: &Path,
    target_brick: &str,
) -> Result<(), MicroError> {
    let manifest_path = workspace_root.join("Cargo.toml");
    let output = Command::new("cargo")
        .args([
            "build",
            "--profile",
            COUNTED_WORKER_PROFILE,
            "--manifest-path",
        ])
        .arg(&manifest_path)
        .args([
            "-p",
            "goodfetch-bench",
            "--bin",
            "goodfetch-bench",
            "--bin",
            DHAT_WORKER_BIN_NAME,
            "--target-dir",
        ])
        .arg(bench_target_dir)
        .current_dir(workspace_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| MicroError::Io {
            context: "building isolated [profile.bench] worker binary".to_owned(),
            source,
        })?;

    let dhat_exe = bench_target_dir.join("release").join(format!(
        "{DHAT_WORKER_BIN_NAME}{}",
        std::env::consts::EXE_SUFFIX
    ));
    if !output.status.success() || !bench_exe.is_file() || !dhat_exe.is_file() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.lines().take(8).collect::<Vec<_>>().join(" | ");
        return Err(MicroError::WorkerFailed {
            brick: target_brick.to_owned(),
            detail: format!(
                "failed to build isolated [profile.bench] workers at `{}` and `{}` ({}): {detail}",
                bench_exe.display(),
                dhat_exe.display(),
                output.status
            ),
        });
    }

    Ok(())
}

fn read_worker_output(brick_id: &str, path: &Path) -> Result<WorkerOutput, MicroError> {
    let raw = std::fs::read_to_string(path).map_err(|source| MicroError::WorkerFailed {
        brick: brick_id.to_owned(),
        detail: format!("missing worker output `{}`: {source}", path.display()),
    })?;
    serde_json::from_str(&raw).map_err(|source| MicroError::Json {
        context: format!("parsing worker output `{}`", path.display()),
        source,
    })
}

/// Dedicated non-inlined entrypoint invoked inside `__worker` so Callgrind's
/// `--toggle-collect=*goodfetch_bench::runner::run_measured_brick*` scopes
/// instruction counting strictly to the brick workload, excluding CLI startup
/// and JSON serialization teardown (spec #4661, #4695).
#[inline(never)]
fn run_measured_brick(
    brick: &BrickSpec,
    options: &crate::bricks::BrickRunOptions,
) -> Result<WorkerOutput, MicroError> {
    (brick.run)(options)
}

/// Executes a single `<family>/<case>` brick worker invocation, stamps
/// `worker_allocator` (`"mimalloc"` or `"system"`), and writes the serialized
/// [`WorkerFileOutput`] JSON payload to `out_path` (shared by `goodfetch-bench`
/// and `goodfetch-bench-dhat-worker`, #4717).
///
/// # Errors
///
/// Returns [`MicroError`] on unknown/ambiguous brick target, brick execution
/// error, serialization error, or I/O error.
pub fn execute_worker_to_file(
    brick_id: &str,
    mode: TrialMode,
    scale_override: Option<u64>,
    out_path: &Path,
    worker_allocator: &str,
) -> Result<(), MicroError> {
    let bricks = resolve_target(brick_id)?;
    if bricks.len() != 1 {
        return Err(MicroError::InvalidArgument(format!(
            "worker `--brick` must name a single `<family>/<case>`, got `{brick_id}`"
        )));
    }
    let browsers_path = std::env::var_os(goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let goodfetch_home = std::env::var_os("GOODFETCH_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let options = crate::bricks::BrickRunOptions {
        mode,
        scale_override,
        browsers_path,
        goodfetch_home,
    };
    let started = Instant::now();
    let mut output = run_measured_brick(bricks[0], &options)?;
    let wall_ns = u64::try_from(started.elapsed().as_nanos())
        .unwrap_or(u64::MAX)
        .max(1);
    output.extra.insert(
        "worker_allocator".to_owned(),
        serde_json::Value::String(worker_allocator.to_owned()),
    );
    let payload = WorkerFileOutput { output, wall_ns };
    let json = serde_json::to_string(&payload).map_err(|source| MicroError::Json {
        context: "serializing worker output".to_owned(),
        source,
    })?;
    std::fs::write(out_path, json).map_err(|source| MicroError::Io {
        context: format!("writing worker output `{}`", out_path.display()),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_micro_request(policy: WorkerRebuildPolicy) -> MicroRunRequest {
        MicroRunRequest {
            target: "parse-extract/dom-query-tree".to_owned(),
            mode: MeasurementMode::Counted,
            allow_dev_slot: true,
            allow_invalidated_artifact: false,
            page_cache: PageCacheMode::Unchanged,
            valgrind_policy: ValgrindPolicy::Skip,
            profile: false,
            json_out: None,
            scale_override: None,
            quiet_cores: Vec::new(),
            lock_path: None,
            counted_worker_bin: None,
            dhat_worker_bin: None,
            worker_rebuild_policy: policy,
            wall_worker_bin: None,
            valgrind_bin: None,
            valgrind_container_image: None,
            build_profile: None,
            reproduction_command: "goodfetch-bench micro parse-extract/dom-query-tree".to_owned(),
        }
    }

    fn git(repo: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git must execute");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn resolve_isolated_counted_worker_verifies_stamp_rebuilds_reuses_and_fails_closed() {
        let dir = TempDir::new().expect("temp repo");
        let repo = dir.path();
        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.name", "Test Signer"]);
        git(repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join(".gitignore"), "/target/\n").expect("write gitignore");
        std::fs::write(repo.join("src.rs"), "pub fn work() {}\n").expect("write src.rs");
        git(repo, &["add", ".gitignore", "src.rs"]);
        git(repo, &["commit", "-q", "-m", "initial"]);

        let current_exe = repo.join("target/release/goodfetch-bench");
        let expected_bench_exe = repo.join("target/bench-worker/release/goodfetch-bench");
        let expected_dhat_exe = repo.join(format!(
            "target/bench-worker/release/{DHAT_WORKER_BIN_NAME}{}",
            std::env::consts::EXE_SUFFIX
        ));
        std::fs::create_dir_all(current_exe.parent().expect("parent")).expect("mkdir release");
        std::fs::create_dir_all(expected_bench_exe.parent().expect("parent"))
            .expect("mkdir bench-worker");
        std::fs::write(&current_exe, b"release-exe-v1").expect("write current exe");
        // Pre-populate an unstamped stale worker binary (the exact bug in #4450).
        std::fs::write(&expected_bench_exe, b"stale-unstamped-worker").expect("write stale");

        let fail_req = test_micro_request(WorkerRebuildPolicy::FailClosed);
        let mut rebuilds = 0usize;
        let err = resolve_isolated_counted_worker_with(&current_exe, &fail_req, repo, |_, _| {
            rebuilds += 1;
            Ok(())
        })
        .expect_err("unstamped pre-existing worker must fail closed when rebuild disabled");
        assert_eq!(rebuilds, 0);
        assert!(matches!(err, MicroError::WorkerFailed { .. }));

        let auto_req = test_micro_request(WorkerRebuildPolicy::AutoRebuild);
        let (resolved_path, resolved_profile) = resolve_isolated_counted_worker_with(
            &current_exe,
            &auto_req,
            repo,
            |target_dir, exe| {
                assert_eq!(target_dir, repo.join("target/bench-worker"));
                assert_eq!(exe, expected_bench_exe);
                rebuilds += 1;
                std::fs::write(exe, b"fresh-rebuilt-worker-v1").expect("write rebuilt");
                std::fs::write(&expected_dhat_exe, b"fresh-dhat-worker-v1").expect("write dhat");
                Ok(())
            },
        )
        .expect("AutoRebuild must rebuild and stamp unstamped worker");
        assert_eq!(resolved_path, expected_bench_exe);
        assert_eq!(resolved_profile, COUNTED_WORKER_PROFILE);
        assert_eq!(rebuilds, 1);
        assert!(worker_freshness_stamp_path(&expected_bench_exe).is_file());

        // Subsequent resolution under BOTH policies reuses the fresh worker without rebuilding.
        for req in [&auto_req, &fail_req] {
            let (reused, profile) =
                resolve_isolated_counted_worker_with(&current_exe, req, repo, |_, _| {
                    rebuilds += 1;
                    Ok(())
                })
                .expect("fresh stamped worker must be reused");
            assert_eq!(reused, expected_bench_exe);
            assert_eq!(profile, COUNTED_WORKER_PROFILE);
        }
        assert_eq!(rebuilds, 1);

        // Removing sibling DHAT worker invalidates cached worker (fail closed vs auto-rebuild).
        std::fs::remove_file(&expected_dhat_exe).expect("remove dhat worker");
        let missing_dhat_err =
            resolve_isolated_counted_worker_with(&current_exe, &fail_req, repo, |_, _| {
                rebuilds += 1;
                Ok(())
            })
            .expect_err("missing sibling dhat worker must fail closed under FailClosed");
        assert_eq!(rebuilds, 1);
        assert!(matches!(missing_dhat_err, MicroError::WorkerFailed { .. }));

        resolve_isolated_counted_worker_with(&current_exe, &auto_req, repo, |_, exe| {
            rebuilds += 1;
            std::fs::write(exe, b"fresh-rebuilt-worker-v1b").expect("write rebuilt v1b");
            std::fs::write(&expected_dhat_exe, b"fresh-dhat-worker-v1b").expect("write dhat v1b");
            Ok(())
        })
        .expect("missing sibling dhat worker must trigger auto-rebuild");
        assert_eq!(rebuilds, 2);

        // Editing a tracked source file invalidates the worktree digest.
        std::fs::write(repo.join("src.rs"), "pub fn work() { let _ = 1; }\n").expect("edit src");
        let err = resolve_isolated_counted_worker_with(&current_exe, &fail_req, repo, |_, _| {
            rebuilds += 1;
            Ok(())
        })
        .expect_err("dirty worktree must fail closed under FailClosed");
        assert_eq!(rebuilds, 2);
        assert!(matches!(err, MicroError::WorkerFailed { .. }));

        resolve_isolated_counted_worker_with(&current_exe, &auto_req, repo, |_, exe| {
            rebuilds += 1;
            std::fs::write(exe, b"fresh-rebuilt-worker-v2").expect("write rebuilt v2");
            std::fs::write(&expected_dhat_exe, b"fresh-dhat-worker-v2").expect("write dhat v2");
            Ok(())
        })
        .expect("dirty worktree must trigger rebuild under AutoRebuild");
        assert_eq!(rebuilds, 3);
    }

    #[test]
    fn execute_worker_to_file_populates_positive_wall_ns() {
        let dir = TempDir::new().expect("temp dir");
        let out_path = dir.path().join("worker-out.json");
        execute_worker_to_file(
            "synthetic/cpu-bound",
            TrialMode::Wall,
            Some(1000),
            &out_path,
            "mimalloc",
        )
        .expect("execute_worker_to_file succeeds");
        let raw = std::fs::read_to_string(&out_path).expect("read worker output");
        let payload: crate::schema::WorkerFileOutput =
            serde_json::from_str(&raw).expect("parse WorkerFileOutput");
        assert!(
            payload.wall_ns > 0,
            "execute_worker_to_file must stamp positive wall_ns, got {}",
            payload.wall_ns
        );
        assert_eq!(
            payload
                .output
                .extra
                .get("worker_allocator")
                .and_then(serde_json::Value::as_str),
            Some("mimalloc")
        );
    }

    #[test]
    fn wall_micro_run_records_post_trial_mid_block_cpu_contention_and_fails_closed_when_strict() {
        use crate::identity::HostSystemMetadata;
        use crate::types::{
            CoreIsolationMode, CpuUsage, HostCapabilities, HostProbe, MemorySample, Metric,
            OptionalCapabilities, OptionalCapabilityState, ProcessTreeUsage, ThermalState,
            TransparentHugePagesState, WorkloadRun,
        };

        struct PostTrialContendedBackend;

        impl HostBackend for PostTrialContendedBackend {
            fn capabilities(&self) -> HostCapabilities {
                HostCapabilities {
                    os: "linux".to_owned(),
                    core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                    can_evict_executable_page_cache: true,
                    can_use_tc_netem: false,
                    supports_uncached_data_reads: true,
                    optional: OptionalCapabilities {
                        perf_event_paranoid: OptionalCapabilityState::Unavailable {
                            reason: "test".to_owned(),
                        },
                        cgroup_v2: OptionalCapabilityState::Available {
                            detail: "test".to_owned(),
                        },
                        tc_netem: OptionalCapabilityState::Unavailable {
                            reason: "test".to_owned(),
                        },
                        valgrind: OptionalCapabilityState::Unavailable {
                            reason: "test".to_owned(),
                        },
                        samply: OptionalCapabilityState::Unavailable {
                            reason: "test".to_owned(),
                        },
                    },
                }
            }

            fn probe(&self) -> Result<HostProbe, HostError> {
                Ok(HostProbe {
                    cpu_idle_percent: Some(99.0),
                    cpu_psi_some_avg10: Some(0.0),
                    memory_psi_some_avg10: Some(0.0),
                    memory_available_percent: Some(80.0),
                    memory_pressure_critical: false,
                    io_psi_some_avg10: Some(0.0),
                    disk_busy_percent: Some(0.0),
                    thermal_state: ThermalState::Nominal,
                    reserved_cores_idle_percent: Some(99.0),
                    thp_state: TransparentHugePagesState::Madvise,
                    active_conflicting_processes: Vec::new(),
                })
            }

            fn probe_mid_block(&self, _reserved_cores: &[u32]) -> Result<HostProbe, HostError> {
                let mut contended = self.probe()?;
                contended.reserved_cores_idle_percent = Some(45.0);
                Ok(contended)
            }

            fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
                Ok(HostIdentity::from_parts(
                    HostSystemMetadata {
                        hardware: "Test Node".to_owned(),
                        os: "Linux".to_owned(),
                        kernel: "7.0.0".to_owned(),
                        arch: "x86_64".to_owned(),
                        cpu_model: "Test CPU".to_owned(),
                        cpu_stepping: None,
                        cpu_microcode: None,
                        logical_cpus: 4,
                        physical_memory_bytes: Some(16 * 1024 * 1024 * 1024),
                        smt_enabled: Some(false),
                        numa_nodes: Some(1),
                        cpu_governor: None,
                        turbo_enabled: None,
                        hostname: Some("test-host".to_owned()),
                        captured_at: Some("2026-12-20T00:00:00Z".to_owned()),
                        transient_notes: BTreeMap::new(),
                    },
                    self.capabilities(),
                    TransparentHugePagesState::Madvise,
                    ctx.to_build_params(),
                ))
            }

            fn prepare_page_cache(
                &self,
                _executable: &Path,
                _mode: PageCacheMode,
            ) -> Result<(), HostError> {
                Ok(())
            }

            fn run_workload(&self, spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
                let out_idx = spec
                    .args
                    .iter()
                    .position(|a| a == "--out")
                    .expect("--out arg present");
                let out_path = Path::new(&spec.args[out_idx + 1]);
                execute_worker_to_file(
                    "synthetic/cpu-bound",
                    TrialMode::Wall,
                    Some(1000),
                    out_path,
                    "mimalloc",
                )
                .expect("worker output written");
                Ok(WorkloadRun {
                    termination: RunTermination::Exited { code: Some(0) },
                    usage: ProcessTreeUsage {
                        cpu: Metric::Measured(CpuUsage {
                            user_seconds: 0.90,
                            system_seconds: 0.02,
                        }),
                        peak_memory_bytes: Metric::Measured(16 * 1024 * 1024),
                        ram_gb_seconds: Metric::Measured(0.01),
                        memory_samples: 10,
                        memory_sample: MemorySample::default(),
                        processes_observed: 1,
                        wall_seconds: 1.0,
                    },
                    surviving_children: 0,
                })
            }
        }

        let dir = TempDir::new().expect("tempdir");
        let lock_path = dir.path().join("micro.lock");
        let mut req = test_micro_request(WorkerRebuildPolicy::FailClosed);
        req.target = "synthetic/cpu-bound".to_owned();
        req.mode = MeasurementMode::Wall;
        req.allow_dev_slot = true;
        req.allow_invalidated_artifact = true;
        req.quiet_cores = vec![0, 1];
        req.scale_override = Some(1000);
        req.lock_path = Some(lock_path);

        let artifact = run_micro_with_backend(&req, &PostTrialContendedBackend)
            .expect("allow_invalidated_artifact records post-trial contention");
        assert_eq!(
            artifact.host_identity.host_status,
            Some(HostFailureStatus::InvalidatedHost)
        );
        assert!(
            artifact
                .host_warnings
                .iter()
                .any(|w| w.contains("reserved quiet-share cores idle 45.0%")),
            "expected post-trial reserved-core contention warning, got {:?}",
            artifact.host_warnings
        );

        req.allow_invalidated_artifact = false;
        let err = run_micro_with_backend(&req, &PostTrialContendedBackend)
            .expect_err("strict run must fail closed on post-trial contention");
        assert!(
            matches!(err, MicroError::Host(HostError::InvalidatedHost { .. })),
            "expected HostError::InvalidatedHost, got {err:?}"
        );
    }
}
