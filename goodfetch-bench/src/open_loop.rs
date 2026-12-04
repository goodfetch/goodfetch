//! Coordinated-omission-free open-loop arrival generator and merged
//! `HdrHistogram` service benchmarks (`just bench open-loop`, spec #4143,
//! ticket #4169).
//!
//! Emits arrivals on independent constant-rate or Poisson schedules, records
//! `(scheduled_at, started_at, finished_at, queue_depth)`, computes full
//! response time strictly from `scheduled_at` (never masking stalls behind
//! closed-loop request-after-reply timers), aggregates across trials strictly
//! by merging [`HdrHistogram`] instances, and enforces statistical modesty on
//! small-sample quantiles (`p95` suppressed below `N = 20`, `p99` suppressed
//! below `N = 100`, `p99.9` suppressed below `N = 1,000`).

pub mod histogram;
mod targets;

pub use targets::drive_open_loop;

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

/// Serializable record of one executed open-loop trial.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenLoopTrialRecord {
    /// Zero-based trial index.
    pub trial_index: u32,
    /// Number of completed arrivals in this trial.
    pub requests: u64,
    /// Maximum queue depth observed in this trial.
    pub max_queue_depth: u64,
    /// Statistically modest response-time summary for this single trial.
    pub response_summary: QuantileSummary,
    /// Lossless `HdrHistogram` snapshot for response times (`finished_at - scheduled_at`).
    pub response_histogram: HdrHistogramSnapshot,
    /// Lossless `HdrHistogram` snapshot for pure service times (`finished_at - started_at`).
    pub service_histogram: HdrHistogramSnapshot,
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
    /// Number of trials merged into the aggregate `HdrHistogram`.
    pub trials_merged: usize,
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
            requests_per_trial: 120,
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

    let selected: Vec<OpenLoopTarget> = match request.target {
        Some(single) => vec![single],
        None => OpenLoopTarget::all().to_vec(),
    };

    let mut target_reports = Vec::with_capacity(selected.len());
    for target in selected {
        target_reports.push(run_open_loop_target(target, request)?);
    }

    let report = OpenLoopReport {
        schema_version: OPEN_LOOP_REPORT_SCHEMA_VERSION.to_owned(),
        publishable: session.host_identity.is_publishable(),
        host_identity: Some(session.host_identity),
        execution_class: Some(request.execution_class),
        host_warnings: session.host_warnings,
        targets: target_reports,
    };
    write_pretty_json(request.json_out.as_deref(), &report, "OpenLoopReport")?;
    Ok(report)
}

fn run_open_loop_target(
    target: OpenLoopTarget,
    request: &OpenLoopRequest,
) -> Result<TargetOpenLoopReport, MicroError> {
    let mut response_hists = Vec::with_capacity(request.trials as usize);
    let mut service_hists = Vec::with_capacity(request.trials as usize);
    let mut jitter_hists: Vec<HdrHistogram> = Vec::new();
    let mut trial_records = Vec::with_capacity(request.trials as usize);
    let mut overall_max_queue = 0u64;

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
        let samples = targets::run_target_trial(
            target,
            trial_schedule,
            request.requests_per_trial,
            request.concurrency,
        )?;

        let mut resp_hist = HdrHistogram::default_nanos();
        let mut svc_hist = HdrHistogram::default_nanos();
        let mut maybe_jitter =
            matches!(target, OpenLoopTarget::PolitenessJitter).then(HdrHistogram::default_nanos);
        let mut max_queue = 0u64;

        for sample in &samples {
            resp_hist.record(sample.response_time_ns);
            svc_hist.record(sample.service_time_ns);
            max_queue = max_queue.max(sample.queue_depth);
            if let (Some(jhist), Some(jitter)) = (maybe_jitter.as_mut(), sample.jitter_ns) {
                jhist.record(jitter);
            }
        }
        overall_max_queue = overall_max_queue.max(max_queue);

        trial_records.push(OpenLoopTrialRecord {
            trial_index: trial_idx,
            requests: u64::try_from(samples.len()).unwrap_or(0),
            max_queue_depth: max_queue,
            response_summary: QuantileSummary::from_histogram(&resp_hist),
            response_histogram: resp_hist.to_snapshot(),
            service_histogram: svc_hist.to_snapshot(),
            jitter_histogram: maybe_jitter.as_ref().map(HdrHistogram::to_snapshot),
        });

        response_hists.push(resp_hist);
        service_hists.push(svc_hist);
        if let Some(jhist) = maybe_jitter {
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
        trials_merged: trial_records.len(),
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
    use crate::open_loop::histogram::ns_to_ms;

    #[test]
    fn analytical_stall_benchmark_exposes_tail_without_coordinated_omission() {
        // Analytical stall benchmark from spec #4143 / #4169:
        // 100 req/s (10 ms inter-arrival), 1 ms normal service, one 1,000 ms stall.
        let one_ms = 1_000_000u64;
        let one_sec = 1_000_000_000u64;
        let trial = simulate_open_loop(
            ArrivalSchedule::ConstantRate {
                rate_per_sec: 100.0,
            },
            1_200,
            |req_idx, _scheduled| if req_idx == 100 { one_sec } else { one_ms },
        )
        .expect("simulate analytical stall");

        assert_eq!(trial.samples.len(), 1_200);
        // During a 1,000 ms stall at 100 req/s, ~100 arrivals accumulate in the queue.
        assert!(
            trial.max_queue_depth >= 95,
            "expected queue depth >= 95 during 1 s stall at 100 req/s, got {}",
            trial.max_queue_depth
        );

        let summary = QuantileSummary::from_histogram(&trial.response_histogram);
        assert_eq!(summary.sample_count, 1_200);
        let p999_ns = summary.p999_ns.expect("p99.9 present for N=1200");
        assert!(
            p999_ns >= 900_000_000,
            "expected p99.9 >= 900 ms under 1 s stall, got {:.3} ms",
            ns_to_ms(p999_ns)
        );
        // Pure service time only saw ONE 1,000 ms sample out of 1,200 (p99 is still ~1 ms),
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

    #[test]
    fn quantile_modesty_enforces_sample_size_thresholds_and_prints_sample_counts() {
        // N = 19 -> p95, p99, p99.9 all suppressed.
        let mut h19 = HdrHistogram::default_nanos();
        for i in 1..=19u64 {
            h19.record(i * 1_000_000);
        }
        let s19 = QuantileSummary::from_histogram(&h19);
        assert_eq!(s19.sample_count, 19);
        assert!(s19.p50_ns.is_some());
        assert_eq!(s19.p95_ns, None);
        assert_eq!(s19.p99_ns, None);
        assert_eq!(s19.p999_ns, None);
        assert!(
            s19.p95_suppressed
                .as_deref()
                .is_some_and(|r| r.contains("19 < 20"))
        );
        let inline19 = s19.format_inline();
        assert!(inline19.contains("N=19"));
        assert!(inline19.contains("suppressed"));

        // N = 20 -> p95 unlocked, p99 still suppressed.
        h19.record(20_000_000);
        let s20 = QuantileSummary::from_histogram(&h19);
        assert!(s20.p95_ns.is_some());
        assert_eq!(s20.p99_ns, None);
        assert!(
            s20.p99_suppressed
                .as_deref()
                .is_some_and(|r| r.contains("20 < 100"))
        );

        // N = 100 -> p99 unlocked, p99.9 still suppressed.
        for i in 21..=100u64 {
            h19.record(i * 1_000_000);
        }
        let s100 = QuantileSummary::from_histogram(&h19);
        assert!(s100.p95_ns.is_some());
        assert!(s100.p99_ns.is_some());
        assert_eq!(s100.p999_ns, None);

        // N = 1,000 -> p99.9 unlocked.
        for i in 101..=1_000u64 {
            h19.record(i * 1_000_000);
        }
        let s1000 = QuantileSummary::from_histogram(&h19);
        assert!(s1000.p999_ns.is_some());
        assert!(s1000.format_inline().contains("N=1000"));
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
