//! Coordinated-omission-free open-loop arrival generator and merged
//! `HdrHistogram` service benchmarks (`just bench open-loop`, specs #4143 and
//! #4661, tickets #4169 and #4692).
//!
//! Emits arrivals on independent constant-rate or Poisson schedules from an
//! isolated OS thread and runtime pinned disjoint from the system under test,
//! records `(scheduled_at, started_at, finished_at, queue_depth)` alongside
//! the Generator Health Tuple, inspects every JSON-RPC reply for error
//! payloads, aggregates across trials strictly by merging [`HdrHistogram`]
//! instances, and enforces NIST quantile floors (`p95` requires `N >= 59`,
//! `p99` requires `N >= 299`, `p99.9` requires `N >= 2,995`).

pub mod generator;
pub mod histogram;
mod targets;

pub use generator::{
    ArrivalOutcome, DEFAULT_ARRIVAL_QUEUE_CAPACITY, GeneratorHealthTuple, IsolatedGeneratorConfig,
    JsonRpcReplyError, MAX_DROPPED_ARRIVAL_FRACTION, MAX_SCHEDULE_LAG_P99_RATIO, OpenLoopCorePlan,
    OpenLoopDriveOutcome, build_pinned_runtime, drive_isolated_open_loop, inspect_json_rpc_reply,
    pin_current_thread_to_cores,
};
pub use histogram::{QuantileMetric, QuantileMissingReason};
pub use targets::{
    MAX_LIVE_VIEW_ACK_WINDOW, drive_json_rpc_io_open_loop, drive_open_loop,
    run_live_view_trial_with_ack_window,
};

use std::fmt::Write as _;
use std::path::PathBuf;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};

use crate::backend::HostBackend;
use crate::identity::HostIdentity;
use crate::open_loop::histogram::{
    HdrHistogram, HdrHistogramSnapshot, QuantileSummary, merge_histograms,
};
use crate::schema::MicroError;
use crate::session::{HostSessionParams, native_backend, open_host_session, write_pretty_json};
use crate::types::{ExecutionClass, PageCacheMode};

/// Schema version stamped on every Layer 2 open-loop latency report.
pub const OPEN_LOOP_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.open-loop.v1";

/// Supported arrival process distributions for the open-loop scheduler.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ArrivalSchedule {
    /// Deterministic uniform spacing (`1 / rate_per_sec` between consecutive arrivals).
    ConstantRate {
        /// Target arrival rate in requests per second (must be finite and `> 0`).
        rate_per_sec: f64,
    },
    /// Deterministic seeded Poisson process (exponential inter-arrival times).
    Poisson {
        /// Mean arrival rate in requests per second (must be finite and `> 0`).
        rate_per_sec: f64,
        /// Deterministic RNG seed for reproducible cross-OS schedules.
        seed: u64,
    },
}

impl ArrivalSchedule {
    /// Target mean arrival rate in requests per second.
    #[must_use]
    pub const fn rate_per_sec(self) -> f64 {
        match self {
            Self::ConstantRate { rate_per_sec } | Self::Poisson { rate_per_sec, .. } => {
                rate_per_sec
            }
        }
    }

    /// Human-readable label for summary output.
    #[must_use]
    pub const fn kind_label(self) -> &'static str {
        match self {
            Self::ConstantRate { .. } => "constant-rate",
            Self::Poisson { .. } => "poisson",
        }
    }
}

/// Real Goodfetch services instrumented by `just bench open-loop`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum OpenLoopTarget {
    /// Shared Daemon / Attached Engine JSON-RPC service (`goodfetch-engine`).
    DaemonRpc,
    /// Model Context Protocol server (`goodfetch-mcp`) over `serve_io`.
    GoodfetchMcp,
    /// Live view frame capture pipeline (`goodfetch-engine::live_view`).
    LiveView,
    /// Shared Collie CDP browser/session pool (`goodfetch-cdp` + `goodfetch-page`).
    ColliePool,
    /// Multi-domain Politeness scheduler measuring `actual_send - earliest_allowed` jitter.
    PolitenessJitter,
}

impl OpenLoopTarget {
    /// Stable kebab-case identifier used in CLI flags and JSON artifacts.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::DaemonRpc => "daemon-rpc",
            Self::GoodfetchMcp => "goodfetch-mcp",
            Self::LiveView => "live-view",
            Self::ColliePool => "collie-pool",
            Self::PolitenessJitter => "politeness-jitter",
        }
    }

    /// All five instrumented service targets in canonical report order.
    #[must_use]
    pub const fn all() -> [Self; 5] {
        [
            Self::DaemonRpc,
            Self::GoodfetchMcp,
            Self::LiveView,
            Self::ColliePool,
            Self::PolitenessJitter,
        ]
    }
}

/// Per-arrival telemetry recorded by the open-loop generator without
/// Coordinated Omission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrivalSample {
    /// Zero-based arrival index in the schedule.
    pub request_index: u64,
    /// Scheduled arrival timestamp in nanoseconds from schedule origin.
    pub scheduled_at_ns: u64,
    /// Actual service start timestamp in nanoseconds from schedule origin.
    pub started_at_ns: u64,
    /// Response completion timestamp in nanoseconds from schedule origin.
    pub finished_at_ns: u64,
    /// Pure service execution time (`finished_at - started_at`).
    pub service_time_ns: u64,
    /// Full coordinated-omission-free response time (`finished_at - scheduled_at`).
    pub response_time_ns: u64,
    /// Queue depth (in-flight/queued arrivals) observed at `scheduled_at`.
    pub queue_depth: u64,
    /// Optional Politeness delay jitter (`actual_send - earliest_allowed`) in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_ns: Option<u64>,
}

impl ArrivalSample {
    /// Constructs an [`ArrivalSample`] computing `service_time_ns` and full
    /// `response_time_ns` strictly from `scheduled_at_ns`.
    #[must_use]
    pub const fn from_timestamps(
        request_index: u64,
        scheduled_at_ns: u64,
        started_at_ns: u64,
        finished_at_ns: u64,
        queue_depth: u64,
        jitter_ns: Option<u64>,
    ) -> Self {
        Self {
            request_index,
            scheduled_at_ns,
            started_at_ns,
            finished_at_ns,
            service_time_ns: finished_at_ns.saturating_sub(started_at_ns),
            response_time_ns: finished_at_ns.saturating_sub(scheduled_at_ns),
            queue_depth,
            jitter_ns,
        }
    }
}

/// Deterministic arrival offsets (in nanoseconds from `t = 0`) for `count`
/// requests under `schedule`.
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if `rate_per_sec` is not finite and
/// strictly positive.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "arrival offsets are non-negative monotonic nanosecond timestamps derived from positive rates"
)]
pub fn generate_arrival_offsets_ns(
    schedule: ArrivalSchedule,
    count: u64,
) -> Result<Vec<u64>, MicroError> {
    let rate = schedule.rate_per_sec();
    if !rate.is_finite() || rate <= 0.0 {
        return Err(MicroError::InvalidArgument(format!(
            "open-loop arrival rate_per_sec must be finite and > 0, got {rate}"
        )));
    }
    let count_usize = usize::try_from(count).map_err(|_| {
        MicroError::InvalidArgument(format!("request count {count} exceeds platform usize"))
    })?;
    let mut offsets = Vec::with_capacity(count_usize);
    match schedule {
        ArrivalSchedule::ConstantRate { rate_per_sec } => {
            let period_ns = 1_000_000_000.0 / rate_per_sec;
            for i in 0..count {
                offsets.push(((i as f64) * period_ns).round() as u64);
            }
        }
        ArrivalSchedule::Poisson { rate_per_sec, seed } => {
            let mut key = [0u8; 32];
            key[..8].copy_from_slice(&seed.to_le_bytes());
            key[8..16].copy_from_slice(b"OPENLOOP");
            let mut rng = ChaCha20Rng::from_seed(key);
            let mut cursor_ns = 0.0f64;
            let mean_ns = 1_000_000_000.0 / rate_per_sec;
            for i in 0..count {
                if i > 0 {
                    // Uniform in (0, 1] using top 53 bits so `-ln(u)` is always finite.
                    let bits = (rng.next_u64() >> 11).max(1);
                    let u = (bits as f64) / ((1u64 << 53) as f64);
                    let delta = -u.ln() * mean_ns;
                    cursor_ns += delta;
                }
                offsets.push(cursor_ns.round() as u64);
            }
        }
    }
    Ok(offsets)
}

/// Result of simulating or running one open-loop trial against a service seam.
#[derive(Clone, Debug)]
pub struct SimulatedTrial {
    /// Recorded per-request arrival/start/finish/queue-depth samples.
    pub samples: Vec<ArrivalSample>,
    /// Full response-time `HdrHistogram` (`finished_at - scheduled_at`).
    pub response_histogram: HdrHistogram,
    /// Pure service-time `HdrHistogram` (`finished_at - started_at`).
    pub service_histogram: HdrHistogram,
    /// Optional delay-jitter `HdrHistogram` (`actual_send - earliest_allowed`).
    pub jitter_histogram: Option<HdrHistogram>,
    /// Maximum queue depth observed across all arrivals in this trial.
    pub max_queue_depth: u64,
}

/// Deterministically simulates a single-server FIFO open-loop service seam in
/// virtual time (zero wall-clock flakiness) where `service_time_ns` returns the
/// service duration for `(request_index, scheduled_at_ns)`.
///
/// Reproduces exact queueing physics under stalls: an arrival scheduled while
/// an earlier request is stalled waits until the server becomes free, and its
/// recorded `response_time_ns` includes the full queueing delay from
/// `scheduled_at_ns`.
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if `schedule` is invalid.
pub fn simulate_open_loop<F>(
    schedule: ArrivalSchedule,
    requests: u64,
    mut service_time_ns: F,
) -> Result<SimulatedTrial, MicroError>
where
    F: FnMut(u64, u64) -> u64,
{
    let offsets = generate_arrival_offsets_ns(schedule, requests)?;
    let mut samples = Vec::with_capacity(offsets.len());
    let mut response_histogram = HdrHistogram::default_nanos();
    let mut service_histogram = HdrHistogram::default_nanos();
    let mut server_free_at = 0u64;
    let mut pending_finishes: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
    let mut max_queue_depth = 0u64;

    for (idx, &scheduled_ns) in offsets.iter().enumerate() {
        let req_index = u64::try_from(idx).unwrap_or(0);
        while pending_finishes
            .front()
            .is_some_and(|&finish| finish <= scheduled_ns)
        {
            pending_finishes.pop_front();
        }
        let started_ns = scheduled_ns.max(server_free_at);
        let svc_ns = service_time_ns(req_index, scheduled_ns);
        let finished_ns = started_ns.saturating_add(svc_ns);
        server_free_at = finished_ns;
        pending_finishes.push_back(finished_ns);

        let queue_depth = u64::try_from(pending_finishes.len()).unwrap_or(u64::MAX);
        max_queue_depth = max_queue_depth.max(queue_depth);

        let sample = ArrivalSample::from_timestamps(
            req_index,
            scheduled_ns,
            started_ns,
            finished_ns,
            queue_depth,
            None,
        );
        response_histogram.record(sample.response_time_ns);
        service_histogram.record(sample.service_time_ns);
        samples.push(sample);
    }

    Ok(SimulatedTrial {
        samples,
        response_histogram,
        service_histogram,
        jitter_histogram: None,
        max_queue_depth,
    })
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a by-reference predicate signature"
)]
const fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// Serializable record of one executed open-loop trial.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenLoopTrialRecord {
    /// Zero-based trial index.
    pub trial_index: u32,
    /// Total arrivals scheduled for this trial.
    pub scheduled_requests: u64,
    /// Number of completed successful arrivals in this trial (matches `response_summary.sample_count`).
    pub requests: u64,
    /// Number of JSON-RPC or application errors excluded from success latency histograms.
    #[serde(default)]
    pub errored_requests: u64,
    /// Number of arrivals dropped by the generator before dispatch.
    #[serde(default)]
    pub dropped_arrivals: u64,
    /// Number of Live view frames coalesced by latest-frame backpressure (when `ack_window > 1`).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub coalesced_frames: u64,
    /// Maximum queue depth observed in this trial.
    pub max_queue_depth: u64,
    /// Whether this trial passed Generator Health Tuple and zero-error validity checks.
    pub valid: bool,
    /// Specific invalidation reasons when `valid` is `false`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalidation_reasons: Vec<String>,
    /// Enforced Generator Health Tuple (`dropped <= 0.1%`, `schedule_lag p99 <= 5% * SUT p99`).
    pub generator_health: GeneratorHealthTuple,
    /// Bounded diagnostic error samples when `errored_requests > 0`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_samples: Vec<String>,
    /// Statistically modest response-time summary for this single trial.
    pub response_summary: QuantileSummary,
    /// Lossless `HdrHistogram` snapshot for response times (`finished_at - scheduled_at`).
    pub response_histogram: HdrHistogramSnapshot,
    /// Lossless `HdrHistogram` snapshot for pure service times (`finished_at - started_at`).
    pub service_histogram: HdrHistogramSnapshot,
    /// Lossless `HdrHistogram` snapshot for generator schedule lag (`dispatched_at - scheduled_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_lag_histogram: Option<HdrHistogramSnapshot>,
    /// Optional lossless `HdrHistogram` snapshot for Politeness delay jitter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_histogram: Option<HdrHistogramSnapshot>,
}

/// Aggregated open-loop benchmark report for one service target across all trials.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TargetOpenLoopReport {
    /// Service target identifier (`daemon-rpc`, `goodfetch-mcp`, `live-view`, `collie-pool`, `politeness-jitter`).
    pub target: String,
    /// Arrival schedule used for every trial.
    pub schedule: ArrivalSchedule,
    /// Disjoint CPU core plan separating the open-loop generator from the SUT.
    pub core_plan: OpenLoopCorePlan,
    /// Parameterized Live view `ack_gate` window concurrency (for `live-view` target).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_view_ack_window: Option<usize>,
    /// Number of trials merged into the aggregate `HdrHistogram`.
    pub trials_merged: usize,
    /// Total JSON-RPC/application errors across all trials (excluded from success histograms).
    #[serde(default)]
    pub errored_requests: u64,
    /// Total arrivals dropped by the generator across all trials.
    #[serde(default)]
    pub dropped_arrivals: u64,
    /// Whether every trial for this target passed Generator Health Tuple and validity checks.
    pub valid: bool,
    /// Aggregated invalidation reasons across invalid trials.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalidation_reasons: Vec<String>,
    /// Maximum queue depth observed across all trials.
    pub max_queue_depth: u64,
    /// Response-time quantile summary derived strictly from the merged `HdrHistogram`.
    pub merged_response: QuantileSummary,
    /// Service-time quantile summary derived strictly from the merged `HdrHistogram`.
    pub merged_service: QuantileSummary,
    /// Politeness delay jitter (`actual_send - earliest_allowed`) derived from the merged `HdrHistogram`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_jitter: Option<QuantileSummary>,
    /// Lossless merged response-time `HdrHistogram` snapshot.
    pub merged_response_histogram: HdrHistogramSnapshot,
    /// Individual trial records (each carrying its own lossless `HdrHistogramSnapshot`).
    pub trials: Vec<OpenLoopTrialRecord>,
}

/// Complete JSON report emitted by `just bench open-loop`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenLoopReport {
    /// Schema version (`goodfetch-bench.open-loop.v1`).
    pub schema_version: String,
    /// Host identity stamped by the fail-closed host contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_identity: Option<HostIdentity>,
    /// Execution class (`strict-exclusive` or `dev-isolated`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_class: Option<ExecutionClass>,
    /// Whether this report is publishable (`strict-exclusive` and quiet-host valid).
    #[serde(default)]
    pub publishable: bool,
    /// Quiet-host warnings collected under `--allow-invalidated-artifact`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_warnings: Vec<String>,
    /// Per-target merged open-loop results.
    pub targets: Vec<TargetOpenLoopReport>,
}

impl OpenLoopReport {
    /// Renders a human-readable Markdown summary printing sample counts beside
    /// every quantile and explicitly flagging suppressed small-sample quantiles.
    #[must_use]
    pub fn format_markdown_table(&self) -> String {
        let mut out = String::new();
        out.push_str("# Layer 2 Open-Loop Latency Report (Merged HdrHistogram)\n\n");
        out.push_str(
            "| Target | Schedule | Trials | Max Queue | Response Time (from scheduled_at) | Delay Jitter |\n",
        );
        out.push_str("|---|---|---:|---:|---|---|\n");
        for target in &self.targets {
            let jitter = target
                .merged_jitter
                .as_ref()
                .map_or_else(|| "n/a".to_owned(), QuantileSummary::format_inline);
            let _ = writeln!(
                out,
                "| `{}` | {} @ {:.1} req/s | {} | {} | {} | {} |",
                target.target,
                target.schedule.kind_label(),
                target.schedule.rate_per_sec(),
                target.trials_merged,
                target.max_queue_depth,
                target.merged_response.format_inline(),
                jitter,
            );
        }
        out
    }
}

/// Invocation request for `goodfetch-bench open-loop`.
#[derive(Clone, Debug)]
pub struct OpenLoopRequest {
    /// Target service to benchmark (`None` runs all 5 services).
    pub target: Option<OpenLoopTarget>,
    /// Arrival schedule (`ConstantRate` or `Poisson`).
    pub schedule: ArrivalSchedule,
    /// Number of requests scheduled per trial.
    pub requests_per_trial: u64,
    /// Number of independent trials merged via `HdrHistogram::merge`.
    pub trials: u32,
    /// Concurrency / connection-pool size for multi-connection targets.
    pub concurrency: usize,
    /// Execution class (`strict-exclusive` default; `dev-isolated` with `--allow-dev-slot`).
    pub execution_class: ExecutionClass,
    /// Allow `dev-isolated` runs to proceed with `invalidated_host` when quiet-host checks fail.
    pub allow_invalidated_artifact: bool,
    /// Reserved quiet-share cores for `dev-isolated` runs.
    pub quiet_cores: Vec<u32>,
    /// Optional explicit host lock file path override (used by parallel tests).
    pub lock_path: Option<PathBuf>,
    /// Cargo build profile label stamped into `HostIdentity`.
    pub build_profile: String,
    /// Exact reproduction command line stamped into `HostIdentity`.
    pub reproduction_command: String,
    /// Optional path to write the structured JSON [`OpenLoopReport`].
    pub json_out: Option<PathBuf>,
}

impl Default for OpenLoopRequest {
    fn default() -> Self {
        Self {
            target: None,
            schedule: ArrivalSchedule::ConstantRate {
                rate_per_sec: 100.0,
            },
            requests_per_trial: 300,
            trials: 2,
            concurrency: 4,
            execution_class: ExecutionClass::StrictExclusive,
            allow_invalidated_artifact: false,
            quiet_cores: Vec::new(),
            lock_path: None,
            build_profile: "bench".to_owned(),
            reproduction_command: "goodfetch-bench open-loop".to_owned(),
            json_out: None,
        }
    }
}

/// Runs `goodfetch-bench open-loop` over one or all 5 real service targets on the
/// active host and merges trial histograms without ever averaging percentiles.
///
/// # Errors
///
/// Returns [`MicroError`] on host-gate refusal, invalid arguments, service errors, or JSON/IO failures.
pub fn run_open_loop(request: &OpenLoopRequest) -> Result<OpenLoopReport, MicroError> {
    let backend = native_backend();
    run_open_loop_with_backend(request, backend.as_ref())
}

/// Runs `goodfetch-bench open-loop` using an explicit [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on host-gate refusal, invalid arguments, service errors, or JSON/IO failures.
pub fn run_open_loop_with_backend(
    request: &OpenLoopRequest,
    backend: &dyn HostBackend,
) -> Result<OpenLoopReport, MicroError> {
    run_open_loop_with_backend_locked(request, backend, false)
}

pub(crate) fn run_open_loop_with_backend_locked(
    request: &OpenLoopRequest,
    backend: &dyn HostBackend,
    lock_already_held: bool,
) -> Result<OpenLoopReport, MicroError> {
    if request.requests_per_trial == 0 {
        return Err(MicroError::InvalidArgument(
            "--requests must be >= 1".to_owned(),
        ));
    }
    if request.trials == 0 {
        return Err(MicroError::InvalidArgument(
            "--trials must be >= 1".to_owned(),
        ));
    }
    let _ = generate_arrival_offsets_ns(request.schedule, 1)?;

    let session = open_host_session(
        &HostSessionParams {
            lock_label: "open-loop",
            execution_class: request.execution_class,
            allow_invalidated_artifact: request.allow_invalidated_artifact,
            requires_timed_gate: true,
            lock_already_held,
            page_cache: PageCacheMode::Warm,
            network_shaper: crate::types::NetworkShaperMode::None,
            quiet_cores: &request.quiet_cores,
            lock_path: request.lock_path.as_deref(),
            build_profile: &request.build_profile,
            reproduction_command: &request.reproduction_command,
        },
        backend,
    )?;

    let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let core_plan = OpenLoopCorePlan::resolve(session.core_assignment.as_ref(), logical_cpus);

    let selected: Vec<OpenLoopTarget> = match request.target {
        Some(single) => vec![single],
        None => OpenLoopTarget::all().to_vec(),
    };

    let mut target_reports = Vec::with_capacity(selected.len());
    for target in selected {
        target_reports.push(run_open_loop_target(target, request, &core_plan)?);
    }

    let all_targets_valid = target_reports.iter().all(|t| t.valid);
    let report = OpenLoopReport {
        schema_version: OPEN_LOOP_REPORT_SCHEMA_VERSION.to_owned(),
        publishable: session.host_identity.is_publishable() && all_targets_valid,
        host_identity: Some(session.host_identity),
        execution_class: Some(request.execution_class),
        host_warnings: session.host_warnings,
        targets: target_reports,
    };
    write_pretty_json(request.json_out.as_deref(), &report, "OpenLoopReport")?;
    Ok(report)
}

struct BuiltTrial {
    record: OpenLoopTrialRecord,
    resp_hist: HdrHistogram,
    svc_hist: HdrHistogram,
    jitter_hist: Option<HdrHistogram>,
}

fn build_trial_record(
    target: OpenLoopTarget,
    trial_idx: u32,
    outcome: OpenLoopDriveOutcome,
) -> BuiltTrial {
    let mut resp_hist = HdrHistogram::default_nanos();
    let mut svc_hist = HdrHistogram::default_nanos();
    let mut jitter_hist =
        matches!(target, OpenLoopTarget::PolitenessJitter).then(HdrHistogram::default_nanos);
    let mut max_queue = 0u64;

    for sample in &outcome.samples {
        resp_hist.record(sample.response_time_ns);
        svc_hist.record(sample.service_time_ns);
        max_queue = max_queue.max(sample.queue_depth);
        if let (Some(jhist), Some(jitter)) = (jitter_hist.as_mut(), sample.jitter_ns) {
            jhist.record(jitter);
        }
    }

    let mut trial_reasons = outcome.generator_health.invalidation_reasons.clone();
    if outcome.errored_requests > 0 {
        trial_reasons.push(format!(
            "{} errored response(s) excluded from success histograms",
            outcome.errored_requests
        ));
    }
    let valid = trial_reasons.is_empty();
    let record = OpenLoopTrialRecord {
        trial_index: trial_idx,
        scheduled_requests: outcome.scheduled_arrivals,
        requests: u64::try_from(outcome.samples.len()).unwrap_or(0),
        errored_requests: outcome.errored_requests,
        dropped_arrivals: outcome.dropped_arrivals,
        coalesced_frames: outcome.coalesced_frames,
        max_queue_depth: max_queue,
        valid,
        invalidation_reasons: trial_reasons,
        generator_health: outcome.generator_health,
        error_samples: outcome.error_samples,
        response_summary: QuantileSummary::from_histogram(&resp_hist),
        response_histogram: resp_hist.to_snapshot(),
        service_histogram: svc_hist.to_snapshot(),
        schedule_lag_histogram: Some(outcome.schedule_lag_histogram.to_snapshot()),
        jitter_histogram: jitter_hist.as_ref().map(HdrHistogram::to_snapshot),
    };
    BuiltTrial {
        record,
        resp_hist,
        svc_hist,
        jitter_hist,
    }
}

fn run_open_loop_target(
    target: OpenLoopTarget,
    request: &OpenLoopRequest,
    core_plan: &OpenLoopCorePlan,
) -> Result<TargetOpenLoopReport, MicroError> {
    let mut response_hists = Vec::with_capacity(request.trials as usize);
    let mut service_hists = Vec::with_capacity(request.trials as usize);
    let mut jitter_hists: Vec<HdrHistogram> = Vec::new();
    let mut trial_records = Vec::with_capacity(request.trials as usize);
    let mut overall_max_queue = 0u64;
    let mut total_errored = 0u64;
    let mut total_dropped = 0u64;
    let mut target_invalidation_reasons = Vec::new();

    for trial_idx in 0..request.trials {
        let trial_schedule = match request.schedule {
            ArrivalSchedule::ConstantRate { rate_per_sec } => {
                ArrivalSchedule::ConstantRate { rate_per_sec }
            }
            ArrivalSchedule::Poisson { rate_per_sec, seed } => ArrivalSchedule::Poisson {
                rate_per_sec,
                seed: seed.wrapping_add(u64::from(trial_idx)),
            },
        };
        let outcome = targets::run_target_trial(
            target,
            trial_schedule,
            request.requests_per_trial,
            request.concurrency,
            core_plan,
        )?;
        let built = build_trial_record(target, trial_idx, outcome);
        overall_max_queue = overall_max_queue.max(built.record.max_queue_depth);
        total_errored = total_errored.saturating_add(built.record.errored_requests);
        total_dropped = total_dropped.saturating_add(built.record.dropped_arrivals);
        for reason in &built.record.invalidation_reasons {
            target_invalidation_reasons.push(format!("trial {trial_idx}: {reason}"));
        }
        trial_records.push(built.record);
        response_hists.push(built.resp_hist);
        service_hists.push(built.svc_hist);
        if let Some(jhist) = built.jitter_hist {
            jitter_hists.push(jhist);
        }
    }

    let merged_resp = merge_histograms(&response_hists)?;
    let merged_svc = merge_histograms(&service_hists)?;
    let merged_jitter = if jitter_hists.is_empty() {
        None
    } else {
        Some(QuantileSummary::from_histogram(&merge_histograms(
            &jitter_hists,
        )?))
    };

    Ok(TargetOpenLoopReport {
        target: target.label().to_owned(),
        schedule: request.schedule,
        core_plan: core_plan.clone(),
        live_view_ack_window: matches!(target, OpenLoopTarget::LiveView)
            .then_some(request.concurrency.clamp(1, MAX_LIVE_VIEW_ACK_WINDOW)),
        trials_merged: trial_records.len(),
        errored_requests: total_errored,
        dropped_arrivals: total_dropped,
        valid: target_invalidation_reasons.is_empty(),
        invalidation_reasons: target_invalidation_reasons,
        max_queue_depth: overall_max_queue,
        merged_response: QuantileSummary::from_histogram(&merged_resp),
        merged_service: QuantileSummary::from_histogram(&merged_svc),
        merged_jitter,
        merged_response_histogram: merged_resp.to_snapshot(),
        trials: trial_records,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_loop::histogram::{
        MIN_SAMPLES_FOR_P95, MIN_SAMPLES_FOR_P99, MIN_SAMPLES_FOR_P999, QuantileMetric,
        QuantileMissingReason, ns_to_ms,
    };

    #[test]
    fn analytical_stall_benchmark_exposes_tail_without_coordinated_omission() {
        // Analytical stall benchmark from spec #4143 / #4169, scaled to 3,000
        // arrivals so p99.9 satisfies the NIST floor (2,995 samples, #4692):
        // 100 req/s (10 ms inter-arrival), 1 ms normal service, one 1,000 ms stall.
        let one_ms = 1_000_000u64;
        let one_sec = 1_000_000_000u64;
        let trial = simulate_open_loop(
            ArrivalSchedule::ConstantRate {
                rate_per_sec: 100.0,
            },
            3_000,
            |req_idx, _scheduled| if req_idx == 100 { one_sec } else { one_ms },
        )
        .expect("simulate analytical stall");

        assert_eq!(trial.samples.len(), 3_000);
        // During a 1,000 ms stall at 100 req/s, ~100 arrivals accumulate in the queue.
        assert!(
            trial.max_queue_depth >= 95,
            "expected queue depth >= 95 during 1 s stall at 100 req/s, got {}",
            trial.max_queue_depth
        );

        let summary = QuantileSummary::from_histogram(&trial.response_histogram);
        assert_eq!(summary.sample_count, 3_000);
        let p999_ns = summary
            .p999_ns
            .expect("p99.9 present for N=3000 (>= NIST floor 2995)");
        assert_eq!(summary.p999_metric, QuantileMetric::Measured(p999_ns));
        assert!(
            p999_ns >= 900_000_000,
            "expected p99.9 >= 900 ms under 1 s stall, got {:.3} ms",
            ns_to_ms(p999_ns)
        );
        // Pure service time only saw ONE 1,000 ms sample out of 3,000 (p99 is still ~1 ms),
        // proving the 900+ ms response-time tail comes from open-loop queueing from scheduled_at.
        let svc_summary = QuantileSummary::from_histogram(&trial.service_histogram);
        assert!(
            svc_summary.p99_ns.expect("service p99") <= 2_000_000,
            "normal service p99 should stay near 1 ms"
        );
    }

    #[test]
    fn hdr_histogram_merge_is_exact_and_round_trips_through_snapshot() {
        let mut combined_direct = HdrHistogram::default_nanos();
        let mut trial_a = HdrHistogram::default_nanos();
        let mut trial_b = HdrHistogram::default_nanos();
        let mut trial_c = HdrHistogram::default_nanos();

        for i in 1..=500u64 {
            let v = i * 1_250_000;
            trial_a.record(v);
            combined_direct.record(v);
        }
        for i in 1..=350u64 {
            let v = i * 4_750_000;
            trial_b.record(v);
            combined_direct.record(v);
        }
        for i in 1..=250u64 {
            let v = 500_000 + i * 9_100_000;
            trial_c.record(v);
            combined_direct.record(v);
        }

        // Round-trip through JSON snapshots before merging to verify lossless persistence.
        let restored: Vec<HdrHistogram> = [&trial_a, &trial_b, &trial_c]
            .into_iter()
            .map(|h| {
                let json = serde_json::to_string(&h.to_snapshot()).expect("serialize snapshot");
                let snap: HdrHistogramSnapshot =
                    serde_json::from_str(&json).expect("deserialize snapshot");
                HdrHistogram::from_snapshot(&snap).expect("restore histogram")
            })
            .collect();

        let merged = merge_histograms(&restored).expect("merge restored histograms");
        assert_eq!(merged, combined_direct);
        for p in [50.0, 90.0, 95.0, 99.0, 99.9, 100.0] {
            assert_eq!(
                merged.value_at_percentile(p),
                combined_direct.value_at_percentile(p),
                "percentile p{p} must be bit-identical between merged and direct histograms"
            );
        }
    }

    fn assert_below_floor(metric: QuantileMetric, observed: u64, required: u64) {
        assert_eq!(
            metric,
            QuantileMetric::Missing(QuantileMissingReason::BelowFloor { observed, required })
        );
    }

    #[test]
    fn quantile_modesty_enforces_sample_size_thresholds_and_prints_sample_counts() {
        assert_eq!(MIN_SAMPLES_FOR_P95, 59);
        assert_eq!(MIN_SAMPLES_FOR_P99, 299);
        assert_eq!(MIN_SAMPLES_FOR_P999, 2_995);

        let empty = HdrHistogram::default_nanos();
        let s0 = QuantileSummary::from_histogram(&empty);
        assert_eq!(
            s0.p50_metric,
            QuantileMetric::Missing(QuantileMissingReason::NoSamplesCollected)
        );
        assert_below_floor(s0.p95_metric, 0, 59);

        // N = 58 -> p95, p99, p99.9 all below NIST floor.
        let mut hist = HdrHistogram::default_nanos();
        for i in 1..=58_u64 {
            hist.record(i * 1_000_000);
        }
        let s58 = QuantileSummary::from_histogram(&hist);
        assert_eq!(s58.sample_count, 58);
        assert_eq!(
            s58.p50_metric,
            QuantileMetric::Measured(s58.p50_ns.unwrap())
        );
        assert_eq!((s58.p95_ns, s58.p99_ns, s58.p999_ns), (None, None, None));
        assert_below_floor(s58.p95_metric, 58, 59);
        assert!(
            s58.p95_suppressed
                .as_deref()
                .is_some_and(|r| r.contains("58 < 59"))
        );
        assert!(s58.format_inline().contains("N=58"));
        assert!(s58.format_inline().contains("suppressed"));

        let json58 = serde_json::to_value(&s58).expect("serialize QuantileSummary");
        assert_eq!(json58["p95_metric"]["status"], "missing");
        assert_eq!(json58["p95_metric"]["data"]["reason"], "below_floor");
        assert_eq!(json58["p95_metric"]["data"]["observed"], 58);
        assert_eq!(json58["p95_metric"]["data"]["required"], 59);

        // N = 59 -> p95 unlocks to Measured, p99 still BelowFloor.
        hist.record(59_000_000);
        let s59 = QuantileSummary::from_histogram(&hist);
        let p95_59 = s59.p95_ns.expect("p95 unlocked at N=59");
        assert_eq!(s59.p95_metric, QuantileMetric::Measured(p95_59));
        assert_eq!(s59.p95_suppressed, None);
        assert_below_floor(s59.p99_metric, 59, 299);
        let json59 = serde_json::to_value(&s59).expect("serialize QuantileSummary");
        assert_eq!(json59["p95_metric"]["status"], "measured");
        assert_eq!(json59["p95_metric"]["data"], p95_59);

        // N = 298 / 299 boundary for p99.
        for i in 60..=298_u64 {
            hist.record(i * 1_000_000);
        }
        let s298 = QuantileSummary::from_histogram(&hist);
        assert_eq!(s298.p99_ns, None);
        assert_below_floor(s298.p99_metric, 298, 299);
        assert!(
            s298.p99_suppressed
                .as_deref()
                .is_some_and(|r| r.contains("298 < 299"))
        );

        hist.record(299_000_000);
        let s299 = QuantileSummary::from_histogram(&hist);
        let p99_299 = s299.p99_ns.expect("p99 unlocked at N=299");
        assert_eq!(s299.p99_metric, QuantileMetric::Measured(p99_299));
        assert_below_floor(s299.p999_metric, 299, 2_995);

        // N = 2,994 / 2,995 boundary for p99.9.
        for i in 300..=2_994_u64 {
            hist.record(i * 100_000);
        }
        let s2994 = QuantileSummary::from_histogram(&hist);
        assert_eq!(s2994.p999_ns, None);
        assert_below_floor(s2994.p999_metric, 2_994, 2_995);
        assert!(
            s2994
                .p999_suppressed
                .as_deref()
                .is_some_and(|r| r.contains("2994 < 2995"))
        );

        hist.record(2_995 * 100_000);
        let s2995 = QuantileSummary::from_histogram(&hist);
        let p999_2995 = s2995.p999_ns.expect("p99.9 unlocked at N=2995");
        assert_eq!(s2995.p999_metric, QuantileMetric::Measured(p999_2995));
        assert!(s2995.format_inline().contains("N=2995"));
    }

    #[test]
    fn poisson_schedule_is_deterministic_monotonic_and_matches_target_rate() {
        let a = generate_arrival_offsets_ns(
            ArrivalSchedule::Poisson {
                rate_per_sec: 100.0,
                seed: 4169,
            },
            500,
        )
        .expect("poisson A");
        let b = generate_arrival_offsets_ns(
            ArrivalSchedule::Poisson {
                rate_per_sec: 100.0,
                seed: 4169,
            },
            500,
        )
        .expect("poisson B");
        assert_eq!(a, b);
        assert!(a.windows(2).all(|w| w[1] >= w[0]));
        // 500 Poisson arrivals at 100 req/s should span roughly 5 s (within 3.5 s..6.5 s).
        let span_s = ns_to_ms(*a.last().expect("non-empty")) / 1_000.0;
        assert!(
            (3.5..=6.5).contains(&span_s),
            "expected ~5 s span for 500 arrivals at 100 req/s, got {span_s:.2} s"
        );
    }
}
