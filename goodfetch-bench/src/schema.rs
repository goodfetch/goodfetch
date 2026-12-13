//! Shared Layer 1–3 benchmark trial record schema and typed microbenchmark
//! errors (ADRs 0025, 0071, 0087; spec #4142).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::identity::HostIdentity;
use crate::types::{ExecutionClass, HostError, MemorySample, Metric};

/// Version identifier stamped on every trial artifact produced across Layers 1–3.
pub const TRIAL_SCHEMA_VERSION: &str = "goodfetch-bench.trial.v1";

/// Benchmark layer that produced a [`TrialArtifact`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BenchmarkLayer {
    /// Layer 1 individually targetable atomic microbenchmarks.
    Layer1Micro,
    /// Layer 2 feature ablation and open-loop latency workloads.
    Layer2Ablation,
    /// Layer 3 end-to-end competitive comparison harness.
    Layer3Competitive,
}

/// Requested measurement mode for a microbenchmark invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum MeasurementMode {
    /// Deterministic structural counters (`CountedWork`, `CountingVfs`) plus
    /// Callgrind/DHAT in the unified `bench` Cargo profile with `0 s` quiet wait.
    Counted,
    /// Wall-clock and process-tree resource accounting (`release` profile, no PGO)
    /// through `HostBackend` with sync-vs-async attribution and Tokio `RuntimeMetrics`.
    Wall,
    /// Run both `counted` and `wall` modes in sequence and record both trials.
    Both,
}

impl MeasurementMode {
    /// Stable kebab-case label used in reports and logs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Counted => "counted",
            Self::Wall => "wall",
            Self::Both => "both",
        }
    }
}

/// Mode of a single recorded trial entry inside [`TrialArtifact::trials`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrialMode {
    /// Deterministic counted trial.
    Counted,
    /// Timed wall-clock trial.
    Wall,
}

/// Self-describing metadata for the workload driving a benchmark invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadDescriptor {
    /// Deterministic generator seed (strictly disjoint from Layer 3 seeds).
    pub seed: u64,
    /// Workload namespace (for example `l1-micro-dev`).
    pub namespace: String,
    /// URL template used by the workload (disjoint from Layer 3 hosts/paths).
    pub url_template: String,
    /// Page structure template identifier (disjoint from Layer 3 page structures).
    pub page_template: String,
    /// Primary scale parameter (pages, URLs, frames, or messages).
    pub scale_units: u64,
    /// Additional deterministic workload parameters.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parameters: BTreeMap<String, String>,
}

/// Cross-platform SQLite/file sync and open counters (`CountingVfs` contract).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountingVfsMetrics {
    /// Total file/WAL sync calls observed (`xSync` / `sync_data` / `sync_all`).
    pub syncs: u64,
    /// Total database or storage file open calls observed (`xOpen` / `File::open`).
    pub opens: u64,
}

/// Aggregation policy used for Callgrind instruction counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallgrindAggregation {
    /// Single deterministic Callgrind measurement.
    Single,
    /// Median of 3 Callgrind runs (used for third-party `adblock` hash-seeded bricks).
    MedianOf3,
}

/// Deterministic Callgrind instruction-count readings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallgrindMetrics {
    /// Final instruction-read count (`Ir`), after aggregation.
    pub ir: u64,
    /// Number of Callgrind runs executed (`1` or `3`).
    pub runs: u32,
    /// Aggregation method applied across runs.
    pub aggregation: CallgrindAggregation,
    /// Individual `Ir` samples collected (length equals `runs`).
    pub raw_ir_samples: Vec<u64>,
    /// Cargo build profile of the binary profiled under Callgrind (`bench`).
    pub build_profile: String,
    /// Entrypoint `--toggle-collect` symbol globs used to scope Callgrind collection
    /// away from process startup and teardown noise (spec #4661, #4695).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub toggle_collect: Vec<String>,
}

/// Deterministic DHAT heap-allocation readings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DhatMetrics {
    /// Total heap allocation blocks (`total_blocks`).
    pub allocs: u64,
    /// Total heap bytes allocated over the run (`total_bytes`).
    pub total_bytes: u64,
    /// Peak live heap bytes (`max_bytes`).
    pub peak_bytes: u64,
    /// Average allocated bytes per completed workload unit.
    pub bytes_per_unit: f64,
}

/// Availability and routing status of Valgrind Callgrind/DHAT on this host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ValgrindStatus {
    /// Native Linux `valgrind` executed directly on this host.
    NativeLinux {
        /// Version banner reported by `valgrind --version`.
        version: String,
    },
    /// Transparent Linux container fallback executed `valgrind` off Linux.
    ContainerLinux {
        /// Container runtime used (`docker` or `podman`).
        runtime: String,
        /// Container image used to execute Linux Valgrind.
        image: String,
    },
    /// Valgrind is unsupported or unavailable on this OS/host (non-fatal unless `--require-valgrind`).
    UnsupportedOnOs {
        /// Active operating system name.
        os: String,
        /// Actionable explanation of why Valgrind did not run.
        reason: String,
    },
    /// Valgrind was explicitly skipped for this invocation.
    Skipped {
        /// Reason Valgrind was skipped.
        reason: String,
    },
}

/// All deterministic metrics collected during a `--mode counted` trial.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CountedMetrics {
    /// Quiet-host sleep performed before this trial (must be `0` for counted runs).
    pub quiet_wait_seconds: u64,
    /// Non-zero `CountedWork` counters emitted by the workload (sorted by row name),
    /// tagged so uninstrumented bricks remain distinct from measured zero-count maps.
    pub counted_work: Metric<BTreeMap<String, u64>>,
    /// Deterministic file/WAL sync and open counts (`CountingVfs`), tagged when not applicable.
    pub counting_vfs: Metric<CountingVfsMetrics>,
    /// Callgrind instruction count readings when Valgrind ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callgrind: Option<CallgrindMetrics>,
    /// DHAT allocation pressure readings when Valgrind ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dhat: Option<DhatMetrics>,
    /// Valgrind routing/availability status.
    pub valgrind_status: ValgrindStatus,
}

/// Stable Tokio `RuntimeMetrics` delta captured across a brick run (ADR 0134;
/// zero `tokio-console` dependency).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokioRuntimeMetrics {
    /// Number of Tokio worker threads in the measured runtime.
    pub num_workers: usize,
    /// Cumulative worker busy time in nanoseconds across all workers.
    pub worker_busy_duration_ns: u64,
    /// Cumulative worker park events observed across all workers.
    pub worker_park_count: u64,
    /// Point-in-time global injection queue depth observed at completion.
    pub global_queue_depth: usize,
    /// Observed blocking thread-pool queued-before-start depth when instrumented
    /// (`None` on stable Tokio 1.53 where `RuntimeMetrics::blocking_queue_depth`
    /// requires `tokio_unstable`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_queue_depth: Option<usize>,
    /// Point-in-time alive task count observed at completion.
    pub num_alive_tasks: usize,
}

/// Closed status for an optional on-demand Flame Graph / profiler capture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProfileStatus {
    /// Profile was written to a persistent artifact path on disk.
    Captured {
        /// Persistent output path of the captured profile/Flame Graph artifact.
        path: String,
    },
    /// Profiler was unavailable on this host or denied by the OS kernel.
    Unavailable {
        /// Diagnostic detail explaining why capture did not succeed.
        detail: String,
    },
}

/// Optional on-demand Flame Graph / profiler capture artifact (`--profile`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileArtifact {
    /// Profiler backend (`samply`, `perf`, or `xctrace`).
    pub profiler: String,
    /// Closed capture status (`captured` with persistent `path`, or `unavailable` with `detail`).
    #[serde(flatten)]
    pub outcome: ProfileStatus,
}

/// Per-trial bitmask of virtual/hardware PMU counters that were both openable
/// and actively scheduled (`time_running > 0`) during a trial (spec #4661, #4695).
#[expect(
    clippy::struct_excessive_bools,
    reason = "four explicit boolean flags mirror the 4-bit hardware PMU capability bitmask in JSON"
)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpmuCapabilityMask {
    /// Raw capability bitmask (`bit 0 = cycles`, `bit 1 = instructions`,
    /// `bit 2 = cache_misses`, `bit 3 = branch_misses`).
    pub bits: u32,
    /// `PERF_COUNT_HW_CPU_CYCLES` was available and scheduled (`time_running > 0`).
    pub cycles: bool,
    /// `PERF_COUNT_HW_INSTRUCTIONS` was available and scheduled (`time_running > 0`).
    pub instructions: bool,
    /// `PERF_COUNT_HW_CACHE_MISSES` was available and scheduled (`time_running > 0`).
    pub cache_misses: bool,
    /// `PERF_COUNT_HW_BRANCH_MISSES` was available and scheduled (`time_running > 0`).
    pub branch_misses: bool,
}

impl VpmuCapabilityMask {
    /// Bit 0: CPU cycles counter supported and scheduled.
    pub const CYCLES_BIT: u32 = 1 << 0;
    /// Bit 1: retired instructions counter supported and scheduled.
    pub const INSTRUCTIONS_BIT: u32 = 1 << 1;
    /// Bit 2: cache misses counter supported and scheduled.
    pub const CACHE_MISSES_BIT: u32 = 1 << 2;
    /// Bit 3: branch mispredictions counter supported and scheduled.
    pub const BRANCH_MISSES_BIT: u32 = 1 << 3;
    /// Mask of all recognized hardware PMU capability bits.
    pub const ALL_BITS: u32 = Self::CYCLES_BIT
        | Self::INSTRUCTIONS_BIT
        | Self::CACHE_MISSES_BIT
        | Self::BRANCH_MISSES_BIT;

    /// Constructs a capability mask from raw capability bits, masking to known bits
    /// so `bits` strictly agrees with the decoded boolean flags.
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        let normalized = bits & Self::ALL_BITS;
        Self {
            bits: normalized,
            cycles: (normalized & Self::CYCLES_BIT) != 0,
            instructions: (normalized & Self::INSTRUCTIONS_BIT) != 0,
            cache_misses: (normalized & Self::CACHE_MISSES_BIT) != 0,
            branch_misses: (normalized & Self::BRANCH_MISSES_BIT) != 0,
        }
    }
}

/// Per-trial hardware / virtual PMU counter readings gated by [`VpmuCapabilityMask`]
/// (spec #4661, #4695).
///
/// Any counter whose kernel `time_running` is `0` emits [`Metric::Unsupported`]
/// and clears its bit in [`Self::capability_mask`] so virtualized hosts never
/// fabricate zero hardware counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpmuMetrics {
    /// Per-trial capability mask of counters actively scheduled (`time_running > 0`).
    pub capability_mask: VpmuCapabilityMask,
    /// CPU cycles (`PERF_COUNT_HW_CPU_CYCLES`).
    pub cycles: Metric<u64>,
    /// Retired instructions (`PERF_COUNT_HW_INSTRUCTIONS`).
    pub instructions: Metric<u64>,
    /// Cache misses (`PERF_COUNT_HW_CACHE_MISSES`).
    pub cache_misses: Metric<u64>,
    /// Branch mispredictions (`PERF_COUNT_HW_BRANCH_MISSES`).
    pub branch_misses: Metric<u64>,
}

impl VpmuMetrics {
    /// Returns an all-unsupported [`VpmuMetrics`] reading with an empty capability mask.
    #[must_use]
    pub const fn all_unsupported() -> Self {
        Self {
            capability_mask: VpmuCapabilityMask::from_bits(0),
            cycles: Metric::Unsupported,
            instructions: Metric::Unsupported,
            cache_misses: Metric::Unsupported,
            branch_misses: Metric::Unsupported,
        }
    }
}

/// All timed wall-clock, sync-vs-async, memory, and Tokio metrics collected
/// during a `--mode wall` trial.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WallMetrics {
    /// Elapsed wall-clock duration in nanoseconds.
    pub wall_ns: u64,
    /// Whole-process-tree user-space CPU time in nanoseconds.
    pub cpu_user_ns: Metric<u64>,
    /// Whole-process-tree kernel/system CPU time in nanoseconds.
    pub cpu_sys_ns: Metric<u64>,
    /// Total whole-process-tree CPU time (`cpu_user_ns + cpu_sys_ns`).
    pub cpu_total_ns: Metric<u64>,
    /// Derived off-CPU waiting time in nanoseconds.
    pub off_cpu_ns: Metric<u64>,
    /// Fraction of wall-clock time spent on-CPU (`cpu_total_ns / wall_ns`).
    pub on_cpu_share: Metric<f64>,
    /// Peak resident/physical memory across the process tree in bytes (`memory.peak`).
    pub memory_peak_bytes: Metric<u64>,
    /// Time-integrated memory consumption in decimal gigabyte-seconds (`RAM·GB·s`).
    pub ram_gb_seconds: Metric<f64>,
    /// Periodic memory samples collected during execution.
    pub memory_samples: u64,
    /// Separated OS-native resident/private memory sample fields by exact kernel semantic.
    pub memory_sample: MemorySample,
    /// Maximum number of concurrent/observed processes in the tree.
    pub processes_observed: u32,
    /// Stable Tokio `RuntimeMetrics` captured inside the worker runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokio_runtime: Option<TokioRuntimeMetrics>,
    /// Optional Flame Graph artifact captured when `--profile` is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_artifact: Option<ProfileArtifact>,
    /// Per-trial virtual PMU counter readings and capability mask (spec #4661, #4695).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpmu: Option<VpmuMetrics>,
}

/// One measured trial of a single Layer 1 brick case.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrickTrialRecord {
    /// Brick family name (for example `http-fetch`, `parse-extract`, `browser-cdp`).
    pub family: String,
    /// Specific case name within the family (for example `h1-reuse`, `adblock-cleanup`).
    pub case: String,
    /// Mode under which this trial ran (`counted` or `wall`).
    pub mode: TrialMode,
    /// Number of workload units completed.
    pub units_completed: u64,
    /// Human-readable label for one workload unit (for example `pages`, `urls`, `frames`).
    pub unit_label: String,
    /// Counted metrics when `mode == TrialMode::Counted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counted: Option<CountedMetrics>,
    /// Wall-clock and sync-vs-async metrics when `mode == TrialMode::Wall`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall: Option<WallMetrics>,
    /// Existing workspace crate bench/example target reused or referenced, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_target: Option<String>,
    /// Additional brick-specific structured measurements.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Top-level JSON artifact emitted by `goodfetch-bench` across Layers 1–3.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrialArtifact {
    /// Shared trial schema version (`goodfetch-bench.trial.v1`).
    pub schema_version: String,
    /// Benchmark layer (`layer1-micro`, `layer2-ablation`, or `layer3-competitive`).
    pub layer: BenchmarkLayer,
    /// Requested measurement mode (`counted`, `wall`, or `both`).
    pub mode: MeasurementMode,
    /// Requested target selector (`<family>` or `<family>/<case>`).
    pub target: String,
    /// Complete Spec 1 host identity card.
    pub host_identity: HostIdentity,
    /// Active execution class (`strict-exclusive` or `dev-isolated`).
    pub execution_class: ExecutionClass,
    /// Publishability coupled strictly to `host_identity.is_publishable()`.
    pub publishable: bool,
    /// Non-empty when the quiet-host gate detected breaches during a dev-isolated run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_warnings: Vec<String>,
    /// Workload descriptor with seed, templates, and scale parameters.
    pub workload: WorkloadDescriptor,
    /// Recorded trial entries (one per brick case and active mode).
    pub trials: Vec<BrickTrialRecord>,
}

impl TrialArtifact {
    /// Validates internal schema invariants (version, non-empty trials, and
    /// strict `publishable` agreement with `host_identity` and `execution_class`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArtifact`] when any invariant is violated.
    pub fn validate(&self) -> Result<(), MicroError> {
        if self.schema_version != TRIAL_SCHEMA_VERSION {
            return Err(MicroError::InvalidArtifact(format!(
                "unexpected schema_version `{}` (expected `{TRIAL_SCHEMA_VERSION}`)",
                self.schema_version
            )));
        }
        self.host_identity.validate().map_err(MicroError::Host)?;
        self.host_identity
            .verify_artifact_agreement(self.execution_class, self.publishable)
            .map_err(MicroError::InvalidArtifact)?;
        if self.trials.is_empty() {
            return Err(MicroError::InvalidArtifact(
                "trial artifact must contain at least one trial record".to_owned(),
            ));
        }
        for (index, trial) in self.trials.iter().enumerate() {
            trial.validate().map_err(|reason| {
                MicroError::InvalidArtifact(format!(
                    "trial[{index}] ({}/{}): {reason}",
                    trial.family, trial.case
                ))
            })?;
        }
        Ok(())
    }
}

impl BrickTrialRecord {
    /// Validates that `mode` agrees strictly with `counted` and `wall` payloads
    /// and that required labels are non-empty.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when any invariant is violated.
    pub fn validate(&self) -> Result<(), String> {
        if self.family.is_empty() || self.case.is_empty() || self.unit_label.is_empty() {
            return Err("family, case, and unit_label must be non-empty".to_owned());
        }
        match self.mode {
            TrialMode::Counted => {
                if self.counted.is_none() || self.wall.is_some() {
                    return Err("counted trial must populate `counted` and omit `wall`".to_owned());
                }
                if let Some(counted) = &self.counted
                    && counted.quiet_wait_seconds != 0
                {
                    return Err(format!(
                        "counted trial must have quiet_wait_seconds=0, got {}",
                        counted.quiet_wait_seconds
                    ));
                }
            }
            TrialMode::Wall => {
                if self.wall.is_none() || self.counted.is_some() {
                    return Err("wall trial must populate `wall` and omit `counted`".to_owned());
                }
            }
        }
        Ok(())
    }
}

/// Internal JSON payload written by `goodfetch-bench __worker` and consumed by
/// the parent orchestrator.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerOutput {
    /// Brick family name.
    pub family: String,
    /// Brick case name.
    pub case: String,
    /// Workload units completed.
    pub units_completed: u64,
    /// Label for one workload unit.
    pub unit_label: String,
    /// Non-zero `CountedWork` counters observed, or unmeasured status when uninstrumented.
    pub counted_work: Metric<BTreeMap<String, u64>>,
    /// Deterministic file/WAL sync and open counts observed, or `NotApplicable` when unused.
    pub counting_vfs: Metric<CountingVfsMetrics>,
    /// Stable Tokio `RuntimeMetrics` delta, when the brick executed on a Tokio runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokio_runtime: Option<TokioRuntimeMetrics>,
    /// Additional brick-specific structured measurements.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Serialized JSON payload written by `goodfetch-bench __worker --out` and
/// read by parent orchestrators (`runner` and `calibrate-aa`).
///
/// Flattens [`WorkerOutput`] so callers deserializing [`WorkerOutput`]
/// directly remain compatible while requiring the in-worker `wall_ns` duration
/// measured strictly around the brick workload (excluding outer process launch
/// and `systemd-run` scope setup/teardown overhead).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerFileOutput {
    /// Core brick measurements returned by the brick function.
    #[serde(flatten)]
    pub output: WorkerOutput,
    /// Monotonic wall-clock duration measured inside `__worker` strictly around
    /// the brick workload, in nanoseconds.
    pub wall_ns: u64,
}

/// Typed errors returned by the `goodfetch-bench` microbenchmark runner.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MicroError {
    /// Host backend, lock, capability, or quiet-host gate failure.
    #[error(transparent)]
    Host(#[from] HostError),
    /// Requested family or `family/case` selector is unknown.
    #[error(
        "unknown microbenchmark target `{target}` (pass `--list` to inspect available targets)"
    )]
    UnknownTarget {
        /// Target string passed on the CLI.
        target: String,
    },
    /// Invalid CLI flag combination or parameter value.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// Worker subprocess exited abnormally or failed to write telemetry output.
    #[error("brick worker `{brick}` failed: {detail}")]
    WorkerFailed {
        /// Full `family/case` identifier.
        brick: String,
        /// Failure details.
        detail: String,
    },
    /// Artifact failed schema or publishability validation.
    #[error("invalid trial artifact: {0}")]
    InvalidArtifact(String),
    /// Filesystem I/O failure.
    #[error("{context}: {source}")]
    Io {
        /// Operation description.
        context: String,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
    /// JSON serialization or deserialization failure.
    #[error("{context}: {source}")]
    Json {
        /// Operation description.
        context: String,
        /// Underlying JSON error.
        #[source]
        source: serde_json::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_worker_output() -> WorkerOutput {
        WorkerOutput {
            family: "parse-extract".to_owned(),
            case: "dom-query-tree".to_owned(),
            units_completed: 60,
            unit_label: "pages".to_owned(),
            counted_work: Metric::Measured(BTreeMap::new()),
            counting_vfs: Metric::NotApplicable,
            tokio_runtime: None,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn worker_file_output_round_trips_required_wall_ns() {
        let payload = WorkerFileOutput {
            output: sample_worker_output(),
            wall_ns: 12_345_678,
        };
        let encoded = serde_json::to_string(&payload).expect("serialize WorkerFileOutput");
        assert!(
            encoded.contains("\"wall_ns\":12345678"),
            "expected top-level wall_ns in JSON: {encoded}"
        );
        let decoded: WorkerFileOutput =
            serde_json::from_str(&encoded).expect("deserialize WorkerFileOutput");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn worker_file_output_deserializes_as_worker_output() {
        let payload = WorkerFileOutput {
            output: sample_worker_output(),
            wall_ns: 12_345_678,
        };
        let encoded = serde_json::to_string(&payload).expect("serialize WorkerFileOutput");
        let as_worker_output: WorkerOutput =
            serde_json::from_str(&encoded).expect("deserialize as WorkerOutput");
        assert_eq!(as_worker_output, payload.output);
    }

    #[test]
    fn worker_file_output_rejects_missing_wall_ns() {
        let legacy_json =
            serde_json::to_string(&sample_worker_output()).expect("serialize bare WorkerOutput");
        let err = serde_json::from_str::<WorkerFileOutput>(&legacy_json)
            .expect_err("WorkerFileOutput must fail closed when wall_ns is absent");
        assert!(
            err.to_string().contains("wall_ns"),
            "expected missing wall_ns error, got: {err}"
        );
    }
}
