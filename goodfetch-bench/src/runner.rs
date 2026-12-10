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
    GateDecision, GateRequest, QuietThresholds, evaluate_block_start, plan_disjoint_cores,
};
use crate::identity::{BuildMetadata, HostIdentity};
use crate::lock::HostLockManager;
use crate::profiler::capture_profile;
use crate::schema::{
    BenchmarkLayer, BrickTrialRecord, CountedMetrics, MeasurementMode, MicroError,
    TRIAL_SCHEMA_VERSION, TrialArtifact, TrialMode, WorkerOutput,
};
use crate::telemetry::build_wall_metrics;
use crate::types::{
    CommandSpec, CoreAssignment, ExecutionClass, HostFailureStatus, NetworkShaperMode,
    PageCacheMode, RunTermination, WorkloadKind,
};
use crate::valgrind::{ValgrindConfig, ValgrindPolicy, run_callgrind_and_dhat};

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

    let (core_assignment, host_warnings, invalidated) = evaluate_gate_for_run(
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
    if invalidated {
        host_identity = host_identity.invalidated(HostFailureStatus::InvalidatedHost);
    }

    let trials = execute_brick_trials(
        &bricks,
        backend,
        request,
        &build_profile,
        core_assignment.as_ref(),
        needs_counted,
        needs_wall,
    )?;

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
    let valgrind_outcome = run_callgrind_and_dhat(
        &brick_id,
        worker_bin,
        &valgrind_worker_args,
        worker.units_completed,
        &valgrind_config,
    )?;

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
    let run = backend.run_workload(&cmd)?;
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
fn resolve_counted_worker(
    current_exe: &Path,
    request: &MicroRunRequest,
) -> Result<(PathBuf, String), MicroError> {
    if let Some(explicit) = request.counted_worker_bin.as_ref() {
        let profile = request
            .build_profile
            .clone()
            .unwrap_or_else(|| "bench".to_owned());
        return Ok((explicit.clone(), profile));
    }
    if cfg!(debug_assertions) {
        let profile = request
            .build_profile
            .clone()
            .unwrap_or_else(|| "dev".to_owned());
        return Ok((current_exe.to_path_buf(), profile));
    }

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
    if bench_exe.exists() {
        return Ok((bench_exe, "bench".to_owned()));
    }

    let output = Command::new("cargo")
        .args([
            "build",
            "--profile",
            "bench",
            "-p",
            "goodfetch-bench",
            "--bin",
            "goodfetch-bench",
            "--target-dir",
        ])
        .arg(&bench_target_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| MicroError::Io {
            context: "building isolated [profile.bench] worker binary".to_owned(),
            source,
        })?;

    if !output.status.success() || !bench_exe.exists() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.lines().take(8).collect::<Vec<_>>().join(" | ");
        return Err(MicroError::WorkerFailed {
            brick: request.target.clone(),
            detail: format!(
                "failed to build isolated [profile.bench] worker at `{}` ({}): {detail}",
                bench_exe.display(),
                output.status
            ),
        });
    }

    Ok((bench_exe, "bench".to_owned()))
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
