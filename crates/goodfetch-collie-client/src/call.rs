//! The builders every call goes through (spec #606, ADR 0099): a [`Call`]
//! waits for its reply and takes `.timeout(d)` or `.no_timeout()`; a
//! [`Query`] asks what the engine answers at once and takes no timeout.
//! Each holds its typed params, `P`, until it is sent, so the members the
//! catalog gives a handle set their options on them; awaiting either only
//! exchanges messages with the Connection's runtime, so it runs on any
//! executor (ADR 0081). Dropping the future once its call is sent cancels
//! the call with `$/cancel`, without waiting, when the catalog says the
//! call is cancellable (ADR 0080).

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::entries;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::page::PageAttempt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::error::Error;
use crate::redirect::RedirectSlot;
pub use crate::rpc::DispatchEvidence;
use crate::rpc::{CallId, Deadline, Outgoing, OutgoingParams, Sender};
use crate::trace_context::{self, TraceContext};

/// A call's reply, as `.await` gives it.
pub type Reply<T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'static>>;

/// How a call reads its reply's JSON: as its result type, then through
/// what [`Call::map`] adds.
type Read<T> = Box<dyn FnOnce(Value) -> Result<T, Error> + Send + 'static>;

/// What the handle a call came from notes of its reply's JSON before the
/// caller reads it: a Run notes that it ended.
pub(crate) type Note = Box<dyn FnOnce(&Value) + Send + 'static>;

/// What answers a call before it is sent, so that it is not: a close of a
/// value already closed answers at once.
type Settled = Box<dyn FnOnce() -> Option<Value> + Send + 'static>;

/// The name of the params member an operation's own `timeout` travels in
/// (ADR 0080).
pub(crate) use crate::rpc::WIRE_TIMEOUT;

/// The deadline of a call's `timeout` that the Client keeps, until the
/// reply, for an operation that takes no `timeout` of its own.
pub(crate) fn kept_by_client(after: Duration) -> Deadline {
    Deadline::Client(after)
}

/// How a [`Call`]'s wire `timeout` parameter and queue deadline are derived.
#[derive(Clone, Copy, Debug)]
enum WireTimeout {
    /// Operation takes no wire `timeout` of its own.
    None,
    /// Typed operation whose wire `timeout` maps to this catalog setting,
    /// written to `params["timeout"]` when set and resolved from
    /// `hello.timeouts` when left at [`Timeout::Default`].
    Setting(&'static str),
    /// Raw call whose `params["timeout"]` already carries a positive integer
    /// wait in milliseconds; bounds queued wait without mutating `params`
    /// upfront.
    RawParam(Duration),
}

/// How long a call waits for its reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Timeout {
    /// The engine's default for an operation that takes its own `timeout`;
    /// for any other, as long as the Connection lasts, until the
    /// Connection takes a scope's default (spec #606).
    Default,
    /// As long as the Connection lasts.
    Off,
    /// At most this long.
    After(Duration),
}

/// What runs after a call's reply (or error) arrives, such as streaming a
/// Daemon Run's Response recording when `run.finish`, `run.stop`, or
/// `run.abort` ends the Run (ADRs 0105 and 0116).
pub(crate) type After = Box<
    dyn FnOnce(Result<Value, Error>) -> Pin<Box<dyn Future<Output = Result<Value, Error>> + Send>>
        + Send
        + 'static,
>;

/// Companion work polled concurrently while a [`Call`] awaits its reply once
/// the request has been written to the connection.
type WhileWaiting =
    Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> + Send + 'static>;

/// A call that waits for its reply, `T`, with its params, `P`. Nothing is
/// sent until it is awaited, and dropping the future once a cancellable
/// call is sent cancels it with `$/cancel`, without waiting (ADR 0080).
///
/// The Connection sends at most the engine's `max_calls_in_flight` calls at
/// once and queues the rest in admission order; calls past the Connection's
/// own `connection.max_pending_calls` or `connection.max_queued_write_bytes`
/// fail at once with `connection_overloaded` before reaching the engine.
/// While a call waits behind `max_calls_in_flight`, its timeout bounds that
/// queued wait: either the caller's explicit `.timeout(d)` (whose queued
/// time is subtracted from the wire `timeout` on first dispatch, floored at
/// 1 ms) or, when left at default on an operation with a wire timeout
/// setting, the resolved setting from `hello.timeouts`. Run-opening
/// operations (`run.start`, `recipe.start`, `catalog_run.start`,
/// `crawl.start`) treat `timeout` as `timeout.run`, the Run's lifetime,
/// rather than a queued-call wait deadline.
#[must_use = "a call is sent only when it is awaited"]
pub struct Call<T, P = Value> {
    request: Request<P>,
    timeout: Timeout,
    /// How the operation's own wire `timeout`, if any, is carried and bounded
    /// (ADR 0080).
    wire: WireTimeout,
    /// The crawl attempt `(crawl_request_id, lease_epoch)` bound to a
    /// handler's page-opening call (`session.new_page`, `run.new_page`).
    attempt: Option<PageAttempt>,
    read: Read<T>,
    after: Option<After>,
    while_waiting: Option<WhileWaiting>,
}

impl<T: DeserializeOwned, P> Call<T, P> {
    /// The call of `method` with `params` over `sender`, its reply read
    /// as `T`.
    pub(crate) fn new(
        sender: Sender,
        redirect: RedirectSlot,
        method: &str,
        params: Result<P, Error>,
    ) -> Self {
        Self {
            request: Request::new(sender, redirect, method, params),
            timeout: Timeout::Default,
            wire: WireTimeout::None,
            attempt: None,
            read: read(),
            after: None,
            while_waiting: None,
        }
    }
}

impl<T, P> Call<T, P> {
    /// Fails the call if its reply has not come within `timeout`: with
    /// `deadline_exceeded`, or with the engine's `deadline_exceeded` for an
    /// operation that takes its own `timeout`. A cancellable call the
    /// client's own timer ends is cancelled with `$/cancel`, as a dropped
    /// one is (ADR 0080). A reply that comes later changes nothing.
    ///
    /// A call still queued behind the engine's `max_calls_in_flight` cap
    /// when its deadline passes is never sent, and fails with
    /// `deadline_exceeded` whose `waited_for` is `calls_in_flight` (or
    /// `hello` while a remote Daemon's Connection is reconnecting); when a
    /// queued call with an explicit wire `timeout` is first dispatched, the
    /// queued wait is subtracted from the wire `timeout` (floored at 1 ms).
    /// Leaving `.timeout(...)` unset on a typed operation with a wire
    /// timeout setting bounds queued wait by the setting resolved in
    /// `hello.timeouts`.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Timeout::After(timeout);
        self
    }

    /// Waits for the reply as long as the Connection lasts, disarming both
    /// any queued-wait deadline (including one resolved from
    /// `hello.timeouts`) and, for wire-timeout operations, sending
    /// `timeout: null`.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = Timeout::Off;
        self
    }

    /// Suppresses automatic transport replay on reconnect (ADR 0081): used by
    /// selected starts and selected stops so a dropped link preserves explicit
    /// uncertainty instead of replaying the request.
    #[doc(hidden)]
    pub fn no_resend(mut self) -> Self {
        self.request.set_no_resend();
        self
    }

    /// Sends the call's timeout as the operation's own `timeout` member,
    /// that of `setting`, rather than keeping a timer of the client's (ADR
    /// 0080); until the call is sent, it bounds its wait for a place among
    /// the engine's calls in flight.
    #[doc(hidden)]
    pub fn wire_timeout(mut self, setting: &'static str) -> Self {
        self.wire = WireTimeout::Setting(setting);
        self
    }

    /// Bounds queued wait for a raw call whose `params["timeout"]` already
    /// carries a positive integer timeout without mutating `params` upfront.
    pub(crate) fn raw_wire_deadline(mut self, after: Duration) -> Self {
        self.wire = WireTimeout::RawParam(after);
        self
    }

    /// Sends `attempt` as the operation's `attempt` member on page-opening
    /// calls made from a crawl handler's Session (`session.new_page` /
    /// `run.new_page`).
    pub(crate) fn wire_attempt(mut self, attempt: PageAttempt) -> Self {
        self.attempt = Some(attempt);
        self
    }

    /// Changes the params before they are sent: an option's builder
    /// method.
    pub(crate) fn edit(mut self, edit: impl FnOnce(&mut P)) -> Self {
        self.request.edit(edit);
        self
    }

    /// Changes the params before they are sent, or fails the call with the
    /// error `edit` returns, which it then answers without sending: an
    /// option's builder method that checks its value, as `settings` does.
    pub(crate) fn try_edit(mut self, edit: impl FnOnce(&mut P) -> Result<(), Error>) -> Self {
        self.request.try_edit(edit);
        self
    }

    /// Runs `note` with the reply's JSON once it has come.
    pub(crate) fn note(mut self, note: impl FnOnce(&Value) + Send + 'static) -> Self {
        self.request.set_note(note);
        self
    }

    /// Runs `settled` when the call is awaited, before anything is sent:
    /// the JSON it returns is the call's reply, and the call is not sent.
    pub(crate) fn settled(
        mut self,
        settled: impl FnOnce() -> Option<Value> + Send + 'static,
    ) -> Self {
        self.request.set_settled(settled);
        self
    }

    /// Runs `after` asynchronously once the call has been answered or failed.
    pub(crate) fn on_settled(mut self, after: After) -> Self {
        self.after = Some(after);
        self
    }

    /// Attaches authoritative Connection dispatch evidence updated
    /// synchronously when RPC admission transitions this call from queued to
    /// sent (ADR 0081).
    pub(crate) fn record_dispatch(mut self, evidence: DispatchEvidence) -> Self {
        self.request.set_dispatch_evidence(evidence);
        self
    }

    /// Polls the future returned by `start` once the request has been written
    /// to the connection, stopping as soon as the call's reply arrives or the
    /// call is dropped. Nothing runs unless the call is awaited.
    #[doc(hidden)]
    pub fn while_waiting<F>(mut self, start: impl FnOnce() -> F + Send + 'static) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.while_waiting = Some(Box::new(move || Box::pin(start())));
        self
    }

    /// The call whose reply is `map` of this one's: an opener's handle, or
    /// the one property of a result (issue 2517).
    pub(crate) fn map<U>(self, map: impl FnOnce(T) -> U + Send + 'static) -> Call<U, P>
    where
        T: 'static,
    {
        let read = self.read;
        Call {
            request: self.request,
            timeout: self.timeout,
            wire: self.wire,
            attempt: self.attempt,
            read: Box::new(move |value| read(value).map(map)),
            after: self.after,
            while_waiting: self.while_waiting,
        }
    }

    /// The call whose reply is `map` of this one's, or fails with the error
    /// `map` returns: a value the program's own type reads.
    pub(crate) fn try_map<U>(
        self,
        map: impl FnOnce(T) -> Result<U, Error> + Send + 'static,
    ) -> Call<U, P>
    where
        T: 'static,
    {
        let read = self.read;
        Call {
            request: self.request,
            timeout: self.timeout,
            wire: self.wire,
            attempt: self.attempt,
            read: Box::new(move |value| read(value).and_then(map)),
            after: self.after,
            while_waiting: self.while_waiting,
        }
    }
}

impl<T: Send + 'static, P: Serialize + Send + 'static> IntoFuture for Call<T, P> {
    type Output = Result<T, Error>;
    type IntoFuture = Reply<T>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            request,
            timeout,
            wire,
            attempt,
            read,
            after,
            while_waiting,
        } = self;
        let deadline = match (timeout, wire) {
            (Timeout::After(after), WireTimeout::None) => Some(kept_by_client(after)),
            // A zero timeout the engine refuses, so the call waits in the
            // queue unbounded and is sent in its turn to hear the refusal.
            (Timeout::After(after), WireTimeout::Setting(setting)) if !after.is_zero() => {
                Some(Deadline::ExplicitEngine { setting, after })
            }
            (Timeout::Default, WireTimeout::Setting(setting)) => {
                Some(Deadline::ResolvedSetting(setting))
            }
            (Timeout::Default, WireTimeout::RawParam(after)) => Some(Deadline::ExplicitEngine {
                setting: WIRE_TIMEOUT,
                after,
            }),
            _ => None,
        };
        let sent = request.send_into_future(
            deadline,
            move |params| {
                if matches!(wire, WireTimeout::Setting(_)) {
                    set_wire_timeout(params, timeout);
                }
                if let Some(attempt) = &attempt {
                    set_wire_attempt(params, attempt);
                }
            },
            while_waiting,
        );
        Box::pin(async move {
            let outcome = sent.await;
            let reply = match after {
                Some(hook) => hook(outcome).await?,
                None => outcome?,
            };
            read(reply)
        })
    }
}

/// A question the engine answers at once, `T`, with its params, `P`,
/// without waiting on a page, a network or anything else, so it takes no
/// timeout. Nothing is sent until it is awaited, and dropping the future
/// once a cancellable query is sent cancels it with `$/cancel`, without
/// waiting.
#[must_use = "a query is sent only when it is awaited"]
pub struct Query<T, P = Value> {
    request: Request<P>,
    read: Read<T>,
}

impl<T: DeserializeOwned, P> Query<T, P> {
    /// The query of `method` with `params` over `sender`, its answer read
    /// as `T`.
    pub(crate) fn new(
        sender: Sender,
        redirect: RedirectSlot,
        method: &str,
        params: Result<P, Error>,
    ) -> Self {
        Self {
            request: Request::new(sender, redirect, method, params),
            read: read(),
        }
    }
}

impl<T, P> Query<T, P> {
    /// Changes the params before they are sent: an option's builder
    /// method, as `config.explain`'s `keys`.
    pub(crate) fn edit(mut self, edit: impl FnOnce(&mut P)) -> Self {
        self.request.edit(edit);
        self
    }

    /// The query whose answer is `map` of this one's: the one property of
    /// a result (issue 2517).
    pub(crate) fn map<U>(self, map: impl FnOnce(T) -> U + Send + 'static) -> Query<U, P>
    where
        T: 'static,
    {
        let read = self.read;
        Query {
            request: self.request,
            read: Box::new(move |value| read(value).map(map)),
        }
    }
}

impl<T: 'static, P> Query<T, P> {
    /// The query whose answer is `map` of this one's, or the error `map`
    /// fails with: a read whose values a program's type reads.
    pub(crate) fn try_map<U>(
        self,
        map: impl FnOnce(T) -> Result<U, Error> + Send + 'static,
    ) -> Query<U, P> {
        let read = self.read;
        Query {
            request: self.request,
            read: Box::new(move |value| read(value).and_then(map)),
        }
    }
}

impl<T: Send + 'static, P: Serialize + Send + 'static> IntoFuture for Query<T, P> {
    type Output = Result<T, Error>;
    type IntoFuture = Reply<T>;

    fn into_future(self) -> Self::IntoFuture {
        let Self { request, read } = self;
        let sent = request.send_into_future(None, |_| (), None);
        Box::pin(async move { read(sent.await?) })
    }
}

/// What a call or a query sends.
struct Request<P> {
    sender: Sender,
    redirect: RedirectSlot,
    method: Arc<str>,
    params: Result<P, Error>,
    note: Option<Note>,
    settled: Option<Settled>,
    dispatched: Option<DispatchEvidence>,
    resend: bool,
}

impl<P> Request<P> {
    fn new(sender: Sender, redirect: RedirectSlot, method: &str, params: Result<P, Error>) -> Self {
        Self {
            sender,
            redirect,
            method: Arc::from(method),
            params,
            note: None,
            settled: None,
            dispatched: None,
            resend: true,
        }
    }

    fn set_no_resend(&mut self) {
        self.resend = false;
    }

    fn set_dispatch_evidence(&mut self, evidence: DispatchEvidence) {
        self.dispatched = Some(evidence);
    }

    fn edit(&mut self, edit: impl FnOnce(&mut P)) {
        if let Ok(params) = &mut self.params {
            edit(params);
        }
    }

    fn try_edit(&mut self, edit: impl FnOnce(&mut P) -> Result<(), Error>) {
        if let Ok(params) = &mut self.params
            && let Err(error) = edit(params)
        {
            self.params = Err(error);
        }
    }

    fn set_note(&mut self, note: impl FnOnce(&Value) + Send + 'static) {
        self.note = Some(Box::new(note));
    }

    fn set_settled(&mut self, settled: impl FnOnce() -> Option<Value> + Send + 'static) {
        self.settled = Some(Box::new(settled));
    }
}

impl<P: Serialize + Send + 'static> Request<P> {
    /// Captures the calling thread's Trace context synchronously and returns
    /// the future that sends the request (ADR 0132).
    fn send_into_future(
        self,
        timeout: Option<Deadline>,
        edit: impl FnOnce(&mut Value) + Send + 'static,
        while_waiting: Option<WhileWaiting>,
    ) -> impl Future<Output = Result<Value, Error>> + Send + 'static {
        let trace_context = self.sender.trace_context();
        self.send(trace_context, timeout, edit, while_waiting)
    }
}

impl<P: Serialize> Request<P> {
    /// Sends the request, its params as JSON once `edit` changed them,
    /// carrying `trace_context`, the Trace context its caller had, and
    /// answers its reply's JSON once the handle noted it; it fails past
    /// `timeout`, queued or, when the Client keeps it, sent. A request its
    /// handle settles first is not sent, and one dropped before its reply
    /// is cancelled: never sent while queued, and once sent, cancelled
    /// with `$/cancel` when the engine cancels it.
    async fn send(
        self,
        trace_context: Option<TraceContext>,
        timeout: Option<Deadline>,
        edit: impl FnOnce(&mut Value),
        while_waiting: Option<WhileWaiting>,
    ) -> Result<Value, Error> {
        self.sender
            .ensure_opener()
            .map_err(|forked| forked.in_call(&self.method))?;
        if let Some(answer) = self.settled.and_then(|settled| settled()) {
            return Ok(answer);
        }
        // A value closed before the call fails it headed by the call, as the
        // Connection's own end does (ADR 0079's note of 2026-11-19).
        let params = self.params.map_err(|error| error.in_call(&self.method))?;
        let mut params = serde_json::to_value(params).map_err(Error::shape)?;
        edit(&mut params);
        trace_context::carry(&mut params, trace_context);
        let (reply, replied) = oneshot::channel();
        let (call_method, call_params, redirect_saved) = if self.redirect.is_enabled() {
            let shared = Arc::new(params);
            (
                Arc::clone(&self.method),
                OutgoingParams::Shared(Arc::clone(&shared)),
                Some((self.method, shared)),
            )
        } else {
            (self.method, OutgoingParams::Owned(params), None)
        };
        let engine_cancels = cancellable(&call_method);
        let (on_sent, sent_rx) = if while_waiting.is_some() {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let call = Outgoing {
            method: call_method,
            params: call_params,
            timeout,
            reply,
            notified: None,
            on_sent,
            dispatched: self.dispatched,
            streams_itself: false,
            resend: self.resend,
        };
        let mut waiting = Waiting {
            call: self.sender.call_noted(call, engine_cancels),
            sender: self.sender.clone(),
            replied: false,
        };
        let replied = match (while_waiting, sent_rx) {
            (Some(start), Some(sent_rx)) => {
                let mut replied = std::pin::pin!(replied);
                let companion = async move {
                    if sent_rx.await.is_ok() {
                        start().await;
                    }
                };
                tokio::select! {
                    biased;
                    reply = &mut replied => reply,
                    () = companion => replied.await,
                }
            }
            _ => replied.await,
        };
        waiting.replied = true;
        let result = match replied.map_err(|_| Error::closed())? {
            Ok(value) => value,
            Err(failure)
                if failure.error.code() == ErrorCode::RUN_MOVED
                    && let Some(advertise_url) = failure
                        .error
                        .detail_text("advertise_url")
                        .map(str::to_owned)
                    && let Some((method, shared)) = redirect_saved =>
            {
                self.redirect
                    .follow_once(crate::redirect::FollowOnceRequest {
                        advertise_url: &advertise_url,
                        method,
                        params: OutgoingParams::Shared(shared),
                        timeout,
                        first_dispatched_timeout_ms: failure.first_dispatched_timeout_ms,
                        client_expires_at: failure.client_expires_at,
                        engine_cancels,
                        resend: self.resend,
                        original: failure.error,
                    })
                    .await?
            }
            Err(failure) => return Err(failure.error),
        };
        if let Some(note) = self.note {
            note(&result);
        }
        Ok(result)
    }
}

/// Whether the catalog says a Client may cancel a call of `method` in
/// flight; the engine ignores `$/cancel` for any other call, including one
/// of a method the catalog does not know.
pub(crate) fn cancellable(method: &str) -> bool {
    entries::operations_of(Product::Foxhound)
        .any(|operation| operation.name == method && operation.cancellable)
}

/// A call its caller waits on: dropped before its reply, as when the
/// caller drops the call's future, it cancels the call without waiting,
/// so that one still queued is never sent and one sent gets `$/cancel`
/// when the engine cancels it (ADR 0080).
pub(crate) struct Waiting {
    pub(crate) sender: Sender,
    pub(crate) call: CallId,
    pub(crate) replied: bool,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if !self.replied {
            self.sender.cancel_call(&self.call);
        }
    }
}

/// Reads a reply's JSON as `T`.
fn read<T: DeserializeOwned>() -> Read<T> {
    Box::new(|value| serde_json::from_value(value).map_err(Error::shape))
}

/// Sets the operation's own `timeout` in `params` (ADR 0080): the engine's
/// default leaves it out, no timeout sends it null, and a duration sends
/// it in milliseconds, rounded up.
pub(crate) fn set_wire_timeout(params: &mut Value, timeout: Timeout) {
    let Value::Object(members) = params else {
        return;
    };
    match timeout {
        Timeout::Default => {
            members.remove(WIRE_TIMEOUT);
        }
        Timeout::Off => {
            members.insert(WIRE_TIMEOUT.to_owned(), Value::Null);
        }
        Timeout::After(after) => {
            members.insert(WIRE_TIMEOUT.to_owned(), Value::from(wire_millis(after)));
        }
    }
}

/// Sets the handler's `attempt` pair in `params` when absent.
fn set_wire_attempt(params: &mut Value, attempt: &PageAttempt) {
    let Value::Object(members) = params else {
        return;
    };
    if !members.contains_key("attempt")
        && let Ok(value) = serde_json::to_value(attempt)
    {
        members.insert("attempt".to_owned(), value);
    }
}

/// A duration in whole milliseconds, rounded up, as a timeout is sent and
/// reported, and a duration Setting too.
pub(crate) use goodfetch_protocol::catalog::wire_millis;

/// C-SEND-SYNC: a call and a query, and the futures they become, move
/// between threads and outlive the borrow that made them.
const _: () = {
    const fn send_static<T: Send + 'static>() {}
    send_static::<Call<Value>>();
    send_static::<Query<Value>>();
    send_static::<Reply<Value>>();
};
