//! Pre-campaign Proving ground headroom certification backed by external native
//! Rust `oha` (#4690).
//!
//! Launches `goodfetch-proving-ground` pinned to its disjoint physical core set
//! with bounded `--workers <N>` and lock-free `--benchmark-observations`, pins
//! `oha` to the disjoint `harness_cores` set with an overall `-q` rate cap at
//! the target headroom envelope (`ceil(min_headroom_ratio × target_rps)` plus
//! pacing margin, #4742), and certifies all three conditions fail-closed before
//! campaign execution begins:
//! 1. Achieved throughput is at least `3×` the target campaign RPS
//!    (`achieved_rps / target_rps >= 3.0`) with `successRate >= min_success_rate`.
//! 2. Proving ground CPU utilization across its assigned physical cores stays
//!    strictly below `50%`.
//! 3. Linux `/proc/net/netstat` `TcpExt.ListenOverflows` delta remains `0`.
//!
//! Size: one concern — pre-campaign `oha` headroom certification request/report
//! types, pure evaluation rules, external `oha` runner, and unit tests.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench headroom certification invokes the external oha CLI synchronously and measures monotonic wall time (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::backend::HostBackend;
use crate::identity::HostIdentity;
use crate::network::resolve_and_validate_wan_shaping;
use crate::proving_ground::{ProvingGroundHandle, ProvingGroundLaunchOptions};
use crate::schema::MicroError;
use crate::session::{
    HostSessionParams, discover_host_topology, native_backend, open_host_session, write_pretty_json,
};
use crate::types::{
    CoreAssignment, ExecutionClass, HostError, ListenOverflowCounters, NetworkLatencyProfile,
    PageCacheMode,
};

/// Schema version stamped on every [`HeadroomReport`] JSON artifact.
pub const HEADROOM_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.headroom.v1";

/// Default minimum throughput headroom multiple over campaign target load (`3×`).
pub const DEFAULT_MIN_HEADROOM_RATIO: f64 = 3.0;

/// Default strict upper bound on Proving ground CPU utilization (`< 50%`).
pub const DEFAULT_MAX_PG_CPU_PERCENT: f64 = 50.0;

/// Default minimum HTTP request success rate required during certification (`100%`).
pub const DEFAULT_MIN_SUCCESS_RATE: f64 = 1.0;

/// Default certification load duration in seconds.
pub const DEFAULT_HEADROOM_DURATION_SECS: u64 = 5;

/// Default `oha` client concurrency.
pub const DEFAULT_HEADROOM_CONCURRENCY: usize = 32;

/// Percentage pacing margin added above `ceil(min_headroom_ratio × target_rps)`
/// when setting `oha -q` so `certify-headroom` load windows (loopback and
/// `--netem`) prove `>= min_headroom_ratio × target_rps` without saturating
/// Proving ground CPU at unthrottled throughput (#4742).
pub const HEADROOM_RATE_CAP_MARGIN_PERCENT: u64 = 10;

/// Upper bound on `ceil(min_headroom_ratio × target_rps)` accepted by
/// [`compute_oha_rate_cap_qps`] so adding [`HEADROOM_RATE_CAP_MARGIN_PERCENT`]
/// stays exact in `f64` and overflow-free in `u64`.
const MAX_HEADROOM_RATE_CAP_BASE_QPS_F64: f64 = 1_000_000_000_000.0;

/// Default Proving ground seed used for headroom certification.
pub const DEFAULT_HEADROOM_SEED: u64 = 4690;

/// Default `Host` header routed on Proving ground during headroom certification.
pub const DEFAULT_HEADROOM_HOST: &str = "realistic.localhost";

/// Default HTTP path requested on Proving ground during headroom certification.
pub const DEFAULT_HEADROOM_PATH: &str = "/sites/100/1";

/// Pass/fail thresholds enforced by pre-campaign headroom certification.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeadroomThresholds {
    /// Minimum required ratio `achieved_rps / target_rps` (default `3.0`).
    pub min_headroom_ratio: f64,
    /// Strict upper bound on Proving ground CPU utilization percent (`observed < max`, default `50.0`).
    pub max_pg_cpu_percent: f64,
    /// Maximum allowed Linux `TcpExt.ListenOverflows` delta during certification (default `0`).
    pub max_listen_overflow_delta: u64,
    /// Minimum required `oha` `summary.successRate` in `0.0..=1.0` (default `1.0`).
    pub min_success_rate: f64,
}

impl Default for HeadroomThresholds {
    fn default() -> Self {
        Self {
            min_headroom_ratio: DEFAULT_MIN_HEADROOM_RATIO,
            max_pg_cpu_percent: DEFAULT_MAX_PG_CPU_PERCENT,
            max_listen_overflow_delta: 0,
            min_success_rate: DEFAULT_MIN_SUCCESS_RATE,
        }
    }
}

impl HeadroomThresholds {
    /// Validates threshold parameters fail-closed.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] if any threshold is non-finite or out of range.
    pub fn validate(&self) -> Result<(), MicroError> {
        if !self.min_headroom_ratio.is_finite() || self.min_headroom_ratio <= 0.0 {
            return Err(MicroError::InvalidArgument(format!(
                "min_headroom_ratio must be finite and > 0 (got {})",
                self.min_headroom_ratio
            )));
        }
        if !self.max_pg_cpu_percent.is_finite()
            || self.max_pg_cpu_percent <= 0.0
            || self.max_pg_cpu_percent > 100.0
        {
            return Err(MicroError::InvalidArgument(format!(
                "max_pg_cpu_percent must be finite in (0.0, 100.0] (got {})",
                self.max_pg_cpu_percent
            )));
        }
        if !self.min_success_rate.is_finite() || !(0.0..=1.0).contains(&self.min_success_rate) {
            return Err(MicroError::InvalidArgument(format!(
                "min_success_rate must be finite in [0.0, 1.0] (got {})",
                self.min_success_rate
            )));
        }
        Ok(())
    }
}

/// Request parameters for pre-campaign Proving ground headroom certification.
#[derive(Clone, Debug)]
pub struct HeadroomRequest {
    /// Expected campaign load in requests per second (certified at `>= min_headroom_ratio × target_rps`).
    pub target_rps: f64,
    /// Load generation window in seconds passed to `oha -z <N>s`.
    pub duration_secs: u64,
    /// Concurrent worker connections passed to `oha -c <N>`.
    pub concurrency: usize,
    /// Deterministic Proving ground seed.
    pub seed: u64,
    /// Virtual host header routed by Proving ground (defaults to `realistic.localhost`).
    pub host: String,
    /// HTTP request path served by Proving ground (defaults to `/sites/100/1`).
    pub path: String,
    /// Network latency profile (`none`, `rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    pub network_profile: NetworkLatencyProfile,
    /// Require kernel `tc netem` shaper when using a shaped profile.
    pub netem: bool,
    /// Optional explicit Proving ground Tokio worker cap (`--workers <N>`); when
    /// `None`, bounded automatically to `core_assignment.proving_ground_cores.len()`.
    pub pg_workers: Option<NonZeroUsize>,
    /// Injectable path override for the external `oha` executable (defaults to `"oha"` on `PATH`).
    pub oha_bin: Option<PathBuf>,
    /// Optional explicit path to `goodfetch-proving-ground`.
    pub proving_ground_bin: Option<PathBuf>,
    /// Pass/fail headroom thresholds.
    pub thresholds: HeadroomThresholds,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    pub allow_dev_slot: bool,
    /// Allow `dev-isolated` runs to emit an invalidated host identity on quiet-host breach.
    pub allow_invalidated_artifact: bool,
    /// Reserved quiet-share cores for `dev-isolated` runs.
    pub quiet_cores: Vec<u32>,
    /// Optional exclusive host lock file override (used by isolated tests).
    pub lock_path: Option<PathBuf>,
    /// Optional path to write the structured JSON [`HeadroomReport`].
    pub json_out: Option<PathBuf>,
    /// Exact reproduction command line stamped into `HostIdentity`.
    pub reproduction_command: String,
}

impl HeadroomRequest {
    /// Builds a standard headroom certification request for `target_rps`.
    #[must_use]
    pub fn for_target_rps(target_rps: f64) -> Self {
        Self {
            target_rps,
            duration_secs: DEFAULT_HEADROOM_DURATION_SECS,
            concurrency: DEFAULT_HEADROOM_CONCURRENCY,
            seed: DEFAULT_HEADROOM_SEED,
            host: DEFAULT_HEADROOM_HOST.to_owned(),
            path: DEFAULT_HEADROOM_PATH.to_owned(),
            network_profile: NetworkLatencyProfile::None,
            netem: false,
            pg_workers: None,
            oha_bin: None,
            proving_ground_bin: None,
            thresholds: HeadroomThresholds::default(),
            allow_dev_slot: false,
            allow_invalidated_artifact: false,
            quiet_cores: Vec::new(),
            lock_path: None,
            json_out: None,
            reproduction_command: format!(
                "goodfetch-bench certify-headroom --target-rps {target_rps}"
            ),
        }
    }
}

/// Parsed summary fields emitted by `oha --no-tui --output-format json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OhaSummary {
    /// Achieved requests per second (`summary.requestsPerSec`).
    pub requests_per_sec: f64,
    /// Fraction of successful requests in `0.0..=1.0` (`summary.successRate`).
    pub success_rate: f64,
    /// Total elapsed test duration in seconds (`summary.total`).
    pub total_seconds: f64,
    /// Average response latency in seconds (`summary.average`), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub average_latency_secs: Option<f64>,
    /// 95th percentile latency in seconds (`latencyPercentiles.p95`), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_latency_secs: Option<f64>,
    /// 99th percentile latency in seconds (`latencyPercentiles.p99`), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_latency_secs: Option<f64>,
    /// HTTP status code histogram (`statusCodeDistribution`).
    pub status_code_distribution: BTreeMap<String, u64>,
    /// Transport/client error histogram (`errorDistribution`).
    pub error_distribution: BTreeMap<String, u64>,
}

/// Structured fail-closed diagnostic identifying a breached headroom condition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "condition", rename_all = "snake_case")]
pub enum HeadroomBreach {
    /// Achieved throughput fell below `required_ratio × target_rps`.
    InsufficientHeadroomRatio {
        /// Throughput achieved by `oha` (requests/sec).
        achieved_rps: f64,
        /// Target campaign load (requests/sec).
        target_rps: f64,
        /// Observed ratio `achieved_rps / target_rps`.
        achieved_ratio: f64,
        /// Minimum required headroom multiple (typically `3.0`).
        required_ratio: f64,
    },
    /// Proving ground CPU utilization reached or exceeded the ceiling (`>= 50%`).
    ProvingGroundCpuCeilingExceeded {
        /// Observed Proving ground CPU utilization percentage across `assigned_cores`.
        observed_cpu_percent: f64,
        /// Strict upper bound (typically `50.0%`).
        max_cpu_percent: f64,
        /// Physical core count assigned to the Proving ground process.
        assigned_cores: usize,
    },
    /// Proving ground CPU utilization telemetry could not be measured (fail-closed).
    ProvingGroundCpuTelemetryUnavailable {
        /// Reason CPU telemetry was unavailable.
        detail: String,
    },
    /// Linux `TcpExt.ListenOverflows` incremented during the headroom probe.
    ListenOverflowDetected {
        /// Observed delta in `/proc/net/netstat` `TcpExt.ListenOverflows`.
        listen_overflow_delta: u64,
        /// Observed delta in `/proc/net/netstat` `TcpExt.ListenDrops`.
        listen_drop_delta: u64,
        /// Maximum allowed overflow delta (typically `0`).
        max_allowed_delta: u64,
    },
    /// Linux `/proc/net/netstat` `ListenOverflows` counter was unreadable (fail-closed).
    ListenOverflowTelemetryUnavailable {
        /// Diagnostic detail explaining why the counter could not be read.
        detail: String,
    },
    /// `oha` observed HTTP or transport errors below `min_success_rate`.
    RequestErrorRateExceeded {
        /// Observed `summary.successRate`.
        success_rate: f64,
        /// Minimum required success rate.
        min_success_rate: f64,
        /// Sum of counts in `errorDistribution`.
        error_count: u64,
    },
    /// Three-way core isolation violated physical disjointness or SMT separation.
    CoreIsolationViolation {
        /// Exact overlapping role pair and core IDs.
        detail: String,
    },
}

impl fmt::Display for HeadroomBreach {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsufficientHeadroomRatio {
                achieved_rps,
                target_rps,
                achieved_ratio,
                required_ratio,
            } => write!(
                f,
                "insufficient_headroom_ratio: achieved {achieved_rps:.1} req/s ({achieved_ratio:.2}x target {target_rps:.1} req/s) < required {required_ratio:.2}x"
            ),
            Self::ProvingGroundCpuCeilingExceeded {
                observed_cpu_percent,
                max_cpu_percent,
                assigned_cores,
            } => write!(
                f,
                "proving_ground_cpu_ceiling_exceeded: Proving ground CPU {observed_cpu_percent:.1}% >= {max_cpu_percent:.1}% across {assigned_cores} assigned core(s)"
            ),
            Self::ProvingGroundCpuTelemetryUnavailable { detail } => {
                write!(f, "proving_ground_cpu_telemetry_unavailable: {detail}")
            }
            Self::ListenOverflowDetected {
                listen_overflow_delta,
                listen_drop_delta,
                max_allowed_delta,
            } => write!(
                f,
                "listen_overflow_detected: TcpExt.ListenOverflows delta {listen_overflow_delta} > {max_allowed_delta} (ListenDrops delta={listen_drop_delta})"
            ),
            Self::ListenOverflowTelemetryUnavailable { detail } => {
                write!(f, "listen_overflow_telemetry_unavailable: {detail}")
            }
            Self::RequestErrorRateExceeded {
                success_rate,
                min_success_rate,
                error_count,
            } => write!(
                f,
                "request_error_rate_exceeded: oha successRate {success_rate:.4} < {min_success_rate:.4} (errors={error_count})"
            ),
            Self::CoreIsolationViolation { detail } => {
                write!(f, "core_isolation_violation: {detail}")
            }
        }
    }
}

/// Pure measurement bundle evaluated by [`evaluate_headroom`].
#[derive(Clone, Debug, PartialEq)]
pub struct HeadroomMeasurements {
    /// Expected campaign load (requests/sec).
    pub target_rps: f64,
    /// Parsed `oha` load generator output.
    pub oha: OhaSummary,
    /// Measured Proving ground CPU utilization percent across `pg_assigned_cores`.
    pub pg_cpu_percent: Option<f64>,
    /// Reason CPU utilization was unavailable, when `pg_cpu_percent` is `None`.
    pub pg_cpu_error: Option<String>,
    /// Number of physical cores assigned to Proving ground.
    pub pg_assigned_cores: usize,
    /// Delta of Linux `/proc/net/netstat` listen-overflow counters across the probe.
    pub listen_overflow_delta: Option<ListenOverflowCounters>,
    /// Reason listen-overflow telemetry was unavailable, when applicable.
    pub listen_overflow_error: Option<String>,
    /// Whether missing listen-overflow telemetry must fail closed (true on Linux).
    pub require_linux_listen_overflow_check: bool,
    /// Optional core-isolation invariant breach detected before launching.
    pub core_isolation_error: Option<String>,
}

/// Pure pass/fail verdict produced by [`evaluate_headroom`].
#[derive(Clone, Debug, PartialEq)]
pub struct HeadroomVerdict {
    /// `true` iff every headroom, CPU, listen-overflow, success-rate, and isolation check passed.
    pub certified: bool,
    /// Ratio `oha.requests_per_sec / target_rps`.
    pub achieved_ratio: f64,
    /// All breached conditions (empty iff `certified == true`).
    pub breaches: Vec<HeadroomBreach>,
}

/// Evaluates headroom measurements against `thresholds` without I/O.
///
/// Collects every breached condition rather than short-circuiting so operators
/// see the complete fail-closed diagnostic in one pass.
#[must_use]
pub fn evaluate_headroom(
    measurements: &HeadroomMeasurements,
    thresholds: &HeadroomThresholds,
) -> HeadroomVerdict {
    let mut breaches = Vec::new();
    let achieved_ratio = if measurements.target_rps > 0.0 && measurements.target_rps.is_finite() {
        measurements.oha.requests_per_sec / measurements.target_rps
    } else {
        0.0
    };

    if let Some(detail) = &measurements.core_isolation_error {
        breaches.push(HeadroomBreach::CoreIsolationViolation {
            detail: detail.clone(),
        });
    }

    if !achieved_ratio.is_finite() || achieved_ratio < thresholds.min_headroom_ratio {
        breaches.push(HeadroomBreach::InsufficientHeadroomRatio {
            achieved_rps: measurements.oha.requests_per_sec,
            target_rps: measurements.target_rps,
            achieved_ratio,
            required_ratio: thresholds.min_headroom_ratio,
        });
    }

    if !measurements.oha.success_rate.is_finite()
        || measurements.oha.success_rate < thresholds.min_success_rate
    {
        let error_count = measurements.oha.error_distribution.values().copied().sum();
        breaches.push(HeadroomBreach::RequestErrorRateExceeded {
            success_rate: measurements.oha.success_rate,
            min_success_rate: thresholds.min_success_rate,
            error_count,
        });
    }

    match measurements.pg_cpu_percent {
        Some(observed) if !observed.is_finite() => {
            breaches.push(HeadroomBreach::ProvingGroundCpuTelemetryUnavailable {
                detail: format!("non-finite Proving ground CPU utilization reading ({observed})"),
            });
        }
        Some(observed) if observed >= thresholds.max_pg_cpu_percent => {
            breaches.push(HeadroomBreach::ProvingGroundCpuCeilingExceeded {
                observed_cpu_percent: observed,
                max_cpu_percent: thresholds.max_pg_cpu_percent,
                assigned_cores: measurements.pg_assigned_cores.max(1),
            });
        }
        Some(_) => {}
        None => {
            breaches.push(HeadroomBreach::ProvingGroundCpuTelemetryUnavailable {
                detail: measurements
                    .pg_cpu_error
                    .clone()
                    .unwrap_or_else(|| "unable to read Proving ground CPU utilization".to_owned()),
            });
        }
    }

    match measurements.listen_overflow_delta {
        Some(delta) if delta.listen_overflows > thresholds.max_listen_overflow_delta => {
            breaches.push(HeadroomBreach::ListenOverflowDetected {
                listen_overflow_delta: delta.listen_overflows,
                listen_drop_delta: delta.listen_drops,
                max_allowed_delta: thresholds.max_listen_overflow_delta,
            });
        }
        None if measurements.require_linux_listen_overflow_check => {
            breaches.push(HeadroomBreach::ListenOverflowTelemetryUnavailable {
                detail: measurements
                    .listen_overflow_error
                    .clone()
                    .unwrap_or_else(|| {
                        "Linux /proc/net/netstat TcpExt.ListenOverflows telemetry unavailable"
                            .to_owned()
                    }),
            });
        }
        Some(_) | None => {}
    }

    HeadroomVerdict {
        certified: breaches.is_empty(),
        achieved_ratio,
        breaches,
    }
}

/// Complete JSON report artifact emitted by `goodfetch-bench certify-headroom`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeadroomReport {
    /// Stable schema version (`goodfetch-bench.headroom.v1`).
    pub schema_version: String,
    /// `true` iff every certification check passed.
    pub certified: bool,
    /// Validated host identity card for provenance.
    pub host_identity: HostIdentity,
    /// Three-way core assignment applied across Proving ground, SUT, and harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_assignment: Option<CoreAssignment>,
    /// Bounded Tokio worker thread count passed via `--workers` to Proving ground.
    pub proving_ground_workers: usize,
    /// Whether Proving ground ran with `--benchmark-observations` enabled.
    pub benchmark_observations_enabled: bool,
    /// Resolved `oha` binary path or command.
    pub oha_binary: String,
    /// Version line reported by `oha --version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oha_version: Option<String>,
    /// Target campaign load in requests/sec.
    pub target_rps: f64,
    /// Achieved Proving ground throughput reported by `oha` (requests/sec).
    pub achieved_rps: f64,
    /// Observed headroom ratio (`achieved_rps / target_rps`).
    pub achieved_ratio: f64,
    /// Required minimum headroom ratio (`>= 3.0`).
    pub required_ratio: f64,
    /// Observed Proving ground CPU utilization percentage across its assigned cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pg_cpu_percent: Option<f64>,
    /// Configured strict upper bound on Proving ground CPU utilization (`< 50.0%`).
    pub max_pg_cpu_percent: f64,
    /// Observed Linux `TcpExt.ListenOverflows` delta across the load window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_overflow_delta: Option<u64>,
    /// Observed Linux `TcpExt.ListenDrops` delta across the load window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_drop_delta: Option<u64>,
    /// Parsed `oha` summary statistics.
    pub oha_summary: OhaSummary,
    /// Structured diagnostics for every breached condition (empty iff `certified`).
    pub breaches: Vec<HeadroomBreach>,
}

impl HeadroomReport {
    /// Fails closed before campaign execution if any headroom condition breached.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::WorkerFailed`] with a structured diagnostic listing
    /// every breached condition when `!self.certified`.
    pub fn ensure_certified(&self) -> Result<(), MicroError> {
        if self.certified && self.breaches.is_empty() {
            return Ok(());
        }
        let summary = if self.breaches.is_empty() {
            "headroom certification marked uncertified without breach detail".to_owned()
        } else {
            self.breaches
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        };
        Err(MicroError::WorkerFailed {
            brick: "headroom".to_owned(),
            detail: format!("headroom_certification_failed: {summary}"),
        })
    }
}

/// Telemetry source seam for measuring Proving ground CPU seconds and Linux
/// TCP listen-overflow counters around the `oha` load window.
pub trait HeadroomTelemetrySource {
    /// Samples cumulative CPU seconds consumed by the Proving ground process tree.
    fn sample_pg_cpu_seconds(&self, pg_pid: u32) -> Result<f64, String>;

    /// Samples cumulative Linux `/proc/net/netstat` listen-overflow counters.
    ///
    /// Returns `Ok(None)` on non-Linux hosts where `/proc/net/netstat` does not exist.
    fn sample_listen_overflows(&self) -> Result<Option<ListenOverflowCounters>, String>;

    /// Whether missing listen-overflow telemetry must fail closed (true on Linux).
    fn require_listen_overflow_check(&self) -> bool;
}

/// Native OS telemetry reader backed by Linux `/proc/<pid>/stat` +
/// `/proc/net/netstat` and macOS `proc_pid_rusage` (`rusage_info_v4`).
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeHeadroomTelemetry;

#[cfg(any(target_os = "macos", test))]
fn macos_rusage_tree_cpu_seconds(
    per_pid: &BTreeMap<u32, crate::platform::macos::MacOsRusageSample>,
    live_pids: &[u32],
    pg_pid: u32,
) -> Result<f64, String> {
    if per_pid.is_empty() {
        return Err(format!(
            "failed to read proc_pid_rusage CPU counters for Proving ground pid {pg_pid}"
        ));
    }
    let (usage, _) = crate::platform::macos::aggregate_tree_rusage(per_pid, live_pids);
    Ok(usage.total_seconds())
}

impl HeadroomTelemetrySource for NativeHeadroomTelemetry {
    fn sample_pg_cpu_seconds(&self, pg_pid: u32) -> Result<f64, String> {
        #[cfg(target_os = "linux")]
        {
            let pids = crate::platform::linux::collect_proc_descendants(pg_pid);
            if pids.is_empty() {
                return Err(format!(
                    "Proving ground process tree for pid {pg_pid} had no live /proc entries"
                ));
            }
            let ticks = crate::platform::linux::sample_pids_cpu_ticks(&pids);
            if ticks.is_empty() {
                return Err(format!(
                    "failed to read /proc/<pid>/stat CPU ticks for Proving ground pid {pg_pid}"
                ));
            }
            let empty = BTreeMap::new();
            let usage =
                crate::platform::linux::proc_ticks_delta_to_cpu_usage(&empty, &ticks, pg_pid);
            Ok(usage.total_seconds())
        }
        #[cfg(target_os = "macos")]
        {
            let pids = crate::platform::macos::collect_descendants(pg_pid);
            let (numerator, denominator) = crate::platform::macos::read_timebase();
            let mut per_pid = BTreeMap::new();
            for &pid in &pids {
                if let Some(sample) =
                    crate::platform::macos::read_pid_rusage(pid, numerator, denominator)
                {
                    per_pid.insert(pid, sample);
                }
            }
            macos_rusage_tree_cpu_seconds(&per_pid, &pids, pg_pid)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = pg_pid;
            Err(format!(
                "native Proving ground CPU utilization sampling is unsupported on `{}`",
                std::env::consts::OS
            ))
        }
    }

    fn sample_listen_overflows(&self) -> Result<Option<ListenOverflowCounters>, String> {
        #[cfg(target_os = "linux")]
        {
            crate::platform::linux::read_linux_listen_overflows()
                .map(Some)
                .map_err(|err| err.to_string())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(None)
        }
    }

    fn require_listen_overflow_check(&self) -> bool {
        cfg!(target_os = "linux")
    }
}

/// Resolves and probes the external `oha` load-generator executable, failing
/// closed with [`HostError::UnsupportedOnOs`] when missing or non-executable.
///
/// # Errors
///
/// Returns [`MicroError::Host`] (`HostError::UnsupportedOnOs` for `"oha"`) if
/// the configured `oha` binary cannot be executed or exits non-zero on `--version`.
pub fn resolve_oha_binary(oha_bin: Option<&Path>) -> Result<(PathBuf, String), MicroError> {
    let binary = oha_bin.map_or_else(|| PathBuf::from("oha"), Path::to_path_buf);
    match Command::new(&binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) if out.status.success() => {
            let version = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("oha")
                .trim()
                .to_owned();
            Ok((binary, version))
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            Err(MicroError::Host(HostError::UnsupportedOnOs {
                capability: "oha".to_owned(),
                os: std::env::consts::OS.to_owned(),
                detail: format!(
                    "oha binary `{}` failed `--version` ({}): {}; install native Rust `oha` or pass `--oha-bin`",
                    binary.display(),
                    out.status,
                    stderr.trim()
                ),
            }))
        }
        Err(err) => Err(MicroError::Host(HostError::UnsupportedOnOs {
            capability: "oha".to_owned(),
            os: std::env::consts::OS.to_owned(),
            detail: format!(
                "oha binary `{}` was not found or could not be executed ({err}); install native Rust `oha` (`cargo install oha`) or pass `--oha-bin`",
                binary.display()
            ),
        })),
    }
}

/// Computes the overall `oha -q <QPS>` rate cap for pre-campaign headroom
/// certification (`ceil(min_headroom_ratio × target_rps)` plus
/// [`HEADROOM_RATE_CAP_MARGIN_PERCENT`]% pacing margin, at least `+1` QPS).
///
/// `oha -q` enforces a global rate limit across all concurrent `-c` connections
/// for every `certify-headroom` load window (both loopback and `--netem`),
/// preventing unthrottled load from saturating Proving ground CPU while
/// preserving enough pacing headroom to prove `>= min_headroom_ratio × target_rps`.
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if `target_rps`, `min_headroom_ratio`,
/// or their product is non-finite, `<= 0.0`, or exceeds the representable QPS bound.
pub fn compute_oha_rate_cap_qps(
    target_rps: f64,
    min_headroom_ratio: f64,
) -> Result<NonZeroU64, MicroError> {
    if !target_rps.is_finite() || target_rps <= 0.0 {
        return Err(MicroError::InvalidArgument(format!(
            "target_rps must be finite and > 0 (got {target_rps})"
        )));
    }
    if !min_headroom_ratio.is_finite() || min_headroom_ratio <= 0.0 {
        return Err(MicroError::InvalidArgument(format!(
            "min_headroom_ratio must be finite and > 0 (got {min_headroom_ratio})"
        )));
    }
    let required_rps = target_rps * min_headroom_ratio;
    if !required_rps.is_finite()
        || required_rps <= 0.0
        || required_rps > MAX_HEADROOM_RATE_CAP_BASE_QPS_F64
    {
        return Err(MicroError::InvalidArgument(format!(
            "required headroom rate (target_rps * min_headroom_ratio = {required_rps}) must be finite and in (0, {MAX_HEADROOM_RATE_CAP_BASE_QPS_F64}]"
        )));
    }
    let ceil_qps = required_rps.ceil();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "ceil_qps is validated finite, positive, integral, and <= 1e12"
    )]
    let base_qps = (ceil_qps as u64).max(1);
    let margin_qps = base_qps
        .saturating_mul(HEADROOM_RATE_CAP_MARGIN_PERCENT)
        .div_ceil(100)
        .max(1);
    let rate_cap = base_qps.saturating_add(margin_qps);
    Ok(NonZeroU64::new(rate_cap).expect("invariant: base_qps >= 1 so rate_cap >= 2"))
}

/// Builds the exact `oha` CLI arguments targeting `address` with a `Host` header,
/// an overall `-q <rate_cap_qps>` rate cap, and JSON output (`--no-tui --output-format json`).
#[must_use]
pub fn build_oha_command_args(
    address: SocketAddr,
    host: &str,
    path: &str,
    duration_secs: u64,
    concurrency: usize,
    rate_cap_qps: NonZeroU64,
) -> Vec<String> {
    let normalized_path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let port = address.port();
    let url = format!("http://{}:{port}{normalized_path}", address.ip());
    vec![
        "--no-tui".to_owned(),
        "--output-format".to_owned(),
        "json".to_owned(),
        "-z".to_owned(),
        format!("{duration_secs}s"),
        "-c".to_owned(),
        concurrency.to_string(),
        "-H".to_owned(),
        format!("Host: {host}:{port}"),
        "-q".to_owned(),
        rate_cap_qps.get().to_string(),
        url,
    ]
}

#[derive(Deserialize)]
struct RawOhaOutput {
    summary: RawOhaSummary,
    #[serde(default, rename = "latencyPercentiles")]
    latency_percentiles: Option<RawOhaLatencyPercentiles>,
    #[serde(default, rename = "statusCodeDistribution")]
    status_code_distribution: BTreeMap<String, u64>,
    #[serde(default, rename = "errorDistribution")]
    error_distribution: BTreeMap<String, u64>,
}

#[derive(Deserialize)]
struct RawOhaSummary {
    #[serde(rename = "requestsPerSec")]
    requests_per_sec: f64,
    #[serde(rename = "successRate")]
    success_rate: f64,
    total: f64,
    #[serde(default)]
    average: Option<f64>,
}

#[derive(Deserialize)]
struct RawOhaLatencyPercentiles {
    #[serde(default)]
    p95: Option<f64>,
    #[serde(default)]
    p99: Option<f64>,
}

/// Parses the JSON output produced by `oha --no-tui --output-format json`.
///
/// # Errors
///
/// Returns [`MicroError::Json`] or [`MicroError::WorkerFailed`] if the JSON is
/// malformed or contains non-finite / out-of-range summary metrics.
pub fn parse_oha_json(raw: &str) -> Result<OhaSummary, MicroError> {
    let parsed: RawOhaOutput =
        serde_json::from_str(raw.trim()).map_err(|source| MicroError::Json {
            context: "parsing `oha --output-format json` stdout".to_owned(),
            source,
        })?;
    if !parsed.summary.requests_per_sec.is_finite() || parsed.summary.requests_per_sec < 0.0 {
        return Err(MicroError::WorkerFailed {
            brick: "headroom".to_owned(),
            detail: format!(
                "oha reported invalid summary.requestsPerSec={}",
                parsed.summary.requests_per_sec
            ),
        });
    }
    if !parsed.summary.success_rate.is_finite()
        || !(0.0..=1.0).contains(&parsed.summary.success_rate)
    {
        return Err(MicroError::WorkerFailed {
            brick: "headroom".to_owned(),
            detail: format!(
                "oha reported invalid summary.successRate={}",
                parsed.summary.success_rate
            ),
        });
    }
    if !parsed.summary.total.is_finite() || parsed.summary.total <= 0.0 {
        return Err(MicroError::WorkerFailed {
            brick: "headroom".to_owned(),
            detail: format!(
                "oha reported invalid summary.total={}",
                parsed.summary.total
            ),
        });
    }

    Ok(OhaSummary {
        requests_per_sec: parsed.summary.requests_per_sec,
        success_rate: parsed.summary.success_rate,
        total_seconds: parsed.summary.total,
        average_latency_secs: parsed.summary.average,
        p95_latency_secs: parsed.latency_percentiles.as_ref().and_then(|p| p.p95),
        p99_latency_secs: parsed.latency_percentiles.as_ref().and_then(|p| p.p99),
        status_code_distribution: parsed.status_code_distribution,
        error_distribution: parsed.error_distribution,
    })
}

/// Runs pre-campaign Proving ground headroom certification using the native
/// platform backend and native OS telemetry.
///
/// # Errors
///
/// Returns [`MicroError`] on invalid arguments, missing `oha` binary, host-gate
/// or lock refusal, Proving ground launch failure, or `oha` execution failure.
/// Call [`HeadroomReport::ensure_certified`] on the returned report to fail
/// closed before campaign execution when any threshold breached.
pub fn certify_headroom(req: &HeadroomRequest) -> Result<HeadroomReport, MicroError> {
    let backend = native_backend();
    certify_headroom_with_backend(req, backend.as_ref())
}

/// Runs pre-campaign Proving ground headroom certification with an explicit
/// [`HostBackend`] and native OS telemetry.
///
/// # Errors
///
/// Returns [`MicroError`] on invalid arguments, missing `oha` binary, host-gate
/// failure, Proving ground launch failure, or `oha` execution failure.
pub fn certify_headroom_with_backend(
    req: &HeadroomRequest,
    backend: &dyn HostBackend,
) -> Result<HeadroomReport, MicroError> {
    certify_headroom_with_backend_and_telemetry(req, backend, &NativeHeadroomTelemetry)
}

fn validate_request_and_rate_cap(req: &HeadroomRequest) -> Result<NonZeroU64, MicroError> {
    if req.duration_secs == 0 {
        return Err(MicroError::InvalidArgument(
            "duration_secs must be >= 1".to_owned(),
        ));
    }
    if req.concurrency == 0 {
        return Err(MicroError::InvalidArgument(
            "concurrency must be >= 1".to_owned(),
        ));
    }
    req.thresholds.validate()?;
    compute_oha_rate_cap_qps(req.target_rps, req.thresholds.min_headroom_ratio)
}

struct OhaWindowResult {
    oha_summary: OhaSummary,
    pg_cpu_percent: Option<f64>,
    pg_cpu_error: Option<String>,
    listen_overflow_delta: Option<ListenOverflowCounters>,
    listen_overflow_error: Option<String>,
}

fn run_oha_load_window(
    oha_binary: &Path,
    pg: ProvingGroundHandle,
    req: &HeadroomRequest,
    rate_cap_qps: NonZeroU64,
    harness_cores: &[u32],
    pg_assigned_cores: usize,
    telemetry: &dyn HeadroomTelemetrySource,
) -> Result<OhaWindowResult, MicroError> {
    let pg_pid = pg.pid().ok_or_else(|| MicroError::WorkerFailed {
        brick: "headroom".to_owned(),
        detail: "spawned Proving ground process did not expose a PID".to_owned(),
    })?;

    let overflows_before = telemetry.sample_listen_overflows();
    let pg_cpu_before = telemetry.sample_pg_cpu_seconds(pg_pid);
    let wall_started = Instant::now();

    let oha_args = build_oha_command_args(
        pg.address(),
        &req.host,
        &req.path,
        req.duration_secs,
        req.concurrency,
        rate_cap_qps,
    );
    let mut oha_cmd = Command::new(oha_binary);
    oha_cmd
        .args(&oha_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(target_os = "linux")]
    if !harness_cores.is_empty() {
        crate::platform::linux::apply_linux_core_affinity_pre_exec(&mut oha_cmd, harness_cores)
            .map_err(|source| MicroError::Io {
                context: format!(
                    "configuring Linux CPU affinity {harness_cores:?} for oha load generator"
                ),
                source,
            })?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = harness_cores;

    let oha_output = oha_cmd.output().map_err(|source| MicroError::Io {
        context: format!("running oha `{}`", oha_binary.display()),
        source,
    })?;
    let wall_seconds = wall_started.elapsed().as_secs_f64();
    let pg_cpu_after = telemetry.sample_pg_cpu_seconds(pg_pid);
    let overflows_after = telemetry.sample_listen_overflows();
    drop(pg);

    if !oha_output.status.success() {
        let stderr = String::from_utf8_lossy(&oha_output.stderr);
        return Err(MicroError::WorkerFailed {
            brick: "headroom".to_owned(),
            detail: format!(
                "oha `{}` exited with {}: {}",
                oha_binary.display(),
                oha_output.status,
                stderr.trim()
            ),
        });
    }

    let oha_stdout =
        std::str::from_utf8(&oha_output.stdout).map_err(|err| MicroError::WorkerFailed {
            brick: "headroom".to_owned(),
            detail: format!("oha stdout was not valid UTF-8: {err}"),
        })?;
    let oha_summary = parse_oha_json(oha_stdout)?;

    #[expect(
        clippy::cast_precision_loss,
        reason = "assigned physical core count is small and exact in f64"
    )]
    let (pg_cpu_percent, pg_cpu_error) = match (pg_cpu_before, pg_cpu_after) {
        (Ok(before), Ok(after)) => {
            let effective_wall = wall_seconds.max(oha_summary.total_seconds).max(1e-6);
            let delta_cpu = (after - before).max(0.0);
            let pct = (delta_cpu / (effective_wall * pg_assigned_cores as f64)) * 100.0;
            (Some(pct), None)
        }
        (Err(e), _) | (_, Err(e)) => (None, Some(e)),
    };

    let (listen_overflow_delta, listen_overflow_error) = match (overflows_before, overflows_after) {
        (Ok(Some(before)), Ok(Some(after))) => (Some(after.saturating_delta(before)), None),
        (Ok(None), _) | (_, Ok(None)) => (None, None),
        (Err(e), _) | (_, Err(e)) => (None, Some(e)),
    };

    Ok(OhaWindowResult {
        oha_summary,
        pg_cpu_percent,
        pg_cpu_error,
        listen_overflow_delta,
        listen_overflow_error,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "assembles the final HeadroomReport from session provenance, oha window, and verdict"
)]
fn build_headroom_report(
    req: &HeadroomRequest,
    host_identity: HostIdentity,
    core_assignment: Option<CoreAssignment>,
    pg_workers: NonZeroUsize,
    oha_binary: &Path,
    oha_version: String,
    window: OhaWindowResult,
    verdict: HeadroomVerdict,
) -> HeadroomReport {
    HeadroomReport {
        schema_version: HEADROOM_REPORT_SCHEMA_VERSION.to_owned(),
        certified: verdict.certified,
        host_identity,
        core_assignment,
        proving_ground_workers: pg_workers.get(),
        benchmark_observations_enabled: true,
        oha_binary: oha_binary.display().to_string(),
        oha_version: Some(oha_version),
        target_rps: req.target_rps,
        achieved_rps: window.oha_summary.requests_per_sec,
        achieved_ratio: verdict.achieved_ratio,
        required_ratio: req.thresholds.min_headroom_ratio,
        pg_cpu_percent: window.pg_cpu_percent,
        max_pg_cpu_percent: req.thresholds.max_pg_cpu_percent,
        listen_overflow_delta: window.listen_overflow_delta.map(|d| d.listen_overflows),
        listen_drop_delta: window.listen_overflow_delta.map(|d| d.listen_drops),
        oha_summary: window.oha_summary,
        breaches: verdict.breaches,
    }
}

fn check_headroom_core_isolation(assignment: Option<&CoreAssignment>) -> Option<String> {
    let host_topology = discover_host_topology();
    match (&host_topology, assignment) {
        (Some(topo), Some(a)) => topo.verify_three_way_disjoint(a).err(),
        (None, Some(a)) if !a.is_three_way_disjoint() => {
            Some("core assignment contains overlapping logical CPUs across roles".to_owned())
        }
        _ => None,
    }
}

/// Runs pre-campaign Proving ground headroom certification with explicit
/// [`HostBackend`] and [`HeadroomTelemetrySource`] seams.
///
/// # Errors
///
/// Returns [`MicroError`] on invalid arguments, missing `oha` binary, host-gate
/// failure, Proving ground launch failure, or `oha` execution failure.
pub fn certify_headroom_with_backend_and_telemetry(
    req: &HeadroomRequest,
    backend: &dyn HostBackend,
    telemetry: &dyn HeadroomTelemetrySource,
) -> Result<HeadroomReport, MicroError> {
    let rate_cap_qps = validate_request_and_rate_cap(req)?;
    let (oha_binary, oha_version) = resolve_oha_binary(req.oha_bin.as_deref())?;
    let execution_class = if req.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };
    let (network_shaper, net_caps) = resolve_and_validate_wan_shaping(
        execution_class,
        req.network_profile,
        req.netem,
        &backend.capabilities(),
    )?;
    let session = open_host_session(
        &HostSessionParams {
            lock_label: "certify-headroom",
            execution_class,
            allow_invalidated_artifact: req.allow_invalidated_artifact,
            requires_timed_gate: true,
            lock_already_held: false,
            page_cache: PageCacheMode::Unchanged,
            network_shaper,
            quiet_cores: &req.quiet_cores,
            lock_path: req.lock_path.as_deref(),
            build_profile: "auto",
            reproduction_command: &req.reproduction_command,
        },
        backend,
    )?;

    let core_isolation_error = check_headroom_core_isolation(session.core_assignment.as_ref());

    let pg_cores: Vec<u32> = session
        .core_assignment
        .as_ref()
        .map_or_else(Vec::new, |c| c.proving_ground_cores.clone());
    let harness_cores: Vec<u32> = session
        .core_assignment
        .as_ref()
        .map_or_else(Vec::new, |c| c.harness_cores.clone());
    let pg_workers = req
        .pg_workers
        .or_else(|| {
            session
                .core_assignment
                .as_ref()
                .and_then(CoreAssignment::proving_ground_workers)
        })
        .unwrap_or_else(|| NonZeroUsize::new(1).expect("invariant: 1 is non-zero"));

    let pg = ProvingGroundHandle::start_for_execution_class_with_options(
        req.seed,
        req.proving_ground_bin.as_deref(),
        execution_class,
        &ProvingGroundLaunchOptions {
            network_profile: req.network_profile,
            shaper_mode: network_shaper,
            workers: Some(pg_workers),
            benchmark_observations: true,
            pinned_cores: pg_cores.clone(),
            online_config: None,
        },
        None,
        &net_caps,
    )?;

    let pg_assigned_cores = pg_cores.len().max(1);
    let window = run_oha_load_window(
        &oha_binary,
        pg,
        req,
        rate_cap_qps,
        &harness_cores,
        pg_assigned_cores,
        telemetry,
    )?;
    let verdict = evaluate_headroom(
        &HeadroomMeasurements {
            target_rps: req.target_rps,
            oha: window.oha_summary.clone(),
            pg_cpu_percent: window.pg_cpu_percent,
            pg_cpu_error: window.pg_cpu_error.clone(),
            pg_assigned_cores,
            listen_overflow_delta: window.listen_overflow_delta,
            listen_overflow_error: window.listen_overflow_error.clone(),
            require_linux_listen_overflow_check: telemetry.require_listen_overflow_check(),
            core_isolation_error,
        },
        &req.thresholds,
    );
    let report = build_headroom_report(
        req,
        session.host_identity,
        session.core_assignment,
        pg_workers,
        &oha_binary,
        oha_version,
        window,
        verdict,
    );
    write_pretty_json(req.json_out.as_deref(), &report, "headroom certification")?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn sample_oha(rps: f64, success_rate: f64) -> OhaSummary {
        OhaSummary {
            requests_per_sec: rps,
            success_rate,
            total_seconds: 5.0,
            average_latency_secs: Some(0.002),
            p95_latency_secs: Some(0.004),
            p99_latency_secs: Some(0.008),
            status_code_distribution: BTreeMap::from([("200".to_owned(), 5000)]),
            error_distribution: BTreeMap::new(),
        }
    }

    #[test]
    fn parses_native_oha_json_output_and_rejects_malformed_values() {
        let json = r#"{
            "summary": {
                "successRate": 1.0,
                "total": 5.01,
                "slowest": 0.02,
                "fastest": 0.0005,
                "average": 0.0021,
                "requestsPerSec": 4250.5
            },
            "latencyPercentiles": {
                "p50": 0.0019,
                "p95": 0.0042,
                "p99": 0.0079
            },
            "statusCodeDistribution": { "200": 21295 },
            "errorDistribution": {}
        }"#;
        let parsed = parse_oha_json(json).expect("valid oha JSON");
        assert!((parsed.requests_per_sec - 4250.5).abs() < 1e-9);
        assert!((parsed.success_rate - 1.0).abs() < 1e-9);
        assert_eq!(parsed.p95_latency_secs, Some(0.0042));
        assert_eq!(parsed.p99_latency_secs, Some(0.0079));
        assert_eq!(parsed.status_code_distribution.get("200"), Some(&21295));

        let bad_rate = r#"{"summary":{"successRate":1.5,"total":1.0,"requestsPerSec":100.0}}"#;
        assert!(parse_oha_json(bad_rate).is_err());
    }

    #[test]
    fn evaluates_passing_headroom_and_fails_closed_on_each_breached_condition() {
        let thresholds = HeadroomThresholds::default();

        // Passing: 4x headroom, 22% PG CPU (< 50%), 0 listen overflows, 100% success.
        let passing = HeadroomMeasurements {
            target_rps: 1_000.0,
            oha: sample_oha(4_000.0, 1.0),
            pg_cpu_percent: Some(22.0),
            pg_cpu_error: None,
            pg_assigned_cores: 4,
            listen_overflow_delta: Some(ListenOverflowCounters {
                listen_overflows: 0,
                listen_drops: 0,
            }),
            listen_overflow_error: None,
            require_linux_listen_overflow_check: true,
            core_isolation_error: None,
        };
        let ok = evaluate_headroom(&passing, &thresholds);
        assert!(ok.certified);
        assert!((ok.achieved_ratio - 4.0).abs() < 1e-9);
        assert_eq!(ok.breaches, Vec::<HeadroomBreach>::new());

        // Breaching ratio (< 3x), CPU (>= 50%), and ListenOverflows (> 0) simultaneously.
        let mut failing = passing.clone();
        failing.oha = sample_oha(2_500.0, 0.98);
        failing
            .oha
            .error_distribution
            .insert("Connection reset".to_owned(), 12);
        failing.pg_cpu_percent = Some(50.0);
        failing.listen_overflow_delta = Some(ListenOverflowCounters {
            listen_overflows: 3,
            listen_drops: 3,
        });
        let verdict = evaluate_headroom(&failing, &thresholds);
        assert!(!verdict.certified);
        assert!(
            verdict
                .breaches
                .iter()
                .any(|b| matches!(b, HeadroomBreach::InsufficientHeadroomRatio { .. }))
        );
        assert!(
            verdict
                .breaches
                .iter()
                .any(|b| matches!(b, HeadroomBreach::ProvingGroundCpuCeilingExceeded { .. }))
        );
        assert!(verdict.breaches.iter().any(|b| matches!(
            b,
            HeadroomBreach::ListenOverflowDetected {
                listen_overflow_delta: 3,
                ..
            }
        )));
        assert!(verdict.breaches.iter().any(|b| matches!(
            b,
            HeadroomBreach::RequestErrorRateExceeded {
                error_count: 12,
                ..
            }
        )));

        // Missing Linux listen-overflow or CPU telemetry must fail closed.
        let mut missing_telemetry = passing;
        missing_telemetry.pg_cpu_percent = None;
        missing_telemetry.listen_overflow_delta = None;
        let missing_verdict = evaluate_headroom(&missing_telemetry, &thresholds);
        assert!(!missing_verdict.certified);
        assert!(missing_verdict.breaches.iter().any(|b| matches!(
            b,
            HeadroomBreach::ProvingGroundCpuTelemetryUnavailable { .. }
        )));
        assert!(
            missing_verdict
                .breaches
                .iter()
                .any(|b| matches!(b, HeadroomBreach::ListenOverflowTelemetryUnavailable { .. }))
        );
    }

    #[test]
    fn missing_oha_binary_fails_closed_with_structured_unsupported_on_os_error() {
        let err = resolve_oha_binary(Some(Path::new("/nonexistent-goodfetch-oha-binary")))
            .expect_err("missing oha must fail closed");
        let text = err.to_string();
        assert!(
            text.contains("unsupported_on_os") && text.contains("oha"),
            "expected structured unsupported_on_os(oha) diagnostic, got: {text}"
        );
    }

    #[rstest]
    #[case::default_3x_1000_rps(1_000.0, 3.0, 3_300)]
    #[case::exact_3x_100_rps_avoids_float_drift(100.0, 3.0, 330)]
    #[case::fractional_required_rps_rounds_up(333.33, 3.0, 1_100)]
    #[case::small_rate_gets_min_plus_one_margin(1.0, 3.0, 4)]
    #[case::sub_one_target_gets_min_rate_cap(0.1, 3.0, 2)]
    #[case::custom_5x_ratio(200.0, 5.0, 1_100)]
    #[case::max_supported_rate_boundary(1_000_000_000_000.0, 1.0, 1_100_000_000_000)]
    fn computes_oha_rate_cap_with_headroom_margin(
        #[case] target_rps: f64,
        #[case] min_headroom_ratio: f64,
        #[case] expected_qps: u64,
    ) {
        let cap = compute_oha_rate_cap_qps(target_rps, min_headroom_ratio)
            .expect("valid target_rps and min_headroom_ratio must produce a rate cap");
        assert_eq!(cap.get(), expected_qps);
    }

    #[rstest]
    #[case::zero_target_rps(0.0, 3.0)]
    #[case::negative_target_rps(-10.0, 3.0)]
    #[case::nan_target_rps(f64::NAN, 3.0)]
    #[case::infinite_target_rps(f64::INFINITY, 3.0)]
    #[case::zero_min_headroom_ratio(1_000.0, 0.0)]
    #[case::negative_min_headroom_ratio(1_000.0, -3.0)]
    #[case::nan_min_headroom_ratio(1_000.0, f64::NAN)]
    #[case::product_underflows_to_zero(1e-320, 1e-320)]
    #[case::product_overflows_f64(1e308, 3.0)]
    #[case::product_exceeds_max_qps_bound(1e20, 3.0)]
    fn rejects_invalid_oha_rate_cap_inputs(
        #[case] target_rps: f64,
        #[case] min_headroom_ratio: f64,
    ) {
        let err = compute_oha_rate_cap_qps(target_rps, min_headroom_ratio)
            .expect_err("invalid rate cap inputs must fail closed");
        assert!(
            matches!(err, MicroError::InvalidArgument(_)),
            "expected MicroError::InvalidArgument, got: {err}"
        );
    }

    #[test]
    fn certify_headroom_rejects_overflowing_rate_cap_before_probing_oha() {
        let mut req = HeadroomRequest::for_target_rps(1e20);
        req.oha_bin = Some(PathBuf::from("/nonexistent-goodfetch-oha-binary"));
        let err = certify_headroom(&req)
            .expect_err("overflowing target_rps * min_headroom_ratio must fail closed");
        assert!(
            matches!(err, MicroError::InvalidArgument(_)),
            "expected InvalidArgument before oha probe, got: {err}"
        );
    }

    #[test]
    fn builds_oha_cli_args_with_host_header_and_json_output() {
        let addr: SocketAddr = "127.0.0.1:18443".parse().expect("addr");
        let rate_cap = NonZeroU64::new(3_300).expect("non-zero");
        let args =
            build_oha_command_args(addr, "realistic.localhost", "/sites/100/1", 5, 32, rate_cap);
        assert_eq!(
            args,
            vec![
                "--no-tui",
                "--output-format",
                "json",
                "-z",
                "5s",
                "-c",
                "32",
                "-H",
                "Host: realistic.localhost:18443",
                "-q",
                "3300",
                "http://127.0.0.1:18443/sites/100/1",
            ]
        );
    }

    #[test]
    fn macos_rusage_tree_cpu_seconds_aggregates_user_and_system_and_fails_closed_when_empty() {
        use crate::platform::macos::MacOsRusageSample;

        let empty = BTreeMap::new();
        let err = macos_rusage_tree_cpu_seconds(&empty, &[42], 42)
            .expect_err("missing rusage samples must fail closed");
        assert!(err.contains("pid 42"), "got: {err}");

        let samples = BTreeMap::from([
            (
                42,
                MacOsRusageSample {
                    user_ns: 250_000_000,
                    system_ns: 100_000_000,
                    phys_footprint_bytes: 0,
                },
            ),
            (
                43,
                MacOsRusageSample {
                    user_ns: 150_000_000,
                    system_ns: 50_000_000,
                    phys_footprint_bytes: 0,
                },
            ),
        ]);
        let total =
            macos_rusage_tree_cpu_seconds(&samples, &[42, 43], 42).expect("valid tree total");
        assert!((total - 0.55).abs() < 1e-9, "expected 0.55s, got {total}");
    }
}
