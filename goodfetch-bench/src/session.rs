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
    GateDecision, GateRequest, QuietThresholds, evaluate_block_start_with_topology,
    plan_disjoint_cores, plan_three_way_cores, validate_capabilities,
};
pub use crate::identity::format_utc_now;
use crate::identity::{BuildMetadata, HostIdentity};
use crate::lock::{HostLockGuard, HostLockManager};
use crate::schema::MicroError;
use crate::types::{
    CoreAssignment, CpuTopology, ExecutionClass, HostFailureStatus, NetworkShaperMode,
    PageCacheMode, WorkloadKind,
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
/// the validated two-tier `HostIdentity`, build metadata, and core assignment.
pub struct ActiveHostSession {
    _lock: Option<HostLockGuard>,
    /// Validated two-tier `HostIdentity` for this run.
    pub host_identity: HostIdentity,
    /// Real build metadata recorded from `build.rs` and explicit overrides.
    pub build_metadata: BuildMetadata,
    /// Planned disjoint core assignment (when supported by the OS).
    pub core_assignment: Option<CoreAssignment>,
    /// Quiet-host warnings collected under `--allow-invalidated-artifact`.
    pub host_warnings: Vec<String>,
}

impl ActiveHostSession {
    /// Returns the deterministic `host_hard_hash` SHA-256 digest for this session.
    #[must_use]
    pub fn host_hard_hash(&self) -> &str {
        self.host_identity.host_hard_hash()
    }
}

/// Discovers the active host's SMT/NUMA [`CpuTopology`] when supported by the OS.
#[must_use]
pub fn discover_host_topology() -> Option<CpuTopology> {
    #[cfg(target_os = "linux")]
    {
        crate::platform::linux::discover_native_cpu_topology()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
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

fn plan_session_cores(
    topology: Option<&CpuTopology>,
    logical_cpus: usize,
    isolation: crate::types::CoreIsolationMode,
    execution_class: ExecutionClass,
    quiet_cores: &[u32],
) -> Option<CoreAssignment> {
    topology.map_or_else(
        || plan_disjoint_cores(logical_cpus, isolation, execution_class, quiet_cores),
        |topo| plan_three_way_cores(topo, isolation, execution_class, quiet_cores),
    )
}

/// Acquires the exclusive host lock at `lock_path` (or the default quiet-share
/// lock path when omitted).
///
/// # Errors
///
/// Returns [`MicroError::Host`] on lock contention or lock-file I/O failure.
pub fn acquire_host_lock(
    lock_path: Option<&Path>,
    owner_label: &str,
) -> Result<HostLockGuard, MicroError> {
    let resolved = lock_path.map_or_else(HostLockManager::default_lock_path, Path::to_path_buf);
    Ok(HostLockManager::acquire(&resolved, owner_label)?)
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
        Some(acquire_host_lock(params.lock_path, params.lock_label)?)
    } else {
        None
    };

    let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let host_topology = discover_host_topology();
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
        let decision = evaluate_block_start_with_topology(
            &caps,
            &gate_req,
            host_topology.as_ref(),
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
                let cores = plan_session_cores(
                    host_topology.as_ref(),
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
        let cores = plan_session_cores(
            host_topology.as_ref(),
            logical_cpus,
            caps.core_isolation,
            params.execution_class,
            params.quiet_cores,
        );
        (cores, Vec::new(), false)
    };

    let build_metadata = BuildMetadata::current_with_profile_override(Some(params.build_profile));
    let mut pinned_versions = BTreeMap::new();
    pinned_versions.insert(
        "goodfetch-bench".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let ctx = IdentityContext {
        allocator: build_metadata.allocator.clone(),
        build_profile: build_metadata.build_profile.clone(),
        pgo: build_metadata.pgo.clone(),
        symbol_ordering: build_metadata.symbol_ordering,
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
        build_metadata,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{BuildMetadata, HostSystemMetadata};
    use crate::types::{
        CommandSpec, CoreIsolationMode, HostCapabilities, HostError, HostProbe,
        OptionalCapabilities, OptionalCapabilityState, ThermalState, TransparentHugePagesState,
        WorkloadRun,
    };

    struct DummyBackend;

    impl HostBackend for DummyBackend {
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
                    cgroup_v2: OptionalCapabilityState::Unavailable {
                        reason: "test".to_owned(),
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
                cpu_idle_percent: Some(98.0),
                cpu_psi_some_avg10: Some(0.0),
                memory_psi_some_avg10: Some(0.0),
                memory_available_percent: Some(80.0),
                memory_pressure_critical: false,
                io_psi_some_avg10: Some(0.0),
                disk_busy_percent: Some(0.5),
                thermal_state: ThermalState::Nominal,
                reserved_cores_idle_percent: Some(98.0),
                thp_state: TransparentHugePagesState::Madvise,
                active_conflicting_processes: Vec::new(),
            })
        }

        fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
            Ok(HostIdentity::from_parts(
                HostSystemMetadata {
                    hardware: "Test Node".to_owned(),
                    os: "Linux".to_owned(),
                    kernel: "6.8.0".to_owned(),
                    arch: "x86_64".to_owned(),
                    cpu_model: "AMD EPYC".to_owned(),
                    cpu_stepping: Some("1".to_owned()),
                    cpu_microcode: Some("0x1".to_owned()),
                    logical_cpus: 8,
                    physical_memory_bytes: Some(16 * 1024 * 1024 * 1024),
                    smt_enabled: Some(true),
                    numa_nodes: Some(1),
                    cpu_governor: Some("performance".to_owned()),
                    turbo_enabled: Some(false),
                    hostname: Some("test-node-01".to_owned()),
                    captured_at: Some(format_utc_now()),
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

        fn run_workload(&self, _spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
            Err(HostError::ExecutionFailed {
                detail: "unused in unit test".to_owned(),
            })
        }
    }

    #[test]
    fn active_host_session_populates_build_metadata_and_host_hard_hash() {
        let session = open_host_session(
            &HostSessionParams {
                lock_label: "test-session",
                execution_class: ExecutionClass::DevIsolated,
                allow_invalidated_artifact: false,
                requires_timed_gate: false,
                lock_already_held: true,
                page_cache: PageCacheMode::Unchanged,
                network_shaper: NetworkShaperMode::None,
                quiet_cores: &[],
                lock_path: None,
                build_profile: "auto",
                reproduction_command: "goodfetch-bench test",
            },
            &DummyBackend,
        )
        .expect("open session");

        let expected = BuildMetadata::current_with_profile_override(Some("auto"));
        assert_eq!(session.build_metadata, expected);
        assert_eq!(session.host_identity.hard.allocator, expected.allocator);
        assert_eq!(
            session.host_identity.hard.build_profile,
            expected.build_profile
        );
        assert_eq!(session.host_identity.hard.pgo, expected.pgo);
        assert_eq!(
            session.host_identity.hard.symbol_ordering,
            expected.symbol_ordering
        );
        assert!(session.host_hard_hash().starts_with("sha256:"));
        assert_eq!(
            session.host_hard_hash(),
            session.host_identity.hard.host_hard_hash()
        );
    }
}
