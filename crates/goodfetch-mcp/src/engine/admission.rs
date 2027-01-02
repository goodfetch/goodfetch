//! Synchronous caller-side admission control, off-lock request encoding,
//! dual-counter write-byte accounting (`queued` + `writer`), and typed MCP
//! error builders delegating shared transport primitives to
//! `goodfetch-rpc-client` (ADRs 0038, 0079, 0080; #4908, #5157).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::connection::{CONNECTION_LOST, CancelledBy, cancelled_call};
use goodfetch_protocol::jsonrpc::{
    ErrorData, ErrorObject, META, ProtocolFailure, RequestId, RequestMeta, TraceContext, Version,
};
use goodfetch_rpc_client::call_bounds::CallBounds;
use goodfetch_rpc_client::deadline::{Deadline, SubmittedDeadline, redirect_engine_deadline};
use goodfetch_rpc_client::wire::{encode_line, patch_map_timeout};
use goodfetch_rpc_client::write_queue::{Frame, Unwritten};
use serde_json::{Map, Value};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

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

impl CallMeta {
    fn deadline(self, arguments: &Map<String, Value>) -> Option<Deadline> {
        self.timeout_setting
            .and_then(|key| Deadline::from_wire_params(key, arguments.get("timeout")))
    }

    /// The temporary link must carry the first-dispatched wire timeout
    /// without subtracting redirect or task-wakeup time again (ADR 0038).
    pub(super) fn prepare_redirect(
        &mut self,
        arguments: &mut Map<String, Value>,
        first_dispatched_ms: Option<u64>,
    ) -> Option<Duration> {
        let (_, handshake_timeout) =
            redirect_engine_deadline(self.deadline(arguments), first_dispatched_ms);
        if let Some(ms) = first_dispatched_ms {
            patch_map_timeout(arguments, ms);
        }
        self.timeout_setting = None;
        handshake_timeout
    }
}

/// Validates caller-supplied [`EngineLinkBounds`] via
/// [`CallBounds::from_overrides`], mapping invalid bounds into a canonical
/// `setting_invalid` [`ErrorObject`].
pub(super) fn validate_bounds(bounds: EngineLinkBounds) -> Result<CallBounds, ErrorObject> {
    CallBounds::from_overrides(bounds.max_pending_calls, bounds.max_queued_write_bytes)
        .map_err(|err| err.to_error_object())
}

/// RAII guard decrementing `pending_calls` when a call completes, expires,
/// fails admission after off-lock encoding, or is cancelled. Always drop before
/// waking the caller so an immediate follow-up call sees the freed slot.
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

/// Terminal failure delivered for an admitted call, recording whether any
/// sequence notification (`$/record` or `$/chunk`) had already been observed
/// so callers only follow `run_moved` before the first sequence item (ADR 0055),
/// and any reduced first-dispatched explicit wire timeout (ADR 0038).
#[derive(Debug)]
pub(super) struct CallFailure {
    pub(super) error: ErrorObject,
    pub(super) sequence_items_received: bool,
    pub(super) first_dispatched_timeout_ms: Option<u64>,
}

impl CallFailure {
    pub(super) const fn new(error: ErrorObject) -> Self {
        Self {
            error,
            sequence_items_received: false,
            first_dispatched_timeout_ms: None,
        }
    }
}

/// Resources owned by an admitted call until its first dispatch.
pub(super) struct PendingCall {
    pub(super) frame: Frame,
    pub(super) cancellable: bool,
    pub(super) run_id: Option<String>,
    pub(super) progress: Option<mpsc::Sender<ProgressUpdate>>,
    pub(super) sequence: Option<SequenceSpec>,
    pub(super) reply: oneshot::Sender<Result<CallOutcome, CallFailure>>,
    pub(super) permit: Permit,
}

impl PendingCall {
    pub(super) fn cancel(self, reply: CancelReply) {
        if reply == CancelReply::AwaitTerminal {
            self.fail(cancelled_call(
                CancelledBy::Client,
                "The continued call was cancelled before dispatch.",
            ));
        }
    }

    pub(super) fn fail(self, error: ErrorObject) {
        // Release frame bytes, admission and progress before waking the caller.
        drop(self.frame);
        drop(self.permit);
        drop(self.progress);
        let _ = self.reply.send(Err(CallFailure::new(error)));
    }
}

/// Commit-time FIFO ordering key assigned under the admission mutex alongside
/// `inbox.push_back` (matching `goodfetch-collie-client`'s `Ticket` order,
/// ADR 0038).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct QueueTicket {
    pub(super) order: u64,
    pub(super) id: i64,
}

/// One admitted call handed from [`Admission`] to the engine actor.
pub(super) struct SubmittedCall {
    pub(super) ticket: QueueTicket,
    pub(super) deadline: Option<SubmittedDeadline>,
    pub(super) call: PendingCall,
}

/// A supervised caller can request cancellation and later abandon its wait.
/// Each cancellation carries its own reply policy.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CancelReply {
    Discard,
    /// Preserve the reply channel so the engine's actual terminal outcome
    /// (normal response vs. confirmed `call_cancelled`) resolves the race.
    AwaitTerminal,
}

/// Events delivered from callers to the engine actor via [`Admission`].
pub(super) enum ActorEvent {
    Submit(Box<SubmittedCall>),
    Cancel { id: i64, reply: CancelReply },
    Close,
}

/// One-shot callback fired outside the admission mutex when a link closes.
pub(super) type OnClosedCallback = Box<dyn FnOnce() + Send>;

/// Why [`Admission::reserve_slot`] rejected a call before off-lock encoding.
#[derive(Debug)]
pub(super) enum ReserveError {
    /// Rejected strictly pre-send because the link was already closed.
    Closed(ErrorObject),
    /// Rejected because `connection.max_pending_calls` is saturated.
    Overloaded(ErrorObject),
}

/// Why [`Admission::submit`] or [`Admission::commit_submission`] rejected a
/// call synchronously before it entered the actor inbox.
#[derive(Debug)]
pub(super) enum SubmitError {
    /// Rejected strictly pre-send (`unsent`, before entering `state.inbox`)
    /// because the link was already closed; returns any progress sender so a
    /// reconnectable handle can retry at most once without cloning.
    ClosedPreSend {
        error: ErrorObject,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
    },
    /// Terminal rejection (`connection_overloaded` or wire encode failure).
    Rejected(ErrorObject),
}

impl SubmitError {
    pub(super) fn into_error(self) -> ErrorObject {
        match self {
            Self::ClosedPreSend { error, .. } | Self::Rejected(error) => error,
        }
    }
}

struct AdmissionState {
    next_id: i64,
    last_order: u64,
    pending_calls: usize,
    closed: bool,
    on_closed: Option<OnClosedCallback>,
    /// Externally bounded by `CallBounds.max_pending_calls()` (at most
    /// `max_pending_calls` submits plus cancellations for live calls and one
    /// close signal; STYLE.md).
    inbox: VecDeque<ActorEvent>,
}

impl AdmissionState {
    fn alloc_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

/// Synchronous caller-side admission gate shared between [`super::EngineLink`]
/// handles and the single engine actor task.
///
/// Tracks unwritten bytes across two [`Unwritten`] counters (`queued` for
/// frames awaiting actor dispatch and `writer` for frames handed to
/// `run_writer` plus control frames) so control traffic counts toward future
/// admission checks while always passing a saturated queue.
pub(super) struct Admission {
    bounds: CallBounds,
    queued: Unwritten,
    writer: Unwritten,
    wake: mpsc::Sender<()>,
    runtime: Handle,
    shared_across_callers: AtomicUsize,
    state: Mutex<AdmissionState>,
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Admission")
            .field("bounds", &self.bounds)
            .field("queued_bytes", &self.queued.bytes())
            .field("writer_bytes", &self.writer.bytes())
            .finish_non_exhaustive()
    }
}

impl Admission {
    pub(super) fn new(
        bounds: CallBounds,
        queued: Unwritten,
        writer: Unwritten,
        wake: mpsc::Sender<()>,
        runtime: Handle,
    ) -> Arc<Self> {
        Arc::new(Self {
            bounds,
            queued,
            writer,
            wake,
            runtime,
            shared_across_callers: AtomicUsize::new(0),
            state: Mutex::new(AdmissionState {
                next_id: super::FIRST_SUBSCRIPTION_ID + 1,
                last_order: 0,
                pending_calls: 0,
                closed: false,
                on_closed: None,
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
        self.state.lock().alloc_id()
    }

    /// Atomically transfers a dispatched frame's byte charge from `queued` to
    /// `writer` under the admission lock so concurrent admission checks observe
    /// one continuous total across `queued + writer`.
    pub(super) fn dispatch_frame(&self, frame: &mut Frame) {
        let _state = self.state.lock();
        frame.dispatch(&self.writer);
    }

    /// Registers a one-shot callback invoked outside the admission mutex when
    /// this link closes, or immediately if it is already closed.
    pub(super) fn set_on_closed(&self, callback: OnClosedCallback) {
        let fire_now = {
            let Some(mut state) = self.state.lock_if_live() else {
                callback();
                return;
            };
            if state.closed {
                Some(callback)
            } else {
                state.on_closed = Some(callback);
                None
            }
        };
        if let Some(cb) = fire_now {
            cb();
        }
    }

    /// Reserves a pending-call slot and unique request ID under lock, then
    /// releases the lock before off-lock JSON-RPC encoding.
    pub(super) fn reserve_slot(self: &Arc<Self>) -> Result<(i64, Permit), ReserveError> {
        let mut state = self.state.lock();
        if state.closed {
            drop(state);
            return Err(ReserveError::Closed(connection_closed_error(
                "The engine connection is closed.",
            )));
        }
        if let Some(refused) = self.bounds.refuses_pending(state.pending_calls) {
            drop(state);
            return Err(ReserveError::Overloaded(refused().to_error_object()));
        }
        let id = state.alloc_id();
        state.pending_calls += 1;
        drop(state);
        let permit = Permit {
            admission: Arc::clone(self),
        };
        Ok((id, permit))
    }

    /// Re-acquires the admission lock after off-lock encoding, checks `closed`
    /// and `queued + writer` byte bounds, charges `queued`, and enqueues the
    /// submission for the actor.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal commit step pairs off-lock encoded frame with reserved Permit and call metadata"
    )]
    pub(super) fn commit_submission(
        &self,
        id: i64,
        permit: Permit,
        encoded: Vec<u8>,
        meta: CallMeta,
        deadline: Option<Deadline>,
        run_id: Option<String>,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        sequence: Option<SequenceSpec>,
    ) -> Result<(i64, oneshot::Receiver<Result<CallOutcome, CallFailure>>), SubmitError> {
        let submitted_deadline = deadline.map(|d| SubmittedDeadline::stamp(d, &self.runtime));
        let mut state = self.state.lock();
        if state.closed {
            drop(state);
            drop(permit);
            return Err(SubmitError::ClosedPreSend {
                error: connection_closed_error("The engine connection is closed."),
                progress,
            });
        }
        let waiting = self.queued.bytes().saturating_add(self.writer.bytes());
        if let Some(refused) = self.bounds.refuses_bytes(waiting, encoded.len()) {
            drop(state);
            drop(permit);
            return Err(SubmitError::Rejected(refused().to_error_object()));
        }
        let frame = self.queued.charge(encoded);
        let (reply_tx, reply_rx) = oneshot::channel();
        state.last_order += 1;
        let ticket = QueueTicket {
            order: state.last_order,
            id,
        };
        state
            .inbox
            .push_back(ActorEvent::Submit(Box::new(SubmittedCall {
                ticket,
                deadline: submitted_deadline,
                call: PendingCall {
                    frame,
                    cancellable: meta.cancellable,
                    run_id,
                    progress,
                    sequence,
                    reply: reply_tx,
                    permit,
                },
            })));
        drop(state);

        let _ = self.wake.try_send(());
        Ok((id, reply_rx))
    }

    /// Synchronously validates local admission bounds, encodes the request
    /// off-lock via [`BorrowedRequest`] without cloning `arguments`, charges
    /// `queued` unwritten bytes, and enqueues the call for the actor.
    ///
    /// Never awaits; returns [`SubmitError::ClosedPreSend`] if the link was
    /// closed before entering the inbox, or [`SubmitError::Rejected`] past
    /// local bounds.
    pub(super) fn submit(
        self: &Arc<Self>,
        method: &str,
        arguments: &Map<String, Value>,
        trace: &TraceContext,
        meta: CallMeta,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        sequence: Option<SequenceSpec>,
    ) -> Result<(i64, oneshot::Receiver<Result<CallOutcome, CallFailure>>), SubmitError> {
        let (id, permit) = match self.reserve_slot() {
            Ok(pair) => pair,
            Err(ReserveError::Closed(error)) => {
                return Err(SubmitError::ClosedPreSend { error, progress });
            }
            Err(ReserveError::Overloaded(error)) => return Err(SubmitError::Rejected(error)),
        };

        let deadline = meta.deadline(arguments);
        let run_id = arguments
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let params = ParamsWithMeta {
            arguments,
            meta: build_request_meta(trace),
        };

        // Encode outside the admission mutex so serialization never stalls
        // concurrent callers, cancellation, or actor inbox draining.
        let request = BorrowedParamsRequest {
            jsonrpc: Version,
            id: RequestId::Number(id),
            method,
            params,
        };
        let encoded = encode_line(&request).map_err(|err| {
            SubmitError::Rejected(connection_closed_error(&format!(
                "failed to encode request: {err}"
            )))
        })?;

        self.commit_submission(
            id, permit, encoded, meta, deadline, run_id, progress, sequence,
        )
    }

    /// Withdraw a submission still in the inbox without waking the actor or
    /// sending `$/cancel`. Once the actor has picked it up, queue the request.
    pub(super) fn cancel(&self, id: i64, reply: CancelReply) {
        let Some(mut state) = self.state.lock_on_drop() else {
            return;
        };
        if let Some(pos) = state
            .inbox
            .iter()
            .position(|event| matches!(event, ActorEvent::Submit(call) if call.ticket.id == id))
        {
            let removed = state.inbox.remove(pos);
            // Dropping a Permit reacquires this mutex.
            drop(state);
            if let Some(ActorEvent::Submit(submit)) = removed {
                submit.call.cancel(reply);
            }
        } else if !state.closed {
            state.inbox.push_back(ActorEvent::Cancel { id, reply });
            drop(state);
            let _ = self.wake.try_send(());
        }
    }

    /// Signals the actor to close, refuses further submissions, and fires any
    /// registered one-shot close callback outside the mutex.
    pub(super) fn close(&self) {
        let (should_wake, on_closed) = {
            let Some(mut state) = self.state.lock_on_drop() else {
                return;
            };
            let on_closed = state.on_closed.take();
            if state.closed {
                (false, on_closed)
            } else {
                state.closed = true;
                state.inbox.push_back(ActorEvent::Close);
                (true, on_closed)
            }
        };
        if let Some(cb) = on_closed {
            cb();
        }
        if should_wake {
            let _ = self.wake.try_send(());
        }
    }

    /// Moves all pending events out of the shared inbox into `out`.
    pub(super) fn drain_inbox(&self, out: &mut VecDeque<ActorEvent>) {
        let mut state = self.state.lock();
        out.append(&mut state.inbox);
    }

    /// Returns whether this admission gate has already been closed.
    pub(super) fn is_closed(&self) -> bool {
        self.state.lock_if_live().is_none_or(|state| state.closed)
    }

    /// Marks the admission gate closed, fires any registered one-shot close
    /// callback outside the mutex, and returns any unconsumed submissions so
    /// the actor can fail them with `connection_lost`.
    pub(super) fn mark_closed_and_drain(&self) -> Vec<PendingCall> {
        let mut drained = Vec::new();
        let on_closed = {
            let mut state = self.state.lock();
            state.closed = true;
            while let Some(event) = state.inbox.pop_front() {
                if let ActorEvent::Submit(submit) = event {
                    drained.push(submit.call);
                }
            }
            state.on_closed.take()
        };
        if let Some(cb) = on_closed {
            cb();
        }
        drained
    }
}

/// Builds a [`RequestMeta`] carrying `traceparent` and `tracestate` (never
/// `baggage`) when either is present (ADR 0132).
fn build_request_meta(trace: &TraceContext) -> Option<RequestMeta> {
    if trace.traceparent.is_some() || trace.tracestate.is_some() {
        Some(RequestMeta {
            traceparent: trace.traceparent.clone(),
            tracestate: trace.tracestate.clone(),
            raw: false,
            form: None,
            acting_for_model: false,
        })
    } else {
        None
    }
}

/// Zero-copy serializer combining borrowed tool `arguments` with an optional
/// `_meta` trace header so pre-send rejections avoid cloning `arguments`.
struct ParamsWithMeta<'a> {
    arguments: &'a Map<String, Value>,
    meta: Option<RequestMeta>,
}

#[derive(serde::Serialize)]
struct BorrowedParamsRequest<'a> {
    jsonrpc: Version,
    id: RequestId,
    method: &'a str,
    params: ParamsWithMeta<'a>,
}

impl serde::Serialize for ParamsWithMeta<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let overwrites_meta = self.meta.is_some() && self.arguments.contains_key(META);
        let len =
            self.arguments.len() + usize::from(self.meta.is_some()) - usize::from(overwrites_meta);
        let mut map = serializer.serialize_map(Some(len))?;
        for (key, value) in self.arguments {
            if self.meta.is_some() && key == META {
                continue;
            }
            map.serialize_entry(key, value)?;
        }
        if let Some(meta) = &self.meta {
            map.serialize_entry(META, meta)?;
        }
        map.end()
    }
}

pub(super) fn connection_closed_error(message: &str) -> ErrorObject {
    let details = Map::from_iter([(
        "fix".to_owned(),
        Value::from("Reconnect to the engine or restart the Daemon, then retry the tool call."),
    )]);
    ErrorObject::from_definition(&CONNECTION_LOST, message.to_owned(), details)
}

/// Builds a canonical `invalid_params` [`ErrorObject`], optionally carrying
/// `fix` guidance in `data.details`.
pub(crate) fn invalid_params_error(message: impl Into<String>, fix: Option<&str>) -> ErrorObject {
    let mut details = Map::new();
    if let Some(fix) = fix {
        details.insert("fix".to_owned(), Value::String(fix.to_owned()));
    }
    ErrorObject {
        code: ProtocolFailure::InvalidParams.code(),
        message: message.into(),
        data: ErrorData {
            code: ProtocolFailure::InvalidParams.name().to_owned(),
            retryable: false,
            details,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use goodfetch_protocol::connection::WaitedFor;
    use goodfetch_rpc_client::deadline::{Deadlines, now};
    use goodfetch_rpc_client::wire::{BorrowedRequest, encode_request_line};
    use serde_json::json;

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
            let line = encode_request_line(
                2,
                "page.goto",
                &json!({ "page": "p1", "url": "https://example.com", "timeout": 1000 }),
            )
            .unwrap();
            let orig_len = line.len();
            let mut frame = unwritten.charge(line);
            assert_eq!(unwritten.bytes(), orig_len);

            let started_at = now();
            let deadlines: Deadlines<i64> = Deadlines::new();
            let deadline = deadlines
                .resolve(
                    Deadline::ExplicitEngine {
                        setting: "timeout.navigation",
                        after: Duration::from_millis(1000),
                    },
                    started_at,
                )
                .expect("explicit deadline resolved");

            // Advance 400 ms in queue -> first dispatch rewrites `1000` -> `600`.
            tokio::time::advance(Duration::from_millis(400)).await;
            let rewritten = deadline
                .prepare_first_dispatch(&mut frame, now(), WaitedFor::CALLS_IN_FLIGHT)
                .expect("still eligible at 400 ms");
            assert_eq!(rewritten, Some(600));

            // Byte accounting reflects exact delta (`"1000"` -> `"600"` is -1 byte).
            assert_eq!(frame.len(), orig_len - 1);
            assert_eq!(unwritten.bytes(), orig_len - 1);

            // Any permitted resend snapshot taken from the first-dispatched frame
            // preserves `"timeout": 600` (never re-inflates to `1000`).
            let first_wire_snapshot = frame.line().to_vec();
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
                let bytes =
                    encode_request_line(3, "page.goto", &json!({ "page": "p1", "timeout": 500 }))
                        .unwrap();
                unwritten.charge(bytes)
            };

            let started_at = now();
            let deadlines: Deadlines<i64> = Deadlines::new();
            let deadline = deadlines
                .resolve(
                    Deadline::ExplicitEngine {
                        setting: "timeout.navigation",
                        after: Duration::from_millis(500),
                    },
                    started_at,
                )
                .unwrap();

            // 499.6 ms elapsed -> 0.4 ms remaining -> 1 ms floor while still eligible.
            tokio::time::advance(Duration::from_micros(499_600)).await;
            let mut frame_floor = make_frame();
            assert_eq!(
                deadline
                    .prepare_first_dispatch(&mut frame_floor, now(), WaitedFor::CALLS_IN_FLIGHT)
                    .unwrap(),
                Some(1)
            );
            let parsed: Value = serde_json::from_slice(frame_floor.line()).unwrap();
            assert_eq!(parsed["params"]["timeout"], 1);
            drop(frame_floor);

            // Advance past 500 ms -> late-timer dispatch check refuses unsent with deadline_exceeded.
            tokio::time::advance(Duration::from_millis(1)).await;
            let mut frame_expired = make_frame();
            let err = deadline
                .prepare_first_dispatch(&mut frame_expired, now(), WaitedFor::CALLS_IN_FLIGHT)
                .unwrap_err()
                .to_error_object();
            assert_eq!(err.data.code, "deadline_exceeded");
            assert_eq!(err.data.details["waited_for"], "calls_in_flight");
            drop(frame_expired);
            assert_eq!(unwritten.bytes(), 0);
        });
    }

    #[test]
    fn bounds_validation_rejects_zero_with_setting_invalid() {
        let default_bounds = validate_bounds(EngineLinkBounds::default()).expect("default bounds");
        assert!(default_bounds.max_pending_calls() >= 1);
        assert!(default_bounds.max_queued_write_bytes() >= 1);

        let custom = validate_bounds(EngineLinkBounds {
            max_pending_calls: Some(7),
            max_queued_write_bytes: Some(4096),
        })
        .expect("positive overrides accepted");
        assert_eq!(custom.max_pending_calls(), 7);
        assert_eq!(custom.max_queued_write_bytes(), 4096);

        let err_pending = validate_bounds(EngineLinkBounds {
            max_pending_calls: Some(0),
            max_queued_write_bytes: None,
        })
        .unwrap_err();
        assert_eq!(err_pending.data.code, "setting_invalid");
        assert!(!err_pending.data.retryable);
        assert_eq!(
            err_pending.data.details["key"],
            "connection.max_pending_calls"
        );
        assert!(
            err_pending.data.details["reason"]
                .as_str()
                .is_some_and(|r| r.contains('0')),
            "reason must cite the invalid value: {:?}",
            err_pending.data.details
        );

        let err_bytes = validate_bounds(EngineLinkBounds {
            max_pending_calls: None,
            max_queued_write_bytes: Some(0),
        })
        .unwrap_err();
        assert_eq!(err_bytes.data.code, "setting_invalid");
        assert!(!err_bytes.data.retryable);
        assert_eq!(
            err_bytes.data.details["key"],
            "connection.max_queued_write_bytes"
        );
        assert!(
            err_bytes.data.details["reason"]
                .as_str()
                .is_some_and(|r| r.contains('0')),
            "reason must cite the invalid value: {:?}",
            err_bytes.data.details
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises reserve, overload, idle commit, cancel, and close races sequentially"
    )]
    fn off_lock_encoding_releases_mutex_between_reserve_and_commit_and_handles_races() {
        let bounds = validate_bounds(EngineLinkBounds {
            max_pending_calls: Some(1),
            max_queued_write_bytes: Some(32),
        })
        .unwrap();
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let queued = Unwritten::new();
        let writer = Unwritten::new();
        let (wake_tx, mut wake_rx) = mpsc::channel(1);
        let admission = Admission::new(
            bounds,
            queued.clone(),
            writer.clone(),
            wake_tx,
            rt.handle().clone(),
        );

        // 1) Reserve slot under cap 1: mutex is released immediately so concurrent
        // callers / cancel / drain are never blocked during off-lock encoding.
        let (id, permit) = admission.reserve_slot().expect("first slot reserved");
        assert_eq!(id, 3);
        assert_eq!(admission.state.lock().pending_calls, 1);
        // Concurrent second caller sees pending_calls == 1 -> overloaded immediately.
        let ReserveError::Overloaded(overloaded) = admission
            .reserve_slot()
            .err()
            .expect("second caller refused while first encodes")
        else {
            panic!("expected Overloaded refusal while first encodes");
        };
        assert_eq!(overloaded.data.code, "connection_overloaded");
        assert!(overloaded.data.retryable);
        assert_eq!(overloaded.data.details["bound"], "pending_calls");
        assert_eq!(overloaded.data.details["value"], 1);

        // 2) While encoding off-lock, writer absorbs 20 bytes -> commit sees
        // `queued + writer + len > 32`, refuses with `queued_write_bytes`, and
        // releases the reserved Permit cleanly.
        let held_writer = writer.charge(vec![b'w'; 20]);
        let encoded = encode_line(&BorrowedRequest::new(id, "run.report", &json!({}))).unwrap();
        assert!(20 + encoded.len() > 32);
        let SubmitError::Rejected(byte_err) = admission
            .commit_submission(
                id,
                permit,
                encoded.clone(),
                CallMeta::default(),
                None,
                None,
                None,
                None,
            )
            .unwrap_err()
        else {
            panic!("expected Rejected overload on byte cap");
        };
        assert_eq!(byte_err.data.code, "connection_overloaded");
        assert!(byte_err.data.retryable);
        assert_eq!(byte_err.data.details["bound"], "queued_write_bytes");
        assert_eq!(byte_err.data.details["value"], 32);
        assert_eq!(queued.bytes(), 0);
        assert_eq!(admission.state.lock().pending_calls, 0);
        drop(held_writer);

        // 3) Happy-path commit when idle admits even an oversized frame, charges
        // queued bytes, signals the actor wake channel, and cancellation drains cleanly.
        let (id_ok, permit_ok) = admission
            .reserve_slot()
            .expect("slot freed after byte refusal");
        assert_eq!(id_ok, 4);
        let (committed_id, _rx_ok) = admission
            .commit_submission(
                id_ok,
                permit_ok,
                encoded.clone(),
                CallMeta::default(),
                None,
                None,
                None,
                None,
            )
            .expect("idle oversized frame admitted");
        assert_eq!(committed_id, id_ok);
        assert_eq!(queued.bytes(), encoded.len());
        assert_eq!(admission.state.lock().pending_calls, 1);
        assert!(wake_rx.try_recv().is_ok(), "commit must wake the actor");
        admission.cancel(id_ok, CancelReply::Discard);
        assert_eq!(queued.bytes(), 0);
        assert_eq!(admission.state.lock().pending_calls, 0);

        // 4) Close racing with off-lock encoding fails with strictly pre-send
        // `ClosedPreSend` (`connection_lost`) and leaves pending_calls and
        // queued bytes at zero.
        let (id2, permit2) = admission.reserve_slot().expect("slot freed after cancel");
        assert_eq!(id2, 5);
        admission.close();
        assert!(admission.is_closed());
        let SubmitError::ClosedPreSend {
            error: closed_err, ..
        } = admission
            .commit_submission(
                id2,
                permit2,
                encoded,
                CallMeta::default(),
                None,
                None,
                None,
                None,
            )
            .unwrap_err()
        else {
            panic!("expected ClosedPreSend when link closes before inbox enqueue");
        };
        assert_eq!(closed_err.data.code, "connection_lost");
        assert!(closed_err.data.retryable);
        assert_eq!(queued.bytes(), 0);
        assert_eq!(admission.state.lock().pending_calls, 0);
        assert!(
            matches!(admission.reserve_slot(), Err(ReserveError::Closed(_))),
            "closed gate must reject subsequent reservations"
        );
    }
}
