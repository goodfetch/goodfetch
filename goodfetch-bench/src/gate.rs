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

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::identity::HostIdentity;
use crate::types::{
    CoreAssignment, CoreIsolationMode, CpuTopology, ExecutionClass, HostCapabilities, HostError,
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

/// Computes a disjoint three-way core assignment for the Proving ground,
/// measured tool (SUT), and harness load generator using a synthetic non-SMT
/// single-NUMA topology of `logical_cpus` cores.
///
/// Prefer [`plan_three_way_cores`] whenever a live [`CpuTopology`] is available
/// so SMT siblings and NUMA nodes are respected.
#[must_use]
pub fn plan_disjoint_cores(
    logical_cpus: usize,
    isolation: CoreIsolationMode,
    execution_class: ExecutionClass,
    reserved_quiet_cores: &[u32],
) -> Option<CoreAssignment> {
    let topology = CpuTopology::synthetic_linear(logical_cpus);
    plan_three_way_cores(&topology, isolation, execution_class, reserved_quiet_cores)
}

/// Computes an SMT- and NUMA-aware three-way disjoint physical core assignment
/// separating the Proving ground server, the measured tool (SUT), and the
/// harness load generator with zero SMT sibling-thread overlap (#4690).
///
/// Every assigned CPU is the primary logical thread of a distinct physical core:
/// - On multi-NUMA `strict-exclusive` hosts, the SUT (`tool_cores`) is kept on
///   a single NUMA node while Proving ground and harness cores are placed on
///   other NUMA node(s) whenever sufficient physical cores exist.
/// - On single-NUMA `strict-exclusive` hosts with `>= 3` physical cores, all
///   three roles receive non-empty disjoint physical core sets.
/// - Under `dev-isolated`, any SMT sibling threads present in
///   `reserved_quiet_cores` are collapsed to one physical core so sibling
///   overlap is impossible even when callers pass adjacent logical CPUs.
#[must_use]
pub fn plan_three_way_cores(
    topology: &CpuTopology,
    isolation: CoreIsolationMode,
    execution_class: ExecutionClass,
    reserved_quiet_cores: &[u32],
) -> Option<CoreAssignment> {
    match execution_class {
        ExecutionClass::StrictExclusive => plan_strict_three_way_cores(topology, isolation),
        ExecutionClass::DevIsolated => {
            plan_dev_isolated_three_way_cores(topology, isolation, reserved_quiet_cores)
        }
    }
}

fn plan_strict_three_way_cores(
    topology: &CpuTopology,
    isolation: CoreIsolationMode,
) -> Option<CoreAssignment> {
    let n = topology.physical_cores.len();
    if n < 2 {
        return None;
    }
    if n == 2 {
        return Some(CoreAssignment {
            proving_ground_cores: vec![topology.physical_cores[0].primary_cpu],
            tool_cores: vec![topology.physical_cores[1].primary_cpu],
            harness_cores: Vec::new(),
            mode: isolation,
        });
    }

    let mut by_numa: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for core in &topology.physical_cores {
        by_numa
            .entry(core.numa_node)
            .or_default()
            .push(core.primary_cpu);
    }

    if by_numa.len() >= 2 {
        // Place SUT (`tool_cores`) on the largest NUMA node (lowest node ID on tie)
        // and isolate Proving ground + harness on the remaining NUMA node(s).
        let mut best_node = 0u32;
        let mut best_len = 0usize;
        for (&node, cpus) in &by_numa {
            if cpus.len() > best_len {
                best_len = cpus.len();
                best_node = node;
            }
        }
        let tool_node_cpus = by_numa.remove(&best_node).unwrap_or_default();
        let remote_cpus: Vec<u32> = by_numa.into_values().flatten().collect();

        if remote_cpus.len() >= 2 && !tool_node_cpus.is_empty() {
            let harness_count = (remote_cpus.len() / 3).clamp(1, 2);
            let pg_count = (remote_cpus.len() - harness_count).clamp(1, 4);
            return Some(CoreAssignment {
                proving_ground_cores: remote_cpus[..pg_count].to_vec(),
                tool_cores: tool_node_cpus,
                harness_cores: remote_cpus[pg_count..pg_count + harness_count].to_vec(),
                mode: isolation,
            });
        }
        if remote_cpus.len() == 1 && tool_node_cpus.len() >= 2 {
            return Some(CoreAssignment {
                proving_ground_cores: remote_cpus,
                harness_cores: vec![tool_node_cpus[0]],
                tool_cores: tool_node_cpus[1..].to_vec(),
                mode: isolation,
            });
        }
    }

    let primary_cpus: Vec<u32> = topology
        .physical_cores
        .iter()
        .map(|c| c.primary_cpu)
        .collect();
    let pg_count = (n / 4).clamp(1, 4).min(n - 2);
    let remaining_after_pg = n - pg_count;
    let harness_count = (remaining_after_pg / 6)
        .clamp(1, 2)
        .min(remaining_after_pg - 1);
    let proving_ground_cores = primary_cpus[..pg_count].to_vec();
    let harness_cores = primary_cpus[pg_count..pg_count + harness_count].to_vec();
    let tool_cores = primary_cpus[pg_count + harness_count..].to_vec();
    Some(CoreAssignment {
        proving_ground_cores,
        tool_cores,
        harness_cores,
        mode: isolation,
    })
}

fn plan_dev_isolated_three_way_cores(
    topology: &CpuTopology,
    isolation: CoreIsolationMode,
    reserved_quiet_cores: &[u32],
) -> Option<CoreAssignment> {
    if reserved_quiet_cores.is_empty() {
        return None;
    }

    let mut seen_physical = BTreeSet::new();
    let mut seen_unmapped = BTreeSet::new();
    let mut selected = Vec::new();
    for &cpu in reserved_quiet_cores {
        if let Some(phys_idx) = topology.physical_core_index_for_cpu(cpu) {
            if seen_physical.insert(phys_idx) {
                selected.push(cpu);
            }
        } else if seen_unmapped.insert(cpu) {
            selected.push(cpu);
        }
    }

    match selected.as_slice() {
        [] => None,
        [only] => Some(CoreAssignment {
            proving_ground_cores: Vec::new(),
            tool_cores: vec![*only],
            harness_cores: Vec::new(),
            mode: isolation,
        }),
        [pg, tool] => Some(CoreAssignment {
            proving_ground_cores: vec![*pg],
            tool_cores: vec![*tool],
            harness_cores: Vec::new(),
            mode: isolation,
        }),
        [pg, harness, tool @ ..] => Some(CoreAssignment {
            proving_ground_cores: vec![*pg],
            tool_cores: tool.to_vec(),
            harness_cores: vec![*harness],
            mode: isolation,
        }),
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
    next_probe: impl FnMut() -> Result<HostProbe, HostError>,
    sleep_secs: impl FnMut(u64),
    elapsed_secs: impl Fn() -> u64,
) -> Result<GateDecision, HostError> {
    evaluate_block_start_with_topology(
        capabilities,
        request,
        None,
        thresholds,
        next_probe,
        sleep_secs,
        elapsed_secs,
    )
}

/// Evaluates capabilities, SMT/NUMA three-way core assignment, and quiet-host
/// calm once per block (#4690).
///
/// When `topology` is `Some`, uses [`plan_three_way_cores`] to prevent SMT
/// sibling overlap and respect NUMA node boundaries; otherwise falls back to
/// [`plan_disjoint_cores`].
///
/// # Errors
///
/// Returns [`HostError::UnsupportedOnOs`] on unsupported strict capabilities,
/// [`HostError::QuietWindowExpired`] when the quiet window expires without
/// settling, or any error surfaced by `next_probe`.
pub fn evaluate_block_start_with_topology(
    capabilities: &HostCapabilities,
    request: &GateRequest,
    topology: Option<&CpuTopology>,
    thresholds: &QuietThresholds,
    mut next_probe: impl FnMut() -> Result<HostProbe, HostError>,
    mut sleep_secs: impl FnMut(u64),
    elapsed_secs: impl Fn() -> u64,
) -> Result<GateDecision, HostError> {
    validate_capabilities(capabilities, request.page_cache, request.network_shaper)?;

    let core_assignment = topology.map_or_else(
        || {
            plan_disjoint_cores(
                request.logical_cpus,
                capabilities.core_isolation,
                request.execution_class,
                &request.reserved_quiet_cores,
            )
        },
        |topo| {
            plan_three_way_cores(
                topo,
                capabilities.core_isolation,
                request.execution_class,
                &request.reserved_quiet_cores,
            )
        },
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
/// Expects a mid-block probe from [`crate::HostBackend::probe_mid_block`],
/// where OS-supported cgroup-scoped CPU and I/O PSI measure external host
/// cgroups outside the harness's own `goodfetch-{bench,warm}-*` SUT scopes
/// (#4743). Both scoped `cpu_psi_some_avg10` and `io_psi_some_avg10` remain
/// strictly enforced alongside `cpu_idle_percent`, `memory_psi_some_avg10`,
/// `memory_available_percent`, `disk_busy_percent`, `thermal_state`,
/// `active_conflicting_processes`, and `reserved_cores_idle_percent` so genuine
/// external contention trips `invalidated_host` while SUT-induced pressure
/// passes. Block-start evaluation (`evaluate_block_start*`) uses full host-wide
/// probes unchanged.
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
        evaluate_mid_block_breach, evaluate_probe, plan_disjoint_cores, plan_three_way_cores,
        validate_capabilities,
    };
    use crate::identity::{HostIdentity, HostIdentityBuildParams, HostSystemMetadata};
    use crate::types::{
        CoreIsolationMode, CpuTopology, ExecutionClass, HostCapabilities, HostError,
        HostFailureStatus, HostProbe, NetworkShaperMode, OptimizationFlag, OptionalCapabilities,
        OptionalCapabilityState, PageCacheMode, PgoDisclosure, PhysicalCore, ThermalState,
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
                assert_eq!(cores.harness_cores, vec![29]);
                assert_eq!(cores.tool_cores, vec![30, 31]);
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
        let identity = test_strict_identity();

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

    #[test]
    fn three_way_core_planner_eliminates_smt_sibling_overlap_on_strided_and_contiguous_hosts() {
        // 16 physical cores, 32 logical CPUs with strided SMT siblings (0,16), (1,17), ..., (15,31).
        let strided = CpuTopology::from_physical_cores(
            (0..16u32)
                .map(|c| PhysicalCore {
                    numa_node: 0,
                    package_id: 0,
                    core_id: c,
                    primary_cpu: c,
                    thread_siblings: vec![c, c + 16],
                })
                .collect(),
        );
        let assigned = plan_three_way_cores(
            &strided,
            CoreIsolationMode::LinuxCgroupCpuset,
            ExecutionClass::StrictExclusive,
            &[],
        )
        .expect("three-way strided SMT assignment");

        assert_eq!(assigned.proving_ground_cores, vec![0, 1, 2, 3]);
        assert_eq!(assigned.harness_cores, vec![4, 5]);
        assert_eq!(
            assigned.tool_cores,
            vec![6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );
        assert_eq!(
            assigned
                .proving_ground_workers()
                .map(std::num::NonZeroUsize::get),
            Some(4)
        );
        assert!(assigned.is_three_way_disjoint());
        strided
            .verify_three_way_disjoint(&assigned)
            .expect("zero SMT sibling overlap on strided host");

        // Contiguous SMT siblings (0,1), (2,3), ..., (30,31) (like AMD EPYC CCX53).
        let contiguous = CpuTopology::from_physical_cores(
            (0..16u32)
                .map(|c| PhysicalCore {
                    numa_node: 0,
                    package_id: 0,
                    core_id: c,
                    primary_cpu: c * 2,
                    thread_siblings: vec![c * 2, c * 2 + 1],
                })
                .collect(),
        );
        let assigned_contig = plan_three_way_cores(
            &contiguous,
            CoreIsolationMode::LinuxCgroupCpuset,
            ExecutionClass::StrictExclusive,
            &[],
        )
        .expect("three-way contiguous SMT assignment");

        assert_eq!(assigned_contig.proving_ground_cores, vec![0, 2, 4, 6]);
        assert_eq!(assigned_contig.harness_cores, vec![8, 10]);
        assert_eq!(
            assigned_contig.tool_cores,
            vec![12, 14, 16, 18, 20, 22, 24, 26, 28, 30]
        );
        contiguous
            .verify_three_way_disjoint(&assigned_contig)
            .expect("zero SMT sibling overlap on contiguous SMT host");

        // DevIsolated deduplicates SMT siblings in reserved_quiet_cores so sibling pair (0,1)
        // never splits across Proving ground and tool.
        let dev_collapsed = plan_three_way_cores(
            &contiguous,
            CoreIsolationMode::LinuxCgroupCpuset,
            ExecutionClass::DevIsolated,
            &[0, 1, 2, 3, 4, 5],
        )
        .expect("dev-isolated with sibling pairs");
        assert_eq!(dev_collapsed.proving_ground_cores, vec![0]);
        assert_eq!(dev_collapsed.harness_cores, vec![2]);
        assert_eq!(dev_collapsed.tool_cores, vec![4]);
        contiguous
            .verify_three_way_disjoint(&dev_collapsed)
            .expect("dev-isolated must have zero SMT sibling overlap");
    }

    #[test]
    fn three_way_core_planner_separates_sut_onto_dedicated_numa_node() {
        // 2 NUMA nodes x 4 physical cores (8 logical CPUs per node, 2-way SMT).
        let mut cores = Vec::new();
        for node in 0..2u32 {
            for local in 0..4u32 {
                let primary = node * 8 + local * 2;
                cores.push(PhysicalCore {
                    numa_node: node,
                    package_id: node,
                    core_id: local,
                    primary_cpu: primary,
                    thread_siblings: vec![primary, primary + 1],
                });
            }
        }
        let topo = CpuTopology::from_physical_cores(cores);
        let assigned = plan_three_way_cores(
            &topo,
            CoreIsolationMode::LinuxCgroupCpuset,
            ExecutionClass::StrictExclusive,
            &[],
        )
        .expect("NUMA three-way assignment");

        // Node 0 -> SUT (`tool_cores`), Node 1 -> Proving ground + harness.
        assert_eq!(assigned.tool_cores, vec![0, 2, 4, 6]);
        assert_eq!(assigned.proving_ground_cores, vec![8, 10, 12]);
        assert_eq!(assigned.harness_cores, vec![14]);
        topo.verify_three_way_disjoint(&assigned)
            .expect("NUMA assignment has zero overlap");
    }

    fn test_strict_identity() -> HostIdentity {
        HostIdentity::from_parts(
            HostSystemMetadata {
                hardware: "Test Host".to_owned(),
                os: "Linux".to_owned(),
                kernel: "6.12.0".to_owned(),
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
                reproduction_command: "goodfetch-bench compare".to_owned(),
            },
        )
    }

    #[test]
    fn mid_block_ignores_self_induced_cpu_psi_ema_while_enforcing_all_other_checks_and_block_start()
    {
        let thresholds = QuietThresholds::default();
        let request = strict_request();
        let identity = test_strict_identity();

        // (a) Mid-block passes when self-induced CPU & I/O PSI have been scoped
        //     out by `HostBackend::probe_mid_block` (external PSI <= 2.0%).
        let mut scoped_quiet = quiet_probe();
        scoped_quiet.cpu_psi_some_avg10 = Some(0.0);
        scoped_quiet.io_psi_some_avg10 = Some(0.0);
        evaluate_mid_block_breach(&scoped_quiet, &request, &thresholds, &identity)
            .expect("mid-block check must pass when scoped external CPU and I/O PSI are quiet");

        // (b) Mid-block fails closed on external scoped CPU PSI > 2.0% and I/O PSI > 2.0%,
        //     as well as every other quiet-host signal.
        let mut external_cpu_psi = quiet_probe();
        external_cpu_psi.cpu_psi_some_avg10 = Some(2.5);
        let cpu_err =
            evaluate_mid_block_breach(&external_cpu_psi, &request, &thresholds, &identity)
                .expect_err("mid-block must fail closed on external scoped cpu_psi_some_avg10");
        assert!(
            cpu_err.1.to_string().contains("CPU PSI some avg10"),
            "mid-block refusal must name CPU PSI breach: {}",
            cpu_err.1
        );

        let mut low_idle = quiet_probe();
        low_idle.cpu_idle_percent = Some(82.0);
        assert!(
            evaluate_mid_block_breach(&low_idle, &request, &thresholds, &identity).is_err(),
            "mid-block must still fail closed on cpu_idle_percent"
        );

        let mut high_disk = quiet_probe();
        high_disk.disk_busy_percent = Some(25.0);
        assert!(
            evaluate_mid_block_breach(&high_disk, &request, &thresholds, &identity).is_err(),
            "mid-block must still fail closed on disk_busy_percent"
        );

        let mut high_mem_psi = quiet_probe();
        high_mem_psi.memory_psi_some_avg10 = Some(2.5);
        assert!(
            evaluate_mid_block_breach(&high_mem_psi, &request, &thresholds, &identity).is_err(),
            "mid-block must still fail closed on memory_psi_some_avg10"
        );

        let mut high_io_psi = quiet_probe();
        high_io_psi.io_psi_some_avg10 = Some(3.0);
        let io_err = evaluate_mid_block_breach(&high_io_psi, &request, &thresholds, &identity)
            .expect_err("mid-block must fail closed on external scoped io_psi_some_avg10");
        assert!(
            io_err.1.to_string().contains("disk I/O PSI some avg10"),
            "mid-block refusal must name I/O PSI breach: {}",
            io_err.1
        );

        let mut throttled = quiet_probe();
        throttled.thermal_state = ThermalState::Serious;
        assert!(
            evaluate_mid_block_breach(&throttled, &request, &thresholds, &identity).is_err(),
            "mid-block must still fail closed on thermal_state"
        );

        let mut conflicting = quiet_probe();
        conflicting.active_conflicting_processes = vec!["cargo".to_owned()];
        assert!(
            evaluate_mid_block_breach(&conflicting, &request, &thresholds, &identity).is_err(),
            "mid-block must still fail closed on active_conflicting_processes"
        );

        // (c) evaluate_block_start STILL strictly rejects cpu_psi_some_avg10 > 2.0%.
        let block_start_thresholds = QuietThresholds {
            max_wait_seconds: 0,
            ..QuietThresholds::default()
        };
        let err = evaluate_block_start(
            &linux_caps(),
            &request,
            &block_start_thresholds,
            || Ok(external_cpu_psi.clone()),
            |_| {},
            || 0,
        )
        .expect_err("evaluate_block_start must still enforce cpu_psi_some_avg10 <= 2.0%");
        assert!(
            err.to_string().contains("CPU PSI some avg10"),
            "block-start refusal must name CPU PSI breach: {err}"
        );
    }
}
