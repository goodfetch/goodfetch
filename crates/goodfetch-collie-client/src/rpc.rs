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
//!
//! Size: one concern, the Connection's JSON-RPC framing, call correlation,
//! in-flight cap queuing, deadlines and reconnect state, kept in one module
//! so `Calls` keeps its `pending`, `queued`, `deadlines` and `in_flight`
//! invariants encapsulated inside the single correlating task.

mod admission;
mod again;
mod in_flight;
mod notification;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::io;
use std::num::NonZeroU64;
use std::ops::Deref;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_protocol::catalog::wire_millis;
use goodfetch_protocol::connection::{CANCEL, EngineExitedDetails, EngineInstance};
use goodfetch_protocol::events::{CREDIT, CreditParams};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, Notification, RequestId, Version};
use goodfetch_protocol::log::LOG;
use goodfetch_protocol::settings::{RunOrigin, SettingLimit, SettingsLayer};
use serde::{Deserialize as _, Serialize};
use serde_json::Value;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader, Lines,
};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};
use tokio_util::time::DelayQueue;
use tokio_util::time::delay_queue::Key;

use crate::call_bounds::CallBounds;
use crate::error::Error;
use crate::handler::Streams;
use crate::line;
use crate::logging;
use crate::opening_process::OpeningProcess;
use crate::relink::Relinking;
use crate::trace_context::{self, TraceContext, TraceContextSource};
use crate::transport::{Exit, Link};
use crate::write_queue::{self, Frame, QueuedLines, WriteQueue};

use self::admission::{Admission, Commands, Frames, Inbox, Permit, Ticket};
use self::again::Again;
use self::in_flight::InFlight;
use self::notification::{cancelled, credited, encoded};

/// How long a Connection whose engine ended it waits to hear how, before
/// its calls fail without that evidence, as the other SDKs wait.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Params handed to [`Outgoing`]: owned on non-daemon connections (zero extra
/// allocation), or shared via [`Arc`] on daemon connections so a `run_moved`
/// redirect can resend them without deep-cloning [`Value`] on the happy path.
pub(crate) enum OutgoingParams {
    Owned(Value),
    Shared(Arc<Value>),
}

impl Deref for OutgoingParams {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(value) => value,
            Self::Shared(value) => value,
        }
    }
}

/// Borrowed JSON-RPC request shape for encoding without cloning `method` or
/// `params`.
#[derive(Serialize)]
struct BorrowedRequest<'a> {
    jsonrpc: Version,
    id: RequestId,
    method: &'a str,
    params: &'a Value,
}

/// What a call's caller hands the Connection's tasks.
pub(crate) struct Outgoing {
    /// The operation.
    pub(crate) method: Arc<str>,
    /// Its params.
    pub(crate) params: OutgoingParams,
    /// How long the call may wait, or `None` to wait for its reply as long
    /// as the Connection lasts.
    pub(crate) timeout: Option<Deadline>,
    /// Where the reply goes.
    pub(crate) reply: oneshot::Sender<Result<Value, Error>>,
    /// Where a streaming call hears its id and its notifications, as many
    /// at once as the credits it grants allow; none for a call that streams
    /// nothing.
    pub(crate) notified: Option<mpsc::Sender<Heard>>,
    /// Fired once right after the call's wire line is enqueued; `None` for
    /// calls that do not need a post-send hook. Kept separate from `notified`
    /// so non-streaming calls never take on streaming relink or error semantics.
    pub(crate) on_sent: Option<oneshot::Sender<()>>,
    /// Whether its items come on the call itself, as a page's listener's,
    /// not on the event stream: a new link resumes it only as `relink` says.
    pub(crate) streams_itself: bool,
}

impl Outgoing {
    fn refuse(self, error: Error) -> CallId {
        let _gone = self.reply.send(Err(error.in_call(&self.method)));
        CallId::default()
    }
}

/// The name of the params member an operation's own `timeout` travels in
/// (ADR 0080).
pub(crate) const WIRE_TIMEOUT: &str = "timeout";

/// How long a call may wait, from when the Connection takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Deadline {
    /// Kept by the Client's own timer, queued and in flight, for an
    /// operation that takes no wire `timeout` of its own.
    Client(Duration),
    /// The caller's explicit `timeout` on an operation that takes a wire
    /// `timeout` (named by `setting`, such as `timeout.navigation` or
    /// `timeout` on a raw call): bounds queued wait, subtracts wait on first
    /// dispatch (floored at 1 ms), and keeps its expiry across reconnects.
    ExplicitEngine {
        setting: &'static str,
        after: Duration,
    },
    /// No explicit timeout on a typed operation backed by `setting` (such as
    /// `timeout.navigation`): resolved against `hello.timeouts` when the
    /// Connection takes the call.
    ResolvedSetting(&'static str),
}

impl Deadline {
    /// The caller's explicit wait duration, if any, used alongside
    /// `timeout.connect` to bound a redirect handshake.
    pub(crate) fn explicit_after(self) -> Option<Duration> {
        match self {
            Self::Client(after) | Self::ExplicitEngine { after, .. } => Some(after),
            Self::ResolvedSetting(_) => None,
        }
    }
}

/// Who keeps an active deadline once the call is sent; until then, the
/// Connection bounds its wait in the queue by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeptBy {
    /// A timer of the Client's, until the reply.
    Client,
    /// The engine, which the call's params tell (ADR 0080).
    Engine,
}

/// A resolved deadline armed on the Connection's Tokio runtime.
#[derive(Clone, Debug)]
struct ActiveDeadline {
    limit: SettingLimit,
    after: Duration,
    /// Whether the caller gave an explicit timeout (`true`) or the deadline
    /// came from `hello.timeouts` (`false`).
    own: bool,
    kept_by: KeptBy,
    started_at: Instant,
    expires_at: Instant,
}

/// The current instant on the Connection's Tokio runtime, honoring paused
/// clocks without calling `Instant::now` directly. Only call inside [`Calls`].
fn now() -> Instant {
    tokio::time::sleep(Duration::ZERO).deadline()
}

/// Elapsed whole milliseconds between `started_at` and `ended_at`.
fn elapsed_millis(started_at: Instant, ended_at: Instant) -> u64 {
    u64::try_from(ended_at.saturating_duration_since(started_at).as_millis()).unwrap_or(u64::MAX)
}

/// Rewrites `params["timeout"]` in an encoded JSON-RPC request line to
/// `left_ms`, preserving all other fields and the trailing newline.
fn rewrite_wire_timeout(encoded_line: &[u8], left_ms: u64) -> Option<Vec<u8>> {
    let mut message: Value = serde_json::from_slice(encoded_line).ok()?;
    let params = message.get_mut("params")?.as_object_mut()?;
    params.insert(WIRE_TIMEOUT.to_owned(), Value::from(left_ms));
    line::encode(&message).ok()
}

/// Subtracts queued wait from an explicit engine-kept wire `timeout` on first
/// dispatch (floored at 1 ms), rewriting `line` in place when reduced.
fn apply_queued_wire_timeout(
    line: &mut Frame,
    deadline: Option<&ActiveDeadline>,
    dispatched_at: Instant,
) {
    let Some(deadline) = deadline.filter(|d| d.own && d.kept_by == KeptBy::Engine) else {
        return;
    };
    let orig_ms = wire_millis(deadline.after);
    let remaining = deadline.expires_at.saturating_duration_since(dispatched_at);
    let left_ms = wire_millis(remaining).max(1);
    if left_ms < orig_ms
        && let Some(rewritten) = rewrite_wire_timeout(line.line(), left_ms)
    {
        line.replace_line(rewritten);
    }
}

/// What a streaming call hears before its reply.
#[derive(Debug)]
pub(crate) enum Heard {
    /// It was sent with this id.
    Sent(i64),
    /// The engine sent the notification `method` naming its id.
    Notified {
        /// The notification.
        method: String,
        /// Its params.
        params: Value,
    },
}

/// A call can be cancelled as soon as it is admitted. A refused call
/// has no id, and only explicit cancellation stops a call.
#[derive(Clone, Debug, Default)]
pub(crate) struct CallId(Option<Ticket>);

impl CallId {
    pub(crate) fn get(&self) -> Option<i64> {
        self.0.map(|ticket| ticket.id)
    }
}

/// What the Connection's correlating task acts on.
enum Command {
    /// An admitted call and the deadline to arm when taken.
    Call(Held, Option<Deadline>),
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

/// How a Connection ended, which fails each call left waiting and every
/// later one alike.
#[derive(Debug)]
enum Ended {
    /// The Client closed it.
    Closed,
    /// The engine's side ended it, with nothing to tell how its engine
    /// ended.
    Dropped,
    /// Its engine ended, as `details` tell.
    Exited(EngineExitedDetails),
    /// The engine, reached again, refused its greeting with this error.
    Refused(ErrorObject),
    /// The engine, reached again, answered its greeting unreadably so.
    Unreadable(String),
    /// Reaching the engine again failed within `timeout.connect`, the last
    /// attempt for this cause.
    GaveUp(String),
}

impl Ended {
    fn error(&self) -> Error {
        match self {
            Self::Closed => Error::closed(),
            Self::Dropped => Error::dropped(),
            Self::Exited(details) => Error::engine_exited(details),
            Self::Refused(error) => Error::answered(error.clone()),
            Self::Unreadable(cause) => Error::shape(serde::de::Error::custom(cause)),
            Self::GaveUp(cause) => Error::gave_up(io::Error::other(cause.clone())),
        }
    }

    /// The error a call still in flight or queued when the Connection
    /// ended fails with: the Client's close cancelled it (ADR 0078), and
    /// any other end fails it as it fails a later call.
    fn in_flight_error(&self) -> Error {
        match self {
            Self::Closed => Error::cancelled_by_close(),
            ended => ended.error(),
        }
    }
}

/// The handle every call goes through: cheap to clone, `Send + Sync`.
#[derive(Clone, Debug)]
pub(crate) struct Sender {
    commands: Arc<Commands>,
    opener: OpeningProcess,
    /// What reads the Trace context each call carries, when the SDK has
    /// one (ADR 0132).
    trace_context_source: Option<Arc<dyn TraceContextSource>>,
}

impl Sender {
    /// The calling thread's Trace context, which a call reads as it
    /// becomes a future, on the thread that makes it, or a blocking call's
    /// caller's (ADR 0132).
    pub(crate) fn trace_context(&self) -> Option<TraceContext> {
        trace_context::current(self.trace_context_source.as_deref())
    }

    /// `connection_forked` unless the calling process opened the
    /// Connection.
    pub(crate) fn ensure_opener(&self) -> Result<(), Error> {
        self.opener.ensure_current()
    }

    /// Whether the calling process opened the Connection.
    pub(crate) fn in_opener(&self) -> bool {
        self.opener.is_current()
    }

    /// Sends `call`; its reply fails as the Connection ended once it has.
    pub(crate) fn call(&self, call: Outgoing) {
        self.send_call(call, None, false);
    }

    /// A stream or a save can be dropped before it hears its sent id.
    pub(crate) fn stream(&self, call: Outgoing) -> CallId {
        self.send_call(call, None, true)
    }

    /// Sends the streaming call `call` and grants it `credits` with
    /// `$/credit` right after it, before any message sent after this one,
    /// whose caller cannot wait to hear its id first. Its caller cancels it
    /// with [`Sender::cancel_call`], even when it stopped listening before
    /// it was sent.
    pub(crate) fn call_granting(&self, call: Outgoing, credits: u32) -> CallId {
        self.send_call(call, Some(credits), true)
    }

    /// Sends `call` and notes its id, so that its caller, who cannot wait
    /// to hear it, cancels it with [`Sender::cancel_call`] once it stops
    /// waiting for its reply: queued, it is never sent, and sent, it gets
    /// `$/cancel` when `engine_cancels`, as the catalog says of its
    /// operation (ADR 0080).
    pub(crate) fn call_noted(&self, call: Outgoing, engine_cancels: bool) -> CallId {
        self.send_call(call, None, engine_cancels)
    }

    fn send_call(&self, call: Outgoing, credits: Option<u32>, engine_cancels: bool) -> CallId {
        if let Err(forked) = self.ensure_opener() {
            return call.refuse(forked);
        }
        self.commands.submit(call, credits, engine_cancels)
    }

    /// Grants the streaming call `id` `credits` more items with
    /// `$/credit`.
    pub(crate) fn credit(&self, id: i64, credits: u32) {
        self.notification(&credited(id, credits));
    }

    /// Sends a JSON-RPC notification of `method` with `params`.
    pub(crate) fn notify(&self, method: &str, params: Value) {
        self.notification(&Notification {
            jsonrpc: Version,
            method: method.to_owned(),
            params: Some(params),
        });
    }

    fn notification(&self, notification: &Notification) {
        if !self.in_opener() {
            return;
        }
        let Some(line) = encoded(notification) else {
            return;
        };
        let params = notification.params.as_ref();
        let credits = if notification.method == CREDIT {
            params
                .and_then(|params| CreditParams::deserialize(params).ok())
                .map(|credit| credit.credits)
        } else {
            None
        };
        self.commands.notify(line, named(params), credits);
    }

    /// Cancels the call `call`, made before this, whether or not its id
    /// was heard yet: one still queued is never sent, and one sent gets
    /// `$/cancel`, when the engine cancels it, after it and before anything
    /// sent after this; one no longer waiting for its reply (answered, or
    /// failed by the Connection) is not cancelled.
    pub(crate) fn cancel_call(&self, call: &CallId) {
        if self.in_opener()
            && let Some(ticket) = call.0
        {
            self.commands.cancel(ticket);
        }
    }

    /// Configures the Connection with the cap on calls in flight and resolved
    /// `timeout.*` settings the engine's `hello` answered, before any call
    /// but `hello` is made.
    pub(crate) fn greeted(&self, cap: Option<NonZeroU64>, timeouts: Vec<SettingLimit>) {
        self.hand(Command::Greeted { cap, timeouts });
    }

    /// Reaches the engine again as `relinking` says whenever the link
    /// drops from now on, sending again the calls made from now on that
    /// [`crate::relink::resend`] lets it, before any call but `hello` is made;
    /// `instance` is the one `hello` answered.
    pub(crate) fn relink_with(&self, relinking: Relinking, instance: EngineInstance) {
        self.hand(Command::Relink(Arc::new(relinking), instance));
    }

    /// Ends the Connection without waiting.
    pub(crate) fn close(&self) {
        self.hand(Command::Close);
    }

    /// Hands `command` to the Connection's tasks, unless they ended or the
    /// calling process is not the opener, where they never run.
    fn hand(&self, command: Command) {
        if self.in_opener() {
            self.commands.hand(command);
        }
    }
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
    let (reader, writer, exit) = link.split();
    let (queue, queued_lines) = write_queue::write_queue();
    let writing = tracker.spawn_on(write(writer, queued_lines), runtime);
    let ended = Arc::new(OnceLock::new());
    let admission = Admission::new(bounds, &queue);
    let (commands, commands_in) = admission.mailbox(Arc::clone(&ended));
    let ending = Ending { exit, ended };
    logging::spawn_under_opener(
        correlate(
            Input::new(reader, writing),
            commands_in,
            Calls::new(queue, admission),
            streams,
            ending,
        ),
        runtime,
        tracker,
    );
    Sender {
        commands: Arc::new(commands),
        opener: OpeningProcess::current(),
        trace_context_source,
    }
}

/// What the correlating task learns, and tells every handle, of how the
/// Connection ended.
struct Ending {
    /// How its engine ended, when the transport can tell.
    exit: Option<Exit>,
    /// Where it notes how the Connection ended.
    ended: Arc<OnceLock<Ended>>,
}

/// Writes each line until every sender is gone, then closes the output,
/// which tells the engine the Connection is over.
async fn write(mut writer: Box<dyn AsyncWrite + Send + Unpin>, mut lines: QueuedLines) {
    while let Some(frame) = lines.next().await {
        if let Err(error) = writer.write_all(frame.line()).await {
            tracing::debug!(target: logging::CLIENT, %error, "the Connection's output closed");
            return;
        }
        if let Err(error) = writer.flush().await {
            tracing::debug!(target: logging::CLIENT, %error, "the Connection's output closed");
            return;
        }
    }
    if let Err(error) = writer.shutdown().await {
        tracing::debug!(target: logging::CLIENT, %error, "the Connection's output was already closed");
    }
}

/// The caller waiting for the result, shared by both stages of a call.
/// Its permit must be released before its reply wakes the caller.
struct Waiting {
    permit: Permit,
    method: Arc<str>,
    reply: oneshot::Sender<Result<Value, Error>>,
    /// Its timer on the Client, if any, and the deadline it keeps.
    deadline: Option<(Key, ActiveDeadline)>,
    notified: Option<mpsc::Sender<Heard>>,
}

impl Waiting {
    fn timer_key(&self) -> Option<Key> {
        self.deadline.as_ref().map(|(key, _)| *key)
    }

    fn resolve(self, outcome: Result<Value, Error>) {
        drop(self.permit);
        let _gone = self.reply.send(outcome);
    }

    fn fail(self, error: Error) {
        let error = error.in_call(&self.method);
        self.resolve(Err(error));
    }
}

/// A call sent and waiting for its reply.
struct Pending {
    waiting: Waiting,
    /// The deadline its engine keeps, re-armed if the link drops and the call
    /// is held for a new link.
    engine_keeps: Option<ActiveDeadline>,
    again: Option<Again>,
}

/// A call queued behind the engine's cap or about to be sent.
struct Held {
    waiting: Waiting,
    on_sent: Option<oneshot::Sender<()>>,
    /// The credits it is granted once sent, if any.
    credits: Option<u32>,
    streams_itself: bool,
}

/// The Connection's calls, sent and queued, their deadlines and the
/// write queue they are written through.
struct Calls {
    writes: WriteQueue,
    admission: Admission,
    in_flight: InFlight,
    /// Resolved `timeout.*` settings from the last `hello`, keyed by setting
    /// name.
    timeouts: BTreeMap<String, SettingLimit>,
    /// The calls sent and waiting for their reply.
    pending: BTreeMap<i64, Pending>,
    /// The calls queued behind the cap, in order of admission.
    queued: BTreeMap<Ticket, Held>,
    deadlines: DelayQueue<Ticket>,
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
            in_flight: InFlight::on_link(None),
            timeouts: BTreeMap::new(),
            pending: BTreeMap::new(),
            queued: BTreeMap::new(),
            deadlines: DelayQueue::new(),
            relinking: None,
            instance: None,
        }
    }

    /// Acts on `command`: false once the Connection is to end.
    fn command(&mut self, command: Option<Command>) -> bool {
        match command {
            Some(Command::Call(call, timeout)) => self.take(call, timeout),
            Some(Command::Notify(frame, id, credits)) => self.notify(frame, id, credits),
            Some(Command::Cancel(ticket, frame)) => self.cancel_call(ticket, frame),
            Some(Command::Greeted { cap, timeouts }) => {
                self.set_timeouts(timeouts);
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

    fn set_timeouts(&mut self, timeouts: Vec<SettingLimit>) {
        self.timeouts = timeouts
            .into_iter()
            .map(|limit| (limit.key.clone(), limit))
            .collect();
    }

    fn resolve_deadline(&self, timeout: Deadline, started_at: Instant) -> Option<ActiveDeadline> {
        match timeout {
            Deadline::Client(after) => {
                let expires_at = started_at.checked_add(after)?;
                Some(ActiveDeadline {
                    limit: SettingLimit {
                        key: WIRE_TIMEOUT.to_owned(),
                        value: Value::from(wire_millis(after)),
                        layer: SettingsLayer::Run,
                        origin: Some(RunOrigin::Argument),
                    },
                    after,
                    own: true,
                    kept_by: KeptBy::Client,
                    started_at,
                    expires_at,
                })
            }
            Deadline::ExplicitEngine { setting, after } => {
                let expires_at = started_at.checked_add(after)?;
                Some(ActiveDeadline {
                    limit: SettingLimit {
                        key: setting.to_owned(),
                        value: Value::from(wire_millis(after)),
                        layer: SettingsLayer::Run,
                        origin: Some(RunOrigin::Argument),
                    },
                    after,
                    own: true,
                    kept_by: KeptBy::Engine,
                    started_at,
                    expires_at,
                })
            }
            Deadline::ResolvedSetting(key) => {
                let limit = self.timeouts.get(key)?;
                let millis = limit.value.as_u64().filter(|&value| value >= 1)?;
                let after = Duration::from_millis(millis);
                let expires_at = started_at.checked_add(after)?;
                Some(ActiveDeadline {
                    limit: limit.clone(),
                    after,
                    own: false,
                    kept_by: KeptBy::Engine,
                    started_at,
                    expires_at,
                })
            }
        }
    }

    /// The Connection's runtime owns timers even for callers running
    /// outside Tokio.
    fn take(&mut self, mut held: Held, timeout: Option<Deadline>) {
        let ticket = held.waiting.permit.ticket;
        let started_at = now();
        held.waiting.deadline = timeout
            .and_then(|deadline| self.resolve_deadline(deadline, started_at))
            .map(|deadline| {
                (
                    self.deadlines.insert_at(ticket, deadline.expires_at),
                    deadline,
                )
            });
        if self.queued.is_empty() && self.in_flight.has_place() {
            self.dispatch(held, false);
        } else {
            self.queued.insert(ticket, held);
        }
    }

    /// Transfer the call to the writer unless its caller already left or its
    /// queued deadline already passed.
    fn dispatch(&mut self, held: Held, was_queued: bool) {
        let id = held.waiting.permit.ticket.id;
        if held
            .waiting
            .notified
            .as_ref()
            .is_some_and(mpsc::Sender::is_closed)
        {
            self.stop_timer(held.waiting.timer_key());
            return;
        }
        let dispatched_at = now();
        if was_queued
            && let Some((_, deadline)) = held.waiting.deadline.as_ref()
            && dispatched_at >= deadline.expires_at
        {
            self.fail_queued_deadline(
                held,
                dispatched_at,
                "a queued call timed out before dispatch",
            );
            return;
        }
        let Some(Frames {
            mut line,
            notes,
            mut again,
        }) = self.admission.dispatch(id)
        else {
            self.stop_timer(held.waiting.timer_key());
            return;
        };
        let id_heard = again.is_some();
        if !id_heard && was_queued {
            apply_queued_wire_timeout(
                &mut line,
                held.waiting.deadline.as_ref().map(|(_, deadline)| deadline),
                dispatched_at,
            );
        }
        if !id_heard && self.relinking.is_some() {
            again = Again::of(&held.waiting.method, line.line(), held.streams_itself);
        }
        if self.writes.send_frame(line).is_err() {
            self.stop_timer(held.waiting.timer_key());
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
        waiting.deadline = waiting
            .deadline
            .and_then(|(key, deadline)| match deadline.kept_by {
                KeptBy::Client => Some((key, deadline)),
                KeptBy::Engine => {
                    engine_keeps = Some(deadline);
                    self.deadlines.remove(&key);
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
                again,
            },
        );
    }

    /// Cancels `held`'s timer and fails it with the unsent deadline error for
    /// the current link state (`relink_timed_out` while `Holding`, else
    /// `queue_timed_out`).
    fn fail_queued_deadline(&mut self, mut held: Held, expired_at: Instant, message: &'static str) {
        let Some((key, deadline)) = held.waiting.deadline.take() else {
            return;
        };
        self.stop_timer(Some(key));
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
            self.dispatch(held, true);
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
                let (_, deadline) = held.waiting.deadline.as_ref()?;
                (current >= deadline.expires_at).then_some(ticket)
            })
            .collect();
        for ticket in expired {
            if let Some(mut held) = self.queued.remove(&ticket) {
                let Some((key, deadline)) = held.waiting.deadline.take() else {
                    continue;
                };
                self.stop_timer(Some(key));
                let elapsed_ms = elapsed_millis(deadline.started_at, current);
                tracing::debug!(
                    target: logging::CLIENT,
                    id = ticket.id,
                    "a held call timed out before draining"
                );
                held.waiting.fail(if self.in_flight.holding() {
                    Error::relink_timed_out(deadline.limit, elapsed_ms)
                } else {
                    Error::queue_timed_out(deadline.limit, elapsed_ms)
                });
            }
        }
    }

    /// A newly greeted link has no calls in flight yet.
    fn cap(&mut self, cap: Option<NonZeroU64>) {
        self.in_flight = InFlight::on_link(cap);
        self.drain();
    }

    /// Stops the timer `key` of a call no longer waiting on it, if any.
    fn stop_timer(&mut self, key: Option<Key>) {
        if let Some(key) = key {
            self.deadlines.remove(&key);
        }
    }

    /// Waits for the next call whose deadline passed, or answers `None` when
    /// no call currently has a deadline.
    async fn next_expired(&mut self) -> Option<Ticket> {
        poll_fn(|context| self.deadlines.poll_expired(context))
            .await
            .map(tokio_util::time::delay_queue::Expired::into_inner)
    }

    /// Fails the call whose deadline passed: one queued with that
    /// deadline, never sent on the link it waits for, and one sent with the
    /// Client's timeout, cancelled when the engine cancels it.
    fn expire(&mut self, ticket: Ticket) {
        let id = ticket.id;
        if let Some(mut held) = self.queued.remove(&ticket) {
            tracing::debug!(target: logging::CLIENT, id, "a queued call timed out");
            let (_, deadline) = held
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
            self.send(&cancelled(ticket.id));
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
            self.stop_timer(held.waiting.timer_key());
            return;
        }
        if let Some(sent) = self.pending.remove(&id) {
            self.stop_timer(sent.waiting.timer_key());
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
        if let Some(line) = encoded(notification) {
            let _closed = self.writes.send(line);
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
            self.stop_timer(call.waiting.timer_key());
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
            self.stop_timer(call.waiting.timer_key());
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
            Some(id) = calls.next_expired() => {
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
