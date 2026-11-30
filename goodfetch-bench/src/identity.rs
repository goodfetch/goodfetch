//! `HostIdentity` report card: complete JSON serialization and Markdown
//! rendering for benchmark provenance and reproducibility (ADR 0025; #4151).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::types::{
    CoreAssignment, ExecutionClass, HostCapabilities, HostError, HostFailureStatus,
    NetworkShaperMode, OptimizationFlag, PageCacheMode, PgoDisclosure, TransparentHugePagesState,
};

const GIB_BYTES: f64 = 1024.0 * 1024.0 * 1024.0;

/// Complete host, build, and execution identity card attached to every JSON
/// and Markdown benchmark report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentity {
    /// Human-readable hardware description (model, cloud instance type, or CPU/board).
    pub hardware: String,
    /// Operating system name and version.
    pub os: String,
    /// Kernel release string.
    pub kernel: String,
    /// CPU architecture (`x86_64`, `aarch64`, etc.).
    pub arch: String,
    /// CPU brand/model string.
    pub cpu_model: String,
    /// Logical CPU count visible to the host.
    pub logical_cpus: usize,
    /// Total physical RAM in bytes, if readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_memory_bytes: Option<u64>,
    /// Whether simultaneous multithreading (SMT / Hyper-Threading) is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smt_enabled: Option<bool>,
    /// Whether CPU frequency boost / turbo is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turbo_enabled: Option<bool>,
    /// Host transparent huge pages (THP) setting.
    pub thp_state: TransparentHugePagesState,
    /// Global allocator disclosure.
    pub allocator: String,
    /// Cargo build profile (for example `release`, `bench`, `ci`).
    pub build_profile: String,
    /// Profile-guided optimization (PGO) status and training workload summary.
    pub pgo: PgoDisclosure,
    /// Linker symbol-ordering status.
    pub symbol_ordering: OptimizationFlag,
    /// Pinned tool, runtime, and competitor versions (sorted deterministically).
    pub pinned_versions: BTreeMap<String, String>,
    /// Execution class (`strict-exclusive` or `dev-isolated`).
    pub execution_class: ExecutionClass,
    /// Whether this report is eligible for publication (`false` for `dev-isolated` or invalidated runs).
    pub publishable: bool,
    /// Optional fail-closed host status tag propagated to every derived view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_status: Option<HostFailureStatus>,
    /// Active OS isolation and optional host capability disclosures.
    pub capabilities: HostCapabilities,
    /// Disjoint core assignment applied for this run, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_assignment: Option<CoreAssignment>,
    /// Requested page-cache conditioning mode.
    pub page_cache_mode: PageCacheMode,
    /// Active network shaper mode.
    pub network_shaper_mode: NetworkShaperMode,
    /// Exact command line that reproduces this run.
    pub reproduction_command: String,
}

impl HostIdentity {
    /// Returns a copy stamped with a fail-closed host status (such as
    /// `invalidated_host`) and marked non-publishable so every derived view
    /// inherits the invalidation.
    #[must_use]
    pub fn invalidated(&self, status: HostFailureStatus) -> Self {
        let mut copy = self.clone();
        copy.host_status = Some(status);
        copy.publishable = false;
        copy
    }

    /// Serializes the identity card as pretty-printed JSON.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::ExecutionFailed`] if JSON serialization fails.
    pub fn to_json_pretty(&self) -> Result<String, HostError> {
        serde_json::to_string_pretty(self).map_err(|error| HostError::ExecutionFailed {
            detail: format!("serializing HostIdentity JSON: {error}"),
        })
    }

    /// Parses a [`HostIdentity`] card from JSON.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::ExecutionFailed`] if JSON parsing fails.
    pub fn from_json(raw: &str) -> Result<Self, HostError> {
        serde_json::from_str(raw).map_err(|error| HostError::ExecutionFailed {
            detail: format!("parsing HostIdentity JSON: {error}"),
        })
    }

    /// Renders a complete, deterministic Markdown identity card.
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "## Host Identity Card\n");
        let _ = writeln!(out, "- **Hardware:** {}", self.hardware);
        let _ = writeln!(
            out,
            "- **OS / Kernel:** {} ({}, {})",
            self.os, self.kernel, self.arch
        );
        let _ = writeln!(
            out,
            "- **CPU:** {} ({} logical CPUs)",
            self.cpu_model, self.logical_cpus
        );
        let _ = writeln!(
            out,
            "- **Memory:** {}",
            self.physical_memory_bytes
                .map_or_else(|| "unknown".to_owned(), format_gib)
        );
        let _ = writeln!(
            out,
            "- **SMT / Turbo / THP:** smt={}, turbo={}, thp={}",
            opt_bool_label(self.smt_enabled),
            opt_bool_label(self.turbo_enabled),
            self.thp_state.label()
        );
        let _ = writeln!(out, "- **Allocator:** {}", self.allocator);
        let _ = writeln!(out, "- **Build profile:** {}", self.build_profile);
        let _ = writeln!(
            out,
            "- **PGO:** {} (training workloads: {})",
            self.pgo.label(),
            self.pgo.training_workloads_label()
        );
        let _ = writeln!(
            out,
            "- **Symbol ordering:** {}",
            self.symbol_ordering.label()
        );
        let _ = writeln!(
            out,
            "- **Execution class:** {} (publishable: {})",
            self.execution_class.label(),
            self.publishable
        );
        if let Some(status) = self.host_status {
            let _ = writeln!(out, "- **Host status:** `{}`", status.code());
        }
        let _ = writeln!(
            out,
            "- **OS isolation capabilities:** core_isolation={}, executable_page_cache_eviction={}, tc_netem={}, uncached_data_reads={}",
            self.capabilities.core_isolation.label(),
            self.capabilities.can_evict_executable_page_cache,
            self.capabilities.can_use_tc_netem,
            self.capabilities.supports_uncached_data_reads
        );
        if let Some(assignment) = &self.core_assignment {
            let _ = writeln!(
                out,
                "- **Core assignment:** proving_ground={:?}, tool={:?} ({})",
                assignment.proving_ground_cores,
                assignment.tool_cores,
                assignment.mode.label()
            );
        }
        let _ = writeln!(
            out,
            "- **Optional host capabilities:** perf_event_paranoid={}, cgroup_v2={}, tc_netem={}, valgrind={}, samply={}",
            self.capabilities.optional.perf_event_paranoid.summary(),
            self.capabilities.optional.cgroup_v2.summary(),
            self.capabilities.optional.tc_netem.summary(),
            self.capabilities.optional.valgrind.summary(),
            self.capabilities.optional.samply.summary(),
        );
        let _ = writeln!(
            out,
            "- **Page-cache mode:** {}",
            self.page_cache_mode.label()
        );
        let _ = writeln!(
            out,
            "- **Network shaper mode:** {}",
            self.network_shaper_mode.label()
        );
        let versions = if self.pinned_versions.is_empty() {
            "none".to_owned()
        } else {
            self.pinned_versions
                .iter()
                .map(|(tool, version)| format!("{tool}={version}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(out, "- **Pinned versions:** {versions}");
        let _ = writeln!(
            out,
            "- **Reproduction command:** `{}`",
            self.reproduction_command
        );
        out
    }
}

const fn opt_bool_label(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "on",
        Some(false) => "off",
        None => "unknown",
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "physical memory in bytes is well below 2^52 precision threshold for GiB display"
)]
fn format_gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB_BYTES)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::identity::HostIdentity;
    use crate::types::{
        CoreAssignment, CoreIsolationMode, ExecutionClass, HostCapabilities, HostFailureStatus,
        NetworkShaperMode, OptimizationFlag, OptionalCapabilities, OptionalCapabilityState,
        PageCacheMode, PgoDisclosure, TransparentHugePagesState,
    };

    fn sample_identity() -> HostIdentity {
        HostIdentity {
            hardware: "Hetzner Cloud CCX53".to_owned(),
            os: "Ubuntu 24.04 LTS".to_owned(),
            kernel: "6.8.0-49-generic".to_owned(),
            arch: "x86_64".to_owned(),
            cpu_model: "AMD EPYC-Milan".to_owned(),
            logical_cpus: 32,
            physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
            smt_enabled: Some(true),
            turbo_enabled: Some(false),
            thp_state: TransparentHugePagesState::Madvise,
            allocator: "mimalloc".to_owned(),
            build_profile: "release".to_owned(),
            pgo: PgoDisclosure::Enabled {
                training_workloads: "12 workloads".to_owned(),
            },
            symbol_ordering: OptimizationFlag::Enabled,
            pinned_versions: BTreeMap::from([
                ("foxhound".to_owned(), "0.0.0-dev".to_owned()),
                ("spider".to_owned(), "2.53.9".to_owned()),
            ]),
            execution_class: ExecutionClass::StrictExclusive,
            publishable: true,
            host_status: None,
            capabilities: HostCapabilities {
                os: "linux".to_owned(),
                core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                can_evict_executable_page_cache: true,
                can_use_tc_netem: true,
                supports_uncached_data_reads: true,
                optional: OptionalCapabilities {
                    perf_event_paranoid: OptionalCapabilityState::Available {
                        detail: "1".to_owned(),
                    },
                    cgroup_v2: OptionalCapabilityState::Available {
                        detail: "user.slice delegated".to_owned(),
                    },
                    tc_netem: OptionalCapabilityState::Available {
                        detail: "sch_netem loaded".to_owned(),
                    },
                    valgrind: OptionalCapabilityState::Available {
                        detail: "3.24.0".to_owned(),
                    },
                    samply: OptionalCapabilityState::Unavailable {
                        reason: "not installed".to_owned(),
                    },
                },
            },
            core_assignment: Some(CoreAssignment {
                proving_ground_cores: vec![0, 1, 2, 3],
                tool_cores: vec![4, 5, 6, 7],
                mode: CoreIsolationMode::LinuxCgroupCpuset,
            }),
            page_cache_mode: PageCacheMode::Cold,
            network_shaper_mode: NetworkShaperMode::KernelTcNetem,
            reproduction_command: "goodfetch-bench run --class strict-exclusive --page-cache cold"
                .to_owned(),
        }
    }

    #[test]
    fn host_identity_round_trips_through_json_without_loss() {
        let identity = sample_identity();

        let json = identity.to_json_pretty().expect("serialize HostIdentity");
        let parsed = HostIdentity::from_json(&json).expect("deserialize HostIdentity");

        assert_eq!(parsed, identity);
    }

    #[test]
    fn host_identity_markdown_contains_all_required_fields() {
        let identity = sample_identity();
        let md = identity.render_markdown();

        for expected in [
            "- **Hardware:** Hetzner Cloud CCX53",
            "- **OS / Kernel:** Ubuntu 24.04 LTS (6.8.0-49-generic, x86_64)",
            "- **CPU:** AMD EPYC-Milan (32 logical CPUs)",
            "- **Memory:** 128.0 GiB",
            "- **SMT / Turbo / THP:** smt=on, turbo=off, thp=madvise",
            "- **Allocator:** mimalloc",
            "- **Build profile:** release",
            "- **PGO:** enabled (training workloads: 12 workloads)",
            "- **Symbol ordering:** enabled",
            "- **Execution class:** strict-exclusive (publishable: true)",
            "- **OS isolation capabilities:** core_isolation=linux_cgroup_cpuset, executable_page_cache_eviction=true, tc_netem=true, uncached_data_reads=true",
            "- **Core assignment:** proving_ground=[0, 1, 2, 3], tool=[4, 5, 6, 7] (linux_cgroup_cpuset)",
            "- **Optional host capabilities:** perf_event_paranoid=available (1), cgroup_v2=available (user.slice delegated), tc_netem=available (sch_netem loaded), valgrind=available (3.24.0), samply=unavailable (not installed)",
            "- **Page-cache mode:** cold",
            "- **Network shaper mode:** tc-netem",
            "- **Pinned versions:** foxhound=0.0.0-dev, spider=2.53.9",
            "- **Reproduction command:** `goodfetch-bench run --class strict-exclusive --page-cache cold`",
        ] {
            assert!(md.contains(expected), "missing `{expected}` in:\n{md}");
        }
    }

    #[test]
    fn invalidated_identity_propagates_status_and_clears_publishable() {
        let invalidated = sample_identity().invalidated(HostFailureStatus::InvalidatedHost);

        assert!(!invalidated.publishable);
        assert_eq!(
            invalidated.host_status,
            Some(HostFailureStatus::InvalidatedHost)
        );
        let md = invalidated.render_markdown();
        assert!(md.contains("- **Execution class:** strict-exclusive (publishable: false)"));
        assert!(md.contains("- **Host status:** `invalidated_host`"));

        let json = invalidated.to_json_pretty().expect("serialize invalidated");
        let parsed = HostIdentity::from_json(&json).expect("parse invalidated");
        assert_eq!(parsed, invalidated);
    }
}
