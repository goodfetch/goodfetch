//! Immutable domain types for cross-platform host metrology, fail-closed
//! execution classes, capability disclosure, SMT/NUMA CPU topology, and
//! process-tree accounting.
//!
//! Size: one concern — immutable shared domain types, tagged `Metric<T>`,
//! fail-closed `HostError` / `HostFailureStatus`, CPU topology, and core
//! assignment contracts imported across the harness.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

mod provenance;
mod rendered;

pub use provenance::{
    ComparisonVersionTrack, DefaultPacingOverride, DocumentCacheState, ExcludedRecoveryTool,
    ExecutableCacheEvidence, HttpClientEvidence, HttpClientSettings, HttpScope, JobInputs,
    ProvenanceAudit, ProvenanceViolation, ProvenanceViolationKind, RecoveryCapability,
    SHIPPED_LINUX_MUSL_TARGET, ShippedBinaryBuildInfo, ShippedProductBuild, SiteTraffic,
    TrialProvenance, TrialWorkload, UnavoidableCleanStopWork,
};
pub use rendered::{
    BrowserCacheVerifyMode, BrowserLifetimeScope, BrowserOpeningMetrics, LendingIsolationEvidence,
    ProcessStartIdentity, RenderedIdentityEffectiveSettings, RenderedIdentityProfile,
    RenderedLifetimeEvidence, RenderedPageEvidence, SandboxCondition, SessionReuseScope,
    SessionRotationSettings, ViewportSize,
};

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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkShaperMode {
    /// No artificial network shaping (loopback at 0 ms).
    #[default]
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

    /// Whether this profile models a non-local WAN link (`rtt-20`, `rtt-100`, `rtt-300`).
    ///
    /// Non-local WAN profiles require symmetric `veth` (`MTU = 1500`) + `IFB` `tc netem`
    /// shaping under [`ExecutionClass::StrictExclusive`] and fail closed with
    /// [`HostFailureStatus::InvalidatedNetwork`] whenever shaping capability is unavailable.
    #[must_use]
    pub const fn is_non_local_wan(self) -> bool {
        matches!(self, Self::Rtt20 | Self::Rtt100 | Self::Rtt300)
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
    /// Required WAN network shaping (`veth`/`IFB` `tc netem`, netns, or shared DNS)
    /// was unavailable or compromised under `strict-exclusive`.
    InvalidatedNetwork,
    /// A requested strict capability is not supported on the active OS.
    UnsupportedOnOs,
}

impl HostFailureStatus {
    /// Stable `snake_case` status code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidatedHost => "invalidated_host",
            Self::InvalidatedNetwork => "invalidated_network",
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
    /// Non-local WAN network shaping capability was missing or setup failed
    /// under `strict-exclusive` (never degrades silently to loopback or sleep timers).
    #[error("invalidated_network: {}", reasons.join("; "))]
    InvalidatedNetwork {
        /// Specific missing network-administration, namespace, qdisc, or policy breaches.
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
            Self::InvalidatedNetwork { .. } => Some(HostFailureStatus::InvalidatedNetwork),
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

/// Reason why a telemetry [`Metric`] could not be measured.
/// Empty struct variants enforce the exact fields of each tagged object.
/// Serde discards extra fields on internally tagged unit variants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
pub enum MissingReason {
    /// Telemetry was not instrumented or collected for this workload or brick.
    NotInstrumented {},
    /// Target process or cgroup exited before a sample could be read.
    ProcessExitedBeforeSample {},
    /// Zero telemetry samples were captured during execution.
    NoSamplesCollected {},
    /// OS or kernel telemetry source was unavailable.
    SourceUnavailable {
        /// Diagnostic detail explaining why the source was unavailable.
        detail: String,
    },
}

/// Tagged telemetry measurement distinguishing real values from partial,
/// missing, denied, unsupported, or not-applicable counters (ADR 0025; #4445).
///
/// Missing, denied, unsupported, and not-applicable states carry no numeric
/// payload and never serialize or round-trip as `0`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Metric<T> {
    /// Complete measurement captured from the authoritative source.
    Measured(T),
    /// Partial measurement captured with degraded coverage (for example some child PIDs denied).
    Partial {
        /// Partial value observed.
        value: T,
        /// Explanation of why coverage was partial.
        reason: String,
    },
    /// Measurement could not be collected.
    Missing(MissingReason),
    /// OS permissions or security policy denied reading the telemetry source.
    Denied,
    /// Telemetry counter is not supported on this OS or kernel.
    Unsupported,
    /// Telemetry counter does not apply to this workload, mode, or platform.
    NotApplicable,
}

impl<T> Metric<T> {
    /// Wraps a complete measured value.
    #[must_use]
    pub const fn measured(value: T) -> Self {
        Self::Measured(value)
    }

    /// Wraps a partial measurement with its coverage reason.
    #[must_use]
    pub fn partial(value: T, reason: impl Into<String>) -> Self {
        Self::Partial {
            value,
            reason: reason.into(),
        }
    }

    /// Returns `true` only when this metric is completely measured.
    #[must_use]
    pub const fn is_measured(&self) -> bool {
        matches!(self, Self::Measured(_))
    }

    /// Returns `true` when a measured or partial value is present.
    #[must_use]
    pub const fn is_present(&self) -> bool {
        matches!(self, Self::Measured(_) | Self::Partial { .. })
    }

    /// Borrows the underlying value for `Measured` or `Partial` states.
    #[must_use]
    pub const fn value(&self) -> Option<&T> {
        match self {
            Self::Measured(value) | Self::Partial { value, .. } => Some(value),
            Self::Missing(_) | Self::Denied | Self::Unsupported | Self::NotApplicable => None,
        }
    }

    /// Borrows the underlying value only when strictly `Measured`.
    #[must_use]
    pub const fn measured_value(&self) -> Option<&T> {
        match self {
            Self::Measured(value) => Some(value),
            Self::Partial { .. }
            | Self::Missing(_)
            | Self::Denied
            | Self::Unsupported
            | Self::NotApplicable => None,
        }
    }

    /// Copies the underlying value for `Measured` or `Partial` states.
    #[must_use]
    pub const fn copied_value(&self) -> Option<T>
    where
        T: Copy,
    {
        match self {
            Self::Measured(value) | Self::Partial { value, .. } => Some(*value),
            Self::Missing(_) | Self::Denied | Self::Unsupported | Self::NotApplicable => None,
        }
    }

    /// Consumes the metric and returns the inner value for `Measured` or `Partial`.
    #[must_use]
    pub fn into_value(self) -> Option<T> {
        match self {
            Self::Measured(value) | Self::Partial { value, .. } => Some(value),
            Self::Missing(_) | Self::Denied | Self::Unsupported | Self::NotApplicable => None,
        }
    }

    /// Transforms the inner value while preserving the exact telemetry status tag.
    #[must_use]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Metric<U> {
        match self {
            Self::Measured(value) => Metric::Measured(f(value)),
            Self::Partial { value, reason } => Metric::Partial {
                value: f(value),
                reason,
            },
            Self::Missing(reason) => Metric::Missing(reason),
            Self::Denied => Metric::Denied,
            Self::Unsupported => Metric::Unsupported,
            Self::NotApplicable => Metric::NotApplicable,
        }
    }

    /// Stable `snake_case` status label.
    #[must_use]
    pub const fn status_label(&self) -> &'static str {
        match self {
            Self::Measured(_) => "measured",
            Self::Partial { .. } => "partial",
            Self::Missing(_) => "missing",
            Self::Denied => "denied",
            Self::Unsupported => "unsupported",
            Self::NotApplicable => "not_applicable",
        }
    }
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

/// Resident and private memory sample separated by exact OS kernel semantics
/// (never conflating legacy lifetime maxima with `sum(PSS)`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySample {
    /// Linux `/proc/<pid>/smaps_rollup` proportional set size summed across live tree (`sum(PSS)`).
    pub sum_pss_bytes: Metric<u64>,
    /// Linux `/proc/<pid>/smaps_rollup` unique set size summed across live tree (`sum(USS)`).
    pub sum_uss_bytes: Metric<u64>,
    /// Linux anonymous resident memory summed across live tree (`RssAnon` / `Anonymous`).
    pub rss_anon_bytes: Metric<u64>,
    /// Linux `cgroup v2` working set (`memory.current`).
    pub cgroup_working_set_bytes: Metric<u64>,
    /// Linux `cgroup v2` lifetime peak (`memory.peak`).
    pub cgroup_peak_bytes: Metric<u64>,
    /// macOS simultaneous process-tree physical footprint (`sum(ri_phys_footprint)`).
    pub phys_footprint_bytes: Metric<u64>,
    /// Windows per-PID private working set sum.
    pub private_working_set_bytes: Metric<u64>,
    /// Legacy lifetime maximum RSS (`ru_maxrss` / `VmHWM` / Win32 peak job memory);
    /// strictly separate from `sum(PSS)` and simultaneous working set.
    pub max_rss_bytes: Metric<u64>,
    /// Idle baseline/history memory in bytes, preserved strictly separate from
    /// simultaneous active `sum(PSS)`, group peak, and maximum child RSS (`#4789`).
    #[serde(default = "metric_not_applicable_u64")]
    pub idle_memory_bytes: Metric<u64>,
}

const fn metric_not_applicable_u64() -> Metric<u64> {
    Metric::NotApplicable
}

impl Default for MemorySample {
    fn default() -> Self {
        Self::not_applicable()
    }
}

impl MemorySample {
    /// Returns a [`MemorySample`] where every OS-specific field is [`Metric::NotApplicable`].
    #[must_use]
    pub const fn not_applicable() -> Self {
        Self {
            sum_pss_bytes: Metric::NotApplicable,
            sum_uss_bytes: Metric::NotApplicable,
            rss_anon_bytes: Metric::NotApplicable,
            cgroup_working_set_bytes: Metric::NotApplicable,
            cgroup_peak_bytes: Metric::NotApplicable,
            phys_footprint_bytes: Metric::NotApplicable,
            private_working_set_bytes: Metric::NotApplicable,
            max_rss_bytes: Metric::NotApplicable,
            idle_memory_bytes: Metric::NotApplicable,
        }
    }
}

/// Externally measured resource usage for an entire process tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessTreeUsage {
    /// Whole-tree user and system CPU seconds (`CPU·s`).
    pub cpu: Metric<CpuUsage>,
    /// Primary peak resident/physical memory across the process tree in bytes
    /// (tagged so missing/denied/unsupported readings never serialize as `0`).
    pub peak_memory_bytes: Metric<u64>,
    /// Time-integrated memory consumption in gigabyte-seconds (`RAM·GB·s`, decimal `1e9` bytes per GB).
    pub ram_gb_seconds: Metric<f64>,
    /// Number of periodic memory samples collected during execution.
    pub memory_samples: u64,
    /// Separated platform-specific memory sample fields by exact OS kernel semantic.
    pub memory_sample: MemorySample,
    /// Maximum number of concurrent or observed processes in the tree.
    pub processes_observed: u32,
    /// Elapsed wall-clock seconds for the workload.
    pub wall_seconds: f64,
}

impl Default for ProcessTreeUsage {
    fn default() -> Self {
        Self {
            cpu: Metric::Missing(MissingReason::NoSamplesCollected {}),
            peak_memory_bytes: Metric::Missing(MissingReason::NoSamplesCollected {}),
            ram_gb_seconds: Metric::Missing(MissingReason::NoSamplesCollected {}),
            memory_samples: 0,
            memory_sample: MemorySample::not_applicable(),
            processes_observed: 0,
            wall_seconds: 0.0,
        }
    }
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

/// One physical CPU core with its NUMA node, package ID, primary logical CPU,
/// and all simultaneous multithreading (SMT) sibling logical CPU IDs (#4690).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalCore {
    /// NUMA node index owning this physical core (`0` on UMA hosts).
    pub numa_node: u32,
    /// Physical package (socket) identifier (`0` when unknown).
    pub package_id: u32,
    /// Physical core identifier within the package.
    pub core_id: u32,
    /// Primary logical CPU thread selected for pinning (lowest sibling ID).
    pub primary_cpu: u32,
    /// All logical CPU IDs sharing this physical core (sorted, deduplicated, non-empty).
    pub thread_siblings: Vec<u32>,
}

/// SMT- and NUMA-aware physical CPU topology used to compute three-way disjoint
/// core partitions with zero SMT sibling-thread overlap (#4690).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuTopology {
    /// Physical cores sorted deterministically by `(numa_node, package_id, primary_cpu)`.
    pub physical_cores: Vec<PhysicalCore>,
}

impl CpuTopology {
    /// Constructs a canonical [`CpuTopology`] from physical core descriptors,
    /// sorting and deduplicating sibling lists and physical cores.
    #[must_use]
    pub fn from_physical_cores(cores: Vec<PhysicalCore>) -> Self {
        let mut normalized: Vec<PhysicalCore> = cores
            .into_iter()
            .filter_map(|mut core| {
                if core.thread_siblings.is_empty() {
                    core.thread_siblings.push(core.primary_cpu);
                }
                core.thread_siblings.sort_unstable();
                core.thread_siblings.dedup();
                let primary = *core.thread_siblings.first()?;
                core.primary_cpu = primary;
                Some(core)
            })
            .collect();
        normalized.sort_by_key(|c| (c.numa_node, c.package_id, c.primary_cpu, c.core_id));
        normalized.dedup_by(|a, b| a.thread_siblings == b.thread_siblings);
        Self {
            physical_cores: normalized,
        }
    }

    /// Builds a synthetic non-SMT single-NUMA topology with one logical CPU per
    /// physical core (`0..logical_cpus`), used when OS topology files are unavailable.
    #[must_use]
    pub fn synthetic_linear(logical_cpus: usize) -> Self {
        let physical_cores = (0..logical_cpus)
            .filter_map(|idx| u32::try_from(idx).ok())
            .map(|cpu| PhysicalCore {
                numa_node: 0,
                package_id: 0,
                core_id: cpu,
                primary_cpu: cpu,
                thread_siblings: vec![cpu],
            })
            .collect();
        Self { physical_cores }
    }

    /// Returns `true` if any physical core exposes more than one SMT thread sibling.
    #[must_use]
    pub fn has_smt(&self) -> bool {
        self.physical_cores
            .iter()
            .any(|core| core.thread_siblings.len() > 1)
    }

    /// Returns the number of distinct NUMA nodes represented in this topology.
    #[must_use]
    pub fn numa_node_count(&self) -> usize {
        self.physical_cores
            .iter()
            .map(|c| c.numa_node)
            .collect::<BTreeSet<_>>()
            .len()
    }

    /// Returns the total number of logical CPUs across all physical cores.
    #[must_use]
    pub fn logical_cpu_count(&self) -> usize {
        self.physical_cores
            .iter()
            .map(|c| c.thread_siblings.len())
            .sum()
    }

    /// Returns the index in `self.physical_cores` owning logical `cpu`, if present.
    #[must_use]
    pub fn physical_core_index_for_cpu(&self, cpu: u32) -> Option<usize> {
        self.physical_cores
            .iter()
            .position(|core| core.thread_siblings.contains(&cpu))
    }

    /// Returns `true` if any logical CPU in `a` shares a physical core (same CPU
    /// or SMT sibling thread) with any logical CPU in `b`.
    #[must_use]
    pub fn has_sibling_overlap(&self, a: &[u32], b: &[u32]) -> bool {
        let mut a_physical = BTreeSet::new();
        for &cpu in a {
            if let Some(idx) = self.physical_core_index_for_cpu(cpu) {
                a_physical.insert(idx);
            } else if b.contains(&cpu) {
                return true;
            }
        }
        for &cpu in b {
            if let Some(idx) = self.physical_core_index_for_cpu(cpu)
                && a_physical.contains(&idx)
            {
                return true;
            }
        }
        false
    }

    /// Verifies that `assignment` assigns pairwise-disjoint physical core sets
    /// across Proving ground, measured tool (SUT), and harness load generator
    /// with zero SMT sibling-thread overlap.
    ///
    /// # Errors
    ///
    /// Returns a descriptive diagnostic string naming the overlapping pair if
    /// any logical CPU or SMT sibling thread overlaps across roles.
    pub fn verify_three_way_disjoint(&self, assignment: &CoreAssignment) -> Result<(), String> {
        let pairs = [
            (
                "proving_ground",
                assignment.proving_ground_cores.as_slice(),
                "tool",
                assignment.tool_cores.as_slice(),
            ),
            (
                "proving_ground",
                assignment.proving_ground_cores.as_slice(),
                "harness",
                assignment.harness_cores.as_slice(),
            ),
            (
                "tool",
                assignment.tool_cores.as_slice(),
                "harness",
                assignment.harness_cores.as_slice(),
            ),
        ];
        for (lhs_name, lhs, rhs_name, rhs) in pairs {
            if self.has_sibling_overlap(lhs, rhs) {
                return Err(format!(
                    "{lhs_name} cores {lhs:?} and {rhs_name} cores {rhs:?} share a physical core or SMT sibling thread"
                ));
            }
        }
        Ok(())
    }
}

/// Linux `/proc/net/netstat` TCP listen-queue overflow counters (#4690).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenOverflowCounters {
    /// Cumulative `TcpExt.ListenOverflows` counter.
    pub listen_overflows: u64,
    /// Cumulative `TcpExt.ListenDrops` counter.
    pub listen_drops: u64,
}

impl ListenOverflowCounters {
    /// Computes saturating counter deltas from an earlier snapshot `before`.
    #[must_use]
    pub const fn saturating_delta(self, before: Self) -> Self {
        Self {
            listen_overflows: self
                .listen_overflows
                .saturating_sub(before.listen_overflows),
            listen_drops: self.listen_drops.saturating_sub(before.listen_drops),
        }
    }
}

/// Disjoint three-way CPU core assignment separating the Proving ground server,
/// the measured tool (system under test), and the harness load generator (#4690).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreAssignment {
    /// Physical core primary CPUs assigned to the Proving ground server.
    pub proving_ground_cores: Vec<u32>,
    /// Physical core primary CPUs assigned to the measured tool (SUT) process tree.
    pub tool_cores: Vec<u32>,
    /// Physical core primary CPUs assigned to the benchmark harness / load generator.
    pub harness_cores: Vec<u32>,
    /// Isolation mechanism enforcing (or hinting) this assignment.
    pub mode: CoreIsolationMode,
}

impl CoreAssignment {
    /// Returns the bounded Tokio worker thread count for the launched Proving
    /// ground process (equal to `proving_ground_cores.len()` when non-empty).
    #[must_use]
    pub fn proving_ground_workers(&self) -> Option<NonZeroUsize> {
        NonZeroUsize::new(self.proving_ground_cores.len())
    }

    /// Returns `true` when `proving_ground_cores`, `tool_cores`, and
    /// `harness_cores` have zero pairwise logical CPU overlap.
    #[must_use]
    pub fn is_three_way_disjoint(&self) -> bool {
        let pg: BTreeSet<u32> = self.proving_ground_cores.iter().copied().collect();
        let tool: BTreeSet<u32> = self.tool_cores.iter().copied().collect();
        let harness: BTreeSet<u32> = self.harness_cores.iter().copied().collect();
        pg.is_disjoint(&tool) && pg.is_disjoint(&harness) && tool.is_disjoint(&harness)
    }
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkloadRun {
    /// Host UTC timestamp immediately before spawning the root process, in
    /// microseconds since the Unix epoch. Absent without a usable host clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_unix_micros: Option<u64>,
    /// How the workload ended.
    pub termination: RunTermination,
    /// Externally collected resource usage across the entire process tree.
    pub usage: ProcessTreeUsage,
    /// Count of surviving descendant PIDs detected after teardown (must be `0`).
    pub surviving_children: u32,
}

/// Lifecycle delivery timing milestones recorded from trial start (`#4775`, `#4776`).
///
/// Keeps first result, last consumed result, mandatory close completion, and
/// steady-state delivery rate strictly distinct so batch-at-end vs streaming
/// delivery and close cost stay auditable.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeliveryTiming {
    /// Elapsed milliseconds from trial start to first delivered result at the consumer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_result_ms: Option<f64>,
    /// Elapsed milliseconds from trial start to last consumed result at the consumer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_consumed_ms: Option<f64>,
    /// Elapsed milliseconds from trial start through mandatory client/engine close.
    pub close_completed_ms: f64,
    /// Steady-state delivery rate (`(verified_results - 1) / ((last - first) / 1000)`),
    /// retained separately from start-to-first-result and close overhead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steady_rate_per_sec: Option<f64>,
}

impl DeliveryTiming {
    /// Constructs a [`DeliveryTiming`] and computes `steady_rate_per_sec` from
    /// `verified_results` when `first_result_ms` and `last_consumed_ms` define
    /// a strictly positive finite steady-state span.
    #[must_use]
    pub fn from_milestones(
        first_result_ms: Option<f64>,
        last_consumed_ms: Option<f64>,
        close_completed_ms: f64,
        verified_results: u64,
    ) -> Self {
        let steady_rate_per_sec =
            compute_steady_rate_per_sec(verified_results, first_result_ms, last_consumed_ms);
        Self {
            first_result_ms,
            last_consumed_ms,
            close_completed_ms,
            steady_rate_per_sec,
        }
    }

    /// Returns a copy with `steady_rate_per_sec` recomputed against `verified_results`.
    #[must_use]
    pub fn with_verified_steady_rate(mut self, verified_results: u64) -> Self {
        self.steady_rate_per_sec = compute_steady_rate_per_sec(
            verified_results,
            self.first_result_ms,
            self.last_consumed_ms,
        );
        self
    }
}

/// Computes steady-state delivery rate in results per second across the window
/// from first received result to last consumed result (`#4776`).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "verified result count fits well within f64 mantissa precision for rate computation"
)]
pub fn compute_steady_rate_per_sec(
    verified_results: u64,
    first_result_ms: Option<f64>,
    last_consumed_ms: Option<f64>,
) -> Option<f64> {
    if verified_results < 2 {
        return None;
    }
    let first = first_result_ms?;
    let last = last_consumed_ms?;
    if !first.is_finite() || !last.is_finite() || first < 0.0 || last <= first {
        return None;
    }
    let span_secs = (last - first) / 1_000.0;
    if !span_secs.is_finite() || span_secs <= 0.0 {
        return None;
    }
    Some(((verified_results - 1) as f64) / span_secs)
}

/// Wire shape shared by visit counters, build profiles and executable digests.
/// A zero value is valid syntax. Each reader decides what it means.
pub(crate) fn is_lower_hex_256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Witness eligibility status separating an unsupported witness from a passing
/// or failing verified run (`#4776`).
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WitnessEligibility {
    /// Independent witness is supported for this scenario and observation mode.
    #[default]
    Eligible,
    /// Witness cannot independently verify this trial (for example unsupported
    /// graph or legacy observation schema); the trial cannot claim success or rank.
    Ineligible {
        /// Human-readable reason the witness is unsupported.
        reason: String,
    },
}

impl WitnessEligibility {
    /// Returns `true` when the witness is supported and eligible for scoring.
    #[must_use]
    pub const fn is_eligible(&self) -> bool {
        matches!(self, Self::Eligible)
    }

    /// Returns the ineligibility reason when unsupported.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Eligible => None,
            Self::Ineligible { reason } => Some(reason.as_str()),
        }
    }
}

/// Typed Product/competitor classification for an arm (ADR 0094).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArmProductKind {
    /// First-party Goodfetch Collie Product.
    Collie,
    /// First-party Goodfetch Foxhound Product.
    Foxhound,
    /// External compared competitor.
    Competitor,
}

impl ArmProductKind {
    /// Classifies an arm identifier into its canonical [`ArmProductKind`].
    #[must_use]
    pub fn from_arm(arm: &str) -> Self {
        match arm.trim().to_ascii_lowercase().as_str() {
            "collie"
            | "collie-guard-off"
            | "collie-stealth-engine"
            | "collie-stealth-basic"
            | "collie-stealth-js"
            | "collie-identified"
            | "goodfetch-collie"
            | "goodfetch-collie-guard-off" => Self::Collie,
            "foxhound"
            | "foxhound-stealth-engine"
            | "foxhound-stealth-basic"
            | "foxhound-stealth-js"
            | "foxhound-identified"
            | "goodfetch-foxhound" => Self::Foxhound,
            _ => Self::Competitor,
        }
    }

    /// Human-readable Product display name or `"competitor"`.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Collie => "Goodfetch Collie",
            Self::Foxhound => "Goodfetch Foxhound",
            Self::Competitor => "competitor",
        }
    }
}

/// Returns `true` when `arm` names a first-party Goodfetch Product arm
/// (excluding `@previous` baseline arms).
#[must_use]
pub fn is_first_party_arm_name(arm: &str) -> bool {
    ArmProductKind::from_arm(arm) != ArmProductKind::Competitor
}

/// Layer 3 adapter scenarios shared by validation and trial replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KnownScenario {
    Raw,
    Polite,
    Realistic,
    Handled,
    Auto,
    Rendered,
    Extraction,
    Browser,
    Collie,
    W8Antibot,
}

impl KnownScenario {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "raw" => Some(Self::Raw),
            "polite" => Some(Self::Polite),
            "realistic" => Some(Self::Realistic),
            "handled" => Some(Self::Handled),
            "auto" => Some(Self::Auto),
            "rendered" => Some(Self::Rendered),
            "extraction" => Some(Self::Extraction),
            "browser" => Some(Self::Browser),
            "collie" => Some(Self::Collie),
            "w8-antibot" | "w8" => Some(Self::W8Antibot),
            _ => None,
        }
    }
}

pub(crate) fn is_known_scenario(name: &str) -> bool {
    KnownScenario::parse(name).is_some()
}

pub(crate) const EXECUTABLE_PAGE_CACHE: &str = "executable_page_cache";
pub(crate) const COLD_EXECUTABLE_CACHE_METHOD: &str = "posix_fadvise_dontneed";

impl TrialProvenance {
    /// An advisory establishes conditioning only if the request, applied
    /// mode and Linux method agree with the launcher contract.
    pub(crate) fn verified_cold_executable_cache(&self) -> bool {
        self.requested_executable_cache == Some(PageCacheMode::Cold)
            && matches!(
                &self.executable_cache_evidence,
                ExecutableCacheEvidence::Verified { applied: PageCacheMode::Cold, method }
                    if method == COLD_EXECUTABLE_CACHE_METHOD
            )
    }
}

/// Scenarios governed by the raw-visit witness (`#4776`).
pub(crate) fn is_raw_visit_scenario(scenario: &str) -> bool {
    matches!(scenario, "raw" | "polite" | "realistic")
}

/// Page jobs with HTTP client controls, excluding the separate auto task.
pub(crate) fn is_http_scenario(scenario: &str) -> bool {
    is_raw_visit_scenario(scenario) || matches!(scenario, "handled" | "extraction")
}

const DESCRIPTIVE_PREFIX: &str = "descriptive/";

pub(crate) fn descriptive_profile(label: &str) -> String {
    format!("{DESCRIPTIVE_PREFIX}{label}")
}

pub(crate) fn descriptive_controls(profile: &str) -> Option<&str> {
    profile.strip_prefix(DESCRIPTIVE_PREFIX)
}

/// Returns `true` when `family` names a descriptive Proving ground site-ledger
/// observation pass (`#2439`, `#4883`) that MUST stay strictly separate from
/// reference timing (`views`), measured targets (`targets_summary`),
/// comparative `Standings` (`stats`), and `release-gate` regressions.
#[must_use]
pub fn is_descriptive_site_ledger_family(family: &str) -> bool {
    matches!(
        family.trim().to_ascii_lowercase().as_str(),
        "hostile"
            | "hostile-16"
            | "site-ledger"
            | "site-ledger-defaults"
            | "site-ledger-traps-16"
            | "site_ledger"
            | "site_ledger_defaults"
            | "site_ledger_traps_16"
    )
}
