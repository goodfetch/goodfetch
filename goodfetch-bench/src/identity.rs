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

/// OS-collected hardware and kernel metadata shared across platform backends
/// when constructing a [`HostIdentity`] card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSystemMetadata {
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
    pub physical_memory_bytes: Option<u64>,
    /// Whether simultaneous multithreading (SMT / Hyper-Threading) is active.
    pub smt_enabled: Option<bool>,
    /// Whether CPU frequency boost / turbo is active.
    pub turbo_enabled: Option<bool>,
}

/// Complete host, build, and execution identity card attached to every JSON
/// and Markdown benchmark report.
///
/// `publishable` is strictly coupled to `execution_class` and `host_status`:
/// it is `true` if and only if `execution_class == ExecutionClass::StrictExclusive`
/// and `host_status.is_none()`. Deserializing an inconsistent JSON payload
/// fails closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawHostIdentity")]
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
    pinned_versions: BTreeMap<String, String>,
    /// Execution class (`strict-exclusive` or `dev-isolated`).
    pub execution_class: ExecutionClass,
    /// Whether this report is eligible for publication (`false` for `dev-isolated` or invalidated runs).
    publishable: bool,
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
    reproduction_command: String,
}

#[derive(Deserialize)]
struct RawHostIdentity {
    hardware: String,
    os: String,
    kernel: String,
    arch: String,
    cpu_model: String,
    logical_cpus: usize,
    #[serde(default)]
    physical_memory_bytes: Option<u64>,
    #[serde(default)]
    smt_enabled: Option<bool>,
    #[serde(default)]
    turbo_enabled: Option<bool>,
    thp_state: TransparentHugePagesState,
    allocator: String,
    build_profile: String,
    pgo: PgoDisclosure,
    symbol_ordering: OptimizationFlag,
    pinned_versions: BTreeMap<String, String>,
    execution_class: ExecutionClass,
    publishable: bool,
    #[serde(default)]
    host_status: Option<HostFailureStatus>,
    capabilities: HostCapabilities,
    #[serde(default)]
    core_assignment: Option<CoreAssignment>,
    page_cache_mode: PageCacheMode,
    network_shaper_mode: NetworkShaperMode,
    reproduction_command: String,
}

impl TryFrom<RawHostIdentity> for HostIdentity {
    type Error = String;

    fn try_from(raw: RawHostIdentity) -> Result<Self, Self::Error> {
        let expected_publishable = raw.execution_class.publishable() && raw.host_status.is_none();
        if raw.publishable != expected_publishable {
            return Err(format!(
                "inconsistent HostIdentity publishable={} for execution_class={} and host_status={:?} (expected {})",
                raw.publishable,
                raw.execution_class.label(),
                raw.host_status.map(HostFailureStatus::code),
                expected_publishable
            ));
        }
        Ok(Self {
            hardware: raw.hardware,
            os: raw.os,
            kernel: raw.kernel,
            arch: raw.arch,
            cpu_model: raw.cpu_model,
            logical_cpus: raw.logical_cpus,
            physical_memory_bytes: raw.physical_memory_bytes,
            smt_enabled: raw.smt_enabled,
            turbo_enabled: raw.turbo_enabled,
            thp_state: raw.thp_state,
            allocator: raw.allocator,
            build_profile: raw.build_profile,
            pgo: raw.pgo,
            symbol_ordering: raw.symbol_ordering,
            pinned_versions: raw.pinned_versions,
            execution_class: raw.execution_class,
            publishable: expected_publishable,
            host_status: raw.host_status,
            capabilities: raw.capabilities,
            core_assignment: raw.core_assignment,
            page_cache_mode: raw.page_cache_mode,
            network_shaper_mode: raw.network_shaper_mode,
            reproduction_command: raw.reproduction_command,
        })
    }
}

/// Build and run parameters supplied when assembling a [`HostIdentity`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostIdentityBuildParams {
    /// Global allocator summary.
    pub allocator: String,
    /// Cargo build profile name.
    pub build_profile: String,
    /// PGO disclosure.
    pub pgo: PgoDisclosure,
    /// Linker symbol-ordering status.
    pub symbol_ordering: OptimizationFlag,
    /// Pinned versions of Goodfetch, runtimes, and competitors.
    pub pinned_versions: BTreeMap<String, String>,
    /// Execution class for the run.
    pub execution_class: ExecutionClass,
    /// Optional disjoint core assignment applied.
    pub core_assignment: Option<CoreAssignment>,
    /// Page-cache mode requested for the run.
    pub page_cache_mode: PageCacheMode,
    /// Network shaper mode requested for the run.
    pub network_shaper_mode: NetworkShaperMode,
    /// Exact reproduction command line.
    pub reproduction_command: String,
}

impl HostIdentity {
    /// Constructs a validated [`HostIdentity`] from OS metadata, capabilities,
    /// THP state, and run parameters with `publishable` derived strictly from
    /// `execution_class`.
    #[must_use]
    pub fn from_parts(
        meta: HostSystemMetadata,
        capabilities: HostCapabilities,
        thp_state: TransparentHugePagesState,
        params: HostIdentityBuildParams,
    ) -> Self {
        let publishable = params.execution_class.publishable();
        Self {
            hardware: meta.hardware,
            os: meta.os,
            kernel: meta.kernel,
            arch: meta.arch,
            cpu_model: meta.cpu_model,
            logical_cpus: meta.logical_cpus,
            physical_memory_bytes: meta.physical_memory_bytes,
            smt_enabled: meta.smt_enabled,
            turbo_enabled: meta.turbo_enabled,
            thp_state,
            allocator: params.allocator,
            build_profile: params.build_profile,
            pgo: params.pgo,
            symbol_ordering: params.symbol_ordering,
            pinned_versions: params.pinned_versions,
            execution_class: params.execution_class,
            publishable,
            host_status: None,
            capabilities,
            core_assignment: params.core_assignment,
            page_cache_mode: params.page_cache_mode,
            network_shaper_mode: params.network_shaper_mode,
            reproduction_command: params.reproduction_command,
        }
    }

    /// Returns whether this report is eligible for publication (`true` iff
    /// `execution_class` is `strict-exclusive` and `host_status` is `None`).
    #[must_use]
    pub const fn is_publishable(&self) -> bool {
        self.execution_class.publishable() && self.host_status.is_none()
    }

    /// Returns the pinned version recorded for `name`, if present.
    #[must_use]
    pub fn pinned_version(&self, name: &str) -> Option<&str> {
        self.pinned_versions.get(name).map(String::as_str)
    }

    /// Returns the exact command line recorded to reproduce this run.
    #[must_use]
    pub fn reproduction_command(&self) -> &str {
        &self.reproduction_command
    }

    /// Returns the list of required named-machine provenance fields that are
    /// blank or placeholder values (`unknown`, `unnamed`, `n/a`, `none`, `-`).
    #[must_use]
    pub fn missing_named_machine_fields(&self) -> Vec<String> {
        let mut missing = Vec::new();
        if is_unnamed_field(&self.hardware) {
            missing.push("hardware".to_owned());
        }
        if is_unnamed_field(&self.cpu_model) {
            missing.push("cpu_model".to_owned());
        }
        if is_unnamed_field(&self.os) {
            missing.push("os".to_owned());
        }
        if self.reproduction_command.trim().is_empty() {
            missing.push("reproduction_command".to_owned());
        }
        missing
    }

    /// Verifies that the stored `publishable` flag agrees with `execution_class`
    /// and `host_status`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::ExecutionFailed`] if an inconsistent state is detected.
    pub fn validate(&self) -> Result<(), HostError> {
        let expected = self.is_publishable();
        if self.publishable != expected {
            return Err(HostError::ExecutionFailed {
                detail: format!(
                    "inconsistent HostIdentity publishable={} for execution_class={} and host_status={:?}",
                    self.publishable,
                    self.execution_class.label(),
                    self.host_status.map(HostFailureStatus::code),
                ),
            });
        }
        Ok(())
    }

    /// Verifies that an artifact's declared `execution_class` and `publishable`
    /// flag agree with this host identity.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when either field disagrees.
    pub fn verify_artifact_agreement(
        &self,
        execution_class: ExecutionClass,
        publishable: bool,
    ) -> Result<(), String> {
        if execution_class != self.execution_class {
            return Err(format!(
                "execution_class `{}` disagrees with host_identity `{}`",
                execution_class.label(),
                self.execution_class.label()
            ));
        }
        if publishable != self.is_publishable() {
            return Err(format!(
                "publishable={publishable} disagrees with host_identity.is_publishable()={}",
                self.is_publishable()
            ));
        }
        Ok(())
    }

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

    /// Serializes the identity card as pretty-printed JSON after enforcing the
    /// publishability invariant.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::ExecutionFailed`] if validation or JSON serialization fails.
    pub fn to_json_pretty(&self) -> Result<String, HostError> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(|error| HostError::ExecutionFailed {
            detail: format!("serializing HostIdentity JSON: {error}"),
        })
    }

    /// Parses and validates a [`HostIdentity`] card from JSON.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::ExecutionFailed`] if JSON parsing or invariant validation fails.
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
            self.is_publishable()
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

fn is_unnamed_field(value: &str) -> bool {
    let norm = value.trim().to_ascii_lowercase();
    norm.is_empty() || matches!(norm.as_str(), "unknown" | "unnamed" | "n/a" | "none" | "-")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::identity::{HostIdentity, HostIdentityBuildParams, HostSystemMetadata};
    use crate::types::{
        CoreAssignment, CoreIsolationMode, ExecutionClass, HostCapabilities, HostFailureStatus,
        NetworkShaperMode, OptimizationFlag, OptionalCapabilities, OptionalCapabilityState,
        PageCacheMode, PgoDisclosure, TransparentHugePagesState,
    };

    fn sample_identity() -> HostIdentity {
        HostIdentity::from_parts(
            HostSystemMetadata {
                hardware: "Hetzner Cloud CCX53".to_owned(),
                os: "Ubuntu 24.04 LTS".to_owned(),
                kernel: "6.8.0-49-generic".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "AMD EPYC-Milan".to_owned(),
                logical_cpus: 32,
                physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
                smt_enabled: Some(true),
                turbo_enabled: Some(false),
            },
            HostCapabilities {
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
            TransparentHugePagesState::Madvise,
            HostIdentityBuildParams {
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
                core_assignment: Some(CoreAssignment {
                    proving_ground_cores: vec![0, 1, 2, 3],
                    tool_cores: vec![4, 5, 6, 7],
                    mode: CoreIsolationMode::LinuxCgroupCpuset,
                }),
                page_cache_mode: PageCacheMode::Cold,
                network_shaper_mode: NetworkShaperMode::KernelTcNetem,
                reproduction_command:
                    "goodfetch-bench run --class strict-exclusive --page-cache cold".to_owned(),
            },
        )
    }

    #[test]
    fn host_identity_round_trips_through_json_without_loss() {
        let identity = sample_identity();

        let json = identity.to_json_pretty().expect("serialize HostIdentity");
        let parsed = HostIdentity::from_json(&json).expect("deserialize HostIdentity");

        assert_eq!(parsed, identity);
        assert!(parsed.is_publishable());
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

        assert!(!invalidated.is_publishable());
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

    #[test]
    fn rejects_inconsistent_publishable_in_json_or_after_mutation() {
        let json = sample_identity().to_json_pretty().expect("serialize");
        let forged_dev = json.replace(
            "\"execution_class\": \"strict-exclusive\"",
            "\"execution_class\": \"dev-isolated\"",
        );
        assert!(
            HostIdentity::from_json(&forged_dev).is_err(),
            "dev-isolated with publishable=true must fail closed"
        );

        let forged_invalidated = json.replace(
            "\"publishable\": true,",
            "\"publishable\": true,\n  \"host_status\": \"invalidated_host\",",
        );
        assert!(
            HostIdentity::from_json(&forged_invalidated).is_err(),
            "invalidated_host with publishable=true must fail closed"
        );

        let mut mutated = sample_identity();
        mutated.execution_class = ExecutionClass::DevIsolated;
        assert!(!mutated.is_publishable());
        assert!(mutated.to_json_pretty().is_err());
    }

    #[test]
    fn named_machine_validation_and_pinned_version_lookup() {
        let identity = sample_identity();
        assert_eq!(
            identity.missing_named_machine_fields(),
            Vec::<String>::new()
        );
        assert_eq!(identity.pinned_version("spider"), Some("2.53.9"));
        assert_eq!(identity.pinned_version("absent"), None);
        assert_eq!(
            identity.reproduction_command(),
            "goodfetch-bench run --class strict-exclusive --page-cache cold"
        );

        let mut unnamed = sample_identity();
        unnamed.hardware = "unknown".to_owned();
        unnamed.cpu_model = "   ".to_owned();
        unnamed.os = "N/A".to_owned();
        unnamed.reproduction_command = "  ".to_owned();
        assert_eq!(
            unnamed.missing_named_machine_fields(),
            vec!["hardware", "cpu_model", "os", "reproduction_command"]
        );
    }
}
