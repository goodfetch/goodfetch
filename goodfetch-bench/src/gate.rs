//! Pure `HostProbe`-driven two-class fail-closed quiet-host gate and
//! capability enforcement (#4152).
//!
//! Eliminates per-trial 3-second quiet sleeps and silent noisy fallbacks:
//! - `strict-exclusive` checks CPU, memory, disk I/O, and thermal calm once per
//!   block, plans disjoint Proving ground vs tool cores, and fails closed (or
//!   stamps `invalidated_host` propagated to every derived view) on breach or
//!   deadline expiry.
//! - `dev-isolated` skips quiet waiting (`0 s` sleep) on deterministic counted
//!   runs, pins quick wall runs to reserved quiet-share cores stamped
//!   `dev-isolated` with `publishable = false`, and still fails closed on
//!   reserved-core or disk I/O breaches.
//! - Demanding an unsupported strict OS capability (`--page-cache cold` without
//!   executable-page eviction or `--netem` without kernel netem) fails closed
//!   with `unsupported_on_os`.

use serde::{Deserialize, Serialize};

use crate::identity::HostIdentity;
use crate::types::{
    CoreAssignment, CoreIsolationMode, ExecutionClass, HostCapabilities, HostError,
    HostFailureStatus, HostProbe, NetworkShaperMode, PageCacheMode, WorkloadKind,
};

/// Calm thresholds enforced by the quiet-host gate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuietThresholds {
    /// Minimum host-wide CPU idle percentage required in `strict-exclusive`.
    pub min_cpu_idle_percent: f64,
    /// Maximum Linux CPU PSI `some avg10` stall percentage.
    pub max_cpu_psi_some_avg10: f64,
    /// Maximum Linux memory PSI `some avg10` stall percentage.
    pub max_memory_psi_some_avg10: f64,
    /// Minimum available physical memory percentage.
    pub min_memory_available_percent: f64,
    /// Maximum Linux I/O PSI `some avg10` stall percentage.
    pub max_io_psi_some_avg10: f64,
    /// Maximum disk busy/utilization percentage (protects SQLite WAL benchmarks).
    pub max_disk_busy_percent: f64,
    /// Minimum CPU idle percentage on reserved quiet-share cores in `dev-isolated`.
    pub min_reserved_cores_idle_percent: f64,
    /// Maximum seconds to wait for a quiet host before failing closed (zero silent fallback).
    pub max_wait_seconds: u64,
    /// Seconds to sleep between quiet-host probes when waiting for a noisy host to settle.
    pub poll_interval_seconds: u64,
}

impl Default for QuietThresholds {
    fn default() -> Self {
        Self {
            min_cpu_idle_percent: 90.0,
            max_cpu_psi_some_avg10: 2.0,
            max_memory_psi_some_avg10: 1.0,
            min_memory_available_percent: 15.0,
            max_io_psi_some_avg10: 2.0,
            max_disk_busy_percent: 10.0,
            min_reserved_cores_idle_percent: 90.0,
            max_wait_seconds: 60,
            poll_interval_seconds: 5,
        }
    }
}

/// Caller configuration evaluated by the quiet-host gate for a benchmark block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateRequest {
    /// Requested execution class (`strict-exclusive` or `dev-isolated`).
    pub execution_class: ExecutionClass,
    /// Whether the block runs deterministic counts or wall-time measurements.
    pub workload_kind: WorkloadKind,
    /// Requested executable/data page-cache conditioning mode.
    pub page_cache: PageCacheMode,
    /// Requested network latency/loss shaper mode.
    pub network_shaper: NetworkShaperMode,
    /// Logical CPU count on the host.
    pub logical_cpus: usize,
    /// Reserved quiet-share core indices (used by `dev-isolated` wall runs).
    pub reserved_quiet_cores: Vec<u32>,
    /// When `true`, a breach returns [`GateDecision::Invalidated`] so callers
    /// can emit an `invalidated_host` artifact rather than aborting immediately.
    pub allow_invalidated_artifact: bool,
}

/// Gate verdict returned before executing a benchmark block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateDecision {
    /// Block is cleared to run under the returned execution class and core layout.
    Proceed {
        /// Active execution class.
        execution_class: ExecutionClass,
        /// Publishability (`true` only for valid `strict-exclusive` runs).
        publishable: bool,
        /// Whether a quiet-host probe/wait was required for this block.
        quiet_check_performed: bool,
        /// Disjoint core assignment configured for this block, when available.
        core_assignment: Option<CoreAssignment>,
    },
    /// Host contract failed and the caller requested an invalidated artifact.
    Invalidated {
        /// Fail-closed status tag (`invalidated_host`).
        status: HostFailureStatus,
        /// Threshold breaches that invalidated the host.
        reasons: Vec<String>,
    },
}

/// Envelope propagating a [`HostIdentity`] (including `invalidated_host` and
/// `publishable = false`) to every derived report view (raw, per-verified, cost).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivedViewEnvelope<T> {
    /// View identifier (for example `raw`, `per_verified`, `cost`).
    pub view: String,
    /// Identity card carrying execution class, publishability, and optional `host_status`.
    pub identity: HostIdentity,
    /// View payload.
    pub payload: T,
}

impl<T> DerivedViewEnvelope<T> {
    /// Builds a derived view carrying `identity` verbatim.
    pub fn new(view: impl Into<String>, identity: HostIdentity, payload: T) -> Self {
        Self {
            view: view.into(),
            identity,
            payload,
        }
    }

    /// Returns a copy stamped with `invalidated_host` and `publishable = false`.
    #[must_use]
    pub fn with_invalidated_host(mut self) -> Self {
        self.identity = self
            .identity
            .invalidated(HostFailureStatus::InvalidatedHost);
        self
    }

    /// Returns a copy stamped with `invalidated_network` and `publishable = false`.
    #[must_use]
    pub fn with_invalidated_network(mut self) -> Self {
        self.identity = self
            .identity
            .invalidated(HostFailureStatus::InvalidatedNetwork);
        self
    }
}

/// Validates that the active OS supports every strict capability demanded by
/// the request, failing closed with [`HostError::UnsupportedOnOs`] otherwise.
///
/// Optional capabilities (`perf_event_paranoid`, `cgroup_v2`, `tc_netem`,
/// `valgrind`, `samply`) never fail runs that do not demand them.
///
/// # Errors
///
/// Returns [`HostError::UnsupportedOnOs`] when `--page-cache cold` or `--netem`
/// is requested on an OS without the required kernel support.
pub fn validate_capabilities(
    capabilities: &HostCapabilities,
    page_cache: PageCacheMode,
    network_shaper: NetworkShaperMode,
) -> Result<(), HostError> {
    if page_cache == PageCacheMode::Cold && !capabilities.can_evict_executable_page_cache {
        return Err(HostError::UnsupportedOnOs {
            capability: "--page-cache cold".to_owned(),
            os: capabilities.os.clone(),
            detail: "executable page-cache eviction is not available without elevation on this OS; pass `--page-cache warm` explicitly".to_owned(),
        });
    }
    if network_shaper == NetworkShaperMode::KernelTcNetem && !capabilities.can_use_tc_netem {
        return Err(HostError::UnsupportedOnOs {
            capability: "--netem".to_owned(),
            os: capabilities.os.clone(),
            detail: "kernel `tc netem` is unavailable on this OS; use the Proving ground user-space network shaper".to_owned(),
        });
    }
    Ok(())
}

/// Computes a disjoint core assignment for the Proving ground and the measured
/// tool according to the execution class and OS isolation capability.
pub fn plan_disjoint_cores(
    logical_cpus: usize,
    isolation: CoreIsolationMode,
    execution_class: ExecutionClass,
    reserved_quiet_cores: &[u32],
) -> Option<CoreAssignment> {
    if logical_cpus < 2 {
        return None;
    }
    match execution_class {
        ExecutionClass::StrictExclusive => {
            let pg_count = (logical_cpus / 4).clamp(1, 4);
            let proving_ground_cores: Vec<u32> = (0..pg_count)
                .filter_map(|idx| u32::try_from(idx).ok())
                .collect();
            let tool_cores: Vec<u32> = (pg_count..logical_cpus)
                .filter_map(|idx| u32::try_from(idx).ok())
                .collect();
            Some(CoreAssignment {
                proving_ground_cores,
                tool_cores,
                mode: isolation,
            })
        }
        ExecutionClass::DevIsolated => {
            if reserved_quiet_cores.is_empty() {
                return None;
            }
            let reserved = reserved_quiet_cores.to_vec();
            if reserved.len() < 2 {
                return Some(CoreAssignment {
                    proving_ground_cores: Vec::new(),
                    tool_cores: reserved,
                    mode: isolation,
                });
            }
            let (pg, tool) = reserved.split_at(1);
            Some(CoreAssignment {
                proving_ground_cores: pg.to_vec(),
                tool_cores: tool.to_vec(),
                mode: isolation,
            })
        }
    }
}

/// Evaluates a single pure [`HostProbe`] snapshot against `request` and
/// `thresholds`, returning every observed contract breach (empty means calm).
///
/// Mandatory cross-platform metrics (`cpu_idle_percent`, `memory_available_percent`,
/// `disk_busy_percent`, and `reserved_cores_idle_percent` for `dev-isolated` timed
/// wall runs) fail closed when `None`. Linux-only kernel PSI metrics remain
/// optional so macOS and Windows hosts pass when PSI is absent.
pub fn evaluate_probe(
    probe: &HostProbe,
    request: &GateRequest,
    thresholds: &QuietThresholds,
) -> Vec<String> {
    let mut breaches = Vec::new();

    match (request.execution_class, request.workload_kind) {
        (ExecutionClass::DevIsolated, WorkloadKind::DeterministicCounted) => {
            // Deterministic counted Layer 1 runs skip quiet-host waiting (0 s sleep).
            return breaches;
        }
        (ExecutionClass::DevIsolated, WorkloadKind::TimedWall) => {
            if request.reserved_quiet_cores.is_empty() {
                breaches.push(
                    "dev-isolated timed wall run requires explicit reserved quiet-share cores"
                        .to_owned(),
                );
            }
            match probe.reserved_cores_idle_percent {
                Some(idle) if idle < thresholds.min_reserved_cores_idle_percent => {
                    breaches.push(format!(
                        "reserved quiet-share cores idle {idle:.1}% < {:.1}%",
                        thresholds.min_reserved_cores_idle_percent
                    ));
                }
                None => {
                    breaches
                        .push("reserved quiet-share cores idle telemetry unavailable".to_owned());
                }
                Some(_) => {}
            }
            check_io_and_thermal(probe, thresholds, &mut breaches);
            if probe.memory_pressure_critical {
                breaches.push("OS kernel reported critical memory pressure".to_owned());
            }
        }
        (ExecutionClass::StrictExclusive, _) => {
            if !probe.active_conflicting_processes.is_empty() {
                breaches.push(format!(
                    "conflicting host activity running: {}",
                    probe.active_conflicting_processes.join(", ")
                ));
            }
            match probe.cpu_idle_percent {
                Some(idle) if idle < thresholds.min_cpu_idle_percent => {
                    breaches.push(format!(
                        "host CPU idle {idle:.1}% < {:.1}%",
                        thresholds.min_cpu_idle_percent
                    ));
                }
                None => {
                    breaches.push("host CPU idle telemetry unavailable".to_owned());
                }
                Some(_) => {}
            }
            if let Some(cpu_psi) = probe.cpu_psi_some_avg10
                && cpu_psi > thresholds.max_cpu_psi_some_avg10
            {
                breaches.push(format!(
                    "CPU PSI some avg10 {cpu_psi:.2}% > {:.2}%",
                    thresholds.max_cpu_psi_some_avg10
                ));
            }
            if let Some(mem_psi) = probe.memory_psi_some_avg10
                && mem_psi > thresholds.max_memory_psi_some_avg10
            {
                breaches.push(format!(
                    "memory PSI some avg10 {mem_psi:.2}% > {:.2}%",
                    thresholds.max_memory_psi_some_avg10
                ));
            }
            match probe.memory_available_percent {
                Some(avail) if avail < thresholds.min_memory_available_percent => {
                    breaches.push(format!(
                        "available physical memory {avail:.1}% < {:.1}%",
                        thresholds.min_memory_available_percent
                    ));
                }
                None => {
                    breaches.push("available physical memory telemetry unavailable".to_owned());
                }
                Some(_) => {}
            }
            if probe.memory_pressure_critical {
                breaches.push("OS kernel reported critical memory pressure".to_owned());
            }
            check_io_and_thermal(probe, thresholds, &mut breaches);
        }
    }

    breaches
}

fn check_io_and_thermal(
    probe: &HostProbe,
    thresholds: &QuietThresholds,
    breaches: &mut Vec<String>,
) {
    if let Some(io_psi) = probe.io_psi_some_avg10
        && io_psi > thresholds.max_io_psi_some_avg10
    {
        breaches.push(format!(
            "disk I/O PSI some avg10 {io_psi:.2}% > {:.2}%",
            thresholds.max_io_psi_some_avg10
        ));
    }
    match probe.disk_busy_percent {
        Some(disk_busy) if disk_busy > thresholds.max_disk_busy_percent => {
            breaches.push(format!(
                "disk busy {disk_busy:.1}% > {:.1}%",
                thresholds.max_disk_busy_percent
            ));
        }
        None => {
            breaches.push("disk busy telemetry unavailable".to_owned());
        }
        Some(_) => {}
    }
    if probe.thermal_state.is_throttled() {
        breaches.push(format!(
            "thermal state is `{}` (throttled)",
            probe.thermal_state.label()
        ));
    }
}

/// Evaluates capabilities and quiet-host calm once per block with injected
/// probe, sleep, and elapsed-time closures (zero interaction mocks, zero
/// per-trial 3-second sleeps, zero silent noisy fallbacks).
///
/// # Errors
///
/// Returns [`HostError::UnsupportedOnOs`] on unsupported strict capabilities,
/// [`HostError::QuietWindowExpired`] when the quiet window expires without
/// settling, or any error surfaced by `next_probe`.
pub fn evaluate_block_start(
    capabilities: &HostCapabilities,
    request: &GateRequest,
    thresholds: &QuietThresholds,
    mut next_probe: impl FnMut() -> Result<HostProbe, HostError>,
    mut sleep_secs: impl FnMut(u64),
    elapsed_secs: impl Fn() -> u64,
) -> Result<GateDecision, HostError> {
    validate_capabilities(capabilities, request.page_cache, request.network_shaper)?;

    let core_assignment = plan_disjoint_cores(
        request.logical_cpus,
        capabilities.core_isolation,
        request.execution_class,
        &request.reserved_quiet_cores,
    );

    if request.execution_class == ExecutionClass::DevIsolated
        && request.workload_kind == WorkloadKind::DeterministicCounted
    {
        return Ok(GateDecision::Proceed {
            execution_class: ExecutionClass::DevIsolated,
            publishable: false,
            quiet_check_performed: false,
            core_assignment,
        });
    }

    let start = elapsed_secs();
    loop {
        let probe = next_probe()?;
        let breaches = evaluate_probe(&probe, request, thresholds);
        if breaches.is_empty() {
            return Ok(GateDecision::Proceed {
                execution_class: request.execution_class,
                publishable: request.execution_class.publishable(),
                quiet_check_performed: true,
                core_assignment,
            });
        }

        let waited = elapsed_secs().saturating_sub(start);
        if waited >= thresholds.max_wait_seconds {
            if request.allow_invalidated_artifact {
                return Ok(GateDecision::Invalidated {
                    status: HostFailureStatus::InvalidatedHost,
                    reasons: breaches,
                });
            }
            return Err(HostError::QuietWindowExpired {
                waited_secs: waited,
                reasons: breaches,
            });
        }

        let remaining = thresholds.max_wait_seconds.saturating_sub(waited);
        let pause = thresholds.poll_interval_seconds.min(remaining).max(1);
        sleep_secs(pause);
    }
}

/// Evaluates a mid-block or post-block [`HostProbe`] snapshot and propagates
/// `invalidated_host` onto `identity` if the quiet contract broke mid-block.
///
/// # Errors
///
/// Returns `(HostIdentity, HostError::InvalidatedHost)` with the identity card
/// already stamped `invalidated_host` and `publishable = false` so callers can
/// propagate it to every derived view or abort fail-closed.
pub fn evaluate_mid_block_breach(
    probe: &HostProbe,
    request: &GateRequest,
    thresholds: &QuietThresholds,
    identity: &HostIdentity,
) -> Result<(), Box<(HostIdentity, HostError)>> {
    let breaches = evaluate_probe(probe, request, thresholds);
    if breaches.is_empty() {
        return Ok(());
    }
    let invalidated = identity.invalidated(HostFailureStatus::InvalidatedHost);
    Err(Box::new((
        invalidated,
        HostError::InvalidatedHost { reasons: breaches },
    )))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;

    use crate::gate::{
        DerivedViewEnvelope, GateDecision, GateRequest, QuietThresholds, evaluate_block_start,
        evaluate_mid_block_breach, evaluate_probe, plan_disjoint_cores, validate_capabilities,
    };
    use crate::identity::{HostIdentity, HostIdentityBuildParams, HostSystemMetadata};
    use crate::types::{
        CoreIsolationMode, ExecutionClass, HostCapabilities, HostError, HostFailureStatus,
        HostProbe, NetworkShaperMode, OptimizationFlag, OptionalCapabilities,
        OptionalCapabilityState, PageCacheMode, PgoDisclosure, ThermalState,
        TransparentHugePagesState, WorkloadKind,
    };

    fn quiet_probe() -> HostProbe {
        HostProbe {
            cpu_idle_percent: Some(98.5),
            cpu_psi_some_avg10: Some(0.1),
            memory_psi_some_avg10: Some(0.0),
            memory_available_percent: Some(72.0),
            memory_pressure_critical: false,
            io_psi_some_avg10: Some(0.2),
            disk_busy_percent: Some(1.5),
            thermal_state: ThermalState::Nominal,
            reserved_cores_idle_percent: Some(99.0),
            thp_state: TransparentHugePagesState::Madvise,
            active_conflicting_processes: Vec::new(),
        }
    }

    fn linux_caps() -> HostCapabilities {
        HostCapabilities {
            os: "linux".to_owned(),
            core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
            can_evict_executable_page_cache: true,
            can_use_tc_netem: true,
            supports_uncached_data_reads: true,
            optional: OptionalCapabilities {
                perf_event_paranoid: OptionalCapabilityState::Unavailable {
                    reason: "paranoid=4".to_owned(),
                },
                cgroup_v2: OptionalCapabilityState::Available {
                    detail: "delegated".to_owned(),
                },
                tc_netem: OptionalCapabilityState::Unavailable {
                    reason: "no CAP_NET_ADMIN".to_owned(),
                },
                valgrind: OptionalCapabilityState::Unavailable {
                    reason: "not installed".to_owned(),
                },
                samply: OptionalCapabilityState::Unavailable {
                    reason: "not installed".to_owned(),
                },
            },
        }
    }

    fn macos_caps() -> HostCapabilities {
        HostCapabilities {
            os: "macos".to_owned(),
            core_isolation: CoreIsolationMode::BestEffortQos,
            can_evict_executable_page_cache: false,
            can_use_tc_netem: false,
            supports_uncached_data_reads: true,
            optional: OptionalCapabilities {
                perf_event_paranoid: OptionalCapabilityState::Unavailable {
                    reason: "linux only".to_owned(),
                },
                cgroup_v2: OptionalCapabilityState::Unavailable {
                    reason: "linux only".to_owned(),
                },
                tc_netem: OptionalCapabilityState::Unavailable {
                    reason: "linux only".to_owned(),
                },
                valgrind: OptionalCapabilityState::Unavailable {
                    reason: "unsupported on Apple Silicon".to_owned(),
                },
                samply: OptionalCapabilityState::Available {
                    detail: "0.13.1".to_owned(),
                },
            },
        }
    }

    fn strict_request() -> GateRequest {
        GateRequest {
            execution_class: ExecutionClass::StrictExclusive,
            workload_kind: WorkloadKind::TimedWall,
            page_cache: PageCacheMode::Cold,
            network_shaper: NetworkShaperMode::ProvingGroundUserSpace,
            logical_cpus: 16,
            reserved_quiet_cores: Vec::new(),
            allow_invalidated_artifact: false,
        }
    }

    #[test]
    fn strict_exclusive_proceeds_with_zero_sleep_when_host_is_quiet_and_disjoint_cores() {
        let slept = Cell::new(0u64);
        let decision = evaluate_block_start(
            &linux_caps(),
            &strict_request(),
            &QuietThresholds::default(),
            || Ok(quiet_probe()),
            |secs| slept.set(slept.get() + secs),
            || 0,
        )
        .expect("quiet host clears block immediately");

        assert_eq!(slept.get(), 0, "no per-trial or unnecessary quiet sleep");
        match decision {
            GateDecision::Proceed {
                execution_class,
                publishable,
                quiet_check_performed,
                core_assignment,
            } => {
                assert_eq!(execution_class, ExecutionClass::StrictExclusive);
                assert!(publishable);
                assert!(quiet_check_performed);
                let cores = core_assignment.expect("disjoint core assignment");
                assert_ne!(cores.proving_ground_cores, [] as [u32; 0]);
                assert_ne!(cores.tool_cores, [] as [u32; 0]);
                for pg in &cores.proving_ground_cores {
                    assert!(
                        !cores.tool_cores.contains(pg),
                        "Proving ground and tool cores must be disjoint"
                    );
                }
            }
            GateDecision::Invalidated { .. } => panic!("expected Proceed"),
        }
    }

    #[test]
    fn strict_exclusive_catches_cpu_memory_io_thermal_and_conflict_breaches() {
        let thresholds = QuietThresholds::default();
        let req = strict_request();

        let mut cpu_busy = quiet_probe();
        cpu_busy.cpu_idle_percent = Some(70.0);
        cpu_busy.cpu_psi_some_avg10 = Some(8.5);
        let cpu_breaches = evaluate_probe(&cpu_busy, &req, &thresholds);
        assert_eq!(cpu_breaches.len(), 2);

        let mut mem_busy = quiet_probe();
        mem_busy.memory_psi_some_avg10 = Some(4.0);
        mem_busy.memory_available_percent = Some(8.0);
        mem_busy.memory_pressure_critical = true;
        let mem_breaches = evaluate_probe(&mem_busy, &req, &thresholds);
        assert_eq!(mem_breaches.len(), 3);

        let mut io_thermal = quiet_probe();
        io_thermal.io_psi_some_avg10 = Some(5.0);
        io_thermal.disk_busy_percent = Some(35.0);
        io_thermal.thermal_state = ThermalState::Serious;
        io_thermal.active_conflicting_processes = vec!["cargo-nextest".to_owned()];
        let breaches = evaluate_probe(&io_thermal, &req, &thresholds);
        assert_eq!(breaches.len(), 4);
    }

    #[test]
    fn quiet_window_expiry_fails_closed_with_zero_silent_fallback() {
        let clock = Cell::new(0u64);
        let mut noisy = quiet_probe();
        noisy.disk_busy_percent = Some(42.0);

        let err = evaluate_block_start(
            &linux_caps(),
            &strict_request(),
            &QuietThresholds {
                max_wait_seconds: 15,
                poll_interval_seconds: 5,
                ..QuietThresholds::default()
            },
            || Ok(noisy.clone()),
            |secs| clock.set(clock.get() + secs),
            || clock.get(),
        )
        .expect_err("must fail closed on quiet-window expiry");

        assert_eq!(
            err.failure_status(),
            Some(HostFailureStatus::InvalidatedHost)
        );
        assert!(matches!(
            err,
            HostError::QuietWindowExpired {
                waited_secs: 15,
                ..
            }
        ));
    }

    #[test]
    fn dev_isolated_counted_skips_quiet_wait_and_marks_non_publishable() {
        let req = GateRequest {
            execution_class: ExecutionClass::DevIsolated,
            workload_kind: WorkloadKind::DeterministicCounted,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: NetworkShaperMode::None,
            logical_cpus: 32,
            reserved_quiet_cores: vec![28, 29, 30, 31],
            allow_invalidated_artifact: false,
        };
        let probes_called = Cell::new(0u32);
        let slept = Cell::new(0u64);

        let decision = evaluate_block_start(
            &linux_caps(),
            &req,
            &QuietThresholds::default(),
            || {
                probes_called.set(probes_called.get() + 1);
                Ok(quiet_probe())
            },
            |secs| slept.set(slept.get() + secs),
            || 0,
        )
        .expect("dev-isolated counted proceeds with 0s wait");

        assert_eq!(probes_called.get(), 0);
        assert_eq!(slept.get(), 0);
        assert!(matches!(
            decision,
            GateDecision::Proceed {
                execution_class: ExecutionClass::DevIsolated,
                publishable: false,
                quiet_check_performed: false,
                ..
            }
        ));
    }

    #[test]
    fn dev_isolated_wall_pins_reserved_cores_and_fails_closed_on_reserved_or_disk_breach() {
        let req = GateRequest {
            execution_class: ExecutionClass::DevIsolated,
            workload_kind: WorkloadKind::TimedWall,
            page_cache: PageCacheMode::Warm,
            network_shaper: NetworkShaperMode::None,
            logical_cpus: 32,
            reserved_quiet_cores: vec![28, 29, 30, 31],
            allow_invalidated_artifact: false,
        };

        // Other cores busy is tolerated when reserved cores and disk are quiet.
        let mut other_cores_busy = quiet_probe();
        other_cores_busy.cpu_idle_percent = Some(25.0);
        other_cores_busy.reserved_cores_idle_percent = Some(97.0);
        let ok = evaluate_block_start(
            &linux_caps(),
            &req,
            &QuietThresholds::default(),
            || Ok(other_cores_busy.clone()),
            |_| {},
            || 0,
        )
        .expect("dev-isolated wall proceeds when reserved cores and disk are calm");
        match ok {
            GateDecision::Proceed {
                publishable,
                core_assignment,
                ..
            } => {
                assert!(!publishable);
                let cores = core_assignment.expect("reserved cores planned");
                assert_eq!(cores.proving_ground_cores, vec![28]);
                assert_eq!(cores.tool_cores, vec![29, 30, 31]);
            }
            GateDecision::Invalidated { .. } => panic!("expected Proceed"),
        }

        // Reserved core busy or disk I/O breach STILL fails closed.
        let mut noisy_reserved = quiet_probe();
        noisy_reserved.reserved_cores_idle_percent = Some(60.0);
        noisy_reserved.disk_busy_percent = Some(25.0);
        let breaches = evaluate_probe(&noisy_reserved, &req, &QuietThresholds::default());
        assert_eq!(breaches.len(), 2);
    }

    #[test]
    fn unsupported_strict_capabilities_fail_closed_while_explicit_supported_modes_succeed() {
        let caps = macos_caps();

        let cold_err = validate_capabilities(&caps, PageCacheMode::Cold, NetworkShaperMode::None)
            .expect_err("cold page cache must fail closed on macOS");
        assert_eq!(
            cold_err.failure_status(),
            Some(HostFailureStatus::UnsupportedOnOs)
        );

        let netem_err =
            validate_capabilities(&caps, PageCacheMode::Warm, NetworkShaperMode::KernelTcNetem)
                .expect_err("tc netem must fail closed on macOS");
        assert_eq!(
            netem_err.failure_status(),
            Some(HostFailureStatus::UnsupportedOnOs)
        );

        // Supported explicit modes proceed even though optional capabilities are unavailable.
        validate_capabilities(
            &caps,
            PageCacheMode::Warm,
            NetworkShaperMode::ProvingGroundUserSpace,
        )
        .expect("warm + user-space shaper succeeds cleanly");
    }

    #[test]
    fn mandatory_none_telemetry_fails_closed_while_optional_linux_psi_none_passes() {
        let thresholds = QuietThresholds::default();

        // macOS / Windows probe with None for Linux-only PSI passes strict-exclusive.
        let mut non_linux_quiet = quiet_probe();
        non_linux_quiet.cpu_psi_some_avg10 = None;
        non_linux_quiet.memory_psi_some_avg10 = None;
        non_linux_quiet.io_psi_some_avg10 = None;
        assert_eq!(
            evaluate_probe(&non_linux_quiet, &strict_request(), &thresholds),
            Vec::<String>::new()
        );

        // Missing mandatory telemetry in strict-exclusive must fail closed.
        let mut missing_strict = non_linux_quiet.clone();
        missing_strict.cpu_idle_percent = None;
        missing_strict.memory_available_percent = None;
        missing_strict.disk_busy_percent = None;
        let strict_breaches = evaluate_probe(&missing_strict, &strict_request(), &thresholds);
        assert_eq!(strict_breaches.len(), 3);

        // DevIsolated TimedWall with missing reserved telemetry or empty reserved cores fails closed.
        let empty_dev_req = GateRequest {
            execution_class: ExecutionClass::DevIsolated,
            workload_kind: WorkloadKind::TimedWall,
            page_cache: PageCacheMode::Warm,
            network_shaper: NetworkShaperMode::None,
            logical_cpus: 16,
            reserved_quiet_cores: Vec::new(),
            allow_invalidated_artifact: false,
        };
        let mut missing_dev = non_linux_quiet;
        missing_dev.reserved_cores_idle_percent = None;
        missing_dev.disk_busy_percent = None;
        let dev_breaches = evaluate_probe(&missing_dev, &empty_dev_req, &thresholds);
        assert_eq!(dev_breaches.len(), 3);
        assert!(
            plan_disjoint_cores(
                16,
                CoreIsolationMode::LinuxCgroupCpuset,
                ExecutionClass::DevIsolated,
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn mid_block_breach_propagates_invalidated_host_to_every_derived_view() {
        let identity = HostIdentity::from_parts(
            HostSystemMetadata {
                hardware: "Test Host".to_owned(),
                os: "Linux".to_owned(),
                kernel: "6.8.0".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "EPYC".to_owned(),
                cpu_stepping: None,
                cpu_microcode: None,
                logical_cpus: 16,
                physical_memory_bytes: None,
                smt_enabled: Some(true),
                numa_nodes: None,
                cpu_governor: None,
                turbo_enabled: Some(false),
                hostname: None,
                captured_at: None,
                transient_notes: BTreeMap::new(),
            },
            linux_caps(),
            TransparentHugePagesState::Madvise,
            HostIdentityBuildParams {
                allocator: "mimalloc".to_owned(),
                build_profile: "release".to_owned(),
                pgo: PgoDisclosure::Disabled,
                symbol_ordering: OptimizationFlag::Disabled,
                pinned_versions: BTreeMap::new(),
                execution_class: ExecutionClass::StrictExclusive,
                core_assignment: plan_disjoint_cores(
                    16,
                    CoreIsolationMode::LinuxCgroupCpuset,
                    ExecutionClass::StrictExclusive,
                    &[],
                ),
                page_cache_mode: PageCacheMode::Cold,
                network_shaper_mode: NetworkShaperMode::ProvingGroundUserSpace,
                reproduction_command: "goodfetch-bench run".to_owned(),
            },
        );

        let mut mid_breach = quiet_probe();
        mid_breach.thermal_state = ThermalState::Critical;
        let boxed = evaluate_mid_block_breach(
            &mid_breach,
            &strict_request(),
            &QuietThresholds::default(),
            &identity,
        )
        .expect_err("mid-block thermal breach must invalidate");
        let (invalidated_identity, err) = *boxed;

        assert_eq!(
            err.failure_status(),
            Some(HostFailureStatus::InvalidatedHost)
        );
        let raw_view = DerivedViewEnvelope::new("raw", invalidated_identity.clone(), 1234u64);
        let cost_view = DerivedViewEnvelope::new("cost", invalidated_identity, "$0.02");
        for view_id in [&raw_view.identity, &cost_view.identity] {
            assert!(!view_id.is_publishable());
            assert_eq!(
                view_id.host_status,
                Some(HostFailureStatus::InvalidatedHost)
            );
        }
        let wrapped = DerivedViewEnvelope::new("per_verified", identity.clone(), 42u64)
            .with_invalidated_host();
        assert_eq!(
            wrapped.identity.host_status,
            Some(HostFailureStatus::InvalidatedHost)
        );
        assert!(!wrapped.identity.is_publishable());

        let net_wrapped =
            DerivedViewEnvelope::new("per_verified", identity, 42u64).with_invalidated_network();
        assert_eq!(
            net_wrapped.identity.host_status,
            Some(HostFailureStatus::InvalidatedNetwork)
        );
        assert!(!net_wrapped.identity.is_publishable());
    }
}
