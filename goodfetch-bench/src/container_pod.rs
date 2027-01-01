//! Reusable container-only `AGPL-3.0` pod lifecycle, completeness verification,
//! and full pod/cgroup `sum(PSS)` + monotonic CPU telemetry accounting
//! (spec `#4667`, tickets `#4672`, `#4744`, ADR 0018, ADR 0025).
//!
//! Enforces strict out-of-process container isolation for `AGPL-3.0` comparators
//! (`firecrawl-local`, `lightpanda`, `webclaw`, and full self-hosted `firecrawl`)
//! and ensures every auxiliary/sidecar container in the pod (for example Redis,
//! PostgreSQL, RabbitMQ, or browser workers) is accounted for alongside the
//! primary service, with explicit fail-closed checks for missing required
//! services and omitted child containers.
//!
//! Size: one concern — container-only pod inspection, completeness/omitted-child
//! verification, Linux `/proc` and cgroup v2 `sum(PSS)` + monotonic CPU
//! accounting, and unit tests.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench inspects container runtimes and reads Linux /proc and cgroup telemetry synchronously (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
#[cfg(target_os = "linux")]
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::competitor::{
    ContainerScaffoldManifest, ContainerServiceRole, ContainerServiceSpec,
    resolve_executable_on_path,
};
pub use crate::platform::linux::proc_metrics::parse_proc_stat_cpu_and_starttime;
use crate::types::{CpuUsage, MemorySample, Metric, ProcessTreeUsage};

/// Label key stamped on every benchmark container pod so the harness can
/// independently verify zero surviving containers after teardown.
pub const BENCH_POD_RUN_LABEL: &str = "goodfetch.bench.run";

/// Label key tagging containers with their logical benchmark pod name so both
/// Podman and Docker teardown can locate and remove all pod containers.
pub const BENCH_POD_NAME_LABEL: &str = "goodfetch.bench.pod";

/// Environment variable passed to container-scaffold adapters carrying the
/// unique per-validation run label value.
pub const BENCH_POD_RUN_ENV: &str = "GOODFETCH_BENCH_RUN_LABEL";

/// Supported OCI container runtime CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContainerRuntime {
    /// Rootless or rootful `podman`.
    Podman,
    /// `docker` CLI.
    Docker,
}

impl ContainerRuntime {
    /// Executable name on `PATH`.
    #[must_use]
    pub const fn binary(self) -> &'static str {
        match self {
            Self::Podman => "podman",
            Self::Docker => "docker",
        }
    }
}

/// Detects an available OCI container runtime on `PATH`, preferring rootless `podman`.
#[must_use]
pub fn detect_container_runtime() -> Option<ContainerRuntime> {
    if resolve_executable_on_path("podman").is_some() {
        Some(ContainerRuntime::Podman)
    } else if resolve_executable_on_path("docker").is_some() {
        Some(ContainerRuntime::Docker)
    } else {
        None
    }
}

/// Source of CPU accounting for one container sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CpuAccountingSource {
    /// Dedicated Linux cgroup v2 leaf (`cpu.stat`).
    DedicatedCgroupV2,
    /// Container PID namespace + descendant process tree (`/proc/<pid>/stat`).
    ProcPidNamespace,
}

/// Observed metadata for one container inside a pod.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodContainerInfo {
    /// Full container ID.
    pub id: String,
    /// Container name.
    pub name: String,
    /// Runtime state (e.g. `"running"`, `"exited"`).
    pub state: String,
    /// Host PID of container init process (`0` when stopped).
    pub pid: u32,
    /// Cgroup path reported by the runtime, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_path: Option<String>,
    /// Whether this container is the pod's pause/infra container.
    #[serde(default)]
    pub is_infra: bool,
    /// Pinned image digest reported by the runtime, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
}

/// Point-in-time resource snapshot for a single container.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContainerSample {
    /// Container name.
    pub container_name: String,
    /// Container ID.
    pub container_id: String,
    /// Service role (`primary` or `sidecar`).
    pub role: ContainerServiceRole,
    /// Observed image digest, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    /// Deduplicated host PIDs observed inside this container.
    pub pids: BTreeSet<u32>,
    /// Sum of proportional set size (`sum(PSS)`) in bytes across all container PIDs.
    pub sum_pss_bytes: u64,
    /// Sum of unique set size (`Private_Clean + Private_Dirty`) in bytes.
    pub sum_uss_bytes: u64,
    /// Sum of resident set size (`RSS`) in bytes.
    pub rss_bytes: u64,
    /// Cgroup v2 `memory.current` when container owns a dedicated cgroup leaf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_working_set_bytes: Option<u64>,
    /// Cgroup v2 `memory.peak` when container owns a dedicated cgroup leaf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_peak_bytes: Option<u64>,
    /// Cumulative user CPU seconds measured for this container.
    pub cpu_user_seconds: f64,
    /// Cumulative system CPU seconds measured for this container.
    pub cpu_system_seconds: f64,
    /// Telemetry source used for CPU accounting.
    pub cpu_source: CpuAccountingSource,
}

/// Finalized per-container resource summary across a trial window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContainerResourceSummary {
    /// Container or service name.
    pub name: String,
    /// Role (`primary` or `sidecar`).
    pub role: ContainerServiceRole,
    /// Executable invoked inside the container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    /// Image digest observed or declared for this container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    /// Peak `sum(PSS)` in bytes observed for this container.
    pub peak_sum_pss_bytes: u64,
    /// Peak `sum(USS)` in bytes observed for this container.
    #[serde(default)]
    pub peak_sum_uss_bytes: u64,
    /// Monotonic user CPU seconds attributed to this container during the window.
    pub cpu_user_seconds: f64,
    /// Monotonic system CPU seconds attributed to this container during the window.
    pub cpu_system_seconds: f64,
    /// Monotonic total CPU seconds (`user + system`) attributed to this container.
    pub cpu_total_seconds: f64,
    /// Distinct host PIDs observed inside this container.
    pub processes_observed: u32,
    /// Telemetry source used for CPU accounting.
    pub cpu_source: CpuAccountingSource,
}

/// Complete pod completeness audit report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodCompletenessReport {
    /// Declared service names from `competitor.toml`.
    pub declared_services: Vec<String>,
    /// All non-infra containers observed in the running pod.
    pub observed_containers: Vec<String>,
    /// Containers included in resource accounting.
    pub accounted_containers: Vec<String>,
    /// Required services absent from the running pod (must be empty).
    pub missing_required_services: Vec<String>,
    /// Running non-infra containers omitted from accounting (must be empty).
    pub omitted_children: Vec<String>,
}

/// Structured container pod evidence emitted by container-only HTTP scaffolds
/// inside `AdapterTrialOutput.container_pod` (`#4672`, `#4744`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContainerPodEvidence {
    /// Deployment shape matching `competitor.toml` (`standalone-zero-db-local`, etc.).
    pub deployment_shape: String,
    /// Unique pod name created for the trial or warm session.
    pub pod_name: String,
    /// Primary executable invoked inside the primary container.
    pub executable: String,
    /// Pinned image digest of the primary container.
    pub image_digest: String,
    /// Effective runtime options active during the run.
    #[serde(default)]
    pub effective_options: BTreeMap<String, String>,
    /// Hosted-only features explicitly marked unavailable to local comparison.
    #[serde(default)]
    pub unavailable_hosted_features: Vec<String>,
    /// Names of all non-infra containers accounted for in the pod.
    #[serde(default)]
    pub accounted_containers: Vec<String>,
    /// Any child containers detected in the pod that were omitted from accounting (must be empty).
    #[serde(default)]
    pub omitted_children: Vec<String>,
    /// Any declared required services missing from the pod (must be empty unless disclosed).
    #[serde(default)]
    pub missing_required_services: Vec<String>,
    /// Per-container telemetry breakdown keyed by service name.
    #[serde(default)]
    pub per_container: BTreeMap<String, ContainerResourceSummary>,
    /// Pod-wide peak `sum(PSS)` in bytes summed simultaneously across primary + all sidecars.
    pub total_peak_sum_pss_bytes: u64,
    /// Pod-wide integrated memory usage in `GB·s`.
    #[serde(default)]
    pub total_ram_gb_seconds: f64,
    /// Pod-wide monotonic user CPU seconds across primary + all sidecars.
    pub total_cpu_user_seconds: f64,
    /// Pod-wide monotonic system CPU seconds across primary + all sidecars.
    pub total_cpu_system_seconds: f64,
    /// Pod-wide monotonic total CPU seconds across primary + all sidecars.
    pub total_cpu_total_seconds: f64,
    /// Total distinct host PIDs observed across the entire pod.
    pub total_processes_observed: u32,
    /// Number of memory samples collected across the trial window.
    #[serde(default)]
    pub memory_samples: u64,
    /// Surviving container count reported after teardown (`0` required).
    #[serde(default)]
    pub surviving_containers: u32,
}

/// Typed errors returned by container pod inspection and telemetry accounting.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ContainerPodError {
    /// No supported container runtime (`podman` or `docker`) is installed.
    #[error("no container runtime (`podman` or `docker`) found on PATH")]
    RuntimeUnavailable,
    /// Container runtime CLI invocation failed.
    #[error("container runtime `{runtime}` failed ({action}): {detail}")]
    CommandFailed {
        runtime: String,
        action: String,
        detail: String,
    },
    /// Failed parsing JSON output from the container runtime.
    #[error("parsing container runtime output ({action}): {detail}")]
    ParseFailed { action: String, detail: String },
    /// One or more required services declared in `competitor.toml` are missing from the pod.
    #[error("missing required pod service(s): {}", missing.join(", "))]
    MissingRequiredService {
        /// Names of missing required services.
        missing: Vec<String>,
    },
    /// One or more running child containers in the pod were omitted from telemetry accounting.
    #[error("omitted child container(s) not charged in pod accounting: {}", omitted.join(", "))]
    OmittedChildContainer {
        /// Names/IDs of omitted child containers.
        omitted: Vec<String>,
    },
    /// One or more child PIDs inside a container's namespace/cgroup were omitted from accounting.
    #[error("omitted child pid(s) not charged in container accounting: {omitted:?}")]
    OmittedChildPids {
        /// Host PIDs omitted from accounting.
        omitted: Vec<u32>,
    },
    /// A pod sample would have double-counted one process or cgroup.
    #[error("overlapping service accounting for `{service}`")]
    OverlappingServices {
        /// Service whose process set overlaps existing accounting.
        service: String,
    },
}

/// Checks whether a container name matches a declared service name (exact match
/// or `<pod_prefix>-<service_name>` suffix).
#[must_use]
pub fn container_matches_service(container_name: &str, service_name: &str) -> bool {
    container_name == service_name
        || container_name
            .strip_suffix(service_name)
            .is_some_and(|prefix| prefix.ends_with('-') || prefix.ends_with('_'))
}

/// Verifies that every declared required service is running in `observed` and
/// that zero running non-infra child containers in `observed` were omitted from
/// `accounted_names_or_ids`.
///
/// # Errors
///
/// Returns [`ContainerPodError::MissingRequiredService`] if any required service
/// is absent, or [`ContainerPodError::OmittedChildContainer`] if any running
/// non-infra container in the pod was omitted from accounting.
pub fn verify_pod_completeness(
    declared_services: &[ContainerServiceSpec],
    observed: &[PodContainerInfo],
    accounted_names_or_ids: &BTreeSet<String>,
) -> Result<PodCompletenessReport, ContainerPodError> {
    let workload_containers: Vec<&PodContainerInfo> = observed
        .iter()
        .filter(|c| !c.is_infra && c.state.eq_ignore_ascii_case("running"))
        .collect();

    let mut missing_required_services = Vec::new();
    for svc in declared_services.iter().filter(|s| s.required) {
        let present = workload_containers
            .iter()
            .any(|c| container_matches_service(&c.name, &svc.name));
        if !present {
            missing_required_services.push(svc.name.clone());
        }
    }

    let mut omitted_children = Vec::new();
    for container in &workload_containers {
        let matched_service = declared_services
            .iter()
            .find(|s| container_matches_service(&container.name, &s.name))
            .map(|s| s.name.as_str());
        let is_accounted = accounted_names_or_ids.contains(&container.id)
            || accounted_names_or_ids.contains(&container.name)
            || matched_service.is_some_and(|svc| accounted_names_or_ids.contains(svc));
        if !is_accounted {
            omitted_children.push(container.name.clone());
        }
    }

    if !missing_required_services.is_empty() {
        return Err(ContainerPodError::MissingRequiredService {
            missing: missing_required_services,
        });
    }
    if !omitted_children.is_empty() {
        return Err(ContainerPodError::OmittedChildContainer {
            omitted: omitted_children,
        });
    }

    Ok(PodCompletenessReport {
        declared_services: declared_services.iter().map(|s| s.name.clone()).collect(),
        observed_containers: workload_containers.iter().map(|c| c.name.clone()).collect(),
        accounted_containers: accounted_names_or_ids.iter().cloned().collect(),
        missing_required_services,
        omitted_children,
    })
}

/// Verifies that no observed PID inside a container's namespace/cgroup was
/// omitted from `accounted_pids`.
///
/// # Errors
///
/// Returns [`ContainerPodError::OmittedChildPids`] when `observed_pids` contains
/// PIDs missing from `accounted_pids`.
pub fn verify_no_omitted_pid_children(
    accounted_pids: &BTreeSet<u32>,
    observed_pids: &BTreeSet<u32>,
) -> Result<(), ContainerPodError> {
    let omitted: Vec<u32> = observed_pids.difference(accounted_pids).copied().collect();
    if omitted.is_empty() {
        Ok(())
    } else {
        Err(ContainerPodError::OmittedChildPids { omitted })
    }
}

/// Parses Linux `/proc/<pid>/smaps_rollup` text into `(pss_bytes, uss_bytes, rss_bytes)`.
#[must_use]
pub fn parse_smaps_rollup_pss_uss_rss(text: &str) -> Option<(u64, u64, u64)> {
    let mut pss_kb: Option<u64> = None;
    let mut private_clean_kb: u64 = 0;
    let mut private_dirty_kb: u64 = 0;
    let mut saw_private = false;
    let mut rss_kb: Option<u64> = None;

    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(val_str) = parts.next() else {
            continue;
        };
        let Ok(val) = val_str.parse::<u64>() else {
            continue;
        };
        match key {
            "Pss:" => pss_kb = Some(val),
            "Private_Clean:" => {
                private_clean_kb = val;
                saw_private = true;
            }
            "Private_Dirty:" => {
                private_dirty_kb = val;
                saw_private = true;
            }
            "Rss:" => rss_kb = Some(val),
            _ => {}
        }
    }

    let pss = pss_kb?.saturating_mul(1024);
    let uss = if saw_private {
        private_clean_kb
            .saturating_add(private_dirty_kb)
            .saturating_mul(1024)
    } else {
        0
    };
    let rss = rss_kb.unwrap_or(0).saturating_mul(1024);
    Some((pss, uss, rss))
}

/// Parses Linux cgroup v2 `cpu.stat` text into `(user_seconds, system_seconds, usage_seconds)`.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "microsecond CPU counters stay well within f64 precision for benchmark windows"
)]
pub fn parse_cgroup_cpu_stat(text: &str) -> Option<(f64, f64, f64)> {
    let mut usage_usec: Option<u64> = None;
    let mut user_usec: Option<u64> = None;
    let mut system_usec: Option<u64> = None;

    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(val_str) = parts.next() else {
            continue;
        };
        let Ok(val) = val_str.parse::<u64>() else {
            continue;
        };
        match key {
            "usage_usec" => usage_usec = Some(val),
            "user_usec" => user_usec = Some(val),
            "system_usec" => system_usec = Some(val),
            _ => {}
        }
    }

    let user = user_usec? as f64 / 1_000_000.0;
    let sys = system_usec? as f64 / 1_000_000.0;
    let total = usage_usec.map_or(user + sys, |u| u as f64 / 1_000_000.0);
    Some((user, sys, total))
}

/// Inspects all containers currently belonging to `pod_name` using `runtime`.
///
/// # Errors
///
/// Returns [`ContainerPodError`] if `podman pod inspect` or container inspection fails.
pub fn inspect_pod_containers(
    runtime: ContainerRuntime,
    pod_name: &str,
) -> Result<Vec<PodContainerInfo>, ContainerPodError> {
    if runtime != ContainerRuntime::Podman {
        return Err(ContainerPodError::CommandFailed {
            runtime: runtime.binary().to_owned(),
            action: "pod inspect".to_owned(),
            detail: "pod inspection requires podman; use inspect_container for docker".to_owned(),
        });
    }
    let out = Command::new(runtime.binary())
        .args([
            "pod",
            "inspect",
            pod_name,
            "--format",
            "{{json .Containers}}",
        ])
        .output()
        .map_err(|err| ContainerPodError::CommandFailed {
            runtime: runtime.binary().to_owned(),
            action: format!("pod inspect {pod_name}"),
            detail: err.to_string(),
        })?;
    if !out.status.success() {
        return Err(ContainerPodError::CommandFailed {
            runtime: runtime.binary().to_owned(),
            action: format!("pod inspect {pod_name}"),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        });
    }
    let raw: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|err| ContainerPodError::ParseFailed {
            action: format!("pod inspect {pod_name}"),
            detail: err.to_string(),
        })?;
    let Some(entries) = raw.as_array() else {
        return Ok(Vec::new());
    };
    let mut containers = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(id) = entry.get("Id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let mut info = inspect_container(runtime, id)?;
        if info.name.is_empty()
            && let Some(name) = entry.get("Name").and_then(serde_json::Value::as_str)
        {
            name.clone_into(&mut info.name);
        }
        if info.state.is_empty()
            && let Some(state) = entry.get("State").and_then(serde_json::Value::as_str)
        {
            state.clone_into(&mut info.state);
        }
        containers.push(info);
    }
    Ok(containers)
}

/// Inspects a single container by ID or name using `runtime`.
///
/// # Errors
///
/// Returns [`ContainerPodError`] if `inspect` fails or emits invalid JSON.
pub fn inspect_container(
    runtime: ContainerRuntime,
    container_ref: &str,
) -> Result<PodContainerInfo, ContainerPodError> {
    let out = Command::new(runtime.binary())
        .args(["inspect", container_ref, "--format", "json"])
        .output()
        .map_err(|err| ContainerPodError::CommandFailed {
            runtime: runtime.binary().to_owned(),
            action: format!("inspect {container_ref}"),
            detail: err.to_string(),
        })?;
    if !out.status.success() {
        return Err(ContainerPodError::CommandFailed {
            runtime: runtime.binary().to_owned(),
            action: format!("inspect {container_ref}"),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        });
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|err| ContainerPodError::ParseFailed {
            action: format!("inspect {container_ref}"),
            detail: err.to_string(),
        })?;
    let item = parsed
        .as_array()
        .and_then(|arr| arr.first())
        .unwrap_or(&parsed);
    let id = item
        .get("Id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(container_ref)
        .to_owned();
    let name = item
        .get("Name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim_start_matches('/')
        .to_owned();
    let state_obj = item.get("State");
    let state = state_obj
        .and_then(|s| s.get("Status"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_owned();
    let pid = state_obj
        .and_then(|s| s.get("Pid"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let cgroup_path = state_obj
        .and_then(|s| s.get("CgroupPath"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let is_infra = item
        .get("IsInfra")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or_else(|| name.ends_with("-infra"));
    let image_digest = item
        .get("ImageDigest")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(PodContainerInfo {
        id,
        name,
        state,
        pid,
        cgroup_path,
        is_infra,
        image_digest,
    })
}

/// Counts containers (running or stopped) matching `label_key=label_value`.
///
/// # Errors
///
/// Returns [`ContainerPodError`] if `ps` fails.
pub fn count_surviving_containers_by_label(
    runtime: ContainerRuntime,
    label_key: &str,
    label_value: &str,
) -> Result<u32, ContainerPodError> {
    let filter = format!("label={label_key}={label_value}");
    let cids =
        list_container_ids_checked(runtime, std::ffi::OsStr::new(runtime.binary()), &filter)?;
    Ok(u32::try_from(cids.len()).unwrap_or(u32::MAX))
}

/// Counts containers (and on Podman, pods) matching `label_key=label_value`,
/// then force-removes every matched container (with `--volumes`) and pod/network
/// so leaked benchmark containers never linger on the host.
///
/// Returns the pre-cleanup leaked count so callers still fail the trial or
/// validation check whenever `leaked > 0`.
///
/// # Errors
///
/// Returns [`ContainerPodError`] if inspecting containers or pods fails.
pub fn count_and_cleanup_surviving_containers_by_label(
    runtime: ContainerRuntime,
    label_key: &str,
    label_value: &str,
) -> Result<u32, ContainerPodError> {
    count_and_cleanup_surviving_containers_by_label_with_binary(
        runtime,
        std::ffi::OsStr::new(runtime.binary()),
        label_key,
        label_value,
    )
}

fn list_container_ids_checked(
    runtime: ContainerRuntime,
    binary: &std::ffi::OsStr,
    filter: &str,
) -> Result<Vec<String>, ContainerPodError> {
    let out = Command::new(binary)
        .args(["ps", "-a", "--filter", filter, "--format", "{{.ID}}"])
        .output()
        .map_err(|err| ContainerPodError::CommandFailed {
            runtime: runtime.binary().to_owned(),
            action: format!("ps --filter {filter}"),
            detail: err.to_string(),
        })?;
    if !out.status.success() {
        return Err(ContainerPodError::CommandFailed {
            runtime: runtime.binary().to_owned(),
            action: format!("ps --filter {filter}"),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        });
    }
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let cid = line.trim();
        if !cid.is_empty() && seen.insert(cid.to_owned()) {
            ids.push(cid.to_owned());
        }
    }
    Ok(ids)
}

fn list_podman_pod_ids_checked(
    runtime: ContainerRuntime,
    binary: &std::ffi::OsStr,
    filter: &str,
) -> Result<Vec<String>, ContainerPodError> {
    let out = Command::new(binary)
        .args(["pod", "ps", "--filter", filter, "--format", "{{.ID}}"])
        .output()
        .map_err(|err| ContainerPodError::CommandFailed {
            runtime: runtime.binary().to_owned(),
            action: format!("pod ps --filter {filter}"),
            detail: err.to_string(),
        })?;
    if !out.status.success() {
        return Err(ContainerPodError::CommandFailed {
            runtime: runtime.binary().to_owned(),
            action: format!("pod ps --filter {filter}"),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        });
    }
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let pid = line.trim();
        if !pid.is_empty() && seen.insert(pid.to_owned()) {
            ids.push(pid.to_owned());
        }
    }
    Ok(ids)
}

fn count_and_cleanup_surviving_containers_by_label_with_binary(
    runtime: ContainerRuntime,
    binary: &std::ffi::OsStr,
    label_key: &str,
    label_value: &str,
) -> Result<u32, ContainerPodError> {
    let filter = format!("label={label_key}={label_value}");
    let mut all_cids = list_container_ids_checked(runtime, binary, &filter)?;
    let mut seen_cids: BTreeSet<String> = all_cids.iter().cloned().collect();

    match runtime {
        ContainerRuntime::Podman => {
            let pod_ids = list_podman_pod_ids_checked(runtime, binary, &filter)?;
            if !pod_ids.is_empty() {
                let pod_filters: Vec<String> =
                    pod_ids.iter().map(|pid| format!("pod={pid}")).collect();
                for cid in list_container_ids_by_filters(runtime, binary, &pod_filters)? {
                    if seen_cids.insert(cid.clone()) {
                        all_cids.push(cid);
                    }
                }
            }
            let leaked = u32::try_from(all_cids.len().max(pod_ids.len())).unwrap_or(u32::MAX);
            if leaked == 0 {
                return Ok(0);
            }
            if !all_cids.is_empty() {
                let _ = Command::new(binary)
                    .args(["rm", "-f", "--volumes", "-t", "0"])
                    .args(&all_cids)
                    .output();
            }
            if !pod_ids.is_empty() {
                let _ = Command::new(binary)
                    .args(["pod", "rm", "-f", "-t", "0"])
                    .args(&pod_ids)
                    .output();
            }
            Ok(leaked)
        }
        ContainerRuntime::Docker => {
            let leaked = u32::try_from(all_cids.len()).unwrap_or(u32::MAX);
            if leaked == 0 {
                return Ok(0);
            }
            let _ = Command::new(binary)
                .args(["rm", "-f", "--volumes"])
                .args(&all_cids)
                .output();
            if let Ok(net_out) = Command::new(binary)
                .args(["network", "ls", "--filter", &filter, "--format", "{{.ID}}"])
                .output()
                && net_out.status.success()
            {
                let net_ids: Vec<String> = String::from_utf8_lossy(&net_out.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect();
                if !net_ids.is_empty() {
                    let _ = Command::new(binary)
                        .args(["network", "rm"])
                        .args(&net_ids)
                        .output();
                }
            }
            Ok(leaked)
        }
    }
}

/// RAII teardown guard for containers/pods stamped with
/// `goodfetch.bench.run=<run_label>`.
///
/// Guarantees that leaked containers, pods, and anonymous volumes are
/// force-removed even when the enclosing validation or comparison scope exits
/// early via `?`, timeout, or panic. Call [`Self::verify_and_cleanup`] on the
/// normal path to both remove survivors and observe the leaked count so the
/// caller still fails closed when `leaked > 0`.
#[derive(Debug)]
pub struct ContainerRunLabelGuard {
    runtime: Option<ContainerRuntime>,
    run_label: String,
    cleaned: bool,
}

impl ContainerRunLabelGuard {
    /// Creates a guard backed by the host's detected OCI runtime (`podman` or `docker`).
    #[must_use]
    pub fn new(run_label: impl Into<String>) -> Self {
        Self {
            runtime: detect_container_runtime(),
            run_label: run_label.into(),
            cleaned: false,
        }
    }

    /// Returns the `goodfetch.bench.run` label value guarded by this instance.
    #[must_use]
    pub fn run_label(&self) -> &str {
        &self.run_label
    }

    /// Counts surviving containers/pods for this run label, force-removes any
    /// survivors (including anonymous volumes), and disarms the [`Drop`] hook
    /// so teardown runs exactly once.
    ///
    /// # Errors
    ///
    /// Returns [`ContainerPodError`] if the runtime is missing or cannot be inspected.
    pub fn verify_and_cleanup(mut self) -> Result<u32, ContainerPodError> {
        self.cleaned = true;
        let runtime = self.runtime.ok_or(ContainerPodError::RuntimeUnavailable)?;
        count_and_cleanup_surviving_containers_by_label(
            runtime,
            BENCH_POD_RUN_LABEL,
            &self.run_label,
        )
    }
}

impl Drop for ContainerRunLabelGuard {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        if let Some(runtime) = self.runtime {
            let _ = count_and_cleanup_surviving_containers_by_label(
                runtime,
                BENCH_POD_RUN_LABEL,
                &self.run_label,
            );
        }
    }
}

/// Force-removes a pod (and its containers plus anonymous volumes) and returns
/// any surviving containers or pods still matching `pod_name`.
///
/// # Errors
///
/// Returns [`ContainerPodError`] if the container runtime cannot be invoked.
pub fn teardown_pod(runtime: ContainerRuntime, pod_name: &str) -> Result<u32, ContainerPodError> {
    teardown_pod_with_binary(runtime, std::ffi::OsStr::new(runtime.binary()), pod_name)
}

fn list_container_ids_by_filters(
    runtime: ContainerRuntime,
    binary: &std::ffi::OsStr,
    filters: &[String],
) -> Result<Vec<String>, ContainerPodError> {
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    for filter in filters {
        let out = Command::new(binary)
            .args(["ps", "-a", "--filter", filter, "--format", "{{.ID}}"])
            .output()
            .map_err(|err| ContainerPodError::CommandFailed {
                runtime: runtime.binary().to_owned(),
                action: format!("ps --filter {filter}"),
                detail: err.to_string(),
            })?;
        if !out.status.success() {
            continue;
        }
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let cid = line.trim();
            if !cid.is_empty() && seen.insert(cid.to_owned()) {
                ids.push(cid.to_owned());
            }
        }
    }
    Ok(ids)
}

fn teardown_pod_with_binary(
    runtime: ContainerRuntime,
    binary: &std::ffi::OsStr,
    pod_name: &str,
) -> Result<u32, ContainerPodError> {
    match runtime {
        ContainerRuntime::Podman => {
            let pod_filter = [format!("pod={pod_name}")];
            let cids = list_container_ids_by_filters(runtime, binary, &pod_filter)?;
            if !cids.is_empty() {
                let _ = Command::new(binary)
                    .args(["rm", "-f", "--volumes", "-t", "0"])
                    .args(&cids)
                    .output();
            }
            let _ = Command::new(binary)
                .args(["pod", "rm", "-f", "-t", "0", pod_name])
                .output();
            let exists = Command::new(binary)
                .args(["pod", "exists", pod_name])
                .status()
                .map_err(|err| ContainerPodError::CommandFailed {
                    runtime: runtime.binary().to_owned(),
                    action: format!("pod exists {pod_name}"),
                    detail: err.to_string(),
                })?;
            let remaining = list_container_ids_by_filters(runtime, binary, &pod_filter)?;
            let remaining_count = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
            Ok(u32::from(exists.success()).max(remaining_count))
        }
        ContainerRuntime::Docker => {
            let filters = [
                format!("label={BENCH_POD_NAME_LABEL}={pod_name}"),
                format!("network={pod_name}"),
            ];
            let cids = list_container_ids_by_filters(runtime, binary, &filters)?;
            if !cids.is_empty() {
                let _ = Command::new(binary)
                    .args(["rm", "-f", "--volumes"])
                    .args(&cids)
                    .output();
            }
            let _ = Command::new(binary)
                .args(["network", "rm", pod_name])
                .output();
            let remaining = list_container_ids_by_filters(runtime, binary, &filters)?;
            Ok(u32::try_from(remaining.len()).unwrap_or(u32::MAX))
        }
    }
}

#[cfg(target_os = "linux")]
fn self_cgroup_v2_path() -> Option<String> {
    let raw = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("0::") {
            return Some(rest.trim().to_owned());
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn collect_container_pids_linux(
    info: &PodContainerInfo,
) -> (BTreeSet<u32>, Option<std::path::PathBuf>) {
    let mut pids = BTreeSet::new();
    let self_cg = self_cgroup_v2_path();

    // Prefer a dedicated cgroup v2 leaf when the container is NOT sharing the
    // harness's ambient session cgroup (for example rootless podman with systemd delegation).
    if let Some(cg_rel) = &info.cgroup_path {
        let trimmed = cg_rel.trim();
        let dedicated = self_cg.as_deref().is_some_and(|mine| {
            !Path::new(mine).starts_with(trimmed) && !Path::new(trimmed).starts_with(mine)
        });
        if !trimmed.is_empty() && dedicated {
            let cg_dir = Path::new("/sys/fs/cgroup").join(trimmed.trim_start_matches('/'));
            let procs_path = cg_dir.join("cgroup.procs");
            if let Ok(raw) = std::fs::read_to_string(&procs_path) {
                for line in raw.lines() {
                    if let Ok(pid) = line.trim().parse::<u32>() {
                        pids.insert(pid);
                    }
                }
                if pids.contains(&info.pid) && !pids.contains(&std::process::id()) {
                    return (pids, Some(cg_dir));
                }
                pids.clear();
            }
        }
    }

    if info.pid == 0 {
        return (pids, None);
    }
    pids.insert(info.pid);

    // Match all processes sharing the container's unique PID namespace.
    let host_ns = std::fs::read_link("/proc/self/ns/pid").ok();
    let container_ns = std::fs::read_link(format!("/proc/{}/ns/pid", info.pid)).ok();
    if let (Some(h_ns), Some(c_ns)) = (host_ns, container_ns)
        && h_ns != c_ns
        && let Ok(entries) = std::fs::read_dir("/proc")
    {
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            if let Ok(ns) = std::fs::read_link(entry.path().join("ns/pid"))
                && ns == c_ns
            {
                pids.insert(pid);
            }
        }
    }

    // Also traverse `/proc/<pid>/task/*/children` recursively in case namespace links are restricted.
    let mut stack: Vec<u32> = pids.iter().copied().collect();
    while let Some(pid) = stack.pop() {
        let task_dir = format!("/proc/{pid}/task");
        let Ok(tasks) = std::fs::read_dir(&task_dir) else {
            continue;
        };
        for task in tasks.flatten() {
            let children_path = task.path().join("children");
            let Ok(raw) = std::fs::read_to_string(&children_path) else {
                continue;
            };
            for token in raw.split_whitespace() {
                if let Ok(child_pid) = token.parse::<u32>()
                    && pids.insert(child_pid)
                {
                    stack.push(child_pid);
                }
            }
        }
    }

    (pids, None)
}

/// Per-`(pid, start_time_ticks)` cumulative `(user_seconds, system_seconds)` map.
type ProcCpuMap = BTreeMap<(u32, u64), (f64, f64)>;

#[cfg(target_os = "linux")]
fn sample_container_linux(
    info: &PodContainerInfo,
    role: ContainerServiceRole,
) -> (ContainerSample, ProcCpuMap) {
    let (pids, dedicated_cgroup) = collect_container_pids_linux(info);
    let mut sum_pss_bytes: u64 = 0;
    let mut unique_set_bytes: u64 = 0;
    let mut rss_bytes: u64 = 0;
    let mut proc_cpu_by_key: ProcCpuMap = BTreeMap::new();
    let ticks = crate::platform::linux::proc_metrics::accounting_ticks_per_second();

    for &pid in &pids {
        if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
            && let Some((pss, uss, rss)) = parse_smaps_rollup_pss_uss_rss(&raw)
        {
            sum_pss_bytes = sum_pss_bytes.saturating_add(pss);
            unique_set_bytes = unique_set_bytes.saturating_add(uss);
            rss_bytes = rss_bytes.saturating_add(rss);
        }
        if let Ok(stat_raw) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some((u_s, s_s, start_ticks)) =
                parse_proc_stat_cpu_and_starttime(&stat_raw, ticks)
        {
            proc_cpu_by_key.insert((pid, start_ticks), (u_s, s_s));
        }
    }

    let mut cgroup_working_set_bytes = None;
    let mut cgroup_peak_bytes = None;
    let mut cpu_source = CpuAccountingSource::ProcPidNamespace;
    let mut cpu_user_seconds: f64 = proc_cpu_by_key.values().map(|(u, _)| *u).sum();
    let mut cpu_system_seconds: f64 = proc_cpu_by_key.values().map(|(_, s)| *s).sum();

    if let Some(cg_dir) = dedicated_cgroup {
        cgroup_working_set_bytes = std::fs::read_to_string(cg_dir.join("memory.current"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        cgroup_peak_bytes = std::fs::read_to_string(cg_dir.join("memory.peak"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        if let Ok(cpu_raw) = std::fs::read_to_string(cg_dir.join("cpu.stat"))
            && let Some((u_s, s_s, _)) = parse_cgroup_cpu_stat(&cpu_raw)
        {
            cpu_user_seconds = u_s;
            cpu_system_seconds = s_s;
            cpu_source = CpuAccountingSource::DedicatedCgroupV2;
        }
    }

    let sample = ContainerSample {
        container_name: info.name.clone(),
        container_id: info.id.clone(),
        role,
        image_digest: info.image_digest.clone(),
        pids,
        sum_pss_bytes,
        sum_uss_bytes: unique_set_bytes,
        rss_bytes,
        cgroup_working_set_bytes,
        cgroup_peak_bytes,
        cpu_user_seconds,
        cpu_system_seconds,
        cpu_source,
    };
    (sample, proc_cpu_by_key)
}

#[cfg(not(target_os = "linux"))]
fn sample_container_linux(
    info: &PodContainerInfo,
    role: ContainerServiceRole,
) -> (ContainerSample, ProcCpuMap) {
    let mut pids = BTreeSet::new();
    if info.pid > 0 {
        pids.insert(info.pid);
    }
    (
        ContainerSample {
            container_name: info.name.clone(),
            container_id: info.id.clone(),
            role,
            image_digest: info.image_digest.clone(),
            pids,
            sum_pss_bytes: 0,
            sum_uss_bytes: 0,
            rss_bytes: 0,
            cgroup_working_set_bytes: None,
            cgroup_peak_bytes: None,
            cpu_user_seconds: 0.0,
            cpu_system_seconds: 0.0,
            cpu_source: CpuAccountingSource::ProcPidNamespace,
        },
        BTreeMap::new(),
    )
}

/// Internal per-container monotonic accumulator state.
#[derive(Clone, Debug)]
struct ContainerAccumulator {
    service_name: String,
    role: ContainerServiceRole,
    executable: Option<String>,
    image_digest: Option<String>,
    peak_sum_pss_bytes: u64,
    peak_sum_uss_bytes: u64,
    seen_pids: BTreeSet<u32>,
    cpu_source: CpuAccountingSource,
    /// Baseline cgroup CPU `(user_s, sys_s)` when using dedicated cgroup v2.
    cgroup_baseline: Option<(f64, f64)>,
    /// Latest cgroup CPU `(user_s, sys_s)` when using dedicated cgroup v2.
    cgroup_latest: (f64, f64),
    /// Baseline per-`(pid, starttime)` CPU `(user_s, sys_s)` at tracker attach.
    proc_baseline: BTreeMap<(u32, u64), (f64, f64)>,
    /// Monotonic high-water per-`(pid, starttime)` CPU `(user_s, sys_s)`.
    proc_high_water: BTreeMap<(u32, u64), (f64, f64)>,
}

impl ContainerAccumulator {
    fn monotonic_cpu_delta(&self) -> (f64, f64) {
        if self.cpu_source == CpuAccountingSource::DedicatedCgroupV2
            && let Some((base_u, base_s)) = self.cgroup_baseline
        {
            return (
                (self.cgroup_latest.0 - base_u).max(0.0),
                (self.cgroup_latest.1 - base_s).max(0.0),
            );
        }
        let mut user_delta = 0.0;
        let mut sys_delta = 0.0;
        for (key, &(hi_u, hi_s)) in &self.proc_high_water {
            let (base_u, base_s) = self.proc_baseline.get(key).copied().unwrap_or((0.0, 0.0));
            user_delta += (hi_u - base_u).max(0.0);
            sys_delta += (hi_s - base_s).max(0.0);
        }
        (user_delta, sys_delta)
    }
}

/// Reusable tracker summing `sum(PSS)` and monotonic CPU time across a pod's
/// primary container and every auxiliary/sidecar container (`#4672`, `#4744`).
#[derive(Debug)]
pub struct PodTelemetryTracker {
    runtime: ContainerRuntime,
    pod_name: String,
    deployment_shape: String,
    executable: String,
    image_digest: String,
    effective_options: BTreeMap<String, String>,
    unavailable_hosted_features: Vec<String>,
    declared_services: Vec<ContainerServiceSpec>,
    accumulators: BTreeMap<String, ContainerAccumulator>,
    total_peak_sum_pss_bytes: u64,
    total_ram_gb_seconds: f64,
    memory_samples: u64,
}

impl PodTelemetryTracker {
    /// Attaches to an active podman pod, verifies pod completeness (no missing
    /// required service, no omitted child container), and captures the baseline
    /// monotonic CPU and memory snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ContainerPodError`] if pod inspection fails, a required service
    /// is absent, or any child container would be omitted.
    pub fn attach_pod(
        runtime: ContainerRuntime,
        pod_name: impl Into<String>,
        manifest: &ContainerScaffoldManifest,
    ) -> Result<Self, ContainerPodError> {
        let pod_name = pod_name.into();
        let mut tracker = Self {
            runtime,
            pod_name,
            deployment_shape: manifest.deployment_shape.clone(),
            executable: manifest.executable.clone(),
            image_digest: manifest.image_digest.clone(),
            effective_options: manifest.effective_options.clone(),
            unavailable_hosted_features: manifest.unavailable_hosted_features.clone(),
            declared_services: manifest.services.clone(),
            accumulators: BTreeMap::new(),
            total_peak_sum_pss_bytes: 0,
            total_ram_gb_seconds: 0.0,
            memory_samples: 0,
        };
        tracker.sample_internal(0.0, true)?;
        Ok(tracker)
    }

    /// Captures a new point-in-time pod sample across primary + all sidecar
    /// containers, integrating `ram_gb_seconds` over `dt_seconds` and enforcing
    /// zero missing required services and zero omitted child containers.
    ///
    /// # Errors
    ///
    /// Returns [`ContainerPodError`] if pod inspection fails or a child is omitted.
    pub fn sample(&mut self, dt_seconds: f64) -> Result<u64, ContainerPodError> {
        self.sample_internal(dt_seconds.max(0.0), false)
    }

    fn sample_internal(
        &mut self,
        dt_seconds: f64,
        is_baseline: bool,
    ) -> Result<u64, ContainerPodError> {
        let observed = inspect_pod_containers(self.runtime, &self.pod_name)?;
        let workload: Vec<&PodContainerInfo> = observed
            .iter()
            .filter(|c| !c.is_infra && c.state.eq_ignore_ascii_case("running"))
            .collect();

        let accounted_names: BTreeSet<String> = workload.iter().map(|c| c.name.clone()).collect();
        let _ = verify_pod_completeness(&self.declared_services, &observed, &accounted_names)?;

        let mut simultaneous_pss_bytes: u64 = 0;
        let mut charged_pids = BTreeSet::from([std::process::id()]);
        let mut charged_services = BTreeSet::new();
        for info in workload {
            let matched_spec = self
                .declared_services
                .iter()
                .find(|s| container_matches_service(&info.name, &s.name));
            let service_name = matched_spec.map_or_else(|| info.name.clone(), |s| s.name.clone());
            let role = matched_spec.map_or(ContainerServiceRole::Sidecar, |s| s.role);
            let executable = matched_spec.map(|s| s.executable.clone());

            let (sample, proc_cpu) = sample_container_linux(info, role);
            if !charged_services.insert(service_name.clone())
                || sample.pids.iter().any(|pid| !charged_pids.insert(*pid))
            {
                return Err(ContainerPodError::OverlappingServices {
                    service: service_name,
                });
            }
            simultaneous_pss_bytes = simultaneous_pss_bytes.saturating_add(sample.sum_pss_bytes);

            let acc = self
                .accumulators
                .entry(service_name.clone())
                .or_insert_with(|| ContainerAccumulator {
                    service_name,
                    role,
                    executable,
                    image_digest: sample.image_digest.clone(),
                    peak_sum_pss_bytes: 0,
                    peak_sum_uss_bytes: 0,
                    seen_pids: BTreeSet::new(),
                    cpu_source: sample.cpu_source,
                    cgroup_baseline: if is_baseline {
                        Some((sample.cpu_user_seconds, sample.cpu_system_seconds))
                    } else {
                        Some((0.0, 0.0))
                    },
                    cgroup_latest: (sample.cpu_user_seconds, sample.cpu_system_seconds),
                    proc_baseline: if is_baseline {
                        proc_cpu.clone()
                    } else {
                        BTreeMap::new()
                    },
                    proc_high_water: proc_cpu.clone(),
                });

            acc.peak_sum_pss_bytes = acc.peak_sum_pss_bytes.max(sample.sum_pss_bytes);
            acc.peak_sum_uss_bytes = acc.peak_sum_uss_bytes.max(sample.sum_uss_bytes);
            acc.seen_pids.extend(sample.pids.iter().copied());
            acc.cpu_source = sample.cpu_source;
            if sample.cpu_source == CpuAccountingSource::DedicatedCgroupV2 {
                acc.cgroup_latest.0 = acc.cgroup_latest.0.max(sample.cpu_user_seconds);
                acc.cgroup_latest.1 = acc.cgroup_latest.1.max(sample.cpu_system_seconds);
            } else {
                for (key, (u_s, s_s)) in proc_cpu {
                    let entry = acc.proc_high_water.entry(key).or_insert((0.0, 0.0));
                    entry.0 = entry.0.max(u_s);
                    entry.1 = entry.1.max(s_s);
                }
            }
        }

        self.total_peak_sum_pss_bytes = self.total_peak_sum_pss_bytes.max(simultaneous_pss_bytes);
        self.memory_samples = self.memory_samples.saturating_add(1);
        self.total_ram_gb_seconds +=
            crate::platform::accumulate_ram_gb_seconds(simultaneous_pss_bytes, dt_seconds);
        Ok(simultaneous_pss_bytes)
    }

    /// Captures a final sample and builds the finalized [`ContainerPodEvidence`].
    ///
    /// # Errors
    ///
    /// Returns [`ContainerPodError`] if final pod inspection fails.
    pub fn finish(
        mut self,
        dt_seconds: f64,
        surviving_containers: u32,
    ) -> Result<ContainerPodEvidence, ContainerPodError> {
        let _ = self.sample(dt_seconds)?;
        let mut per_container = BTreeMap::new();
        let mut total_cpu_user_seconds = 0.0;
        let mut total_cpu_system_seconds = 0.0;
        let mut total_pids = BTreeSet::new();

        for (name, acc) in &self.accumulators {
            let (u_s, s_s) = acc.monotonic_cpu_delta();
            let tot_s = u_s + s_s;
            total_cpu_user_seconds += u_s;
            total_cpu_system_seconds += s_s;
            total_pids.extend(acc.seen_pids.iter().copied());
            per_container.insert(
                name.clone(),
                ContainerResourceSummary {
                    name: acc.service_name.clone(),
                    role: acc.role,
                    executable: acc.executable.clone(),
                    image_digest: acc.image_digest.clone(),
                    peak_sum_pss_bytes: acc.peak_sum_pss_bytes,
                    peak_sum_uss_bytes: acc.peak_sum_uss_bytes,
                    cpu_user_seconds: u_s,
                    cpu_system_seconds: s_s,
                    cpu_total_seconds: tot_s,
                    processes_observed: u32::try_from(acc.seen_pids.len()).unwrap_or(u32::MAX),
                    cpu_source: acc.cpu_source,
                },
            );
        }

        let accounted_containers: Vec<String> = per_container.keys().cloned().collect();
        Ok(ContainerPodEvidence {
            deployment_shape: self.deployment_shape,
            pod_name: self.pod_name,
            executable: self.executable,
            image_digest: self.image_digest,
            effective_options: self.effective_options,
            unavailable_hosted_features: self.unavailable_hosted_features,
            accounted_containers,
            omitted_children: Vec::new(),
            missing_required_services: Vec::new(),
            per_container,
            total_peak_sum_pss_bytes: self.total_peak_sum_pss_bytes,
            total_ram_gb_seconds: self.total_ram_gb_seconds,
            total_cpu_user_seconds,
            total_cpu_system_seconds,
            total_cpu_total_seconds: total_cpu_user_seconds + total_cpu_system_seconds,
            total_processes_observed: u32::try_from(total_pids.len()).unwrap_or(u32::MAX),
            memory_samples: self.memory_samples,
            surviving_containers,
        })
    }
}

fn partial<T>(metric: Metric<T>, detail: &str) -> Metric<T> {
    match metric {
        Metric::Measured(value) => Metric::partial(value, detail),
        Metric::Partial { value, reason } => Metric::partial(value, format!("{reason}. {detail}")),
        unavailable => unavailable,
    }
}

fn partial_usage(mut client: ProcessTreeUsage, window: &str, peak: &str) -> ProcessTreeUsage {
    client.cpu = partial(client.cpu, window);
    client.ram_gb_seconds = partial(client.ram_gb_seconds, window);
    client.peak_memory_bytes = partial(client.peak_memory_bytes, peak);
    let sample = client.memory_sample;
    let local = "client only, excludes external pod";
    client.memory_sample = MemorySample {
        sum_pss_bytes: partial(sample.sum_pss_bytes, peak),
        sum_uss_bytes: partial(sample.sum_uss_bytes, peak),
        rss_anon_bytes: partial(sample.rss_anon_bytes, local),
        cgroup_working_set_bytes: partial(sample.cgroup_working_set_bytes, local),
        cgroup_peak_bytes: partial(sample.cgroup_peak_bytes, local),
        phys_footprint_bytes: partial(sample.phys_footprint_bytes, local),
        private_working_set_bytes: partial(sample.private_working_set_bytes, local),
        max_rss_bytes: partial(sample.max_rss_bytes, local),
        idle_memory_bytes: partial(sample.idle_memory_bytes, local),
    };
    client
}

/// A failed or malformed pod reply cannot turn client-only counters into total costs.
pub(crate) fn mark_unobserved_pod_usage(client: ProcessTreeUsage) -> ProcessTreeUsage {
    let detail = "client only, missing external pod telemetry";
    partial_usage(client, detail, detail)
}

/// Combine additive diagnostics while preserving missing and denied tags. The
/// pod collector observes service work after readiness and before teardown.
/// Neither collector proves a shared interval or disjoint process trees, so
/// these estimates must not enter full-cost rankings. A sum of independent
/// maxima is an upper bound on the observed peaks, never a simultaneous peak.
#[must_use]
pub fn merge_pod_evidence_into_usage(
    mut client: ProcessTreeUsage,
    evidence: &ContainerPodEvidence,
) -> ProcessTreeUsage {
    if !valid_counter(evidence.total_cpu_user_seconds)
        || !valid_counter(evidence.total_cpu_system_seconds)
        || !valid_counter(evidence.total_ram_gb_seconds)
    {
        return mark_unobserved_pod_usage(client);
    }
    client.cpu = client.cpu.map(|cpu| CpuUsage {
        user_seconds: cpu.user_seconds + evidence.total_cpu_user_seconds,
        system_seconds: cpu.system_seconds + evidence.total_cpu_system_seconds,
    });
    client.ram_gb_seconds = client
        .ram_gb_seconds
        .map(|gb_seconds| gb_seconds + evidence.total_ram_gb_seconds);
    let add_pss = |bytes: u64| bytes.saturating_add(evidence.total_peak_sum_pss_bytes);
    client.peak_memory_bytes = client.peak_memory_bytes.map(add_pss);
    client.memory_sample.sum_pss_bytes = client.memory_sample.sum_pss_bytes.map(add_pss);
    client.memory_sample.sum_uss_bytes = client.memory_sample.sum_uss_bytes.map(|bytes| {
        evidence
            .per_container
            .values()
            .fold(bytes, |sum, svc| sum.saturating_add(svc.peak_sum_uss_bytes))
    });
    client.processes_observed = client
        .processes_observed
        .saturating_add(evidence.total_processes_observed);
    // Each sampler retains its own count. There are no additional joint samples.
    partial_usage(
        client,
        "pod window excludes setup and teardown, process-tree disjointness unverified",
        "upper bound from independently sampled client and service peaks",
    )
}

fn valid_counter(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
            && hex.bytes().any(|b| b != b'0')
    })
}

fn same_cpu(left: f64, right: f64) -> bool {
    valid_counter(left) && valid_counter(right) && (left - right).abs() <= 1e-9 * left.max(1.0)
}

fn validate_services(
    manifest: &ContainerScaffoldManifest,
    evidence: &ContainerPodEvidence,
    scenario: &str,
    violations: &mut Vec<String>,
) {
    let names = evidence
        .accounted_containers
        .iter()
        .collect::<BTreeSet<_>>();
    if names.len() != evidence.accounted_containers.len()
        || !names.into_iter().eq(evidence.per_container.keys())
    {
        violations.push("duplicate or inconsistent container accounting".to_owned());
    }
    for svc in &manifest.services {
        let renderer = svc.name == "playwright-service" && !svc.required;
        let present = evidence.per_container.contains_key(&svc.name);
        if !present && (svc.required || renderer && scenario == "rendered") {
            violations.push(format!("missing required pod service `{}`", svc.name));
        }
        if renderer && scenario != "rendered" && present {
            violations.push("browser service active during HTTP-only work".to_owned());
        }
    }

    let mut total_user = 0.0;
    let mut total_system = 0.0;
    let mut n_processes = 0_u32;
    let mut sum_peaks = 0_u64;
    for (name, summary) in &evidence.per_container {
        let Some(svc) = manifest.services.iter().find(|s| s.name == *name) else {
            violations.push(format!("undeclared pod service `{name}`"));
            continue;
        };
        if summary.name != *name
            || summary.role != svc.role
            || summary.executable.as_deref() != Some(&svc.executable)
            || summary.image_digest.as_deref() != Some(&svc.image_digest)
            || !valid_digest(&svc.image_digest)
        {
            violations.push(format!(
                "pod service `{name}` has inconsistent identity or image"
            ));
        }
        if summary.peak_sum_pss_bytes == 0
            || summary.peak_sum_pss_bytes > evidence.total_peak_sum_pss_bytes
            || summary.processes_observed == 0
        {
            violations.push(format!(
                "pod service `{name}` has incomplete process accounting"
            ));
        }
        if !valid_counter(summary.cpu_user_seconds)
            || !valid_counter(summary.cpu_system_seconds)
            || !same_cpu(
                summary.cpu_total_seconds,
                summary.cpu_user_seconds + summary.cpu_system_seconds,
            )
        {
            violations.push(format!("pod service `{name}` has invalid CPU accounting"));
        }
        total_user += summary.cpu_user_seconds;
        total_system += summary.cpu_system_seconds;
        n_processes = n_processes.saturating_add(summary.processes_observed);
        sum_peaks = sum_peaks.saturating_add(summary.peak_sum_pss_bytes);
    }
    if n_processes == 0 || n_processes != evidence.total_processes_observed {
        violations.push("pod process totals disagree or overlap".to_owned());
    }
    if !same_cpu(total_user, evidence.total_cpu_user_seconds)
        || !same_cpu(total_system, evidence.total_cpu_system_seconds)
        || !same_cpu(total_user + total_system, evidence.total_cpu_total_seconds)
    {
        violations.push("pod CPU totals disagree with service accounting".to_owned());
    }
    if evidence.memory_samples < 2
        || evidence.total_peak_sum_pss_bytes == 0
        || evidence.total_peak_sum_pss_bytes > sum_peaks
    {
        violations.push("incomplete or inconsistent pod PSS samples".to_owned());
    }
    if !valid_counter(evidence.total_ram_gb_seconds) || evidence.total_ram_gb_seconds == 0.0 {
        violations.push("pod RAM integral is missing or invalid".to_owned());
    }
}

/// Validates pod identity, membership and counter consistency for the requested scenario.
#[must_use]
pub fn validate_container_pod_evidence(
    manifest: &ContainerScaffoldManifest,
    evidence: &ContainerPodEvidence,
    scenario: &str,
) -> Vec<String> {
    let mut violations = Vec::new();
    if evidence.deployment_shape != manifest.deployment_shape {
        violations.push(format!(
            "container pod deployment_shape mismatch: expected `{}`, got `{}`",
            manifest.deployment_shape, evidence.deployment_shape
        ));
    }
    if evidence.executable != manifest.executable {
        violations.push(format!(
            "container pod executable mismatch: expected `{}`, got `{}`",
            manifest.executable, evidence.executable
        ));
    }
    if !valid_digest(&evidence.image_digest) || evidence.image_digest != manifest.image_digest {
        violations.push(format!(
            "container pod image_digest mismatch: manifest pins `{}`, adapter ran `{}`",
            manifest.image_digest, evidence.image_digest
        ));
    }
    if !evidence.missing_required_services.is_empty() {
        violations.push(format!(
            "container pod missing required service(s): {}",
            evidence.missing_required_services.join(", ")
        ));
    }
    if !evidence.omitted_children.is_empty() {
        violations.push(format!(
            "container pod omitted child container(s): {}",
            evidence.omitted_children.join(", ")
        ));
    }
    validate_services(manifest, evidence, scenario, &mut violations);
    if evidence.surviving_containers > 0 {
        violations.push(format!(
            "container pod reported {} surviving container(s) after teardown",
            evidence.surviving_containers
        ));
    }
    violations
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn sample_services() -> Vec<ContainerServiceSpec> {
        let digest = format!("sha256:{}", "1".repeat(64));
        vec![
            ContainerServiceSpec {
                name: "api".to_owned(),
                role: ContainerServiceRole::Primary,
                image: "ghcr.io/firecrawl/firecrawl:latest".to_owned(),
                image_digest: digest.clone(),
                executable: "node".to_owned(),
                required: true,
                effective_options: BTreeMap::new(),
            },
            ContainerServiceSpec {
                name: "redis".to_owned(),
                role: ContainerServiceRole::Sidecar,
                image: "docker.io/library/redis:alpine".to_owned(),
                image_digest: digest,
                executable: "redis-server".to_owned(),
                required: true,
                effective_options: BTreeMap::new(),
            },
        ]
    }

    #[test]
    fn pod_cpu_keeps_the_process_identity_and_clamps_negative_child_ticks() {
        let stat = "42 (worker (1)) S 1 1 1 0 -1 0 0 0 0 0 125 250 -7 125 20 0 1 0 789";
        let (user, system, started) =
            parse_proc_stat_cpu_and_starttime(stat, 250.0).expect("CPU sample");

        assert!((user - 0.5).abs() < f64::EPSILON);
        assert!((system - 1.0).abs() < f64::EPSILON);
        assert_eq!(started, 789);
    }

    #[rstest::rstest]
    #[case::zero(0.0)]
    #[case::negative(-1.0)]
    #[case::infinite(f64::INFINITY)]
    #[case::undefined(f64::NAN)]
    fn pod_cpu_rejects_an_invalid_tick_frequency(#[case] hz: f64) {
        let stat = "42 (worker) S 1 1 1 0 -1 0 0 0 0 0 125 250 0 125 20 0 1 0 789";

        assert!(parse_proc_stat_cpu_and_starttime(stat, hz).is_none());
    }

    #[test]
    fn parses_smaps_rollup_cgroup_cpu_stat_and_proc_stat() {
        let rollup = "\
5b5183c0e000-7ffc4adfb000 ---p 00000000 00:00 0                          [rollup]
Rss:                4096 kB
Pss:                2048 kB
Shared_Clean:       1024 kB
Shared_Dirty:        512 kB
Private_Clean:       512 kB
Private_Dirty:      1024 kB
";
        assert_eq!(
            parse_smaps_rollup_pss_uss_rss(rollup),
            Some((2048 * 1024, 1536 * 1024, 4096 * 1024))
        );

        let cpu_stat = "usage_usec 1250000\nuser_usec 900000\nsystem_usec 350000\n";
        let (u, s, tot) = parse_cgroup_cpu_stat(cpu_stat).expect("parse cpu.stat");
        assert!((u - 0.9).abs() < 1e-9);
        assert!((s - 0.35).abs() < 1e-9);
        assert!((tot - 1.25).abs() < 1e-9);

        // Synthetic /proc/<pid>/stat with parens inside comm field to verify rfind(')').
        let proc_line = "1234 (firecrawl (local)) S 1 1 1 0 -1 4194304 0 0 0 0 150 50 25 10 20 0 1 0 987654 0 0";
        let (pu, ps, boot_ticks) =
            parse_proc_stat_cpu_and_starttime(proc_line, 100.0).expect("parse proc stat");
        assert!((pu - 1.50).abs() < 1e-9);
        assert!((ps - 0.50).abs() < 1e-9);
        assert_eq!(boot_ticks, 987_654);
    }

    #[test]
    fn verify_pod_completeness_catches_omitted_child_and_missing_required_service() {
        let services = sample_services();
        let observed = vec![
            PodContainerInfo {
                id: "infra-id".to_owned(),
                name: "pod1-infra".to_owned(),
                state: "running".to_owned(),
                pid: 100,
                cgroup_path: None,
                is_infra: true,
                image_digest: None,
            },
            PodContainerInfo {
                id: "api-id".to_owned(),
                name: "pod1-api".to_owned(),
                state: "running".to_owned(),
                pid: 101,
                cgroup_path: None,
                is_infra: false,
                image_digest: None,
            },
            PodContainerInfo {
                id: "redis-id".to_owned(),
                name: "pod1-redis".to_owned(),
                state: "running".to_owned(),
                pid: 102,
                cgroup_path: None,
                is_infra: false,
                image_digest: None,
            },
        ];

        // Omitting the redis sidecar MUST fail closed with OmittedChildContainer.
        let partial_accounted = BTreeSet::from(["pod1-api".to_owned()]);
        let omitted_err = verify_pod_completeness(&services, &observed, &partial_accounted)
            .expect_err("omitted sidecar must fail");
        assert!(
            matches!(omitted_err, ContainerPodError::OmittedChildContainer { ref omitted } if omitted == &vec!["pod1-redis".to_owned()]),
            "expected OmittedChildContainer for pod1-redis, got {omitted_err:?}"
        );

        // Accounting both primary + sidecar passes.
        let full_accounted = BTreeSet::from(["pod1-api".to_owned(), "pod1-redis".to_owned()]);
        let report = verify_pod_completeness(&services, &observed, &full_accounted)
            .expect("complete accounting passes");
        assert_eq!(report.omitted_children, Vec::<String>::new());
        assert_eq!(report.missing_required_services, Vec::<String>::new());

        // Missing required redis service from the running pod MUST fail closed.
        let missing_redis = vec![observed[0].clone(), observed[1].clone()];
        let missing_err = verify_pod_completeness(&services, &missing_redis, &partial_accounted)
            .expect_err("missing required sidecar must fail");
        assert!(
            matches!(missing_err, ContainerPodError::MissingRequiredService { ref missing } if missing == &vec!["redis".to_owned()]),
            "expected MissingRequiredService for redis, got {missing_err:?}"
        );
    }

    #[test]
    fn verify_no_omitted_pid_children_detects_unaccounted_pids() {
        let accounted = BTreeSet::from([100, 101]);
        let observed = BTreeSet::from([100, 101, 202]);
        let err = verify_no_omitted_pid_children(&accounted, &observed)
            .expect_err("unaccounted pid must fail");
        assert!(
            matches!(err, ContainerPodError::OmittedChildPids { ref omitted } if omitted == &vec![202]),
            "expected OmittedChildPids([202]), got {err:?}"
        );
        assert!(verify_no_omitted_pid_children(&observed, &observed).is_ok());
    }

    fn sample_evidence() -> ContainerPodEvidence {
        ContainerPodEvidence {
            deployment_shape: "self-hosted-multi-service-pod".to_owned(),
            pod_name: "pod-1".to_owned(),
            executable: "node".to_owned(),
            image_digest: format!("sha256:{}", "1".repeat(64)),
            effective_options: BTreeMap::new(),
            unavailable_hosted_features: Vec::new(),
            accounted_containers: vec!["api".to_owned(), "redis".to_owned()],
            omitted_children: Vec::new(),
            missing_required_services: Vec::new(),
            per_container: BTreeMap::from([
                (
                    "api".to_owned(),
                    ContainerResourceSummary {
                        name: "api".to_owned(),
                        role: ContainerServiceRole::Primary,
                        executable: Some("node".to_owned()),
                        image_digest: Some(format!("sha256:{}", "1".repeat(64))),
                        peak_sum_pss_bytes: 50_000_000,
                        peak_sum_uss_bytes: 40_000_000,
                        cpu_user_seconds: 0.5,
                        cpu_system_seconds: 0.1,
                        cpu_total_seconds: 0.6,
                        processes_observed: 2,
                        cpu_source: CpuAccountingSource::ProcPidNamespace,
                    },
                ),
                (
                    "redis".to_owned(),
                    ContainerResourceSummary {
                        name: "redis".to_owned(),
                        role: ContainerServiceRole::Sidecar,
                        executable: Some("redis-server".to_owned()),
                        image_digest: Some(format!("sha256:{}", "1".repeat(64))),
                        peak_sum_pss_bytes: 20_000_000,
                        peak_sum_uss_bytes: 18_000_000,
                        cpu_user_seconds: 0.2,
                        cpu_system_seconds: 0.05,
                        cpu_total_seconds: 0.25,
                        processes_observed: 1,
                        cpu_source: CpuAccountingSource::ProcPidNamespace,
                    },
                ),
            ]),
            total_peak_sum_pss_bytes: 70_000_000,
            total_ram_gb_seconds: 0.07,
            total_cpu_user_seconds: 0.7,
            total_cpu_system_seconds: 0.15,
            total_cpu_total_seconds: 0.85,
            total_processes_observed: 3,
            memory_samples: 4,
            surviving_containers: 0,
        }
    }

    fn sample_manifest() -> ContainerScaffoldManifest {
        ContainerScaffoldManifest {
            deployment_shape: "self-hosted-multi-service-pod".to_owned(),
            distinct_from: Vec::new(),
            executable: "node".to_owned(),
            image: "ghcr.io/firecrawl/firecrawl:latest".to_owned(),
            image_digest: format!("sha256:{}", "1".repeat(64)),
            containerfile: Some("Containerfile".to_owned()),
            services: sample_services(),
            effective_options: BTreeMap::new(),
            unavailable_hosted_features: Vec::new(),
        }
    }

    #[test]
    fn pod_image_and_accounting_require_observed_matching_services() {
        assert_eq!(
            validate_container_pod_evidence(&sample_manifest(), &sample_evidence(), "raw"),
            Vec::<String>::new()
        );
    }

    #[rstest::rstest]
    #[case::truncated("sha256:abc".to_owned())]
    #[case::zero(format!("sha256:{}", "0".repeat(64)))]
    #[case::different_image(format!("sha256:{}", "b".repeat(64)))]
    fn pod_rejects_mismatched_images(#[case] digest: String) {
        let mut evidence = sample_evidence();
        evidence.image_digest = digest;
        let issues = validate_container_pod_evidence(&sample_manifest(), &evidence, "raw");
        assert_eq!(issues.len(), 1, "{issues:?}");
    }

    #[rstest::rstest]
    #[case::missing_sidecar_digest(|e: &mut ContainerPodEvidence| e.per_container.get_mut("redis").expect("service").image_digest = None)]
    #[case::duplicate_accounting(|e: &mut ContainerPodEvidence| e.accounted_containers.push("redis".to_owned()))]
    #[case::negative_cpu(|e: &mut ContainerPodEvidence| e.total_cpu_user_seconds = -1.0)]
    #[case::nonfinite_ram(|e: &mut ContainerPodEvidence| e.total_ram_gb_seconds = f64::NAN)]
    #[case::no_memory_samples(|e: &mut ContainerPodEvidence| e.memory_samples = 0)]
    fn pod_rejects_incomplete_accounting(#[case] change: fn(&mut ContainerPodEvidence)) {
        let mut evidence = sample_evidence();
        change(&mut evidence);
        let issues = validate_container_pod_evidence(&sample_manifest(), &evidence, "raw");
        assert_eq!(issues.len(), 1, "{issues:?}");
    }

    #[test]
    fn pod_reports_all_invalid_resource_counters_together() {
        let mut invalid = sample_evidence();
        invalid.total_cpu_user_seconds = -1.0;
        invalid.total_ram_gb_seconds = f64::NAN;
        invalid.memory_samples = 0;
        let issues = validate_container_pod_evidence(&sample_manifest(), &invalid, "raw");
        assert_eq!(issues.len(), 3, "{issues:?}");
    }

    fn pod_with_browser() -> (ContainerScaffoldManifest, ContainerPodEvidence) {
        let mut manifest = sample_manifest();
        manifest.containerfile = None;
        let browser = "playwright-service";
        manifest.services[1].name = browser.to_owned();
        manifest.services[1].required = false;
        let mut evidence = sample_evidence();
        let mut renderer = evidence.per_container.remove("redis").expect("service");
        renderer.name = browser.to_owned();
        evidence.per_container.insert(browser.to_owned(), renderer);
        evidence.accounted_containers[1] = browser.to_owned();
        (manifest, evidence)
    }

    #[test]
    fn browser_sidecar_is_accepted_for_rendering() {
        let (manifest, evidence) = pod_with_browser();
        assert_eq!(
            validate_container_pod_evidence(&manifest, &evidence, "rendered"),
            Vec::<String>::new()
        );
    }

    #[rstest::rstest]
    #[case::raw("raw")]
    #[case::polite("polite")]
    #[case::extraction("extraction")]
    fn browser_sidecar_is_forbidden_for_http(#[case] scenario: &str) {
        let (manifest, evidence) = pod_with_browser();
        let issues = validate_container_pod_evidence(&manifest, &evidence, scenario);
        assert_eq!(issues.len(), 1, "{issues:?}");
    }

    #[rstest::rstest]
    #[case::raw("raw", 0)]
    #[case::rendered("rendered", 1)]
    fn browser_sidecar_is_required_only_for_rendering(
        #[case] scenario: &str,
        #[case] expected: usize,
    ) {
        let (manifest, mut evidence) = pod_with_browser();
        evidence.per_container.remove("playwright-service");
        evidence.accounted_containers.pop();
        evidence.total_processes_observed = 2;
        evidence.total_peak_sum_pss_bytes = 50_000_000;
        evidence.total_cpu_user_seconds = 0.5;
        evidence.total_cpu_system_seconds = 0.1;
        evidence.total_cpu_total_seconds = 0.6;
        let issues = validate_container_pod_evidence(&manifest, &evidence, scenario);
        assert_eq!(issues.len(), expected, "{issues:?}");
    }

    #[test]
    fn merge_pod_evidence_adds_pod_pss_and_cpu_to_client_usage() {
        let client = ProcessTreeUsage {
            cpu: Metric::Measured(CpuUsage {
                user_seconds: 0.1,
                system_seconds: 0.05,
            }),
            peak_memory_bytes: Metric::Measured(10_000_000),
            ram_gb_seconds: Metric::Measured(0.01),
            memory_samples: 2,
            memory_sample: MemorySample {
                sum_pss_bytes: Metric::Measured(10_000_000),
                sum_uss_bytes: Metric::Measured(8_000_000),
                ..MemorySample::not_applicable()
            },
            processes_observed: 1,
            wall_seconds: 1.0,
        };
        let evidence = sample_evidence();
        let unavailable = merge_pod_evidence_into_usage(
            ProcessTreeUsage {
                cpu: Metric::Denied,
                ram_gb_seconds: Metric::Unsupported,
                peak_memory_bytes: Metric::Denied,
                memory_sample: MemorySample::not_applicable(),
                ..client.clone()
            },
            &evidence,
        );
        assert_eq!(unavailable.cpu, Metric::Denied);
        assert_eq!(unavailable.ram_gb_seconds, Metric::Unsupported);
        assert_eq!(unavailable.peak_memory_bytes, Metric::Denied);
        assert_eq!(
            unavailable.memory_sample.sum_pss_bytes,
            Metric::NotApplicable
        );
        let incomplete = mark_unobserved_pod_usage(client.clone());
        assert!(matches!(incomplete.cpu, Metric::Partial { .. }));
        assert!(matches!(incomplete.ram_gb_seconds, Metric::Partial { .. }));
        assert!(matches!(
            incomplete.peak_memory_bytes,
            Metric::Partial { .. }
        ));
        assert!((incomplete.wall_seconds - client.wall_seconds).abs() < f64::EPSILON);
        let merged = merge_pod_evidence_into_usage(client, &evidence);
        // Sampling starts at service readiness. Independent peaks are only upper bounds.
        assert!(!merged.cpu.is_measured());
        assert!(!merged.ram_gb_seconds.is_measured());
        assert!(!merged.peak_memory_bytes.is_measured());
        assert!(!merged.memory_sample.sum_pss_bytes.is_measured());
        assert!(!merged.memory_sample.sum_uss_bytes.is_measured());
        assert_eq!(merged.memory_samples, 2);
        assert_eq!(merged.peak_memory_bytes.copied_value(), Some(80_000_000));
        assert_eq!(
            merged.memory_sample.sum_pss_bytes.copied_value(),
            Some(80_000_000)
        );
        let cpu = merged.cpu.value().expect("cpu measured");
        assert!((cpu.user_seconds - 0.8).abs() < 1e-9);
        assert!((cpu.system_seconds - 0.2).abs() < 1e-9);
        assert_eq!(merged.processes_observed, 4);
    }

    #[cfg(unix)]
    #[test]
    fn teardown_pod_podman_removes_containers_with_volumes_before_pod_rm() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let log_path = tmp.path().join("podman.log");
        let fake_podman = tmp.path().join("podman");
        let script = format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import pathlib, sys\n",
                "log = pathlib.Path({})\n",
                "args = sys.argv[1:]\n",
                "with log.open('a', encoding='utf-8') as f:\n",
                "    f.write(' '.join(args) + '\\n')\n",
                "if args[:2] == ['ps', '-a']:\n",
                "    if any('rm -f --volumes' in line for line in log.read_text(encoding='utf-8').splitlines()):\n",
                "        sys.exit(0)\n",
                "    print('cid-a\\ncid-b')\n",
                "    sys.exit(0)\n",
                "if args[:2] == ['pod', 'exists']:\n",
                "    sys.exit(1)\n",
                "sys.exit(0)\n",
            ),
            serde_json::to_string(&log_path.to_string_lossy().as_ref()).expect("encode log path")
        );
        std::fs::write(&fake_podman, script).expect("write fake podman");
        std::fs::set_permissions(&fake_podman, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake podman");

        let survivors =
            teardown_pod_with_binary(ContainerRuntime::Podman, fake_podman.as_os_str(), "pod-x")
                .expect("podman teardown succeeds");
        assert_eq!(survivors, 0);

        let calls: Vec<String> = std::fs::read_to_string(&log_path)
            .expect("read log")
            .lines()
            .map(str::to_owned)
            .collect();
        let rm_idx = calls
            .iter()
            .position(|line| line == "rm -f --volumes -t 0 cid-a cid-b")
            .unwrap_or_else(|| panic!("expected container rm with --volumes; calls={calls:?}"));
        let pod_rm_idx = calls
            .iter()
            .position(|line| line == "pod rm -f -t 0 pod-x")
            .unwrap_or_else(|| panic!("expected pod rm; calls={calls:?}"));
        assert!(rm_idx < pod_rm_idx, "calls={calls:?}");
    }

    #[cfg(unix)]
    #[test]
    fn teardown_pod_docker_removes_labeled_and_network_containers_and_reports_survivors() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let log_path = tmp.path().join("docker.log");
        let fake_docker = tmp.path().join("docker");
        let script = format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import pathlib, sys\n",
                "log = pathlib.Path({})\n",
                "args = sys.argv[1:]\n",
                "with log.open('a', encoding='utf-8') as f:\n",
                "    f.write(' '.join(args) + '\\n')\n",
                "if args[:2] == ['ps', '-a']:\n",
                "    removed = any(line.startswith('rm -f --volumes ') for line in log.read_text(encoding='utf-8').splitlines())\n",
                "    if 'label=' in ' '.join(args):\n",
                "        print('cid-stuck' if removed else 'cid-1\\ncid-stuck')\n",
                "    elif not removed:\n",
                "        print('cid-2')\n",
                "    sys.exit(0)\n",
                "sys.exit(0)\n",
            ),
            serde_json::to_string(&log_path.to_string_lossy().as_ref()).expect("encode log path")
        );
        std::fs::write(&fake_docker, script).expect("write fake docker");
        std::fs::set_permissions(&fake_docker, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake docker");

        let survivors =
            teardown_pod_with_binary(ContainerRuntime::Docker, fake_docker.as_os_str(), "pod-d")
                .expect("docker teardown returns real survivor count");
        assert_eq!(
            survivors, 1,
            "docker teardown must report surviving container instead of silent Ok(0)"
        );
        let calls: Vec<String> = std::fs::read_to_string(&log_path)
            .expect("read log")
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(
            calls
                .iter()
                .any(|line| line == "rm -f --volumes cid-1 cid-stuck cid-2"),
            "docker teardown must remove label+network containers with --volumes; calls={calls:?}"
        );
        assert!(
            calls.iter().any(|line| line == "network rm pod-d"),
            "docker teardown must clean up pod network; calls={calls:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn count_and_cleanup_surviving_containers_by_label_podman_counts_and_removes_containers_and_pods()
     {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let log_path = tmp.path().join("podman-label.log");
        let fake_podman = tmp.path().join("podman");
        let script = format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import pathlib, sys\n",
                "log = pathlib.Path({})\n",
                "args = sys.argv[1:]\n",
                "with log.open('a', encoding='utf-8') as f:\n",
                "    f.write(' '.join(args) + '\\n')\n",
                "lines = log.read_text(encoding='utf-8').splitlines()\n",
                "c_removed = any(line.startswith('rm -f --volumes -t 0 ') for line in lines)\n",
                "p_removed = any(line.startswith('pod rm -f -t 0 ') for line in lines)\n",
                "if args[:2] == ['ps', '-a']:\n",
                "    if not c_removed:\n",
                "        if any('pod=pod-leaked' in a for a in args):\n",
                "            print('cid-1\\ncid-sidecar')\n",
                "        else:\n",
                "            print('cid-1')\n",
                "    sys.exit(0)\n",
                "if args[:2] == ['pod', 'ps']:\n",
                "    if not p_removed:\n",
                "        print('pod-leaked')\n",
                "    sys.exit(0)\n",
                "sys.exit(0)\n",
            ),
            serde_json::to_string(&log_path.to_string_lossy().as_ref()).expect("encode log path")
        );
        std::fs::write(&fake_podman, script).expect("write fake podman");
        std::fs::set_permissions(&fake_podman, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake podman");

        let leaked = count_and_cleanup_surviving_containers_by_label_with_binary(
            ContainerRuntime::Podman,
            fake_podman.as_os_str(),
            BENCH_POD_RUN_LABEL,
            "run-leak-1",
        )
        .expect("podman label cleanup succeeds");
        assert_eq!(
            leaked, 2,
            "must report all surviving containers (including sidecar in labeled pod)"
        );

        let calls: Vec<String> = std::fs::read_to_string(&log_path)
            .expect("read log")
            .lines()
            .map(str::to_owned)
            .collect();
        let rm_idx = calls
            .iter()
            .position(|line| line == "rm -f --volumes -t 0 cid-1 cid-sidecar")
            .unwrap_or_else(|| panic!("expected container rm with --volumes; calls={calls:?}"));
        let pod_rm_idx = calls
            .iter()
            .position(|line| line == "pod rm -f -t 0 pod-leaked")
            .unwrap_or_else(|| panic!("expected pod rm; calls={calls:?}"));
        assert!(rm_idx < pod_rm_idx, "calls={calls:?}");

        // Second check sees 0 survivors and does not issue extra rm calls.
        let after = count_and_cleanup_surviving_containers_by_label_with_binary(
            ContainerRuntime::Podman,
            fake_podman.as_os_str(),
            BENCH_POD_RUN_LABEL,
            "run-leak-1",
        )
        .expect("second check succeeds");
        assert_eq!(after, 0);
    }

    #[cfg(unix)]
    #[test]
    fn count_and_cleanup_surviving_containers_by_label_docker_counts_and_removes_with_volumes() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let log_path = tmp.path().join("docker-label.log");
        let fake_docker = tmp.path().join("docker");
        let script = format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import pathlib, sys\n",
                "log = pathlib.Path({})\n",
                "args = sys.argv[1:]\n",
                "with log.open('a', encoding='utf-8') as f:\n",
                "    f.write(' '.join(args) + '\\n')\n",
                "lines = log.read_text(encoding='utf-8').splitlines()\n",
                "removed = any(line.startswith('rm -f --volumes ') for line in lines)\n",
                "if args[:2] == ['ps', '-a']:\n",
                "    if not removed:\n",
                "        print('cid-a\\ncid-b')\n",
                "    sys.exit(0)\n",
                "if args[:2] == ['network', 'ls']:\n",
                "    if not any(line.startswith('network rm ') for line in lines):\n",
                "        print('net-leaked')\n",
                "    sys.exit(0)\n",
                "sys.exit(0)\n",
            ),
            serde_json::to_string(&log_path.to_string_lossy().as_ref()).expect("encode log path")
        );
        std::fs::write(&fake_docker, script).expect("write fake docker");
        std::fs::set_permissions(&fake_docker, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake docker");

        let leaked = count_and_cleanup_surviving_containers_by_label_with_binary(
            ContainerRuntime::Docker,
            fake_docker.as_os_str(),
            BENCH_POD_RUN_LABEL,
            "run-docker-1",
        )
        .expect("docker label cleanup succeeds");
        assert_eq!(leaked, 2);

        let calls: Vec<String> = std::fs::read_to_string(&log_path)
            .expect("read log")
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(
            calls
                .iter()
                .any(|line| line == "rm -f --volumes cid-a cid-b"),
            "docker cleanup must remove containers with --volumes (no -t 0); calls={calls:?}"
        );
        assert!(
            calls.iter().any(|line| line == "network rm net-leaked"),
            "docker cleanup must remove labeled networks; calls={calls:?}"
        );

        let after = count_and_cleanup_surviving_containers_by_label_with_binary(
            ContainerRuntime::Docker,
            fake_docker.as_os_str(),
            BENCH_POD_RUN_LABEL,
            "run-docker-1",
        )
        .expect("second docker check succeeds");
        assert_eq!(after, 0);
    }

    #[cfg(unix)]
    pub(crate) fn run_test_with_fake_podman_on_path(
        test_name: &str,
        child_env: (&str, &str),
        leaked_containers: &[&str],
        leaked_pod: &str,
    ) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let log_path = tmp.path().join("fake-podman.log");
        let fake_podman = tmp.path().join("podman");
        let container_lines = leaked_containers.join("\n");
        let script = format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import pathlib, sys\n",
                "log = pathlib.Path({})\n",
                "args = sys.argv[1:]\n",
                "with log.open('a', encoding='utf-8') as f:\n",
                "    f.write(' '.join(args) + '\\n')\n",
                "if args[:2] == ['ps', '-a']:\n",
                "    if not any('pod=' in a for a in args):\n",
                "        print({})\n",
                "    sys.exit(0)\n",
                "if args[:2] == ['pod', 'ps']:\n",
                "    print({})\n",
                "    sys.exit(0)\n",
                "sys.exit(0)\n",
            ),
            serde_json::to_string(&log_path.to_string_lossy().as_ref()).expect("encode log path"),
            serde_json::to_string(&container_lines).expect("encode container lines"),
            serde_json::to_string(leaked_pod).expect("encode pod name"),
        );
        std::fs::write(&fake_podman, script).expect("write fake podman");
        std::fs::set_permissions(&fake_podman, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake podman");

        let mut path_entries = vec![tmp.path().to_path_buf()];
        if let Some(existing) = std::env::var_os("PATH") {
            path_entries.extend(std::env::split_paths(&existing));
        }
        let child_path = std::env::join_paths(path_entries).expect("join PATH");
        let out = Command::new(std::env::current_exe().expect("current_exe"))
            .args(["--exact", test_name, "--nocapture"])
            .env("PATH", child_path)
            .env(child_env.0, child_env.1)
            .output()
            .expect("spawn child test with fake podman on PATH");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "child test `{test_name}` failed:\nstdout={stdout}\nstderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(&log_path)
            .expect("read fake podman log")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    fn run_container_guard_child_mode(mode: &str) {
        match mode {
            "early" => {
                let early_err = (|| -> Result<(), &'static str> {
                    let _guard = ContainerRunLabelGuard::new("run-early-drop");
                    Err("simulated timeout or proving ground error")?;
                    Ok(())
                })();
                assert!(early_err.is_err());
            }
            "explicit" => {
                let guard = ContainerRunLabelGuard::new("run-explicit");
                assert_eq!(guard.run_label(), "run-explicit");
                let leaked = guard.verify_and_cleanup().expect("verify_and_cleanup");
                assert_eq!(leaked, 1);
            }
            other => panic!("unexpected child mode: {other}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn container_run_label_guard_cleans_up_on_early_return_drop_and_avoids_double_cleanup() {
        const CHILD_MODE_ENV: &str = "GF_TEST_CONTAINER_GUARD_CHILD_MODE";
        if let Ok(mode) = std::env::var(CHILD_MODE_ENV) {
            run_container_guard_child_mode(&mode);
            return;
        }

        let test_name = "container_pod::tests::container_run_label_guard_cleans_up_on_early_return_drop_and_avoids_double_cleanup";

        // 1. Early `?` return drops guard without verify_and_cleanup -> Drop MUST clean up.
        let drop_calls = run_test_with_fake_podman_on_path(
            test_name,
            (CHILD_MODE_ENV, "early"),
            &["cid-early"],
            "pod-early",
        );
        assert!(
            drop_calls
                .iter()
                .any(|line| line == "rm -f --volumes -t 0 cid-early"),
            "Drop must force-remove leaked containers; calls={drop_calls:?}"
        );
        assert!(
            drop_calls
                .iter()
                .any(|line| line == "pod rm -f -t 0 pod-early"),
            "Drop must force-remove leaked pods; calls={drop_calls:?}"
        );

        // 2. Explicit verify_and_cleanup cleans up once, reports leaked > 0, and Drop does NOT repeat.
        let explicit_calls = run_test_with_fake_podman_on_path(
            test_name,
            (CHILD_MODE_ENV, "explicit"),
            &["cid-early"],
            "pod-early",
        );
        let rm_count = explicit_calls
            .iter()
            .filter(|line| line.starts_with("rm -f --volumes -t 0 "))
            .count();
        assert_eq!(
            rm_count, 1,
            "verify_and_cleanup + Drop must clean up exactly once; calls={explicit_calls:?}"
        );
    }
}
