//! Synchronous caller-side admission control, local bounds validation,
//! in-flight cap tracking, queued call deadline accounting, and typed MCP
//! error builders (ADRs 0038, 0079, 0080; #4908).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::{ErrorCodeDefinition, Setting, wire_millis};
use goodfetch_protocol::connection::{
    CONNECTION_LOST, CONNECTION_MAX_PENDING_CALLS, CONNECTION_MAX_QUEUED_WRITE_BYTES,
    CONNECTION_OVERLOADED, CancelledBy, ConnectionOverloadedDetails, DEADLINE_EXCEEDED,
    DeadlineExceededDetails, OverloadedBound, WaitedFor, cancelled_call,
};
use goodfetch_protocol::jsonrpc::{
    ErrorObject, META, Request, RequestId, RequestMeta, TraceContext, Version,
};
use goodfetch_protocol::settings::{
    RunOrigin, SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer,
};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::write_queue::{Frame, Unwritten};
use super::{CallOutcome, ProgressUpdate, SequenceSpec};
use crate::sync::{AtomicUsize, Mutex, Ordering};

/// Configurable local admission bounds for an [`super::EngineLink`] (ADR 0038,
/// #4908).
///
/// Leaving either field `None` selects the protocol default (`10_000` pending
/// calls; `64 MiB` queued write bytes). Setting either bound to `Some(0)` is
/// rejected at connect time with `setting_invalid`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EngineLinkBounds {
    /// Override for `connection.max_pending_calls` (default `10_000`, `>= 1`).
    pub max_pending_calls: Option<u64>,
    /// Override for `connection.max_queued_write_bytes` (default `64 MiB`,
    /// `>= 1`).
    pub max_queued_write_bytes: Option<u64>,
}

/// Per-call metadata projected from the catalog operation (ADRs 0038, 0080).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallMeta {
    /// Whether the engine cancels an in-flight call on `$/cancel`.
    pub cancellable: bool,
    /// The `timeout.*` setting key governing this call's own wait timeout, or
    /// `None` for operations without a call-wait timeout and Run-lifetime
    /// openers (`OperationKind::Opener`, ADR 0080).
    pub timeout_setting: Option<&'static str>,
}

/// Validated local admission bounds enforced synchronously before dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ValidatedBounds {
    max_pending_calls: usize,
    max_queued_write_bytes: usize,
}

impl ValidatedBounds {
    /// Validates caller-supplied [`EngineLinkBounds`], substituting catalog
    /// defaults for `None` and refusing `0` with `setting_invalid`.
    pub(super) fn from_config(bounds: EngineLinkBounds) -> Result<Self, ErrorObject> {
        let max_pending_calls =
            validate_positive_bound(&CONNECTION_MAX_PENDING_CALLS, bounds.max_pending_calls)?;
        let max_queued_write_bytes = validate_positive_bound(
            &CONNECTION_MAX_QUEUED_WRITE_BYTES,
            bounds.max_queued_write_bytes,
        )?;
        Ok(Self {
            max_pending_calls,
            max_queued_write_bytes,
        })
    }

    /// Refuses admission when `pending` has reached `max_pending_calls`.
    pub(super) fn check_pending(self, pending: usize) -> Option<ErrorObject> {
        (pending >= self.max_pending_calls).then(|| {
            connection_overloaded_error(
                OverloadedBound::PendingCalls,
                self.max_pending_calls,
                format!(
                    "The Connection already holds {pending} calls waiting for their answer, reaching its bound of {}, so this call was not sent.",
                    self.max_pending_calls
                ),
                format!(
                    "Wait for earlier calls to finish, or raise `{}`.",
                    CONNECTION_MAX_PENDING_CALLS.name
                ),
            )
        })
    }

    /// Refuses admission when `waiting > 0` and adding `frame_len` exceeds
    /// `max_queued_write_bytes`. A single oversized message is always admitted
    /// while `waiting == 0`.
    pub(super) fn check_bytes(self, waiting: usize, frame_len: usize) -> Option<ErrorObject> {
        (waiting > 0 && waiting.saturating_add(frame_len) > self.max_queued_write_bytes).then(
            || {
                connection_overloaded_error(
                    OverloadedBound::QueuedWriteBytes,
                    self.max_queued_write_bytes,
                    format!(
                        "The Connection already holds {waiting} bytes waiting to be written, and this call's {frame_len} bytes would exceed its bound of {}, so it was not sent.",
                        self.max_queued_write_bytes
                    ),
                    format!(
                        "Wait for the engine to read queued traffic, or raise `{}`.",
                        CONNECTION_MAX_QUEUED_WRITE_BYTES.name
                    ),
                )
            },
        )
    }
}

fn validate_positive_bound(setting: &Setting, given: Option<u64>) -> Result<usize, ErrorObject> {
    let raw = match given {
        Some(value) => value,
        None => (setting.default)()
            .as_u64()
            .expect("invariant: connection bound default is u64"),
    };
    if raw < 1 {
        let default = (setting.default)();
        let reason = format!("{raw} is not a whole number of 1 or more");
        let fix = format!(
            "Set `{}` to a whole number of 1 or more, or leave it unset for the default ({default}).",
            setting.name
        );
        let details = serde_json::to_value(SettingInvalidDetails {
            key: setting.name.to_owned(),
            layer: Some(SettingsLayer::Run),
            reason: reason.clone(),
            limit: None,
            fix: Some(fix.clone()),
        })
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
        return Err(error_from_definition(
            &SETTING_INVALID,
            format!("`{}` is invalid: {reason}; {fix}", setting.name),
            details,
        ));
    }
    Ok(usize::try_from(raw).unwrap_or(usize::MAX))
}

/// Reads the current Tokio clock instant without calling the disallowed
/// `tokio::time::Instant::now` directly (honors paused Tokio clocks).
pub(super) fn now() -> Instant {
    tokio::time::sleep(Duration::ZERO).deadline()
}

/// Classification of a caller-supplied `"timeout"` argument before resolving
/// `hello.timeouts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExplicitTimeout {
    /// `"timeout"` was omitted from tool arguments (eligible for `hello.timeouts`).
    Missing,
    /// `"timeout"` is a positive whole millisecond count `>= 1`.
    Positive(u64),
    /// `"timeout"` is `null` (unbounded) or `0`/invalid (passed untouched to the
    /// engine for `setting_invalid`).
    PassThrough,
}

impl ExplicitTimeout {
    /// Inspects `"timeout"` inside raw tool `arguments`.
    fn parse(arguments: &Map<String, Value>) -> Self {
        match arguments.get("timeout") {
            None => Self::Missing,
            Some(value) => match value.as_u64().filter(|&ms| ms >= 1) {
                Some(ms) => Self::Positive(ms),
                None => Self::PassThrough,
            },
        }
    }
}

/// Upper bound on local queue-wait timers in milliseconds.
///
/// Stays well below `tokio_util::time::DelayQueue`'s maximum wheel horizon
/// (`(1 << 36) - 1` ms, ~2.17 years) so huge caller or `hello.timeouts` values
/// never overflow `Instant` or panic the timer wheel; larger timeouts stay
/// untimed locally and pass through untouched to the engine.
const MAX_LOCAL_DEADLINE_MS: u64 = 1 << 35;

/// Computes a bounded local queue-wait expiry instant, returning `None` when
/// `ms` exceeds [`MAX_LOCAL_DEADLINE_MS`] or overflows [`Instant`].
fn resolve_expires_at(started_at: Instant, ms: u64) -> Option<Instant> {
    if ms > MAX_LOCAL_DEADLINE_MS {
        return None;
    }
    started_at.checked_add(Duration::from_millis(ms))
}

/// Active queue-wait deadline for one queued call.
#[derive(Clone, Debug)]
pub(super) struct ActiveDeadline {
    /// Setting limit attributed in `DeadlineExceededDetails`.
    pub(super) limit: SettingLimit,
    /// Original timeout in milliseconds (`limit.value` as `u64`).
    pub(super) orig_ms: u64,
    /// `true` when explicitly supplied by the call (`params.timeout`), `false`
    /// when inherited from `hello.timeouts`.
    pub(super) own: bool,
    /// Instant at which the call entered the queue.
    pub(super) started_at: Instant,
    /// Instant at or after which the call must expire unsent.
    pub(super) expires_at: Instant,
}

impl ActiveDeadline {
    /// Resolves the queue deadline for a call given its catalog [`CallMeta`],
    /// parsed explicit timeout argument, and the engine's `hello.timeouts`.
    ///
    /// Run-lifetime openers (`meta.timeout_setting == None`) never receive a
    /// queue deadline or wire-timeout rewrite (ADR 0080). Timeouts beyond
    /// [`MAX_LOCAL_DEADLINE_MS`] or overflowing [`Instant`] are also treated as
    /// untimed locally so `DelayQueue` never panics.
    pub(super) fn resolve(
        meta: CallMeta,
        explicit: ExplicitTimeout,
        hello_timeouts: &BTreeMap<String, SettingLimit>,
        started_at: Instant,
    ) -> Option<Self> {
        let setting_key = meta.timeout_setting?;
        match explicit {
            ExplicitTimeout::Positive(ms) => {
                let expires_at = resolve_expires_at(started_at, ms)?;
                Some(Self {
                    limit: SettingLimit {
                        key: setting_key.to_owned(),
                        value: Value::from(ms),
                        layer: SettingsLayer::Run,
                        origin: Some(RunOrigin::Argument),
                    },
                    orig_ms: ms,
                    own: true,
                    started_at,
                    expires_at,
                })
            }
            ExplicitTimeout::PassThrough => None,
            ExplicitTimeout::Missing => {
                let setting = hello_timeouts.get(setting_key)?;
                let ms = setting.value.as_u64().filter(|&v| v >= 1)?;
                let expires_at = resolve_expires_at(started_at, ms)?;
                Some(Self {
                    limit: setting.clone(),
                    orig_ms: ms,
                    own: false,
                    started_at,
                    expires_at,
                })
            }
        }
    }

    /// Computes elapsed wait time in milliseconds since `started_at`.
    pub(super) fn elapsed_ms(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.started_at).as_millis()).unwrap_or(u64::MAX)
    }

    /// Checks dispatch-time expiry (late-timer guard) and, for explicit
    /// call-wait timeouts (`own == true`), subtracts elapsed queue wait down to
    /// a `1 ms` floor by rewriting `frame` in place.
    ///
    /// Returns `Ok(Some(left_ms))` when `frame` was rewritten, `Ok(None)` when
    /// `frame` stays unchanged, or `Err(deadline_exceeded)` when `at >= expires_at`.
    pub(super) fn prepare_first_dispatch(
        &self,
        frame: &mut Frame,
        at: Instant,
    ) -> Result<Option<u64>, ErrorObject> {
        if at >= self.expires_at {
            return Err(deadline_exceeded_error(
                self.limit.clone(),
                self.elapsed_ms(at),
                WaitedFor::CALLS_IN_FLIGHT,
            ));
        }
        if !self.own {
            return Ok(None);
        }
        let remaining = self.expires_at.saturating_duration_since(at);
        let left_ms = wire_millis(remaining).max(1);
        if left_ms < self.orig_ms {
            rewrite_frame_timeout(frame, left_ms);
            return Ok(Some(left_ms));
        }
        Ok(None)
    }
}

/// Rewrites `params.timeout` on an encoded JSON-RPC request [`Frame`] and
/// updates its [`Unwritten`] byte accounting atomically.
fn rewrite_frame_timeout(frame: &mut Frame, left_ms: u64) {
    let Ok(mut value) = serde_json::from_slice::<Value>(frame.as_bytes()) else {
        return;
    };
    let Some(params) = value.get_mut("params").and_then(Value::as_object_mut) else {
        return;
    };
    params.insert("timeout".to_owned(), Value::from(left_ms));
    if let Ok(mut rewritten) = serde_json::to_vec(&value) {
        rewritten.push(b'\n');
        frame.replace_line(rewritten);
    }
}

/// Engine `max_calls_in_flight` concurrency cap tracker (ADR 0038).
///
/// Tracks every active request on the wire—including `events.subscribe` when
/// active and cancelled in-flight calls awaiting their engine reply.
#[derive(Debug)]
pub(super) enum InFlightCap {
    /// Engine omitted `max_calls_in_flight`.
    Uncapped,
    /// Engine announced a positive cap `limit`.
    Capped { limit: usize, active: BTreeSet<i64> },
}

impl InFlightCap {
    /// Builds the tracker from `HelloResult.max_calls_in_flight`.
    pub(super) fn from_hello(cap: Option<NonZeroU64>) -> Self {
        match cap {
            None => Self::Uncapped,
            Some(value) => Self::Capped {
                limit: usize::try_from(value.get()).unwrap_or(usize::MAX),
                active: BTreeSet::new(),
            },
        }
    }

    /// Returns `true` when the engine announced exactly one in-flight place.
    pub(super) const fn is_single_slot(&self) -> bool {
        matches!(self, Self::Capped { limit: 1, .. })
    }

    /// Returns `true` when at least one in-flight place is currently free.
    pub(super) fn has_place(&self) -> bool {
        match self {
            Self::Uncapped => true,
            Self::Capped { limit, active } => active.len() < *limit,
        }
    }

    /// Claims one in-flight place for request `id`.
    pub(super) fn occupy(&mut self, id: i64) {
        if let Self::Capped { active, .. } = self {
            active.insert(id);
        }
    }

    /// Releases the in-flight place held by request `id`, returning `true` if a
    /// tracked place was freed.
    pub(super) fn release(&mut self, id: i64) -> bool {
        match self {
            Self::Uncapped => false,
            Self::Capped { active, .. } => active.remove(&id),
        }
    }
}

/// RAII guard decrementing `pending_calls` when a call completes, expires, or
/// is cancelled. Always drop before waking the caller so an immediate follow-up
/// call sees the freed slot.
pub(super) struct Permit {
    admission: Arc<Admission>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(mut state) = self.admission.state.lock_if_live() {
            state.pending_calls = state.pending_calls.saturating_sub(1);
        }
    }
}

/// One admitted call handed from [`Admission`] to the engine actor.
pub(super) struct SubmittedCall {
    pub(super) id: i64,
    pub(super) frame: Frame,
    pub(super) meta: CallMeta,
    pub(super) explicit_timeout: ExplicitTimeout,
    pub(super) run_id: Option<String>,
    pub(super) progress: Option<mpsc::Sender<ProgressUpdate>>,
    pub(super) sequence: Option<SequenceSpec>,
    pub(super) reply: oneshot::Sender<Result<CallOutcome, ErrorObject>>,
    pub(super) permit: Permit,
}

/// Events delivered from callers to the engine actor via [`Admission`].
pub(super) enum ActorEvent {
    Submit(Box<SubmittedCall>),
    Cancel {
        id: i64,
    },
    /// Requests cancellation of a supervised call without discarding its reply
    /// channel so the engine's actual terminal outcome (normal response vs.
    /// confirmed `call_cancelled`) resolves any cancel-vs-delivery race.
    RequestCancel {
        id: i64,
    },
    Close,
}

struct AdmissionState {
    next_id: i64,
    pending_calls: usize,
    closed: bool,
    /// Externally bounded by `ValidatedBounds.max_pending_calls` (at most
    /// `max_pending_calls` submits plus cancellations for live calls and one
    /// close signal; STYLE.md).
    inbox: VecDeque<ActorEvent>,
}

/// Synchronous caller-side admission gate shared between [`super::EngineLink`]
/// handles and the single engine actor task.
pub(super) struct Admission {
    bounds: ValidatedBounds,
    unwritten: Unwritten,
    wake: mpsc::Sender<()>,
    shared_across_callers: AtomicUsize,
    state: Mutex<AdmissionState>,
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Admission")
            .field("bounds", &self.bounds)
            .field("unwritten_bytes", &self.unwritten.bytes())
            .finish_non_exhaustive()
    }
}

impl Admission {
    /// Creates a new admission gate whose request IDs start at `first_id`.
    pub(super) fn new(
        bounds: ValidatedBounds,
        unwritten: Unwritten,
        wake: mpsc::Sender<()>,
        first_id: i64,
    ) -> Arc<Self> {
        Arc::new(Self {
            bounds,
            unwritten,
            wake,
            shared_across_callers: AtomicUsize::new(0),
            state: Mutex::new(AdmissionState {
                next_id: first_id,
                pending_calls: 0,
                closed: false,
                inbox: VecDeque::new(),
            }),
        })
    }

    /// Marks this connection as shared across multiple independent callers
    /// (for example a stateless HTTP `EngineLink`), preventing untargeted
    /// notifications from being broadcast across callers.
    pub(super) fn mark_shared_across_callers(&self) {
        self.shared_across_callers.store(1, Ordering::Release);
    }

    /// Returns `true` if this connection is shared across independent callers.
    pub(super) fn is_shared_across_callers(&self) -> bool {
        self.shared_across_callers.load(Ordering::Acquire) != 0
    }

    /// Allocates a unique JSON-RPC request ID from the shared sequence (used by
    /// the actor for `events.subscribe` so IDs never collide with user calls).
    pub(super) fn alloc_id(&self) -> i64 {
        let mut state = self.state.lock();
        let id = state.next_id;
        state.next_id += 1;
        id
    }

    /// Synchronously validates local admission bounds, encodes and charges the
    /// request [`Frame`], and enqueues the call for the actor.
    ///
    /// Never awaits; returns `connection_overloaded` immediately when past
    /// either bound or `connection_lost` once closed.
    pub(super) fn submit(
        self: &Arc<Self>,
        method: &str,
        arguments: Map<String, Value>,
        trace: TraceContext,
        meta: CallMeta,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        sequence: Option<SequenceSpec>,
    ) -> Result<(i64, oneshot::Receiver<Result<CallOutcome, ErrorObject>>), ErrorObject> {
        let explicit_timeout = ExplicitTimeout::parse(&arguments);
        let run_id = arguments
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let params = attach_trace_meta(arguments, trace);
        let mut state = self.state.lock();
        if state.closed {
            return Err(connection_closed_error("The engine connection is closed."));
        }
        if let Some(refused) = self.bounds.check_pending(state.pending_calls) {
            return Err(refused);
        }
        let id = state.next_id;
        let request = Request {
            jsonrpc: Version,
            id: RequestId::Number(id),
            method: method.to_owned(),
            params: Some(params),
        };
        let mut encoded = serde_json::to_vec(&request)
            .map_err(|err| connection_closed_error(&format!("failed to encode request: {err}")))?;
        encoded.push(b'\n');

        let waiting = self.unwritten.bytes();
        if let Some(refused) = self.bounds.check_bytes(waiting, encoded.len()) {
            return Err(refused);
        }

        state.next_id += 1;
        state.pending_calls += 1;
        let frame = self.unwritten.charge(encoded);
        let (reply_tx, reply_rx) = oneshot::channel();
        let permit = Permit {
            admission: Arc::clone(self),
        };
        state
            .inbox
            .push_back(ActorEvent::Submit(Box::new(SubmittedCall {
                id,
                frame,
                meta,
                explicit_timeout,
                run_id,
                progress,
                sequence,
                reply: reply_tx,
                permit,
            })));
        drop(state);

        let _ = self.wake.try_send(());
        Ok((id, reply_rx))
    }

    /// Requests cancellation of call `id`. If `id` has not yet been pulled by
    /// the actor, removes it synchronously from the inbox without waking the
    /// actor or sending `$/cancel`.
    pub(super) fn cancel(&self, id: i64) {
        let mut removed_unsent: Option<Box<SubmittedCall>> = None;
        let mut should_wake = false;
        {
            let mut state = self.state.lock();
            if let Some(pos) = state
                .inbox
                .iter()
                .position(|event| matches!(event, ActorEvent::Submit(call) if call.id == id))
            {
                if let Some(ActorEvent::Submit(call)) = state.inbox.remove(pos) {
                    removed_unsent = Some(call);
                }
            } else if !state.closed {
                state.inbox.push_back(ActorEvent::Cancel { id });
                should_wake = true;
            }
        }
        // Drop any removed call (and its Permit/Frame) strictly outside the mutex.
        drop(removed_unsent);
        if should_wake {
            let _ = self.wake.try_send(());
        }
    }

    /// Requests cancellation of a supervised call `id` while preserving its
    /// reply channel so either the engine's normal response or confirmed
    /// `call_cancelled` wins atomically. If `id` has not yet been pulled by
    /// the actor, withdraws it unsent and answers its reply channel with
    /// `call_cancelled` directly.
    pub(super) fn request_cancel(&self, id: i64) {
        let mut removed_unsent: Option<Box<SubmittedCall>> = None;
        let mut should_wake = false;
        {
            let mut state = self.state.lock();
            if let Some(pos) = state
                .inbox
                .iter()
                .position(|event| matches!(event, ActorEvent::Submit(call) if call.id == id))
            {
                if let Some(ActorEvent::Submit(call)) = state.inbox.remove(pos) {
                    removed_unsent = Some(call);
                }
            } else if !state.closed {
                state.inbox.push_back(ActorEvent::RequestCancel { id });
                should_wake = true;
            }
        }
        if let Some(call) = removed_unsent {
            let reply = call.reply;
            drop(call.frame);
            drop(call.permit);
            drop(call.progress);
            let _ = reply.send(Err(cancelled_call_error(
                CancelledBy::Client,
                "The continued call was cancelled before dispatch.",
            )));
        }
        if should_wake {
            let _ = self.wake.try_send(());
        }
    }

    /// Signals the actor to close and refuses further submissions.
    pub(super) fn close(&self) {
        let should_wake = {
            let mut state = self.state.lock();
            if state.closed {
                false
            } else {
                state.closed = true;
                state.inbox.push_back(ActorEvent::Close);
                true
            }
        };
        if should_wake {
            let _ = self.wake.try_send(());
        }
    }

    /// Moves all pending events out of the shared inbox into `out`.
    pub(super) fn drain_inbox(&self, out: &mut VecDeque<ActorEvent>) {
        let mut state = self.state.lock();
        out.append(&mut state.inbox);
    }

    /// Marks the admission gate closed and returns any unconsumed submissions
    /// so the actor can fail them with `connection_lost`.
    pub(super) fn mark_closed_and_drain(&self) -> Vec<SubmittedCall> {
        let mut drained = Vec::new();
        let mut state = self.state.lock();
        state.closed = true;
        while let Some(event) = state.inbox.pop_front() {
            if let ActorEvent::Submit(call) = event {
                drained.push(*call);
            }
        }
        drained
    }
}

/// Attaches `_meta` carrying `traceparent` and `tracestate` (never `baggage`)
/// when either is present (ADR 0132).
fn attach_trace_meta(mut arguments: Map<String, Value>, trace: TraceContext) -> Value {
    if trace.traceparent.is_some() || trace.tracestate.is_some() {
        let meta = RequestMeta {
            traceparent: trace.traceparent,
            tracestate: trace.tracestate,
            raw: false,
            form: None,
        };
        if let Ok(value) = serde_json::to_value(meta) {
            arguments.insert(META.to_owned(), value);
        }
    }
    Value::Object(arguments)
}

/// Builds a JSON-RPC [`ErrorObject`] from a canonical [`ErrorCodeDefinition`].
pub(super) fn error_from_definition(
    definition: &ErrorCodeDefinition,
    message: String,
    details: Map<String, Value>,
) -> ErrorObject {
    ErrorObject::from_definition(definition, message, details)
}

/// Builds a canonical `call_cancelled` [`ErrorObject`].
pub(super) fn cancelled_call_error(by: CancelledBy, message: &str) -> ErrorObject {
    cancelled_call(by, message)
}

/// Builds a canonical `connection_lost` [`ErrorObject`].
pub(super) fn connection_closed_error(message: &str) -> ErrorObject {
    let details = json!({
        "fix": "Reconnect to the engine or restart the Daemon, then retry the tool call."
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    error_from_definition(&CONNECTION_LOST, message.to_owned(), details)
}

/// Builds a canonical `connection_overloaded` [`ErrorObject`] with `bound`,
/// `value`, and `fix`.
pub(super) fn connection_overloaded_error(
    bound: OverloadedBound,
    value: usize,
    message: String,
    fix: String,
) -> ErrorObject {
    let mut details = serde_json::to_value(ConnectionOverloadedDetails {
        bound,
        value: u64::try_from(value).unwrap_or(u64::MAX),
    })
    .ok()
    .and_then(|val| val.as_object().cloned())
    .unwrap_or_default();
    details.insert("fix".to_owned(), Value::String(fix));
    error_from_definition(&CONNECTION_OVERLOADED, message, details)
}

/// Builds a canonical `deadline_exceeded` [`ErrorObject`] for an unsent queued
/// call carrying `limit`, `elapsed`, `waited_for`, and `fix`.
pub(super) fn deadline_exceeded_error(
    limit: SettingLimit,
    elapsed: u64,
    waited_for: WaitedFor,
) -> ErrorObject {
    let limit_key = limit.key.clone();
    let limit_value = limit.value.clone();
    let message = format!(
        "The call waited {elapsed} ms (limit `{limit_key}` = {limit_value} ms) for a place among the engine's calls in flight, so it was not sent."
    );
    let mut details = serde_json::to_value(DeadlineExceededDetails {
        limit,
        elapsed,
        waited_for,
        ended_by: None,
        observed: None,
    })
    .ok()
    .and_then(|val| val.as_object().cloned())
    .unwrap_or_default();
    details.insert(
        "fix".to_owned(),
        Value::String(
            "Make fewer calls at once on this Connection, or give the call a longer `timeout`."
                .to_owned(),
        ),
    );
    error_from_definition(&DEADLINE_EXCEEDED, message, details)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_dispatch_subtraction_updates_unwritten_bytes_and_preserves_wire_timeout_for_resend() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let unwritten = Unwritten::new();
            let raw = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "page.goto",
                "params": { "page": "p1", "url": "https://example.com", "timeout": 1000 }
            }))
            .unwrap();
            let mut line = raw;
            line.push(b'\n');
            let orig_len = line.len();
            let mut frame = unwritten.charge(line);
            assert_eq!(unwritten.bytes(), orig_len);

            let started_at = now();
            let deadline = ActiveDeadline::resolve(
                CallMeta {
                    cancellable: true,
                    timeout_setting: Some("timeout.navigation"),
                },
                ExplicitTimeout::Positive(1000),
                &BTreeMap::new(),
                started_at,
            )
            .expect("explicit deadline resolved");

            // Advance 400 ms in queue -> first dispatch rewrites `1000` -> `600`.
            tokio::time::advance(Duration::from_millis(400)).await;
            let rewritten = deadline
                .prepare_first_dispatch(&mut frame, now())
                .expect("still eligible at 400 ms");
            assert_eq!(rewritten, Some(600));

            // Byte accounting reflects exact delta (`"1000"` -> `"600"` is -1 byte).
            assert_eq!(frame.as_bytes().len(), orig_len - 1);
            assert_eq!(unwritten.bytes(), orig_len - 1);

            // Any permitted resend snapshot taken from the first-dispatched frame
            // preserves `"timeout": 600` (never re-inflates to `1000`).
            let first_wire_snapshot = frame.as_bytes().to_vec();
            let parsed: Value = serde_json::from_slice(&first_wire_snapshot).unwrap();
            assert_eq!(parsed["params"]["timeout"], 600);

            drop(frame);
            assert_eq!(unwritten.bytes(), 0);
        });
    }

    #[test]
    fn first_dispatch_enforces_one_ms_floor_and_late_timer_expiry() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let unwritten = Unwritten::new();
            let make_frame = || {
                let mut bytes = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "page.goto",
                    "params": { "page": "p1", "timeout": 500 }
                }))
                .unwrap();
                bytes.push(b'\n');
                unwritten.charge(bytes)
            };

            let started_at = now();
            let deadline = ActiveDeadline::resolve(
                CallMeta {
                    cancellable: true,
                    timeout_setting: Some("timeout.navigation"),
                },
                ExplicitTimeout::Positive(500),
                &BTreeMap::new(),
                started_at,
            )
            .unwrap();

            // 499.6 ms elapsed -> 0.4 ms remaining -> 1 ms floor while still eligible.
            tokio::time::advance(Duration::from_micros(499_600)).await;
            let mut frame_floor = make_frame();
            assert_eq!(
                deadline
                    .prepare_first_dispatch(&mut frame_floor, now())
                    .unwrap(),
                Some(1)
            );
            let parsed: Value = serde_json::from_slice(frame_floor.as_bytes()).unwrap();
            assert_eq!(parsed["params"]["timeout"], 1);
            drop(frame_floor);

            // Advance past 500 ms -> late-timer dispatch check refuses unsent with deadline_exceeded.
            tokio::time::advance(Duration::from_millis(1)).await;
            let mut frame_expired = make_frame();
            let err = deadline
                .prepare_first_dispatch(&mut frame_expired, now())
                .unwrap_err();
            assert_eq!(err.data.code, "deadline_exceeded");
            assert_eq!(err.data.details["waited_for"], "calls_in_flight");
            drop(frame_expired);
            assert_eq!(unwritten.bytes(), 0);
        });
    }

    #[test]
    fn bounds_validation_rejects_zero_with_setting_invalid() {
        let err_pending = ValidatedBounds::from_config(EngineLinkBounds {
            max_pending_calls: Some(0),
            max_queued_write_bytes: None,
        })
        .unwrap_err();
        assert_eq!(err_pending.data.code, "setting_invalid");
        assert_eq!(
            err_pending.data.details["key"],
            "connection.max_pending_calls"
        );

        let err_bytes = ValidatedBounds::from_config(EngineLinkBounds {
            max_pending_calls: None,
            max_queued_write_bytes: Some(0),
        })
        .unwrap_err();
        assert_eq!(err_bytes.data.code, "setting_invalid");
        assert_eq!(
            err_bytes.data.details["key"],
            "connection.max_queued_write_bytes"
        );
    }
}
