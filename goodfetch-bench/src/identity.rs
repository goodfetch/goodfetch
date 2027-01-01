//! Two-tier `HostIdentity` report card (`HostIdentityHard` + `HostIdentitySoft`
//! with deterministic `host_hard_hash` SHA-256), real build metadata detection,
//! JSON serialization, and Markdown rendering for benchmark provenance and
//! reproducibility (ADR 0025; #4151, #4697).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::types::{
    CoreAssignment, ExecutionClass, HostCapabilities, HostError, HostFailureStatus,
    NetworkShaperMode, OptimizationFlag, PageCacheMode, PgoDisclosure, TransparentHugePagesState,
};

const GIB_BYTES: f64 = 1024.0 * 1024.0 * 1024.0;
const HOST_HARD_HASH_DOMAIN: &[u8] = b"goodfetch-bench.host-identity-hard.v1\0";

/// Real compile-time and build-environment metadata captured by `build.rs` and
/// optional explicit runtime profile overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildMetadata {
    /// Global allocator linked into the active executable (`system`, `mimalloc`, `jemalloc`, etc.).
    pub allocator: String,
    /// Cargo optimization profile (`debug`, `release`, `bench`, `ci`, etc.).
    pub build_profile: String,
    /// Cargo `OPT_LEVEL` (`0`, `1`, `2`, `3`, `s`, `z`).
    pub opt_level: String,
    /// Profile-guided optimization (PGO) status and training profile summary.
    pub pgo: PgoDisclosure,
    /// Linker symbol-ordering status (`enabled` or `disabled`).
    pub symbol_ordering: OptimizationFlag,
}

impl BuildMetadata {
    /// Returns the Cargo profile recorded at compile time by `build.rs`.
    #[must_use]
    pub const fn compiled_profile() -> &'static str {
        env!("GOODFETCH_BENCH_BUILD_PROFILE")
    }

    /// Detects real build metadata from compile-time `build.rs` variables and
    /// optional explicit benchmark environment variables (`GOODFETCH_BENCH_ALLOCATOR`,
    /// `GOODFETCH_BENCH_PROFILE`, `GOODFETCH_PGO`, `GOODFETCH_SYMBOL_ORDERING`).
    #[must_use]
    pub fn current() -> Self {
        Self::current_with_profile_override(None)
    }

    /// Detects real build metadata with an optional explicit caller profile override.
    ///
    /// Empty overrides or `"auto"` defer to the compiled Cargo profile.
    #[must_use]
    #[expect(
        clippy::disallowed_methods,
        reason = "goodfetch-bench is a standalone benchmark harness reading explicit build/allocator/PGO profile env overrides (ADR 0025)"
    )]
    pub fn current_with_profile_override(profile_override: Option<&str>) -> Self {
        let env_allocator = std::env::var("GOODFETCH_BENCH_ALLOCATOR").ok();
        let env_profile = std::env::var("GOODFETCH_BENCH_PROFILE").ok();
        let env_pgo = std::env::var("GOODFETCH_PGO").ok();
        let env_symbol_ordering = std::env::var("GOODFETCH_SYMBOL_ORDERING").ok();
        Self::from_inputs(
            env!("GOODFETCH_BENCH_BUILD_PROFILE"),
            env!("GOODFETCH_BENCH_OPT_LEVEL"),
            env!("GOODFETCH_BENCH_COMPILED_ALLOCATOR"),
            env!("GOODFETCH_BENCH_COMPILED_PGO_PROFILE"),
            env!("GOODFETCH_BENCH_COMPILED_SYMBOL_ORDERING"),
            profile_override,
            env_allocator.as_deref(),
            env_profile.as_deref(),
            env_pgo.as_deref(),
            env_symbol_ordering.as_deref(),
        )
    }

    /// Pure deterministic constructor used by [`Self::current_with_profile_override`]
    /// and unit tests.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "pure test seam separates compile-time build.rs outputs from runtime env overrides without mutating process env"
    )]
    pub fn from_inputs(
        compiled_profile: &str,
        compiled_opt_level: &str,
        compiled_allocator: &str,
        compiled_pgo_profile: &str,
        compiled_symbol_ordering: &str,
        profile_override: Option<&str>,
        env_allocator: Option<&str>,
        env_profile: Option<&str>,
        env_pgo: Option<&str>,
        env_symbol_ordering: Option<&str>,
    ) -> Self {
        let allocator = non_empty_trimmed(env_allocator)
            .or_else(|| non_empty_trimmed(Some(compiled_allocator)))
            .unwrap_or("system")
            .to_owned();

        let build_profile = non_empty_trimmed(profile_override)
            .filter(|p| !p.eq_ignore_ascii_case("auto"))
            .or_else(|| non_empty_trimmed(env_profile))
            .or_else(|| non_empty_trimmed(Some(compiled_profile)))
            .unwrap_or("unknown")
            .to_owned();

        let opt_level = non_empty_trimmed(Some(compiled_opt_level))
            .unwrap_or("0")
            .to_owned();

        let pgo = match non_empty_trimmed(env_pgo) {
            Some(v)
                if v.eq_ignore_ascii_case("off")
                    || v.eq_ignore_ascii_case("disabled")
                    || v == "0" =>
            {
                PgoDisclosure::Disabled
            }
            Some(v) => PgoDisclosure::Enabled {
                training_workloads: v.to_owned(),
            },
            None => match non_empty_trimmed(Some(compiled_pgo_profile)) {
                Some(path) => PgoDisclosure::Enabled {
                    training_workloads: path.to_owned(),
                },
                None => PgoDisclosure::Disabled,
            },
        };

        let symbol_ordering = match non_empty_trimmed(env_symbol_ordering) {
            Some(v)
                if v.eq_ignore_ascii_case("enabled")
                    || v.eq_ignore_ascii_case("true")
                    || v.eq_ignore_ascii_case("on")
                    || v == "1" =>
            {
                OptimizationFlag::Enabled
            }
            Some(v)
                if v.eq_ignore_ascii_case("disabled")
                    || v.eq_ignore_ascii_case("false")
                    || v.eq_ignore_ascii_case("off")
                    || v == "0" =>
            {
                OptimizationFlag::Disabled
            }
            _ => {
                if compiled_symbol_ordering.eq_ignore_ascii_case("enabled") {
                    OptimizationFlag::Enabled
                } else {
                    OptimizationFlag::Disabled
                }
            }
        };

        Self {
            allocator,
            build_profile,
            opt_level,
            pgo,
            symbol_ordering,
        }
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Wall-clock time shared by benchmark artifacts and same-host request observations.
#[expect(
    clippy::disallowed_methods,
    reason = "stamps wall-clock UTC timestamps for benchmark artifacts via SystemTime::now (STYLE.md)"
)]
pub(crate) fn unix_time_now() -> Option<std::time::Duration> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
}

/// Formats the current wall-clock UTC timestamp as RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub fn format_utc_now() -> String {
    let secs = unix_time_now().map_or(0, |d| d.as_secs());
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

/// OS-collected hardware, kernel, and transient environmental metadata shared
/// across platform backends when constructing a [`HostIdentity`] card.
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
    /// CPU stepping identifier, when exposed by the OS.
    pub cpu_stepping: Option<String>,
    /// CPU microcode revision, when exposed by the OS.
    pub cpu_microcode: Option<String>,
    /// Logical CPU count visible to the host.
    pub logical_cpus: usize,
    /// Total physical RAM in bytes, if readable.
    pub physical_memory_bytes: Option<u64>,
    /// Whether simultaneous multithreading (SMT / Hyper-Threading) is active.
    pub smt_enabled: Option<bool>,
    /// Number of NUMA nodes visible to the host, when readable.
    pub numa_nodes: Option<u32>,
    /// Active CPU frequency scaling governor (for example `performance`), when readable.
    pub cpu_governor: Option<String>,
    /// Whether CPU frequency boost / turbo is active.
    pub turbo_enabled: Option<bool>,
    /// Hostname (soft identity only; never hashed into `host_hard_hash`).
    pub hostname: Option<String>,
    /// UTC capture timestamp (soft identity only; never hashed into `host_hard_hash`).
    pub captured_at: Option<String>,
    /// Transient environmental annotations (soft identity only; never hashed into `host_hard_hash`).
    pub transient_notes: BTreeMap<String, String>,
}

/// Immutable hardware, kernel, frequency/THP policy, and build equivalence tier
/// hashed deterministically into `host_hard_hash`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentityHard {
    /// CPU architecture (`x86_64`, `aarch64`, etc.).
    pub arch: String,
    /// Operating system name and version.
    pub os: String,
    /// Kernel release string.
    pub kernel: String,
    /// CPU brand/model string.
    pub cpu_model: String,
    /// CPU stepping identifier, when exposed by the OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_stepping: Option<String>,
    /// CPU microcode revision, when exposed by the OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_microcode: Option<String>,
    /// Logical CPU count visible to the host.
    pub logical_cpus: usize,
    /// Whether simultaneous multithreading (SMT / Hyper-Threading) is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smt_enabled: Option<bool>,
    /// Number of NUMA nodes visible to the host, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numa_nodes: Option<u32>,
    /// Total physical RAM in bytes, if readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_memory_bytes: Option<u64>,
    /// Active CPU frequency scaling governor, when exposed by the OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_governor: Option<String>,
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
}

impl HostIdentityHard {
    /// Computes the deterministic SHA-256 digest (`sha256:<64-hex>`) over every
    /// field of [`HostIdentityHard`].
    ///
    /// Invariant to [`HostIdentitySoft`] (hostname, timestamps, transient notes)
    /// and sensitive to any hardware, kernel, governor, THP, or build change.
    #[must_use]
    pub fn host_hard_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(HOST_HARD_HASH_DOMAIN);
        hash_str(&mut hasher, "arch", &self.arch);
        hash_str(&mut hasher, "os", &self.os);
        hash_str(&mut hasher, "kernel", &self.kernel);
        hash_str(&mut hasher, "cpu_model", &self.cpu_model);
        hash_opt_str(&mut hasher, "cpu_stepping", self.cpu_stepping.as_deref());
        hash_opt_str(&mut hasher, "cpu_microcode", self.cpu_microcode.as_deref());
        hash_u64(
            &mut hasher,
            "logical_cpus",
            u64::try_from(self.logical_cpus).unwrap_or(u64::MAX),
        );
        hash_opt_bool(&mut hasher, "smt_enabled", self.smt_enabled);
        hash_opt_u64(&mut hasher, "numa_nodes", self.numa_nodes.map(u64::from));
        hash_opt_u64(
            &mut hasher,
            "physical_memory_bytes",
            self.physical_memory_bytes,
        );
        hash_opt_str(&mut hasher, "cpu_governor", self.cpu_governor.as_deref());
        hash_opt_bool(&mut hasher, "turbo_enabled", self.turbo_enabled);
        hash_str(&mut hasher, "thp_state", self.thp_state.label());
        hash_str(&mut hasher, "allocator", &self.allocator);
        hash_str(&mut hasher, "build_profile", &self.build_profile);
        match &self.pgo {
            PgoDisclosure::Disabled => {
                hash_str(&mut hasher, "pgo", "disabled");
                hash_opt_str(&mut hasher, "pgo_training", None);
            }
            PgoDisclosure::Enabled { training_workloads } => {
                hash_str(&mut hasher, "pgo", "enabled");
                hash_opt_str(&mut hasher, "pgo_training", Some(training_workloads));
            }
        }
        hash_str(&mut hasher, "symbol_ordering", self.symbol_ordering.label());

        let digest = hasher.finalize();
        let mut hex = String::with_capacity("sha256:".len() + digest.len() * 2);
        hex.push_str("sha256:");
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }
}

fn hash_str(hasher: &mut Sha256, field: &str, value: &str) {
    hasher.update(field.as_bytes());
    hasher.update(b"=");
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update(b"\0");
}

fn hash_opt_str(hasher: &mut Sha256, field: &str, value: Option<&str>) {
    hasher.update(field.as_bytes());
    match value {
        Some(v) => {
            hasher.update(b"=1:");
            let len = u64::try_from(v.len()).unwrap_or(u64::MAX);
            hasher.update(len.to_le_bytes());
            hasher.update(v.as_bytes());
        }
        None => {
            hasher.update(b"=0");
        }
    }
    hasher.update(b"\0");
}

fn hash_u64(hasher: &mut Sha256, field: &str, value: u64) {
    hasher.update(field.as_bytes());
    hasher.update(b"=");
    hasher.update(value.to_le_bytes());
    hasher.update(b"\0");
}

fn hash_opt_u64(hasher: &mut Sha256, field: &str, value: Option<u64>) {
    hasher.update(field.as_bytes());
    match value {
        Some(v) => {
            hasher.update(b"=1:");
            hasher.update(v.to_le_bytes());
        }
        None => {
            hasher.update(b"=0");
        }
    }
    hasher.update(b"\0");
}

fn hash_opt_bool(hasher: &mut Sha256, field: &str, value: Option<bool>) {
    hasher.update(field.as_bytes());
    match value {
        Some(true) => hasher.update(b"=1:1"),
        Some(false) => hasher.update(b"=1:0"),
        None => hasher.update(b"=0"),
    }
    hasher.update(b"\0");
}

/// Transient environmental, labeling, and reproducibility metadata excluded
/// from `host_hard_hash`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentitySoft {
    /// Human-readable hardware description (model, cloud instance type, or CPU/board).
    pub hardware: String,
    /// Hostname observed when capturing the card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// UTC capture timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<String>,
    /// Transient environmental annotations (for example ambient sensor readings).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transient_notes: BTreeMap<String, String>,
    /// Pinned tool, runtime, and competitor versions (sorted deterministically).
    #[serde(default)]
    pub pinned_versions: BTreeMap<String, String>,
    /// Exact command line that reproduces this run.
    pub reproduction_command: String,
}

/// Complete two-tier host, build, and execution identity card attached to every
/// JSON and Markdown benchmark report.
///
/// `publishable` is strictly coupled to `execution_class` and `host_status`:
/// it is `true` if and only if `execution_class == ExecutionClass::StrictExclusive`
/// and `host_status.is_none()`. `host_hard_hash` must match
/// `hard.host_hard_hash()`. Deserializing an inconsistent JSON payload fails
/// closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawHostIdentity")]
pub struct HostIdentity {
    /// Immutable hardware, kernel, governor, THP, and build fingerprint.
    pub hard: HostIdentityHard,
    /// Deterministic SHA-256 digest of [`Self::hard`] (`sha256:<64-hex>`).
    pub host_hard_hash: String,
    /// Transient machine label, hostname, timestamps, notes, versions, and reproduction command.
    pub soft: HostIdentitySoft,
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
}

#[derive(Deserialize)]
struct RawHostIdentity {
    hard: HostIdentityHard,
    host_hard_hash: String,
    soft: HostIdentitySoft,
    execution_class: ExecutionClass,
    publishable: bool,
    #[serde(default)]
    host_status: Option<HostFailureStatus>,
    capabilities: HostCapabilities,
    #[serde(default)]
    core_assignment: Option<CoreAssignment>,
    page_cache_mode: PageCacheMode,
    network_shaper_mode: NetworkShaperMode,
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
        let expected_hash = raw.hard.host_hard_hash();
        if raw.host_hard_hash != expected_hash {
            return Err(format!(
                "inconsistent HostIdentity host_hard_hash `{}` (expected `{expected_hash}`)",
                raw.host_hard_hash
            ));
        }
        Ok(Self {
            hard: raw.hard,
            host_hard_hash: expected_hash,
            soft: raw.soft,
            execution_class: raw.execution_class,
            publishable: expected_publishable,
            host_status: raw.host_status,
            capabilities: raw.capabilities,
            core_assignment: raw.core_assignment,
            page_cache_mode: raw.page_cache_mode,
            network_shaper_mode: raw.network_shaper_mode,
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
    /// Constructs a validated two-tier [`HostIdentity`] from OS metadata,
    /// capabilities, THP state, and run parameters with `publishable` derived
    /// strictly from `execution_class` and `host_hard_hash` computed from
    /// [`HostIdentityHard`].
    #[must_use]
    pub fn from_parts(
        meta: HostSystemMetadata,
        capabilities: HostCapabilities,
        thp_state: TransparentHugePagesState,
        params: HostIdentityBuildParams,
    ) -> Self {
        let publishable = params.execution_class.publishable();
        let hard = HostIdentityHard {
            arch: meta.arch,
            os: meta.os,
            kernel: meta.kernel,
            cpu_model: meta.cpu_model,
            cpu_stepping: meta.cpu_stepping,
            cpu_microcode: meta.cpu_microcode,
            logical_cpus: meta.logical_cpus,
            smt_enabled: meta.smt_enabled,
            numa_nodes: meta.numa_nodes,
            physical_memory_bytes: meta.physical_memory_bytes,
            cpu_governor: meta.cpu_governor,
            turbo_enabled: meta.turbo_enabled,
            thp_state,
            allocator: params.allocator,
            build_profile: params.build_profile,
            pgo: params.pgo,
            symbol_ordering: params.symbol_ordering,
        };
        let host_hard_hash = hard.host_hard_hash();
        let soft = HostIdentitySoft {
            hardware: meta.hardware,
            hostname: meta.hostname,
            captured_at: meta.captured_at,
            transient_notes: meta.transient_notes,
            pinned_versions: params.pinned_versions,
            reproduction_command: params.reproduction_command,
        };
        Self {
            hard,
            host_hard_hash,
            soft,
            execution_class: params.execution_class,
            publishable,
            host_status: None,
            capabilities,
            core_assignment: params.core_assignment,
            page_cache_mode: params.page_cache_mode,
            network_shaper_mode: params.network_shaper_mode,
        }
    }

    /// Returns the deterministic SHA-256 digest of [`Self::hard`].
    #[must_use]
    pub fn host_hard_hash(&self) -> &str {
        &self.host_hard_hash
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
        self.soft.pinned_versions.get(name).map(String::as_str)
    }

    /// Returns the exact command line recorded to reproduce this run.
    #[must_use]
    pub fn reproduction_command(&self) -> &str {
        &self.soft.reproduction_command
    }

    /// Returns the list of required named-machine provenance fields that are
    /// blank or placeholder values (`unknown`, `unnamed`, `n/a`, `none`, `-`).
    #[must_use]
    pub fn missing_named_machine_fields(&self) -> Vec<String> {
        let mut missing = Vec::new();
        if is_unnamed_field(&self.soft.hardware) {
            missing.push("hardware".to_owned());
        }
        if is_unnamed_field(&self.hard.cpu_model) {
            missing.push("cpu_model".to_owned());
        }
        if is_unnamed_field(&self.hard.os) {
            missing.push("os".to_owned());
        }
        if self.soft.reproduction_command.trim().is_empty() {
            missing.push("reproduction_command".to_owned());
        }
        missing
    }

    /// Verifies that `publishable` agrees with `execution_class` and `host_status`,
    /// and that `host_hard_hash` matches `hard.host_hard_hash()`.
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
        let expected_hash = self.hard.host_hard_hash();
        if self.host_hard_hash != expected_hash {
            return Err(HostError::ExecutionFailed {
                detail: format!(
                    "inconsistent HostIdentity host_hard_hash `{}` (expected `{expected_hash}`)",
                    self.host_hard_hash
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
    /// publishability and hard-hash invariants.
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
        let _ = writeln!(out, "- **Host hard hash:** `{}`", self.host_hard_hash);
        let _ = writeln!(out, "- **Hardware:** {}", self.soft.hardware);
        if let Some(hostname) = &self.soft.hostname {
            let _ = writeln!(out, "- **Hostname:** {hostname}");
        }
        if let Some(captured_at) = &self.soft.captured_at {
            let _ = writeln!(out, "- **Captured at:** {captured_at}");
        }
        self.write_hard_markdown(&mut out);
        self.write_isolation_and_soft_markdown(&mut out);
        out
    }

    fn write_hard_markdown(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "- **OS / Kernel:** {} ({}, {})",
            self.hard.os, self.hard.kernel, self.hard.arch
        );
        let _ = writeln!(
            out,
            "- **CPU:** {} ({} logical CPUs)",
            self.hard.cpu_model, self.hard.logical_cpus
        );
        if self.hard.cpu_stepping.is_some()
            || self.hard.cpu_microcode.is_some()
            || self.hard.numa_nodes.is_some()
            || self.hard.cpu_governor.is_some()
        {
            let _ = writeln!(
                out,
                "- **CPU detail:** stepping={}, microcode={}, numa_nodes={}, governor={}",
                self.hard.cpu_stepping.as_deref().unwrap_or("unknown"),
                self.hard.cpu_microcode.as_deref().unwrap_or("unknown"),
                self.hard
                    .numa_nodes
                    .map_or_else(|| "unknown".to_owned(), |n| n.to_string()),
                self.hard.cpu_governor.as_deref().unwrap_or("unknown"),
            );
        }
        let _ = writeln!(
            out,
            "- **Memory:** {}",
            self.hard
                .physical_memory_bytes
                .map_or_else(|| "unknown".to_owned(), format_gib)
        );
        let _ = writeln!(
            out,
            "- **SMT / Turbo / THP:** smt={}, turbo={}, thp={}",
            opt_bool_label(self.hard.smt_enabled),
            opt_bool_label(self.hard.turbo_enabled),
            self.hard.thp_state.label()
        );
        let _ = writeln!(out, "- **Allocator:** {}", self.hard.allocator);
        let _ = writeln!(out, "- **Build profile:** {}", self.hard.build_profile);
        let _ = writeln!(
            out,
            "- **PGO:** {} (training workloads: {})",
            self.hard.pgo.label(),
            self.hard.pgo.training_workloads_label()
        );
        let _ = writeln!(
            out,
            "- **Symbol ordering:** {}",
            self.hard.symbol_ordering.label()
        );
    }

    fn write_isolation_and_soft_markdown(&self, out: &mut String) {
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
            if assignment.harness_cores.is_empty() {
                let _ = writeln!(
                    out,
                    "- **Core assignment:** proving_ground={:?}, tool={:?} ({})",
                    assignment.proving_ground_cores,
                    assignment.tool_cores,
                    assignment.mode.label()
                );
            } else {
                let _ = writeln!(
                    out,
                    "- **Core assignment:** proving_ground={:?}, tool={:?}, harness={:?} ({})",
                    assignment.proving_ground_cores,
                    assignment.tool_cores,
                    assignment.harness_cores,
                    assignment.mode.label()
                );
            }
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
        let versions = if self.soft.pinned_versions.is_empty() {
            "none".to_owned()
        } else {
            self.soft
                .pinned_versions
                .iter()
                .map(|(tool, version)| format!("{tool}={version}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(out, "- **Pinned versions:** {versions}");
        let _ = writeln!(
            out,
            "- **Reproduction command:** `{}`",
            self.soft.reproduction_command
        );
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
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use crate::identity::{
        BuildMetadata, HostIdentity, HostIdentityBuildParams, HostSystemMetadata,
    };
    use crate::types::{
        CoreAssignment, CoreIsolationMode, ExecutionClass, HostCapabilities, HostFailureStatus,
        NetworkShaperMode, OptimizationFlag, OptionalCapabilities, OptionalCapabilityState,
        PageCacheMode, PgoDisclosure, TransparentHugePagesState,
    };

    fn sample_metadata() -> HostSystemMetadata {
        HostSystemMetadata {
            hardware: "Hetzner Cloud CCX53".to_owned(),
            os: "Ubuntu 24.04 LTS".to_owned(),
            kernel: "6.8.0-49-generic".to_owned(),
            arch: "x86_64".to_owned(),
            cpu_model: "AMD EPYC-Milan".to_owned(),
            cpu_stepping: Some("1".to_owned()),
            cpu_microcode: Some("0xa0011d5".to_owned()),
            logical_cpus: 32,
            physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
            smt_enabled: Some(true),
            numa_nodes: Some(1),
            cpu_governor: Some("performance".to_owned()),
            turbo_enabled: Some(false),
            hostname: Some("ccx53-bench-01".to_owned()),
            captured_at: Some("2026-12-10T18:00:00Z".to_owned()),
            transient_notes: BTreeMap::from([("ambient_c".to_owned(), "24".to_owned())]),
        }
    }

    pub(crate) fn sample_identity() -> HostIdentity {
        HostIdentity::from_parts(
            sample_metadata(),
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
                    proving_ground_cores: vec![0, 2, 4, 6],
                    tool_cores: vec![12, 14, 16, 18],
                    harness_cores: vec![8, 10],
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
    fn host_hard_hash_is_deterministic_invariant_to_soft_and_sensitive_to_hard_fields() {
        type HardMutation = (&'static str, fn(&mut super::HostIdentityHard));

        let base = sample_identity();
        assert!(base.host_hard_hash.starts_with("sha256:"));
        assert_eq!(base.host_hard_hash.len(), "sha256:".len() + 64);
        assert_eq!(base.host_hard_hash, base.hard.host_hard_hash());

        // Mutating any soft field must never change host_hard_hash.
        let mut soft_meta = sample_metadata();
        soft_meta.hardware = "Renamed Host Label".to_owned();
        soft_meta.hostname = Some("different-hostname.internal".to_owned());
        soft_meta.captured_at = Some("2027-01-01T00:00:00Z".to_owned());
        soft_meta
            .transient_notes
            .insert("note".to_owned(), "changed".to_owned());
        let soft_changed = HostIdentity::from_parts(
            soft_meta,
            base.capabilities.clone(),
            base.hard.thp_state,
            HostIdentityBuildParams {
                allocator: base.hard.allocator.clone(),
                build_profile: base.hard.build_profile.clone(),
                pgo: base.hard.pgo.clone(),
                symbol_ordering: base.hard.symbol_ordering,
                pinned_versions: BTreeMap::from([("extra".to_owned(), "9.9.9".to_owned())]),
                execution_class: base.execution_class,
                core_assignment: base.core_assignment.clone(),
                page_cache_mode: base.page_cache_mode,
                network_shaper_mode: base.network_shaper_mode,
                reproduction_command: "goodfetch-bench different-cmd".to_owned(),
            },
        );
        assert_eq!(
            soft_changed.host_hard_hash, base.host_hard_hash,
            "HostIdentitySoft changes must never alter host_hard_hash"
        );

        // Mutating each hard field must change host_hard_hash.
        let hard_mutations: [HardMutation; 10] = [
            ("cpu_model", |h| h.cpu_model = "AMD EPYC-Genoa".to_owned()),
            ("cpu_stepping", |h| h.cpu_stepping = Some("2".to_owned())),
            ("cpu_microcode", |h| {
                h.cpu_microcode = Some("0xa0011e0".to_owned());
            }),
            ("kernel", |h| h.kernel = "6.11.0-generic".to_owned()),
            ("cpu_governor", |h| {
                h.cpu_governor = Some("powersave".to_owned());
            }),
            ("thp_state", |h| {
                h.thp_state = TransparentHugePagesState::Never;
            }),
            ("allocator", |h| h.allocator = "system".to_owned()),
            ("build_profile", |h| h.build_profile = "bench".to_owned()),
            ("pgo", |h| h.pgo = PgoDisclosure::Disabled),
            ("symbol_ordering", |h| {
                h.symbol_ordering = OptimizationFlag::Disabled;
            }),
        ];
        for (field, mutate) in hard_mutations {
            let mut mutated = base.hard.clone();
            mutate(&mut mutated);
            assert_ne!(
                mutated.host_hard_hash(),
                base.host_hard_hash,
                "mutating hard field `{field}` must change host_hard_hash"
            );
        }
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

        let hash_line = format!("- **Host hard hash:** `{}`", identity.host_hard_hash);
        for expected in [
            hash_line.as_str(),
            "- **Hardware:** Hetzner Cloud CCX53",
            "- **Hostname:** ccx53-bench-01",
            "- **OS / Kernel:** Ubuntu 24.04 LTS (6.8.0-49-generic, x86_64)",
            "- **CPU:** AMD EPYC-Milan (32 logical CPUs)",
            "- **CPU detail:** stepping=1, microcode=0xa0011d5, numa_nodes=1, governor=performance",
            "- **Memory:** 128.0 GiB",
            "- **SMT / Turbo / THP:** smt=on, turbo=off, thp=madvise",
            "- **Allocator:** mimalloc",
            "- **Build profile:** release",
            "- **PGO:** enabled (training workloads: 12 workloads)",
            "- **Symbol ordering:** enabled",
            "- **Execution class:** strict-exclusive (publishable: true)",
            "- **OS isolation capabilities:** core_isolation=linux_cgroup_cpuset, executable_page_cache_eviction=true, tc_netem=true, uncached_data_reads=true",
            "- **Core assignment:** proving_ground=[0, 2, 4, 6], tool=[12, 14, 16, 18], harness=[8, 10] (linux_cgroup_cpuset)",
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

        let forged_hash = json.replace(
            &sample_identity().host_hard_hash,
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        );
        assert!(
            HostIdentity::from_json(&forged_hash).is_err(),
            "forged host_hard_hash must fail closed"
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
        unnamed.soft.hardware = "unknown".to_owned();
        unnamed.hard.cpu_model = "   ".to_owned();
        unnamed.hard.os = "N/A".to_owned();
        unnamed.soft.reproduction_command = "  ".to_owned();
        assert_eq!(
            unnamed.missing_named_machine_fields(),
            vec!["hardware", "cpu_model", "os", "reproduction_command"]
        );
    }

    #[test]
    fn build_metadata_detects_real_compile_and_env_flags() {
        let current = BuildMetadata::current();
        assert_ne!(current.build_profile, "");
        assert_ne!(current.allocator, "");
        assert_ne!(current.opt_level, "");

        let compiled_pgo = BuildMetadata::from_inputs(
            "release",
            "3",
            "mimalloc",
            "/tmp/merged.profdata",
            "enabled",
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(compiled_pgo.allocator, "mimalloc");
        assert_eq!(compiled_pgo.build_profile, "release");
        assert_eq!(
            compiled_pgo.pgo,
            PgoDisclosure::Enabled {
                training_workloads: "/tmp/merged.profdata".to_owned(),
            }
        );
        assert_eq!(compiled_pgo.symbol_ordering, OptimizationFlag::Enabled);

        let env_disabled = BuildMetadata::from_inputs(
            "release",
            "3",
            "mimalloc",
            "/tmp/merged.profdata",
            "enabled",
            Some("auto"),
            Some("system"),
            Some("base-matched"),
            Some("off"),
            Some("disabled"),
        );
        assert_eq!(env_disabled.allocator, "system");
        assert_eq!(env_disabled.build_profile, "base-matched");
        assert_eq!(env_disabled.pgo, PgoDisclosure::Disabled);
        assert_eq!(env_disabled.symbol_ordering, OptimizationFlag::Disabled);
    }
}
