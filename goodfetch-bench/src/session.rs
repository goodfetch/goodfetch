//! Shared host-contract session setup for Layer 2 benchmark subcommands
//! (`extraction`, `open-loop`, `ablation`): enforces `HostLockManager`,
//! `strict-exclusive` vs `dev-isolated` quiet-host gating, `HostIdentity`
//! stamping, and JSON report persistence (`docs/testing/benchmarking-host-contract.md`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::backend::{HostBackend, IdentityContext};
use crate::gate::{
    GateDecision, GateRequest, QuietThresholds, evaluate_block_start, plan_disjoint_cores,
    validate_capabilities,
};
use crate::identity::HostIdentity;
use crate::lock::{HostLockGuard, HostLockManager};
use crate::schema::MicroError;
use crate::types::{
    CoreAssignment, ExecutionClass, HostFailureStatus, NetworkShaperMode, OptimizationFlag,
    PageCacheMode, PgoDisclosure, WorkloadKind,
};

/// Host-gate and identity parameters shared across Layer 2 benchmark commands.
#[derive(Clone, Debug)]
pub struct HostSessionParams<'a> {
    /// Label stamped into the exclusive host lock file.
    pub lock_label: &'a str,
    /// Requested execution class (`strict-exclusive` default; `dev-isolated` with `--allow-dev-slot`).
    pub execution_class: ExecutionClass,
    /// Allow `dev-isolated` timed runs to proceed with `invalidated_host` on quiet-host breach.
    pub allow_invalidated_artifact: bool,
    /// Whether this invocation performs timed wall/CPU/RAM measurements requiring host lock + quiet gate.
    pub requires_timed_gate: bool,
    /// Set to `true` only by an outer orchestrator (such as `baseline-0`) that already holds
    /// the exclusive host lock continuously across nested sub-campaigns.
    pub lock_already_held: bool,
    /// OS page-cache conditioning mode.
    pub page_cache: PageCacheMode,
    /// Network latency/loss shaper mode (`none`, `tc-netem`, or `proving-ground-userspace`).
    pub network_shaper: NetworkShaperMode,
    /// Reserved quiet-share cores for `dev-isolated` runs.
    pub quiet_cores: &'a [u32],
    /// Optional explicit lock path override (used by parallel tests).
    pub lock_path: Option<&'a Path>,
    /// Cargo build profile label stamped into `HostIdentity`.
    pub build_profile: &'a str,
    /// Exact reproduction command line stamped into `HostIdentity`.
    pub reproduction_command: &'a str,
}

/// Active host session holding the optional OS-enforced lock guard alongside
/// the validated `HostIdentity` and core assignment.
pub struct ActiveHostSession {
    _lock: Option<HostLockGuard>,
    /// Validated `HostIdentity` for this run.
    pub host_identity: HostIdentity,
    /// Planned disjoint core assignment (when supported by the OS).
    pub core_assignment: Option<CoreAssignment>,
    /// Quiet-host warnings collected under `--allow-invalidated-artifact`.
    pub host_warnings: Vec<String>,
}

/// Returns the active OS's native [`HostBackend`].
#[must_use]
pub fn native_backend() -> Box<dyn HostBackend> {
    #[cfg(target_os = "linux")]
    {
        Box::new(crate::platform::linux::LinuxHostBackend::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(crate::platform::macos::MacOsHostBackend::new())
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(crate::platform::windows::WindowsHostBackend::new())
    }
}

/// Acquires the exclusive host lock (for timed blocks), evaluates quiet-host
/// gates, and constructs a validated [`HostIdentity`].
///
/// # Errors
///
/// Returns [`MicroError`] on lock contention, capability refusal, or quiet-host breach.
#[expect(
    clippy::disallowed_methods,
    reason = "quiet-host gate timeout uses real monotonic wall time via Instant::now (ADR 0059)"
)]
pub fn open_host_session(
    params: &HostSessionParams<'_>,
    backend: &dyn HostBackend,
) -> Result<ActiveHostSession, MicroError> {
    let lock = if params.requires_timed_gate && !params.lock_already_held {
        let lock_path = params.lock_path.map_or_else(
            || HostLockManager::lock_path_in(&std::env::temp_dir()),
            Path::to_path_buf,
        );
        Some(HostLockManager::acquire(&lock_path, params.lock_label)?)
    } else {
        None
    };

    let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let caps = backend.capabilities();

    let (core_assignment, host_warnings, invalidated) = if params.requires_timed_gate {
        let gate_req = GateRequest {
            execution_class: params.execution_class,
            workload_kind: WorkloadKind::TimedWall,
            page_cache: params.page_cache,
            network_shaper: params.network_shaper,
            logical_cpus,
            reserved_quiet_cores: params.quiet_cores.to_vec(),
            allow_invalidated_artifact: params.execution_class == ExecutionClass::DevIsolated
                && params.allow_invalidated_artifact,
        };
        let mut thresholds = QuietThresholds::default();
        if params.execution_class == ExecutionClass::DevIsolated {
            thresholds.max_wait_seconds = 0;
        }
        let started = Instant::now();
        let decision = evaluate_block_start(
            &caps,
            &gate_req,
            &thresholds,
            || {
                if params.execution_class == ExecutionClass::DevIsolated {
                    backend.probe_reserved_cores(params.quiet_cores)
                } else {
                    backend.probe()
                }
            },
            sleep_seconds,
            || started.elapsed().as_secs(),
        )?;
        match decision {
            GateDecision::Proceed {
                core_assignment, ..
            } => (core_assignment, Vec::new(), false),
            GateDecision::Invalidated { reasons, .. } => {
                let cores = plan_disjoint_cores(
                    logical_cpus,
                    caps.core_isolation,
                    params.execution_class,
                    params.quiet_cores,
                );
                (cores, reasons, true)
            }
        }
    } else {
        validate_capabilities(&caps, params.page_cache, params.network_shaper)?;
        let cores = plan_disjoint_cores(
            logical_cpus,
            caps.core_isolation,
            params.execution_class,
            params.quiet_cores,
        );
        (cores, Vec::new(), false)
    };

    let mut pinned_versions = BTreeMap::new();
    pinned_versions.insert(
        "goodfetch-bench".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let ctx = IdentityContext {
        allocator: "system".to_owned(),
        build_profile: params.build_profile.to_owned(),
        pgo: PgoDisclosure::Disabled,
        symbol_ordering: OptimizationFlag::Disabled,
        pinned_versions,
        execution_class: params.execution_class,
        core_assignment: core_assignment.clone(),
        page_cache_mode: params.page_cache,
        network_shaper_mode: params.network_shaper,
        reproduction_command: params.reproduction_command.to_owned(),
    };
    let mut host_identity = backend.build_identity(&ctx)?;
    if invalidated {
        host_identity = host_identity.invalidated(HostFailureStatus::InvalidatedHost);
    }

    Ok(ActiveHostSession {
        _lock: lock,
        host_identity,
        core_assignment,
        host_warnings,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous quiet-host gate polling runs outside any Tokio worker thread"
)]
fn sleep_seconds(secs: u64) {
    std::thread::sleep(Duration::from_secs(secs));
}

/// Serializes `value` as pretty JSON to `path`, creating parent directories when needed.
///
/// # Errors
///
/// Returns [`MicroError::Io`] or [`MicroError::Json`] on failure.
#[expect(
    clippy::disallowed_methods,
    reason = "writes benchmark JSON report artifacts synchronously from the host harness"
)]
pub fn write_pretty_json<T: Serialize>(
    path: Option<&Path>,
    value: &T,
    label: &str,
) -> Result<(), MicroError> {
    let Some(path) = path else {
        return Ok(());
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| MicroError::Io {
            context: format!("creating {label} JSON directory `{}`", parent.display()),
            source,
        })?;
    }
    let encoded = serde_json::to_string_pretty(value).map_err(|source| MicroError::Json {
        context: format!("serializing {label} JSON"),
        source,
    })?;
    std::fs::write(path, encoded).map_err(|source| MicroError::Io {
        context: format!("writing {label} JSON to `{}`", path.display()),
        source,
    })
}

/// Helper converting an `Option<PathBuf>` CLI flag into `Option<&Path>`.
#[must_use]
pub fn opt_path(path: Option<&PathBuf>) -> Option<&Path> {
    path.map(PathBuf::as_path)
}

/// Formats the current wall-clock UTC timestamp as RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "stamps wall-clock UTC timestamps for benchmark artifacts via SystemTime::now (STYLE.md)"
)]
pub fn format_utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Civil date from Unix epoch days (Howard Hinnant's algorithm).
    let z = days.cast_signed() + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Resolves the Git `HEAD` commit SHA in `workspace_root` (falling back to `"unknown"`).
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "resolves git HEAD SHA synchronously for benchmark provenance"
)]
pub fn resolve_git_head_sha(workspace_root: &Path) -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(workspace_root)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|sha| !sha.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}
