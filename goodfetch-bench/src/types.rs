//! Immutable domain types for cross-platform host metrology, fail-closed
//! execution classes, capability disclosure, and process-tree accounting.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Execution class governing host isolation, locking, and publishability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionClass {
    /// Exclusive host lock, per-block CPU/memory/I/O/thermal calm checks, and
    /// disjoint core assignment where supported. Required for Layer 2, Layer 3,
    /// Baseline 0, and any publishable report.
    StrictExclusive,
    /// Explicit opt-in for Layer 1 rapid iteration only: zero quiet-wait sleep
    /// on deterministic counted runs, reserved quiet-share cores on quick wall
    /// runs, always stamped `publishable = false`.
    DevIsolated,
}

impl ExecutionClass {
    /// Whether measurements produced under this execution class are eligible
    /// for publication.
    pub const fn publishable(self) -> bool {
        match self {
            Self::StrictExclusive => true,
            Self::DevIsolated => false,
        }
    }

    /// Stable kebab-case label used in reports and logs.
    pub const fn label(self) -> &'static str {
        match self {
            Self::StrictExclusive => "strict-exclusive",
            Self::DevIsolated => "dev-isolated",
        }
    }
}

/// Whether a workload measures deterministic counts or wall-clock time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    /// Deterministic instruction, allocation, or structural-work counts.
    DeterministicCounted,
    /// Wall-clock or throughput timing sensitive to host noise.
    TimedWall,
}

/// Requested executable and data page-cache conditioning before a trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PageCacheMode {
    /// Evict executable and data pages before the trial so code faults in cold.
    Cold,
    /// Pre-warm executable and data pages in cache before the trial.
    Warm,
    /// Leave the OS page cache untouched.
    Unchanged,
}

impl PageCacheMode {
    /// Stable kebab-case label used in reports.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Warm => "warm",
            Self::Unchanged => "unchanged",
        }
    }
}

/// Active network latency/loss shaper mode for a benchmark run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkShaperMode {
    /// No artificial network shaping (loopback at 0 ms).
    None,
    /// Linux kernel `tc netem` packet scheduler.
    KernelTcNetem,
    /// Cross-platform Proving ground user-space latency/loss shaper.
    ProvingGroundUserSpace,
}

impl NetworkShaperMode {
    /// Stable kebab-case label used in reports.
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::KernelTcNetem => "tc-netem",
            Self::ProvingGroundUserSpace => "proving-ground-userspace",
        }
    }
}

/// Shaped round-trip latency profile passed to `goodfetch-proving-ground serve --network-profile`
/// (ADR 0025 and Spec #4145: `0 / 20 / 100 / 300 ms`).
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkLatencyProfile {
    /// Unshaped loopback (`--network-profile none`).
    #[default]
    None,
    /// 0 ms added round-trip time through the active shaper (`--network-profile rtt-0`).
    #[value(name = "rtt-0")]
    Rtt0,
    /// 20 ms added round-trip time (`--network-profile rtt-20`).
    #[value(name = "rtt-20")]
    Rtt20,
    /// 100 ms added round-trip time (`--network-profile rtt-100`).
    #[value(name = "rtt-100")]
    Rtt100,
    /// 300 ms added round-trip time (`--network-profile rtt-300`).
    #[value(name = "rtt-300")]
    Rtt300,
}

impl NetworkLatencyProfile {
    /// The four shaped Baseline 0 latency profiles (`0 / 20 / 100 / 300 ms`).
    pub const BASELINE_0_PROFILES: [Self; 4] =
        [Self::Rtt0, Self::Rtt20, Self::Rtt100, Self::Rtt300];

    /// Argument passed to `goodfetch-proving-ground serve --network-profile`.
    #[must_use]
    pub const fn proving_ground_arg(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Rtt0 => "rtt-0",
            Self::Rtt20 => "rtt-20",
            Self::Rtt100 => "rtt-100",
            Self::Rtt300 => "rtt-300",
        }
    }

    /// Added round-trip latency in milliseconds (`0` for `None` and `Rtt0`).
    #[must_use]
    pub const fn rtt_ms(self) -> u32 {
        match self {
            Self::None | Self::Rtt0 => 0,
            Self::Rtt20 => 20,
            Self::Rtt100 => 100,
            Self::Rtt300 => 300,
        }
    }

    /// Whether this profile activates a network shaper (`rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    #[must_use]
    pub const fn is_shaped(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Resolves and validates the [`NetworkShaperMode`] for this profile and `--netem` flag.
    ///
    /// Fails closed when `require_netem` is `true` with [`NetworkLatencyProfile::None`],
    /// because `--netem` requires a shaped profile (`rtt-0`, `rtt-20`, `rtt-100`, or `rtt-300`)
    /// so `HostIdentity` and the Proving ground invocation never disagree.
    ///
    /// # Errors
    ///
    /// Returns an actionable error string if `require_netem` is combined with `None`.
    pub fn resolve_shaper_mode(self, require_netem: bool) -> Result<NetworkShaperMode, String> {
        if require_netem {
            if !self.is_shaped() {
                return Err(
                    "`--netem` requires a shaped `--network-profile` (`rtt-0`, `rtt-20`, `rtt-100`, or `rtt-300`), not `none`"
                        .to_owned(),
                );
            }
            Ok(NetworkShaperMode::KernelTcNetem)
        } else if self.is_shaped() {
            Ok(NetworkShaperMode::ProvingGroundUserSpace)
        } else {
            Ok(NetworkShaperMode::None)
        }
    }
}

/// Mechanism used to isolate workload CPU cores on the active OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreIsolationMode {
    /// Linux rootless `cgroup v2` `AllowedCPUs` cpuset pinning.
    LinuxCgroupCpuset,
    /// Windows Win32 Job Object / process hard affinity mask.
    WindowsHardAffinity,
    /// macOS P-core `QoS` hint; XNU does not expose hard core pinning on Apple Silicon.
    BestEffortQos,
    /// No core isolation available on this host.
    Unsupported,
}

impl CoreIsolationMode {
    /// Stable `snake_case` label used in reports.
    pub const fn label(self) -> &'static str {
        match self {
            Self::LinuxCgroupCpuset => "linux_cgroup_cpuset",
            Self::WindowsHardAffinity => "windows_hard_affinity",
            Self::BestEffortQos => "best_effort_qos",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Fail-closed status codes propagated to reports and derived views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostFailureStatus {
    /// Quiet-host contract was breached before or during a block.
    InvalidatedHost,
    /// A requested strict capability is not supported on the active OS.
    UnsupportedOnOs,
}

impl HostFailureStatus {
    /// Stable `snake_case` status code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidatedHost => "invalidated_host",
            Self::UnsupportedOnOs => "unsupported_on_os",
        }
    }
}

/// Typed host metrology, locking, and execution errors.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum HostError {
    /// A requested strict capability is unsupported on the active OS.
    #[error("unsupported_on_os: `{capability}` is not supported on {os}: {detail}")]
    UnsupportedOnOs {
        /// Capability name or CLI flag demanded (for example `--page-cache cold`).
        capability: String,
        /// Active OS name.
        os: String,
        /// Actionable explanation and supported alternative.
        detail: String,
    },
    /// Quiet-host contract was violated before or during a benchmark block.
    #[error("invalidated_host: {}", reasons.join("; "))]
    InvalidatedHost {
        /// One or more specific threshold breaches observed on the host.
        reasons: Vec<String>,
    },
    /// Another exclusive benchmark, build, gate, or agent holds the host lock.
    #[error("exclusive host lock at `{}` is already held ({holder})", lock_path.display())]
    HostLockHeld {
        /// Path of the exclusive OS lock file.
        lock_path: PathBuf,
        /// Diagnostic identifying the current lock holder.
        holder: String,
    },
    /// The host failed to become quiet before the configured deadline expired.
    #[error("invalidated_host: quiet window expired after {waited_secs}s: {}", reasons.join("; "))]
    QuietWindowExpired {
        /// Seconds waited before failing closed.
        waited_secs: u64,
        /// Last failing quiet-host reasons observed.
        reasons: Vec<String>,
    },
    /// A backend invocation or process-tree operation failed.
    #[error("host execution failed: {detail}")]
    ExecutionFailed {
        /// Failure context.
        detail: String,
    },
    /// An OS I/O error occurred while probing or managing a workload.
    #[error("{context}: {source}")]
    Io {
        /// Operation that failed.
        context: String,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
}

impl HostError {
    /// Returns the fail-closed report status code when this error maps to one.
    pub const fn failure_status(&self) -> Option<HostFailureStatus> {
        match self {
            Self::UnsupportedOnOs { .. } => Some(HostFailureStatus::UnsupportedOnOs),
            Self::InvalidatedHost { .. } | Self::QuietWindowExpired { .. } => {
                Some(HostFailureStatus::InvalidatedHost)
            }
            Self::HostLockHeld { .. } | Self::ExecutionFailed { .. } | Self::Io { .. } => None,
        }
    }
}

/// Availability of an optional host diagnostic or profiling capability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OptionalCapabilityState {
    /// Capability is present and usable.
    Available {
        /// Version, sysctl value, or path detail.
        detail: String,
    },
    /// Capability is absent or restricted; non-fatal unless explicitly required.
    Unavailable {
        /// Reason the capability is unavailable.
        reason: String,
    },
}

impl OptionalCapabilityState {
    /// Concise human-readable summary for Markdown reports.
    pub fn summary(&self) -> String {
        match self {
            Self::Available { detail } => format!("available ({detail})"),
            Self::Unavailable { reason } => format!("unavailable ({reason})"),
        }
    }
}

/// Probed optional capabilities recorded in `HostIdentity` without failing
/// runs that do not require them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionalCapabilities {
    /// Linux `kernel.perf_event_paranoid` value (unavailable off Linux).
    pub perf_event_paranoid: OptionalCapabilityState,
    /// Linux rootless user `cgroup v2` scope availability.
    pub cgroup_v2: OptionalCapabilityState,
    /// Linux `tc netem` kernel packet-shaper availability.
    pub tc_netem: OptionalCapabilityState,
    /// Valgrind (`valgrind`) availability for Callgrind/DHAT runs.
    pub valgrind: OptionalCapabilityState,
    /// Samply (`samply`) availability for CPU sampling profiles.
    pub samply: OptionalCapabilityState,
}

/// Explicit OS capabilities disclosed on every report and checked by the gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilities {
    /// Operating system identifier (`linux`, `macos`, `windows`, etc.).
    pub os: String,
    /// Active core-isolation mechanism on this OS.
    pub core_isolation: CoreIsolationMode,
    /// Whether the OS can evict executable pages without elevation (`--page-cache cold`).
    pub can_evict_executable_page_cache: bool,
    /// Whether the OS supports kernel `tc netem` (`--netem`).
    pub can_use_tc_netem: bool,
    /// Whether uncached data reads (such as `F_NOCACHE` or `POSIX_FADV_DONTNEED`) are available.
    pub supports_uncached_data_reads: bool,
    /// Optional host capabilities probed for identity disclosure.
    pub optional: OptionalCapabilities,
}

/// Whole-process-tree CPU time breakdown in seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CpuUsage {
    /// User-space CPU seconds across the entire process tree.
    pub user_seconds: f64,
    /// Kernel/system CPU seconds across the entire process tree.
    pub system_seconds: f64,
}

impl CpuUsage {
    /// Total CPU seconds (`user + system`) across the entire process tree.
    pub fn total_seconds(self) -> f64 {
        self.user_seconds + self.system_seconds
    }
}

/// Platform-specific resident and private memory breakdown in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryBreakdown {
    /// Linux `smaps_rollup` proportional set size (`Pss`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pss_bytes: Option<u64>,
    /// Linux `smaps_rollup` unique set size (`Private_Clean + Private_Dirty`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uss_bytes: Option<u64>,
    /// Linux anonymous resident memory (`RssAnon` / `Anonymous`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_anon_bytes: Option<u64>,
    /// macOS `proc_pid_rusage` physical footprint (`ri_phys_footprint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phys_footprint_bytes: Option<u64>,
    /// Windows per-PID private working set sum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_working_set_bytes: Option<u64>,
}

/// Externally measured resource usage for an entire process tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessTreeUsage {
    /// Whole-tree user and system CPU seconds (`CPU·s`).
    pub cpu: CpuUsage,
    /// Peak resident/physical memory across the process tree in bytes (`memory.peak`).
    pub peak_memory_bytes: u64,
    /// Time-integrated memory consumption in gigabyte-seconds (`RAM·GB·s`, base-2 GiB·s or decimal GB·s consistently using `1e9` bytes per GB).
    pub ram_gb_seconds: f64,
    /// Number of periodic memory samples collected during execution.
    pub memory_samples: u64,
    /// Detailed platform-specific memory breakdown at peak or final sample.
    pub memory_breakdown: MemoryBreakdown,
    /// Maximum number of concurrent or observed processes in the tree.
    pub processes_observed: u32,
    /// Elapsed wall-clock seconds for the workload.
    pub wall_seconds: f64,
}

/// Host thermal state reported by the platform backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThermalState {
    /// Normal thermal headroom; no throttling.
    Nominal,
    /// Mildly elevated temperature; still safe on some laptops.
    Fair,
    /// Significant thermal pressure; performance may be throttled.
    Serious,
    /// Critical thermal throttling; fail-closed breach.
    Critical,
    /// Platform exposes no thermal telemetry.
    Unknown,
}

impl ThermalState {
    /// Whether this thermal state indicates active throttling or thermal breach.
    pub const fn is_throttled(self) -> bool {
        matches!(self, Self::Serious | Self::Critical)
    }

    /// Stable `snake_case` label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::Fair => "fair",
            Self::Serious => "serious",
            Self::Critical => "critical",
            Self::Unknown => "unknown",
        }
    }
}

/// Host transparent huge pages (THP) setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransparentHugePagesState {
    /// Kernel allocates transparent huge pages for all anonymous mappings.
    Always,
    /// Kernel allocates transparent huge pages only for `MADV_HUGEPAGE` regions.
    Madvise,
    /// Transparent huge pages are disabled.
    Never,
    /// Platform does not expose Linux transparent huge pages.
    Unsupported,
    /// Setting could not be determined.
    Unknown,
}

impl TransparentHugePagesState {
    /// Parses `/sys/kernel/mm/transparent_hugepage/enabled` (for example `always [madvise] never`).
    pub fn parse_linux_sysfs(raw: &str) -> Self {
        let active = raw.split_whitespace().find_map(|token| {
            token
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
        });
        match active {
            Some("always") => Self::Always,
            Some("madvise") => Self::Madvise,
            Some("never") => Self::Never,
            _ => Self::Unknown,
        }
    }

    /// Stable `snake_case` label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Madvise => "madvise",
            Self::Never => "never",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
        }
    }
}

/// Pure immutable snapshot of host health evaluated by the quiet-host gate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostProbe {
    /// Host-wide CPU idle percentage (`0.0..=100.0`).
    pub cpu_idle_percent: Option<f64>,
    /// Linux CPU PSI `some avg10` stall percentage (`0.0..=100.0`).
    pub cpu_psi_some_avg10: Option<f64>,
    /// Linux memory PSI `some avg10` stall percentage (`0.0..=100.0`).
    pub memory_psi_some_avg10: Option<f64>,
    /// Available physical memory percentage (`0.0..=100.0`).
    pub memory_available_percent: Option<f64>,
    /// Whether the OS kernel flagged critical VM or low-memory pressure.
    pub memory_pressure_critical: bool,
    /// Linux I/O PSI `some avg10` stall percentage (`0.0..=100.0`).
    pub io_psi_some_avg10: Option<f64>,
    /// Disk busy/utilization percentage (`0.0..=100.0`), critical for SQLite WAL calm.
    pub disk_busy_percent: Option<f64>,
    /// Current thermal headroom state.
    pub thermal_state: ThermalState,
    /// CPU idle percentage on the reserved quiet-share cores (used in `dev-isolated`).
    pub reserved_cores_idle_percent: Option<f64>,
    /// Observed transparent huge page setting.
    pub thp_state: TransparentHugePagesState,
    /// Conflicting build, merge-gate, or agent processes detected on the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_conflicting_processes: Vec<String>,
}

/// Binary enabled/disabled optimization disclosure flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptimizationFlag {
    /// Optimization was applied to the benchmarked build.
    Enabled,
    /// Optimization was not applied to the benchmarked build.
    Disabled,
}

impl OptimizationFlag {
    /// Stable `snake_case` label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }
}

/// Profile-guided optimization (PGO) disclosure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PgoDisclosure {
    /// PGO was enabled, with its training workload summary disclosed.
    Enabled {
        /// Summary of workloads used to generate the PGO profile.
        training_workloads: String,
    },
    /// PGO was not enabled.
    Disabled,
}

impl PgoDisclosure {
    /// Stable status label (`enabled` or `disabled`).
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Enabled { .. } => "enabled",
            Self::Disabled => "disabled",
        }
    }

    /// Training workload summary (`none` when disabled).
    pub fn training_workloads_label(&self) -> &str {
        match self {
            Self::Enabled { training_workloads } => training_workloads.as_str(),
            Self::Disabled => "none",
        }
    }
}

/// Disjoint CPU core assignment between the Proving ground and the measured tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreAssignment {
    /// Core indices assigned to the Proving ground server.
    pub proving_ground_cores: Vec<u32>,
    /// Core indices assigned to the measured tool process tree.
    pub tool_cores: Vec<u32>,
    /// Isolation mechanism enforcing (or hinting) this assignment.
    pub mode: CoreIsolationMode,
}

/// Specification for executing one isolated workload through [`crate::HostBackend`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    /// Executable path to spawn.
    pub program: PathBuf,
    /// Command-line arguments passed directly without a shell.
    pub args: Vec<String>,
    /// Optional working directory for the child process.
    pub cwd: Option<PathBuf>,
    /// Explicit environment variables to add to the child process.
    pub env: BTreeMap<String, String>,
    /// Maximum wall-clock duration before atomic process-tree termination.
    pub timeout: Duration,
    /// Page-cache conditioning requested before launch.
    pub page_cache: PageCacheMode,
    /// Core indices to pin the workload tree onto (empty means backend default).
    pub pinned_cores: Vec<u32>,
    /// Interval between periodic process-tree memory samples for `RAM·GB·s`.
    pub sample_interval: Duration,
}

/// How an isolated workload terminated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunTermination {
    /// Root process exited on its own with an optional OS exit code.
    Exited {
        /// Process exit code, or `None` if terminated by signal.
        code: Option<i32>,
    },
    /// Workload exceeded its timeout and the entire process tree was terminated.
    TimedOut,
    /// Workload was cancelled and the entire process tree was terminated.
    Cancelled,
}

/// Observable result of running one workload through [`crate::HostBackend`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkloadRun {
    /// How the workload ended.
    pub termination: RunTermination,
    /// Externally collected resource usage across the entire process tree.
    pub usage: ProcessTreeUsage,
    /// Count of surviving descendant PIDs detected after teardown (must be `0`).
    pub surviving_children: u32,
}
