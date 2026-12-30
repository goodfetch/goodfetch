//! Framing and correlation: one JSON-RPC message per line each way, each
//! reply matched to its call by id (ADR 0038). One task on the Connection's
//! runtime owns the calls, their deadlines and the input; a second writes
//! the output, so a slow reader never holds the input up. Callers reserve
//! capacity and hand over encoded requests from any executor
//! (ADR 0081). A streaming call, such as one whose engine sends a file in
//! `$/chunk` notifications, is told its id once it is sent and hears the
//! notifications that name that id, until its reply comes; the Connection
//! sends its own notifications, such as `$/credit`, the same way it sends
//! calls.
//!
//! The Connection sends at most the `max_calls_in_flight` its engine's
//! `hello` answered and queues the other calls in the order they were
//! made, each sent as an answer frees a place (ADR 0038's note of
//! 2026-11-21; issue 3189). A call cancelled once sent keeps its place
//! until the engine answers it; a queued one cancelled, or past its
//! timeout, is never sent. Past the Connection's own bounds, a call fails
//! at once, unsent, with `connection_overloaded` (see [`CallBounds`]).
//!
//! Once told how ([`Sender::relink_with`]), as a remote Daemon's
//! Connection, it reaches the engine again by itself when the link drops,
//! within `timeout.connect` (spec 606): it holds every call meanwhile,
//! greets the new link with `hello` ahead of them, then sends again, by the
//! same id, each call in flight that [`crate::relink::resend`] lets it, a stream
//! after the last item read with the credits it still had; every other one
//! fails with `connection_lost`, never sent again (ADR 0079).

mod admission;
mod again;
mod sender;
#[cfg(test)]
mod tests;
mod wire_types;

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_protocol::connection::{CANCEL, EngineExitedDetails, EngineInstance};
use goodfetch_protocol::jsonrpc::{Message, Notification, RequestId};
use goodfetch_protocol::log::LOG;
use goodfetch_protocol::settings::SettingLimit;
use goodfetch_rpc_client::call_bounds::CallBounds;
pub(crate) use goodfetch_rpc_client::deadline::Deadline;
use goodfetch_rpc_client::deadline::{
    ActiveDeadline, Deadlines, KeptBy, SubmittedDeadline, apply_queued_wire_timeout,
    elapsed_millis, now,
};
use goodfetch_rpc_client::in_flight::InFlightCap;
pub(crate) use goodfetch_rpc_client::wire::WIRE_TIMEOUT;
use goodfetch_rpc_client::wire::cancel_notification;
use goodfetch_rpc_client::write_queue::{self, Frame, WriteQueue, run_writer};
use serde::Deserialize as _;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader, Lines};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};
use tokio_util::time::delay_queue::Key;

use crate::error::Error;
use crate::handler::Streams;
use crate::logging;
use crate::opening_process::OpeningProcess;
use crate::relink::Relinking;
use crate::sync::Mutex;
use crate::trace_context::TraceContextSource;
use crate::transport::{Exit, Link};

pub use self::admission::DispatchEvidence;
use self::admission::{Admission, Frames, Inbox, Permit, Ticket};
use self::again::{Again, Ended};
pub(crate) use self::sender::Sender;
use self::wire_types::encode_notification;
pub(crate) use self::wire_types::{CallFailure, CallId, Heard, Outgoing, OutgoingParams};

/// How long a Connection whose engine ended it waits to hear how, before
/// its calls fail without that evidence, as the other SDKs wait.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// What the Connection's correlating task acts on.
enum Command {
    /// An admitted call and the deadline to arm when taken.
    Call(Box<Held>, Option<SubmittedDeadline>),
    /// A notification, its call's id and the credits it grants, if any.
    Notify(Frame, Option<i64>, Option<u32>),
    /// A caller left after the correlator took its call.
    Cancel(Ticket, Option<Frame>),
    /// Configures the link's cap on calls in flight and resolved `timeout.*`
    /// settings from the engine's `hello` answer.
    Greeted {
        cap: Option<NonZeroU64>,
        timeouts: Vec<SettingLimit>,
    },
    /// Reaches the engine again as the [`Relinking`] says whenever the
    /// link drops from now on, the engine instance `hello` answered
    /// publishing the events read until then.
    Relink(Arc<Relinking>, EngineInstance),
    /// Ends the Connection: no more calls, the output closed, every call
    /// in flight or queued failed as cancelled by the close.
    Close,
}

/// Starts the Connection's tasks over `link` on `runtime`, tracked by
/// `tracker`, holding the calls within `bounds`; the engine's requests go
/// to `streams`, and each call carries the Trace context
/// `trace_context_source` reads.
pub(crate) fn start(
    link: Link,
    runtime: &Handle,
    tracker: &TaskTracker,
    streams: Streams,
    bounds: CallBounds,
    trace_context_source: Option<Arc<dyn TraceContextSource>>,
) -> Sender {
    start_from_id(
        link,
        runtime,
        tracker,
        streams,
        bounds,
        trace_context_source,
        0,
    )
}

/// Starts a Connection's tasks numbering subsequent calls from `last_id + 1`.
pub(crate) fn start_from_id(
    link: Link,
    runtime: &Handle,
    tracker: &TaskTracker,
    streams: Streams,
    bounds: CallBounds,
    trace_context_source: Option<Arc<dyn TraceContextSource>>,
    last_id: i64,
) -> Sender {
    let (reader, writer, exit) = link.split();
    let (queue, queued_lines) = write_queue::write_queue();
    let writing = tracker.spawn_on(run_writer(queued_lines, writer, None), runtime);
    let ended = Arc::new(OnceLock::new());
    let admission = Admission::new_with_last_id(bounds, &queue, last_id);
    let (commands, commands_in) = admission.mailbox(Arc::clone(&ended), runtime.clone());
    let timeouts = Arc::new(Mutex::new(BTreeMap::new()));
    let ending = Ending { exit, ended };
    logging::spawn_under_opener(
        correlate(
            Input::new(reader, writing),
            commands_in,
            Calls::new(queue, admission).with_shared_timeouts(Arc::clone(&timeouts)),
            streams,
            ending,
        ),
        runtime,
        tracker,
    );
    Sender::new(
        Arc::new(commands),
        OpeningProcess::current(),
        trace_context_source,
        timeouts,
    )
}

/// What the correlating task learns, and tells every handle, of how the
/// Connection ended.
struct Ending {
    /// How its engine ended, when the transport can tell.
    exit: Option<Exit>,
    /// Where it notes how the Connection ended.
    ended: Arc<OnceLock<Ended>>,
}

/// The caller waiting for the result, shared by both stages of a call.
/// Its permit must be released before its reply wakes the caller.
struct Waiting {
    permit: Permit,
    method: Arc<str>,
    reply: oneshot::Sender<Result<Value, CallFailure>>,
    /// Its resolved local deadline, if any.
    deadline: Option<ActiveDeadline>,
    /// Armed timer handle in `Calls.deadlines`, if currently armed.
    timer_key: Option<Key>,
    notified: Option<mpsc::Sender<Heard>>,
}

impl Waiting {
    fn timer_key(&self) -> Option<Key> {
        self.timer_key
    }

    fn resolve(self, outcome: Result<Value, CallFailure>) {
        drop(self.permit);
        let _gone = self.reply.send(outcome);
    }

    fn fail(self, error: Error) {
        let error = error.in_call(&self.method);
        self.resolve(Err(CallFailure::plain(error)));
    }
}

/// A call sent and waiting for its reply.
struct Pending {
    waiting: Waiting,
    /// The deadline its engine keeps, re-armed if the link drops and the call
    /// is held for a new link.
    engine_keeps: Option<ActiveDeadline>,
    /// Reduced explicit wire `timeout` (ms) written on first dispatch, if any.
    first_dispatched_timeout_ms: Option<u64>,
    again: Option<Again>,
}

/// A call queued behind the engine's cap or about to be sent.
struct Held {
    waiting: Waiting,
    on_sent: Option<oneshot::Sender<()>>,
    /// The credits it is granted once sent, if any.
    credits: Option<u32>,
    /// Reduced explicit wire `timeout` (ms) preserved across relink hold.
    first_dispatched_timeout_ms: Option<u64>,
    streams_itself: bool,
    resend: bool,
}

/// The Connection's calls, sent and queued, their deadlines and the
/// write queue they are written through.
struct Calls {
    writes: WriteQueue,
    admission: Admission,
    in_flight: InFlightCap,
    /// The calls sent and waiting for their reply.
    pending: BTreeMap<i64, Pending>,
    /// The calls queued behind the cap, in order of admission.
    queued: BTreeMap<Ticket, Held>,
    deadlines: Deadlines<Ticket>,
    /// Shared view of resolved `hello.timeouts`, updated on initial greeting
    /// and on relink so waiters read the latest `timeout.wait` setting.
    shared_timeouts: Arc<Mutex<BTreeMap<String, SettingLimit>>>,
    /// How it reaches the engine again once the link drops, if it does.
    relinking: Option<Arc<Relinking>>,
    /// The engine instance the last `hello` answered.
    instance: Option<EngineInstance>,
}

impl Calls {
    fn new(writes: WriteQueue, admission: Admission) -> Self {
        Self {
            writes,
            admission,
            in_flight: InFlightCap::on_link(None),
            pending: BTreeMap::new(),
            queued: BTreeMap::new(),
            deadlines: Deadlines::new(),
            shared_timeouts: Arc::new(Mutex::new(BTreeMap::new())),
            relinking: None,
            instance: None,
        }
    }

    fn with_shared_timeouts(
        mut self,
        shared_timeouts: Arc<Mutex<BTreeMap<String, SettingLimit>>>,
    ) -> Self {
        self.shared_timeouts = shared_timeouts;
        self
    }

    /// Acts on `command`: false once the Connection is to end.
    fn command(&mut self, command: Option<Command>) -> bool {
        match command {
            Some(Command::Call(call, timeout)) => self.take(*call, timeout),
            Some(Command::Notify(frame, id, credits)) => self.notify(frame, id, credits),
            Some(Command::Cancel(ticket, frame)) => self.cancel_call(ticket, frame),
            Some(Command::Greeted { cap, timeouts }) => {
                self.deadlines.set_timeouts(timeouts);
                self.cap(cap);
            }
            Some(Command::Relink(relinking, instance)) => {
                self.relinking = Some(relinking);
                self.instance = Some(instance);
            }
            Some(Command::Close) | None => return false,
        }
        true
    }

    /// The Connection's runtime owns timers even for callers running
    /// outside Tokio.
    fn take(&mut self, mut held: Held, timeout: Option<SubmittedDeadline>) {
        let ticket = held.waiting.permit.ticket;
        held.waiting.deadline =
            timeout.and_then(|submitted| self.deadlines.resolve_submitted(submitted));
        if self.queued.is_empty() && self.in_flight.has_place() {
            self.dispatch(held);
        } else {
            if let Some(deadline) = held.waiting.deadline.as_ref() {
                let current = now();
                if deadline.is_expired(current) {
                    self.fail_queued_deadline(
                        held,
                        current,
                        "a call timed out before entering the queue",
                    );
                    return;
                }
                held.waiting.timer_key = self.deadlines.arm_resolved(ticket, deadline);
                if held.waiting.timer_key.is_none() {
                    held.waiting.deadline = None;
                }
            }
            self.queued.insert(ticket, held);
        }
    }

    /// Transfer the call to the writer unless its caller already left or its
    /// deadline already passed in the inbox or queue.
    fn dispatch(&mut self, held: Held) {
        let id = held.waiting.permit.ticket.id;
        if held
            .waiting
            .notified
            .as_ref()
            .is_some_and(mpsc::Sender::is_closed)
        {
            self.deadlines.stop(held.waiting.timer_key());
            return;
        }
        let dispatched_at = held.waiting.deadline.as_ref().map(|_| now());
        if let (Some(deadline), Some(dispatched_at)) =
            (held.waiting.deadline.as_ref(), dispatched_at)
            && deadline.is_expired(dispatched_at)
        {
            self.fail_queued_deadline(held, dispatched_at, "a call timed out before dispatch");
            return;
        }
        let Some(Frames {
            mut line,
            notes,
            mut again,
        }) = self.admission.dispatch(id)
        else {
            self.deadlines.stop(held.waiting.timer_key());
            return;
        };
        let id_heard = again.is_some();
        let mut first_dispatched_timeout_ms = held.first_dispatched_timeout_ms;
        if !id_heard && let Some(dispatched_at) = dispatched_at {
            first_dispatched_timeout_ms =
                apply_queued_wire_timeout(&mut line, held.waiting.deadline.as_ref(), dispatched_at);
        }
        if !id_heard && self.relinking.is_some() {
            again = Again::of(
                &held.waiting.method,
                line.line(),
                held.streams_itself,
                held.resend,
            );
        }
        if self.writes.send_frame(line).is_err() {
            self.deadlines.stop(held.waiting.timer_key());
            drop(notes);
            held.waiting.fail(Error::closed());
            return;
        }
        let Held {
            mut waiting,
            on_sent,
            credits,
            ..
        } = held;
        self.in_flight.sent(id);
        let mut engine_keeps = None;
        let timer_key = waiting.timer_key.take();
        waiting.deadline = waiting
            .deadline
            .and_then(|deadline| match deadline.kept_by {
                KeptBy::Client => {
                    let key = timer_key.or_else(|| {
                        self.deadlines
                            .arm_resolved(waiting.permit.ticket, &deadline)
                    });
                    waiting.timer_key = key;
                    key.map(|_| deadline)
                }
                KeptBy::Engine => {
                    engine_keeps = Some(deadline);
                    self.deadlines.stop(timer_key);
                    None
                }
            });
        if let Some(notified) = waiting.notified.as_ref().filter(|_| !id_heard) {
            let _unheard = notified.try_send(Heard::Sent(id));
        }
        if let Some(on_sent) = on_sent {
            let _unheard = on_sent.send(());
        }
        if let (Some(credits), Some(again)) = (credits, &mut again) {
            again.granted(u64::from(credits));
        }
        for note in notes {
            let _closed = self.writes.send_frame(note);
        }
        self.pending.insert(
            id,
            Pending {
                waiting,
                engine_keeps,
                first_dispatched_timeout_ms,
                again,
            },
        );
    }

    /// Cancels `held`'s timer and fails it with the unsent deadline error for
    /// the current link state (`relink_timed_out` while `Holding`, else
    /// `queue_timed_out`).
    fn fail_queued_deadline(&mut self, mut held: Held, expired_at: Instant, message: &'static str) {
        let Some(deadline) = held.waiting.deadline.take() else {
            return;
        };
        self.deadlines.stop(held.waiting.timer_key.take());
        let id = held.waiting.permit.ticket.id;
        let elapsed_ms = elapsed_millis(deadline.started_at, expired_at);
        tracing::debug!(target: logging::CLIENT, id, "{message}");
        held.waiting.fail(if self.in_flight.holding() {
            Error::relink_timed_out(deadline.limit, elapsed_ms)
        } else {
            Error::queue_timed_out(deadline.limit, elapsed_ms)
        });
    }

    /// Sends the queued calls, in the order they were made, while the cap
    /// has places.
    fn drain(&mut self) {
        while self.in_flight.has_place() {
            let Some((_, held)) = self.queued.pop_first() else {
                return;
            };
            self.dispatch(held);
        }
    }

    /// Fails any queued call whose deadline has already passed while waiting
    /// in the current state (such as while `Holding` for `hello` on a new
    /// link), before clearing that state.
    fn expire_late_held(&mut self) {
        let current = now();
        let expired: Vec<Ticket> = self
            .queued
            .iter()
            .filter_map(|(&ticket, held)| {
                let deadline = held.waiting.deadline.as_ref()?;
                deadline.is_expired(current).then_some(ticket)
            })
            .collect();
        for ticket in expired {
            if let Some(held) = self.queued.remove(&ticket) {
                self.fail_queued_deadline(held, current, "a held call timed out before draining");
            }
        }
    }

    /// A newly greeted link has no calls in flight yet.
    fn cap(&mut self, cap: Option<NonZeroU64>) {
        self.in_flight = InFlightCap::on_link(cap);
        self.drain();
    }

    /// Fails the call whose deadline passed: one queued with that
    /// deadline, never sent on the link it waits for, and one sent with the
    /// Client's timeout, cancelled when the engine cancels it.
    fn expire(&mut self, ticket: Ticket) {
        let id = ticket.id;
        if let Some(mut held) = self.queued.remove(&ticket) {
            tracing::debug!(target: logging::CLIENT, id, "a queued call timed out");
            held.waiting.timer_key = None;
            let deadline = held
                .waiting
                .deadline
                .take()
                .expect("invariant: a queued call expires only by its own deadline");
            let elapsed_ms = elapsed_millis(deadline.started_at, now());
            held.waiting.fail(if self.in_flight.holding() {
                Error::relink_timed_out(deadline.limit, elapsed_ms)
            } else {
                Error::queue_timed_out(deadline.limit, elapsed_ms)
            });
            return;
        }
        if let Some(call) = self.pending.remove(&id) {
            tracing::debug!(target: logging::CLIENT, id, "a call timed out");
            self.fail_sent(call.waiting, Error::timed_out());
        }
    }

    /// A locally failed call still holds its place in flight until the
    /// engine answers. Stop its work even if the reader never polls again.
    fn fail_sent(&self, waiting: Waiting, error: Error) {
        let ticket = waiting.permit.ticket;
        if ticket.cancellable {
            self.send(&cancel_notification(ticket.id));
        }
        waiting.fail(error);
    }

    /// Cancels a call. One queued leaves the queue unsent, and
    /// one sent and waiting for its reply waits no more and gets
    /// `$/cancel` when the engine cancels it. A sent one keeps its place in
    /// flight until the engine answers it, but no longer counts against
    /// the pending calls' bound, as no one waits for its reply.
    fn cancel_call(&mut self, ticket: Ticket, frame: Option<Frame>) {
        let id = ticket.id;
        if let Some(held) = self.queued.remove(&ticket) {
            self.deadlines.stop(held.waiting.timer_key());
            return;
        }
        if let Some(sent) = self.pending.remove(&id) {
            self.deadlines.stop(sent.waiting.timer_key());
            if let Some(frame) = frame {
                self.notify(frame, Some(id), None);
            }
        }
    }

    /// Sends `notification`, or holds it until its call, still queued, is
    /// sent; while the calls are held for a new link, one naming no call
    /// queued is not sent. A stream that resumes counts the credits it
    /// grants.
    fn notify(&mut self, frame: Frame, id: Option<i64>, credits: Option<u32>) {
        if let Some(credits) = credits
            && let Some(again) = id.and_then(|id| self.pending.get_mut(&id)?.again.as_mut())
        {
            again.granted(u64::from(credits));
        }
        if let Some(frame) = self.admission.note(id, frame, credits)
            && !self.in_flight.holding()
        {
            let _closed = self.writes.send_frame(frame);
        }
    }

    /// Sends `notification`, about a call already sent.
    fn send(&self, notification: &Notification) {
        if let Some(line) = encode_notification(notification) {
            let _closed = self.writes.send_control(line);
        }
    }

    /// Resolves the call `line` answers, freeing its place for the next
    /// queued one, or hands the engine's request `line` is to `streams`,
    /// whose answers go out through the output; a reply to no call in
    /// flight, late past its timeout or never asked, resolves nothing.
    fn answer(&mut self, line: &str, streams: &Streams) {
        let (id, outcome) = match serde_json::from_str::<Message>(line) {
            Ok(Message::Response(response)) => (Some(response.id), Ok(response.result)),
            Ok(Message::Error(failure)) => (failure.id, Err(Error::answered(failure.error))),
            Ok(Message::Notification(notification)) if notification.method == LOG => {
                logging::relay(notification.params);
                return;
            }
            Ok(Message::Notification(notification)) if notification.method == CANCEL => {
                if let Some(id) = named_request_id(notification.params.as_ref()) {
                    streams.cancel(&id, &self.writes);
                }
                return;
            }
            Ok(Message::Notification(notification)) => {
                self.hand_over(notification);
                return;
            }
            Ok(Message::Request(request)) => {
                streams.hand(request, &self.writes);
                return;
            }
            Err(error) => {
                tracing::warn!(target: logging::CLIENT, %error, "the engine sent a line that is no message");
                return;
            }
        };
        let Some(RequestId::Number(id)) = id else {
            tracing::debug!(target: logging::CLIENT, "a reply to no call of this Connection");
            return;
        };
        if let Some(call) = self.pending.remove(&id) {
            let client_expires_at = call
                .waiting
                .deadline
                .as_ref()
                .filter(|deadline| deadline.kept_by == KeptBy::Client)
                .map(|deadline| deadline.expires_at);
            let first_dispatched_timeout_ms = call.first_dispatched_timeout_ms;
            self.deadlines.stop(call.waiting.timer_key());
            let outcome = outcome.map_err(|error| CallFailure {
                error,
                first_dispatched_timeout_ms,
                client_expires_at,
            });
            call.waiting.resolve(outcome);
        } else {
            tracing::debug!(target: logging::CLIENT, id, "a reply to a call no longer waiting for it");
        }
        if self.in_flight.answered(id) {
            self.drain();
        }
    }

    /// Hands `notification` to the streaming call in flight whose id its
    /// params name; one that names no such call changes nothing. A call
    /// that has not taken what it was handed fails: its engine sent past
    /// the credits the call granted. A stream that resumes counts the
    /// items it carries and where the last stands.
    fn hand_over(&mut self, notification: Notification) {
        let Notification { method, params, .. } = notification;
        if let Some((again, params)) = named(params.as_ref())
            .and_then(|id| self.pending.get_mut(&id)?.again.as_mut())
            .zip(params.as_ref())
        {
            again.read(&method, params);
        }
        let call = named(params.as_ref())
            .and_then(|id| Some((id, self.pending.get(&id)?.waiting.notified.as_ref()?)));
        let Some((id, notified)) = call else {
            tracing::trace!(target: logging::CLIENT, %method, "a notification no one awaits");
            return;
        };
        let heard = Heard::Notified {
            method,
            params: params.unwrap_or(Value::Null),
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = notified.try_send(heard) {
            let Some(call) = self.pending.remove(&id) else {
                return;
            };
            self.deadlines.stop(call.waiting.timer_key());
            tracing::debug!(target: logging::CLIENT, id, "a streaming call's engine sent past its credits");
            self.fail_sent(
                call.waiting,
                Error::shape(serde::de::Error::custom(
                    "the engine streamed past the credits the call granted",
                )),
            );
        }
    }

    /// Fails every call sent or queued as `ended` fails them.
    fn end(&mut self, ended: &Ended) {
        for call in std::mem::take(&mut self.queued).into_values() {
            call.waiting.fail(ended.in_flight_error());
        }
        for call in std::mem::take(&mut self.pending).into_values() {
            call.waiting.fail(ended.in_flight_error());
        }
    }
}

/// Losing the input retires the same link's writer, even during a
/// greeting. Dropping its queue alone cannot interrupt a blocked write.
struct Input {
    lines: Lines<BufReader<Box<dyn AsyncRead + Send + Unpin>>>,
    writer: AbortOnDropHandle<()>,
}

impl Input {
    fn new(reader: Box<dyn AsyncRead + Send + Unpin>, writer: JoinHandle<()>) -> Self {
        Self {
            lines: BufReader::new(reader).lines(),
            writer: AbortOnDropHandle::new(writer),
        }
    }
}

/// How serving a link ended.
enum Served {
    /// The Client closed the Connection.
    Closed,
    /// The engine's side ended the link, for this cause.
    Dropped(String),
}

/// Takes calls, matches replies and deadlines to them, hands the engine's
/// requests to `streams`, and fails what is left when the Connection ends,
/// by `close()`, by every handle dropped or by the engine closing its
/// output, which also ends the streams. When the Client ended it, a call
/// in flight or queued fails with `call_cancelled` and one made behind the
/// close with `closed`; when the engine's side did, all fail as closed, or
/// with `engine_exited` when `ending` tells how its engine ended. Every
/// call made after fails as one made behind the close. Once told how, it
/// reaches the engine again instead when the link drops.
async fn correlate(
    mut input: Input,
    mut commands: Inbox,
    mut calls: Calls,
    streams: Streams,
    ending: Ending,
) {
    let ended = loop {
        let cause = match serve(&mut input, &mut commands, &mut calls, &streams).await {
            Served::Closed => {
                // A local close lets the tracked writer drain and shut down.
                drop(input.writer.detach());
                break Ended::Closed;
            }
            Served::Dropped(cause) => cause,
        };
        drop(input);
        let Some(relinking) = calls.relinking.clone() else {
            break Ended::Dropped;
        };
        match again::relink(&relinking, cause, &mut commands, &mut calls).await {
            Ok(reached) => input = reached,
            Err(ended) => break ended,
        }
    };
    streams.end();
    // Calls made while it waits to hear how the engine ended wait in the
    // commands, and fail below with that evidence.
    let ended = match (ended, ending.exit) {
        (Ended::Dropped, Some(exit)) => Ended::Exited(
            tokio::time::timeout(EXIT_GRACE, exit)
                .await
                .unwrap_or_else(|_| EngineExitedDetails::without_evidence()),
        ),
        (ended, _) => ended,
    };
    let ended = ending.ended.get_or_init(|| ended);
    for command in commands.close().into_values() {
        if let Command::Call(call, _) = command {
            call.waiting.fail(ended.error());
        }
    }
    calls.end(ended);
}

/// Serves the link `input` reads until the Client closes the Connection
/// or the engine's side ends the link.
async fn serve(
    input: &mut Input,
    commands: &mut Inbox,
    calls: &mut Calls,
    streams: &Streams,
) -> Served {
    let writes = calls.writes.clone();
    let closed = writes.closed();
    tokio::pin!(closed);
    loop {
        tokio::select! {
            () = &mut closed => return Served::Dropped("the Connection's output closed".to_owned()),
            command = commands.recv() => if !calls.command(command) {
                return Served::Closed;
            },
            Some(id) = calls.deadlines.next_expired() => {
                calls.expire(id);
            }
            line = input.lines.next_line() => match line {
                Ok(Some(line)) => calls.answer(&line, streams),
                Ok(None) => {
                    tracing::debug!(target: logging::CLIENT, "the engine closed the Connection");
                    return Served::Dropped("the engine closed the link".to_owned());
                }
                Err(error) => {
                    tracing::debug!(target: logging::CLIENT, %error, "the Connection's input failed");
                    return Served::Dropped(error.to_string());
                }
            },
        }
    }
}

/// The call a notification's params name by its `id`, if any.
fn named(params: Option<&Value>) -> Option<i64> {
    params?.get("id")?.as_i64()
}

/// The engine request a `$/cancel` notification's params name by its `id`,
/// number or string.
fn named_request_id(params: Option<&Value>) -> Option<RequestId> {
    let id = params?.get("id")?;
    RequestId::deserialize(id).ok()
}
