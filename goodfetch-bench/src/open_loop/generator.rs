//! Isolated open-loop arrival generator, core-affinity pinning, JSON-RPC 2.0
//! reply error inspection, and Generator Health Tuple enforcement (#4692).
//!
//! Runs the arrival pacing loop on a dedicated OS thread (hybrid sleep +
//! short spin-wait) pinned to the Harness core set, feeding a dedicated
//! Generator Tokio runtime completely separate from the system under test's
//! async runtime so SUT saturation cannot induce hidden Coordinated Omission.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;

use crate::open_loop::ArrivalSample;
use crate::open_loop::histogram::HdrHistogram;
use crate::schema::MicroError;
use crate::types::CoreAssignment;

/// Maximum permitted dropped-arrival fraction (`0.1%` = `1 / 1,000`).
pub const MAX_DROPPED_ARRIVAL_FRACTION: f64 = 0.001;

/// Maximum permitted generator schedule-lag `p99` as a fraction of SUT `p99` (`5%` = `1 / 20`).
pub const MAX_SCHEDULE_LAG_P99_RATIO: f64 = 0.05;

/// Default non-blocking arrival queue capacity between the dedicated OS pacer
/// thread and the isolated Generator Tokio runtime.
pub const DEFAULT_ARRIVAL_QUEUE_CAPACITY: usize = 4_096;

/// Maximum number of per-request error diagnostic strings retained per trial.
const MAX_ERROR_SAMPLES_RETAINED: usize = 16;

/// Coarse sleep lead margin before switching to a tight `spin_loop` wait on
/// the dedicated pacer OS thread so arrival dispatch achieves sub-microsecond
/// schedule accuracy independent of Tokio's 1 ms timer wheel.
const SPIN_HANDOFF_MARGIN: Duration = Duration::from_millis(2);

/// Lock-free atomic counter for tracking open-loop queue depth outside loom scope.
#[expect(
    clippy::disallowed_types,
    reason = "tracks benchmark open-loop queue depth outside engine loom scope (ADR 0060)"
)]
#[derive(Default)]
pub(crate) struct InFlightCounter(std::sync::atomic::AtomicU64);

impl InFlightCounter {
    pub(crate) fn enter(&self) -> u64 {
        self.0.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(crate) fn leave(&self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Disjoint CPU core partition separating the open-loop arrival generator
/// (`harness_cores`) from the system under test (`sut_cores`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenLoopCorePlan {
    /// CPU core indices pinned to the open-loop arrival generator OS thread and runtime.
    pub harness_cores: Vec<u32>,
    /// CPU core indices pinned to the system-under-test Tokio runtime.
    pub sut_cores: Vec<u32>,
}

impl OpenLoopCorePlan {
    /// Derives a disjoint `(harness_cores, sut_cores)` plan from an optional
    /// host-session [`CoreAssignment`] and host logical CPU count.
    #[must_use]
    pub fn resolve(core_assignment: Option<&CoreAssignment>, logical_cpus: usize) -> Self {
        if let Some(assign) = core_assignment {
            if !assign.harness_cores.is_empty() && !assign.tool_cores.is_empty() {
                return Self {
                    harness_cores: assign.harness_cores.clone(),
                    sut_cores: assign.tool_cores.clone(),
                };
            }
            if !assign.proving_ground_cores.is_empty() && !assign.tool_cores.is_empty() {
                return Self {
                    harness_cores: assign.proving_ground_cores.clone(),
                    sut_cores: assign.tool_cores.clone(),
                };
            }
            if assign.tool_cores.len() >= 2 {
                return Self {
                    harness_cores: vec![assign.tool_cores[0]],
                    sut_cores: assign.tool_cores[1..].to_vec(),
                };
            }
        }
        if logical_cpus >= 2 {
            let sut_end = logical_cpus.min(8);
            let sut_cores = (1..sut_end)
                .filter_map(|idx| u32::try_from(idx).ok())
                .collect();
            return Self {
                harness_cores: vec![0],
                sut_cores,
            };
        }
        Self::default()
    }

    /// Returns `true` when `harness_cores` and `sut_cores` share zero core indices.
    #[must_use]
    pub fn is_disjoint(&self) -> bool {
        self.harness_cores
            .iter()
            .all(|core| !self.sut_cores.contains(core))
    }
}

/// Pins the **calling OS thread** (never other threads in the process) to
/// `cores`. Returns `true` when the OS confirmed the affinity update.
#[cfg(target_os = "linux")]
#[expect(
    unsafe_code,
    reason = "pins calling open-loop generator or SUT worker thread via libc::sched_setaffinity(0, ...)"
)]
#[must_use]
pub fn pin_current_thread_to_cores(cores: &[u32]) -> bool {
    if cores.is_empty() {
        return false;
    }
    // SAFETY: `cpu_set_t` is a plain-old-data C bitset initialized via `CPU_ZERO`
    // and populated strictly with indices `< CPU_SETSIZE`. Passing `pid = 0` to
    // `sched_setaffinity` targets only the calling OS thread and reads `&set`
    // for the duration of the syscall without retaining the pointer.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        let mut added = false;
        for &core in cores {
            if let Ok(idx) = usize::try_from(core)
                && idx < libc::CPU_SETSIZE as usize
            {
                libc::CPU_SET(idx, &mut set);
                added = true;
            }
        }
        if !added {
            return false;
        }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &raw const set) == 0
    }
}

/// Pins the **calling OS thread** to `cores` on Windows.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "pins calling open-loop generator or SUT worker thread via Win32 SetThreadAffinityMask"
)]
#[must_use]
pub fn pin_current_thread_to_cores(cores: &[u32]) -> bool {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};
    let mut mask = 0usize;
    for &core in cores {
        if (core as usize) < usize::BITS as usize {
            mask |= 1usize << core;
        }
    }
    if mask == 0 {
        return false;
    }
    // SAFETY: `GetCurrentThread()` returns a valid pseudo-handle for the calling
    // thread and `mask` is non-zero.
    unsafe { SetThreadAffinityMask(GetCurrentThread(), mask) != 0 }
}

/// Best-effort no-op on platforms without hard per-thread CPU affinity (e.g. macOS).
#[cfg(not(any(target_os = "linux", windows)))]
#[must_use]
pub fn pin_current_thread_to_cores(_cores: &[u32]) -> bool {
    false
}

/// Builds a named multi-thread Tokio runtime via `goodfetch-runtime` (ADR 0081)
/// whose worker threads are pinned to `pinned_cores` at thread start.
///
/// # Errors
///
/// Returns [`MicroError::WorkerFailed`] if the OS refuses to spawn runtime threads.
pub fn build_pinned_runtime(
    label: &str,
    thread_prefix: &'static str,
    workers: usize,
    blocking: usize,
    pinned_cores: &[u32],
) -> Result<tokio::runtime::Runtime, MicroError> {
    let pin_cores = pinned_cores.to_vec();
    let mut builder = goodfetch_runtime::multi_thread();
    builder
        .enable_all()
        .worker_threads(workers.max(1))
        .max_blocking_threads(blocking.max(1))
        .thread_name(thread_prefix)
        .on_thread_start(move || {
            if !pin_cores.is_empty() {
                let _ = pin_current_thread_to_cores(&pin_cores);
            }
        });
    builder.build().map_err(|err| MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: format!("failed to build isolated Tokio runtime `{thread_prefix}`: {err}"),
    })
}

/// Typed classification of an invalid JSON-RPC 2.0 reply line (#4692).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonRpcReplyError {
    /// Reply was not valid JSON or not a JSON object.
    MalformedJson {
        /// Diagnostic parse error message.
        detail: String,
    },
    /// Reply carried a non-null JSON-RPC `"error"` payload.
    RpcError {
        /// Optional JSON-RPC integer error code (`error.code`).
        code: Option<i64>,
        /// Error message (`error.message` or serialized error payload).
        message: String,
        /// Full serialized JSON `"error"` field.
        raw_error: String,
    },
    /// Reply object contained neither `"result"` nor `"error"`.
    MissingResult,
}

impl std::fmt::Display for JsonRpcReplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MalformedJson { detail } => write!(f, "malformed JSON-RPC reply: {detail}"),
            Self::RpcError {
                code: Some(code),
                message,
                ..
            } => write!(f, "JSON-RPC error ({code}): {message}"),
            Self::RpcError {
                code: None,
                message,
                ..
            } => write!(f, "JSON-RPC error: {message}"),
            Self::MissingResult => write!(f, "JSON-RPC reply missing both `result` and `error`"),
        }
    }
}

/// Inspects a raw JSON-RPC 2.0 reply line, rejecting malformed JSON, non-null
/// `"error"` payloads, and replies omitting `"result"`.
///
/// # Errors
///
/// Returns [`JsonRpcReplyError`] whenever the reply is malformed or carries an
/// error payload so errored responses are never folded into success histograms.
pub fn inspect_json_rpc_reply(raw: &str) -> Result<Value, JsonRpcReplyError> {
    let parsed: Value =
        serde_json::from_str(raw).map_err(|err| JsonRpcReplyError::MalformedJson {
            detail: err.to_string(),
        })?;
    let Some(obj) = parsed.as_object() else {
        return Err(JsonRpcReplyError::MalformedJson {
            detail: "expected JSON-RPC response object".to_owned(),
        });
    };
    if let Some(err_val) = obj.get("error")
        && !err_val.is_null()
    {
        let code = err_val.get("code").and_then(Value::as_i64);
        let raw_error = err_val.to_string();
        let message = err_val
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| raw_error.clone(), str::to_owned);
        return Err(JsonRpcReplyError::RpcError {
            code,
            message,
            raw_error,
        });
    }
    if obj.contains_key("result") {
        Ok(parsed)
    } else {
        Err(JsonRpcReplyError::MissingResult)
    }
}

/// Generator Health Tuple recorded and enforced on every open-loop trial (#4692).
///
/// A trial is healthy if and only if:
/// - `dropped_fraction <= 0.001` (`<= 0.1%` dropped arrivals), and
/// - `schedule_lag_p99_ns <= 0.05 * sut_p99_ns` (`<= 5%` of SUT `p99`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GeneratorHealthTuple {
    /// Total arrivals scheduled in the trial.
    pub scheduled_arrivals: u64,
    /// Arrivals dropped by the generator before dispatch/execution.
    pub dropped_arrivals: u64,
    /// Fraction of scheduled arrivals dropped (`dropped_arrivals / scheduled_arrivals`).
    pub dropped_fraction: f64,
    /// Enforced maximum dropped-arrival fraction (`0.001` = 0.1%).
    pub max_dropped_fraction: f64,
    /// Generator schedule-lag `p99` in nanoseconds (`dispatched_at - scheduled_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_lag_p99_ns: Option<u64>,
    /// System-under-test response-time `p99` in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sut_p99_ns: Option<u64>,
    /// Observed ratio `schedule_lag_p99_ns / sut_p99_ns` when `sut_p99_ns > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_lag_p99_ratio: Option<f64>,
    /// Enforced maximum schedule-lag ratio (`0.05` = 5% of SUT `p99`).
    pub max_schedule_lag_p99_ratio: f64,
    /// Whether both Generator Health Tuple bounds passed.
    pub healthy: bool,
    /// Specific breach reasons when `healthy` is `false`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalidation_reasons: Vec<String>,
}

impl GeneratorHealthTuple {
    /// Evaluates the Generator Health Tuple against the exact `<= 0.1%` drop
    /// and `<= 5%` schedule-lag `p99` bounds.
    #[expect(
        clippy::cast_precision_loss,
        reason = "diagnostic fractions and ratios are summary floating-point figures; exact integer math gates boundary checks"
    )]
    #[must_use]
    pub fn evaluate(
        scheduled_arrivals: u64,
        dropped_arrivals: u64,
        schedule_lag_p99_ns: Option<u64>,
        sut_p99_ns: Option<u64>,
    ) -> Self {
        let mut invalidation_reasons = Vec::new();
        let dropped_fraction = if scheduled_arrivals == 0 {
            invalidation_reasons.push("generator scheduled zero arrivals".to_owned());
            0.0
        } else {
            let frac = (dropped_arrivals as f64) / (scheduled_arrivals as f64);
            // Exact rational boundary: dropped / scheduled <= 1 / 1000  <=>  dropped * 1000 <= scheduled.
            if u128::from(dropped_arrivals) * 1_000 > u128::from(scheduled_arrivals) {
                let mut msg = String::new();
                let _ = write!(
                    msg,
                    "dropped arrival fraction {frac:.6} ({dropped_arrivals}/{scheduled_arrivals}) exceeds limit {MAX_DROPPED_ARRIVAL_FRACTION:.6}"
                );
                invalidation_reasons.push(msg);
            }
            frac
        };

        let schedule_lag_p99_ratio = match (schedule_lag_p99_ns, sut_p99_ns) {
            (Some(lag_p99), Some(sut_p99)) => {
                if sut_p99 == 0 {
                    if lag_p99 > 0 {
                        invalidation_reasons.push(format!(
                            "schedule_lag p99 ({lag_p99}ns) exceeds 5.0% of SUT p99 (0ns)"
                        ));
                        None
                    } else {
                        Some(0.0)
                    }
                } else {
                    let ratio = (lag_p99 as f64) / (sut_p99 as f64);
                    // Exact rational boundary: lag_p99 / sut_p99 <= 1 / 20  <=>  lag_p99 * 20 <= sut_p99.
                    if u128::from(lag_p99) * 20 > u128::from(sut_p99) {
                        let limit_ns = sut_p99 / 20;
                        let mut msg = String::new();
                        let _ = write!(
                            msg,
                            "schedule_lag p99 ({lag_p99}ns, {:.2}% of SUT p99 {sut_p99}ns) exceeds 5.0% limit ({limit_ns}ns)",
                            ratio * 100.0
                        );
                        invalidation_reasons.push(msg);
                    }
                    Some(ratio)
                }
            }
            (None, _) => {
                invalidation_reasons
                    .push("generator recorded zero schedule-lag samples".to_owned());
                None
            }
            (Some(_), None) => {
                invalidation_reasons.push(
                    "zero completed SUT samples available to evaluate schedule_lag p99 against SUT p99"
                        .to_owned(),
                );
                None
            }
        };

        Self {
            scheduled_arrivals,
            dropped_arrivals,
            dropped_fraction,
            max_dropped_fraction: MAX_DROPPED_ARRIVAL_FRACTION,
            schedule_lag_p99_ns,
            sut_p99_ns,
            schedule_lag_p99_ratio,
            max_schedule_lag_p99_ratio: MAX_SCHEDULE_LAG_P99_RATIO,
            healthy: invalidation_reasons.is_empty(),
            invalidation_reasons,
        }
    }
}

/// Configuration for the isolated OS-thread open-loop arrival generator.
#[derive(Clone, Debug)]
pub struct IsolatedGeneratorConfig {
    /// CPU cores to pin the pacer OS thread and Generator Tokio runtime onto.
    pub harness_cores: Vec<u32>,
    /// Non-blocking bounded arrival queue capacity from pacer thread to workers.
    pub queue_capacity: usize,
}

impl Default for IsolatedGeneratorConfig {
    fn default() -> Self {
        Self {
            harness_cores: Vec::new(),
            queue_capacity: DEFAULT_ARRIVAL_QUEUE_CAPACITY,
        }
    }
}

impl IsolatedGeneratorConfig {
    /// Builds a standard production configuration pinned to `harness_cores` with
    /// queue capacity sized generously above `scheduled_count`.
    #[must_use]
    pub fn for_run(harness_cores: Vec<u32>, scheduled_count: usize) -> Self {
        Self {
            harness_cores,
            queue_capacity: scheduled_count.max(DEFAULT_ARRIVAL_QUEUE_CAPACITY),
        }
    }
}

/// One arrival token emitted by the dedicated OS pacer thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PacedArrival {
    pub(crate) request_index: u64,
    pub(crate) scheduled_at_ns: u64,
    pub(crate) queue_depth: u64,
}

/// Summary returned by the dedicated OS pacer thread once every offset is processed.
#[derive(Clone, Debug)]
pub(crate) struct PacerSummary {
    pub(crate) scheduled_arrivals: u64,
    pub(crate) dropped_arrivals: u64,
    pub(crate) schedule_lag_histogram: HdrHistogram,
    pub(crate) pacer_thread_id: String,
    pub(crate) pinning_applied: bool,
}

/// Outcome of executing one dispatched arrival against a service seam.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArrivalOutcome {
    /// Request succeeded and belongs in the latency histograms.
    Succeeded {
        /// Optional Politeness delay jitter (`actual_send - earliest_allowed`).
        jitter_ns: Option<u64>,
    },
    /// Request failed (e.g., JSON-RPC `"error"` payload) and MUST NOT enter
    /// success latency histograms.
    Failed {
        /// Human-readable error diagnostic.
        detail: String,
    },
}

/// Complete outcome of driving one isolated open-loop trial.
#[derive(Clone, Debug)]
pub struct OpenLoopDriveOutcome {
    /// Completed successful samples ONLY (never includes errored replies).
    pub samples: Vec<ArrivalSample>,
    /// Total arrivals scheduled.
    pub scheduled_arrivals: u64,
    /// Arrivals that returned an application/JSON-RPC error (excluded from histograms).
    pub errored_requests: u64,
    /// Bounded sample of error diagnostics for operator triage.
    pub error_samples: Vec<String>,
    /// Arrivals dropped by the generator before execution.
    pub dropped_arrivals: u64,
    /// Frames coalesced by SUT latest-frame backpressure (Live view only).
    pub coalesced_frames: u64,
    /// Schedule-lag histogram (`dispatched_at - scheduled_at`) recorded by the pacer.
    pub schedule_lag_histogram: HdrHistogram,
    /// Enforced Generator Health Tuple for this trial.
    pub generator_health: GeneratorHealthTuple,
    /// OS thread identifier of the dedicated pacer thread.
    pub pacer_thread_id: String,
    /// Whether OS thread affinity pinning succeeded on the pacer thread.
    pub pinning_applied: bool,
}

#[expect(
    clippy::disallowed_methods,
    reason = "open-loop latency generator reads real monotonic time via Instant::now (ADR 0059)"
)]
pub(crate) fn now_instant() -> Instant {
    Instant::now()
}

pub(crate) fn duration_to_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[expect(
    clippy::disallowed_methods,
    reason = "dedicated OS pacer thread uses hybrid std::thread::sleep + spin_loop outside any Tokio runtime (#4692)"
)]
fn wait_until_precise(target: Instant) {
    loop {
        let now = now_instant();
        if now >= target {
            break;
        }
        let remaining = target.saturating_duration_since(now);
        if remaining > SPIN_HANDOFF_MARGIN {
            std::thread::sleep(remaining.saturating_sub(Duration::from_millis(1)));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Spawns the dedicated OS pacer thread pinned to `config.harness_cores`.
///
/// Sends arrivals non-blockingly over `tx` (`try_send`): if the bounded queue
/// is full or closed, the arrival is counted in `dropped_arrivals` instead of
/// blocking subsequent arrivals (zero Coordinated Omission).
///
/// # Errors
///
/// Returns [`MicroError::WorkerFailed`] if the OS refuses to spawn the thread.
#[expect(
    clippy::disallowed_methods,
    reason = "open-loop arrival pacer intentionally runs on a dedicated OS thread disjoint from the SUT Tokio runtime (#4692)"
)]
pub(crate) fn spawn_isolated_pacer(
    offsets_ns: Vec<u64>,
    origin: Instant,
    tx: mpsc::Sender<PacedArrival>,
    in_flight: Arc<InFlightCounter>,
    config: IsolatedGeneratorConfig,
    on_dispatched_done: Option<tokio::sync::oneshot::Sender<u64>>,
    brick: &str,
) -> Result<std::thread::JoinHandle<PacerSummary>, MicroError> {
    std::thread::Builder::new()
        .name("open-loop-pacer".to_owned())
        .spawn(move || {
            let pinning_applied = pin_current_thread_to_cores(&config.harness_cores);
            let pacer_thread_id = format!("{:?}", std::thread::current().id());
            let mut schedule_lag_histogram = HdrHistogram::default_nanos();
            let scheduled_arrivals = u64::try_from(offsets_ns.len()).unwrap_or(u64::MAX);
            let mut dispatched_arrivals = 0u64;
            let mut dropped_arrivals = 0u64;

            for (idx, scheduled_ns) in offsets_ns.into_iter().enumerate() {
                let target_instant = origin + Duration::from_nanos(scheduled_ns);
                wait_until_precise(target_instant);
                let dispatched_ns = duration_to_ns(origin.elapsed());
                let schedule_lag_ns = dispatched_ns.saturating_sub(scheduled_ns);
                let depth = in_flight.enter();
                let arrival = PacedArrival {
                    request_index: u64::try_from(idx).unwrap_or(0),
                    scheduled_at_ns: scheduled_ns,
                    queue_depth: depth,
                };
                match tx.try_send(arrival) {
                    Ok(()) => {
                        dispatched_arrivals += 1;
                        schedule_lag_histogram.record(schedule_lag_ns);
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        in_flight.leave();
                        dropped_arrivals += 1;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        in_flight.leave();
                        dropped_arrivals += 1;
                        break;
                    }
                }
            }
            drop(tx);
            if let Some(done_tx) = on_dispatched_done {
                let _ = done_tx.send(dispatched_arrivals);
            }
            PacerSummary {
                scheduled_arrivals,
                dropped_arrivals,
                schedule_lag_histogram,
                pacer_thread_id,
                pinning_applied,
            }
        })
        .map_err(|err| MicroError::WorkerFailed {
            brick: brick.to_owned(),
            detail: format!("failed to spawn isolated open-loop pacer thread: {err}"),
        })
}

async fn drain_open_loop_requests(
    requests_set: &mut JoinSet<Result<Result<ArrivalSample, String>, MicroError>>,
    expected_count: usize,
    brick: &'static str,
) -> Result<(Vec<ArrivalSample>, u64, Vec<String>), MicroError> {
    let mut samples = Vec::with_capacity(expected_count);
    let mut errored_requests = 0u64;
    let mut error_samples = Vec::new();
    while let Some(joined) = requests_set.join_next().await {
        let outcome = joined.map_err(|err| MicroError::WorkerFailed {
            brick: brick.to_owned(),
            detail: format!("open-loop request task panicked or cancelled: {err}"),
        })??;
        match outcome {
            Ok(sample) => samples.push(sample),
            Err(detail) => {
                errored_requests += 1;
                if error_samples.len() < MAX_ERROR_SAMPLES_RETAINED {
                    error_samples.push(detail);
                }
            }
        }
    }
    samples.sort_by_key(|s| s.request_index);
    Ok((samples, errored_requests, error_samples))
}

/// Drives an asynchronous request closure from an isolated OS pacer thread
/// pinned to `config.harness_cores`, separating successful latencies from
/// errored replies and enforcing the [`GeneratorHealthTuple`].
///
/// # Cancel safety
///
/// Not cancel-safe for in-flight work. Dropping the returned future closes the
/// arrival channel receiver and aborts spawned worker tasks in the internal
/// [`JoinSet`]; the OS pacer thread observes `TrySendError::Closed` and exits
/// on its next tick, though the thread handle is detached rather than joined
/// and any partial arrival samples are discarded.
///
/// # Errors
///
/// Returns [`MicroError`] if the pacer thread fails to spawn/join or a worker
/// task panics/cancels or returns a fatal harness error.
pub async fn drive_isolated_open_loop<F, Fut>(
    offsets_ns: &[u64],
    concurrency: usize,
    brick: &'static str,
    config: &IsolatedGeneratorConfig,
    mut op: F,
) -> Result<OpenLoopDriveOutcome, MicroError>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<ArrivalOutcome, MicroError>> + Send + 'static,
{
    let queue_capacity = config.queue_capacity.max(1);
    let (tx, mut rx) = mpsc::channel::<PacedArrival>(queue_capacity);
    let concurrency_gate = Arc::new(Semaphore::new(concurrency.clamp(1, 32)));
    let origin = now_instant();
    let in_flight = Arc::new(InFlightCounter::default());

    let pacer_handle = spawn_isolated_pacer(
        offsets_ns.to_vec(),
        origin,
        tx,
        Arc::clone(&in_flight),
        config.clone(),
        None,
        brick,
    )?;

    let mut requests_set: JoinSet<Result<Result<ArrivalSample, String>, MicroError>> =
        JoinSet::new();

    let loop_result: Result<(Vec<ArrivalSample>, u64, Vec<String>), MicroError> = async {
        while let Some(arrival) = rx.recv().await {
            let permit = Arc::clone(&concurrency_gate)
                .acquire_owned()
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: brick.to_owned(),
                    detail: format!("{brick} concurrency semaphore closed: {err}"),
                })?;
            let in_flight_ref = Arc::clone(&in_flight);
            let fut = op(arrival.request_index);

            requests_set.spawn(async move {
                let _permit = permit;
                let started_ns = duration_to_ns(origin.elapsed());
                let res = fut.await;
                let finished_ns = duration_to_ns(origin.elapsed());
                in_flight_ref.leave();
                match res? {
                    ArrivalOutcome::Succeeded { jitter_ns } => {
                        Ok(Ok(ArrivalSample::from_timestamps(
                            arrival.request_index,
                            arrival.scheduled_at_ns,
                            started_ns,
                            finished_ns,
                            arrival.queue_depth,
                            jitter_ns,
                        )))
                    }
                    ArrivalOutcome::Failed { detail } => Ok(Err(detail)),
                }
            });
        }
        drop(rx);
        drain_open_loop_requests(&mut requests_set, offsets_ns.len(), brick).await
    }
    .await;

    let (samples, errored_requests, error_samples) = match loop_result {
        Ok(ok) => ok,
        Err(err) => {
            requests_set.abort_all();
            while requests_set.join_next().await.is_some() {}
            let _ = pacer_handle.join();
            return Err(err);
        }
    };

    let pacer = pacer_handle.join().map_err(|_| MicroError::WorkerFailed {
        brick: brick.to_owned(),
        detail: "isolated open-loop pacer thread panicked".to_owned(),
    })?;

    let mut resp_hist = HdrHistogram::default_nanos();
    for sample in &samples {
        resp_hist.record(sample.response_time_ns);
    }

    let generator_health = GeneratorHealthTuple::evaluate(
        pacer.scheduled_arrivals,
        pacer.dropped_arrivals,
        pacer.schedule_lag_histogram.value_at_percentile(99.0),
        resp_hist.value_at_percentile(99.0),
    );

    Ok(OpenLoopDriveOutcome {
        samples,
        scheduled_arrivals: pacer.scheduled_arrivals,
        errored_requests,
        error_samples,
        dropped_arrivals: pacer.dropped_arrivals,
        coalesced_frames: 0,
        schedule_lag_histogram: pacer.schedule_lag_histogram,
        generator_health,
        pacer_thread_id: pacer.pacer_thread_id,
        pinning_applied: pacer.pinning_applied,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::CoreIsolationMode;

    #[test]
    fn core_plan_splits_harness_and_sut_disjointly() {
        let assign_three_way = CoreAssignment {
            proving_ground_cores: vec![0, 1],
            tool_cores: vec![2, 3, 4, 5],
            harness_cores: vec![6, 7],
            mode: CoreIsolationMode::LinuxCgroupCpuset,
        };
        let three_way = OpenLoopCorePlan::resolve(Some(&assign_three_way), 8);
        assert_eq!(three_way.harness_cores, vec![6, 7]);
        assert_eq!(three_way.sut_cores, vec![2, 3, 4, 5]);
        assert!(three_way.is_disjoint());

        let assign = CoreAssignment {
            proving_ground_cores: vec![0, 1],
            tool_cores: vec![2, 3, 4, 5],
            harness_cores: Vec::new(),
            mode: CoreIsolationMode::LinuxCgroupCpuset,
        };
        let plan = OpenLoopCorePlan::resolve(Some(&assign), 8);
        assert_eq!(plan.harness_cores, vec![0, 1]);
        assert_eq!(plan.sut_cores, vec![2, 3, 4, 5]);
        assert!(plan.is_disjoint());

        let fallback = OpenLoopCorePlan::resolve(None, 4);
        assert_eq!(fallback.harness_cores, vec![0]);
        assert_eq!(fallback.sut_cores, vec![1, 2, 3]);
        assert!(fallback.is_disjoint());
    }

    #[test]
    fn json_rpc_reply_inspector_rejects_errors_and_malformed_payloads() {
        let ok = inspect_json_rpc_reply(r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#)
            .expect("valid result");
        assert_eq!(ok["result"]["ok"], true);

        let rpc_err = inspect_json_rpc_reply(
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"Method not found"}}"#,
        )
        .expect_err("error payload must be rejected");
        assert!(matches!(
            rpc_err,
            JsonRpcReplyError::RpcError {
                code: Some(-32601),
                ..
            }
        ));

        let missing = inspect_json_rpc_reply(r#"{"jsonrpc":"2.0","id":3}"#)
            .expect_err("missing result must be rejected");
        assert_eq!(missing, JsonRpcReplyError::MissingResult);

        let malformed =
            inspect_json_rpc_reply("not-json").expect_err("malformed json must be rejected");
        assert!(matches!(malformed, JsonRpcReplyError::MalformedJson { .. }));
    }

    #[test]
    fn generator_health_tuple_enforces_exact_drop_and_lag_boundaries() {
        // Exact healthy boundary: 1/1000 drops (0.1%) and 50_000 / 1_000_000 lag (5.0%).
        let healthy = GeneratorHealthTuple::evaluate(1_000, 1, Some(50_000), Some(1_000_000));
        assert!(healthy.healthy, "exact boundary should pass: {healthy:?}");
        assert_eq!(healthy.invalidation_reasons, Vec::<String>::new());

        // Drop breach: 2/1000 drops (0.2% > 0.1%).
        let drop_breach = GeneratorHealthTuple::evaluate(1_000, 2, Some(10_000), Some(1_000_000));
        assert!(!drop_breach.healthy);
        assert!(
            drop_breach
                .invalidation_reasons
                .iter()
                .any(|r| r.contains("dropped arrival fraction"))
        );

        // Subtle drop breach: 1/999 drops (> 0.1%).
        let edge_drop_breach =
            GeneratorHealthTuple::evaluate(999, 1, Some(10_000), Some(1_000_000));
        assert!(!edge_drop_breach.healthy);

        // Schedule lag breach: 50_001 / 1_000_000 (> 5.0% of SUT p99).
        let lag_breach = GeneratorHealthTuple::evaluate(1_000, 0, Some(50_001), Some(1_000_000));
        assert!(!lag_breach.healthy);
        assert!(
            lag_breach
                .invalidation_reasons
                .iter()
                .any(|r| r.contains("schedule_lag p99"))
        );

        // Both breached simultaneously records both reasons.
        let both = GeneratorHealthTuple::evaluate(100, 5, Some(200_000), Some(1_000_000));
        assert!(!both.healthy);
        assert_eq!(both.invalidation_reasons.len(), 2);
    }

    #[test]
    fn isolated_driver_uses_disjoint_pacer_thread_and_invalidates_on_queue_drops() {
        let rt = build_pinned_runtime("test-gen", "open-loop-test-gen", 2, 1, &[])
            .expect("build runtime");
        let caller_tid = format!("{:?}", std::thread::current().id());

        // Tiny queue_capacity = 1 against a slow 25 ms single-concurrency SUT at 1,000 req/s
        // causes non-blocking generator drops (> 0.1%) -> invalid, while pacer stays on its
        // own dedicated OS thread.
        let burst_offsets: Vec<u64> = (0..25_u64).map(|i| i * 1_000_000).collect();
        let drop_cfg = IsolatedGeneratorConfig {
            harness_cores: Vec::new(),
            queue_capacity: 1,
        };
        let drop_outcome = rt
            .block_on(drive_isolated_open_loop(
                &burst_offsets,
                1,
                "test/queue-drops",
                &drop_cfg,
                |_idx| async {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    Ok(ArrivalOutcome::Succeeded { jitter_ns: None })
                },
            ))
            .expect("drive with bounded queue drops");
        assert_ne!(
            drop_outcome.pacer_thread_id, caller_tid,
            "pacer must execute on a dedicated OS thread disjoint from caller"
        );
        assert!(
            drop_outcome.dropped_arrivals > 0,
            "expected generator drops under saturated bounded queue"
        );
        assert!(!drop_outcome.generator_health.healthy);
        assert!(
            drop_outcome
                .generator_health
                .invalidation_reasons
                .iter()
                .any(|r| r.contains("dropped arrival fraction")),
            "expected drop invalidation, got {:?}",
            drop_outcome.generator_health
        );
    }

    #[test]
    fn isolated_driver_excludes_errored_outcomes_from_samples() {
        let rt = build_pinned_runtime("test-err", "open-loop-test-err", 2, 1, &[])
            .expect("build runtime");
        let offsets: Vec<u64> = (0..10_u64).map(|i| i * 1_000_000).collect();
        let cfg = IsolatedGeneratorConfig::for_run(Vec::new(), offsets.len());
        let outcome = rt
            .block_on(drive_isolated_open_loop(
                &offsets,
                2,
                "test/errors",
                &cfg,
                |idx| async move {
                    if idx % 2 == 0 {
                        Ok(ArrivalOutcome::Failed {
                            detail: format!("rpc error on {idx}"),
                        })
                    } else {
                        Ok(ArrivalOutcome::Succeeded { jitter_ns: None })
                    }
                },
            ))
            .expect("drive errors");
        assert_eq!(outcome.scheduled_arrivals, 10);
        assert_eq!(outcome.errored_requests, 5);
        assert_eq!(outcome.samples.len(), 5);
        assert!(outcome.samples.iter().all(|s| s.request_index % 2 == 1));
    }
}
