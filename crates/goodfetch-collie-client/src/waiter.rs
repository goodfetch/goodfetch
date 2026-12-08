//! App-state waiters (ADRs 0080 and 0081): a [`Waiter`] arms its wait on the
//! engine before driving a triggering action through [`Waiter::during`], so a
//! response or event an action triggers can never arrive before its waiter.
//! A waiter can also be awaited alone, filtered with [`Waiter::matching`],
//! and bounded with [`Waiter::timeout`] or [`Waiter::no_timeout`]. Dropping a
//! waiter's future once sent cancels the wait with `$/cancel` without waiting.

use std::future::IntoFuture;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::ErrorCodeDefinition;
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails, WaitedFor};
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::settings::{
    RunOrigin, SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer, TIMEOUT_WAIT,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::call::{
    Reply, Timeout, Waiting, cancellable, kept_by_client, set_wire_timeout, wire_millis,
};
use crate::error::Error;
use crate::event_stream::EventStream;
use crate::redirect::RedirectSlot;
use crate::rpc::{Deadline, KeptBy, Outgoing, OutgoingParams, Sender};
use crate::trace_context::{self, TraceContext};

/// What a refused wait `timeout` tells its program to give instead.
const TIMEOUT_FIX: &str = "give at least 1 ms, or `.no_timeout()` for no timeout";

/// How a waiter reads its reply's JSON; repeatable for [`Waiter::matching`].
type Read<T> = Arc<dyn Fn(Value) -> Result<T, Error> + Send + Sync + 'static>;

/// A client-side predicate filtering awaited values (ADR 0081).
type Predicate<T> = Arc<dyn Fn(&T) -> bool + Send + Sync + 'static>;

/// Opens the underlying event stream once an event waiter is driven, firing
/// `on_sent` right after the `page.on` request is enqueued on the wire.
type OpenEvent<T> = Box<dyn FnOnce(Option<oneshot::Sender<()>>) -> EventStream<T> + Send + 'static>;

/// An app-state wait returning `T`, armed on the engine before any trigger
/// passed to [`Waiter::during`] begins (ADR 0080). Can also be awaited alone
/// through [`IntoFuture`]; dropping the future cancels the wait with
/// `$/cancel` without waiting.
#[must_use = "a waiter is sent only when awaited or driven with `.during(...)`"]
pub struct Waiter<T, P = Value> {
    kind: Kind<T, P>,
    timeout: Timeout,
    predicate: Option<Predicate<T>>,
}

enum Kind<T, P> {
    Call(CallWaiter<T, P>),
    Event(EventWaiter<T>),
}

struct CallWaiter<T, P> {
    sender: Sender,
    redirect: RedirectSlot,
    handle: Handle,
    method: Arc<str>,
    params: Result<P, Error>,
    wire: Option<&'static str>,
    read: Read<T>,
}

struct EventWaiter<T> {
    handle: Handle,
    event_name: &'static str,
    open: OpenEvent<T>,
}

impl<T: DeserializeOwned + Send + 'static, P> Waiter<T, P> {
    /// A catalog waiter of `method` with `params` over `sender`, its reply
    /// read as `T`.
    pub(crate) fn call(
        sender: Sender,
        redirect: RedirectSlot,
        handle: Handle,
        method: &str,
        params: Result<P, Error>,
    ) -> Self {
        Self {
            kind: Kind::Call(CallWaiter {
                sender,
                redirect,
                handle,
                method: Arc::from(method),
                params,
                wire: None,
                read: Arc::new(|value| serde_json::from_value(value).map_err(Error::shape)),
            }),
            timeout: Timeout::Default,
            predicate: None,
        }
    }
}

impl<T: Send + 'static> Waiter<T, Value> {
    /// An event waiter backed by a `page.on` stream, opened when driven.
    pub(crate) fn event(
        handle: Handle,
        event_name: &'static str,
        open: impl FnOnce(Option<oneshot::Sender<()>>) -> EventStream<T> + Send + 'static,
    ) -> Self {
        Self {
            kind: Kind::Event(EventWaiter {
                handle,
                event_name,
                open: Box::new(open),
            }),
            timeout: Timeout::Default,
            predicate: None,
        }
    }
}

impl<T, P> Waiter<T, P> {
    /// Fails the wait if its condition has not been met within `timeout`
    /// (`deadline_exceeded`, ADR 0080). A zero duration fails with
    /// `setting_invalid` naming `.no_timeout()`.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Timeout::After(timeout);
        self
    }

    /// Waits without a timeout of its own; an enclosing timeout and the
    /// lifetime of the page or Connection still apply (ADR 0080).
    pub fn no_timeout(mut self) -> Self {
        self.timeout = Timeout::Off;
        self
    }

    /// Keeps only values for which `predicate` returns `true` (ADR 0081).
    /// Chaining multiple `.matching(...)` calls requires every predicate to
    /// hold.
    pub fn matching(mut self, predicate: impl Fn(&T) -> bool + Send + Sync + 'static) -> Self
    where
        T: 'static,
    {
        let next: Predicate<T> = Arc::new(predicate);
        self.predicate = Some(match self.predicate {
            Some(prev) => Arc::new(move |value| prev(value) && next(value)),
            None => next,
        });
        self
    }

    /// Sends the waiter's timeout as the operation's own `timeout` member,
    /// that of `setting`, rather than keeping a client-side timer alone.
    #[doc(hidden)]
    pub fn wire_timeout(mut self, setting: &'static str) -> Self {
        if let Kind::Call(call) = &mut self.kind {
            call.wire = Some(setting);
        }
        self
    }

    /// Changes the params before they are sent: an option's builder method.
    pub(crate) fn edit(mut self, edit: impl FnOnce(&mut P)) -> Self {
        if let Kind::Call(call) = &mut self.kind
            && let Ok(params) = &mut call.params
        {
            edit(params);
        }
        self
    }

    /// Changes the params before they are sent, or fails the waiter with the
    /// error `edit` returns.
    #[expect(
        dead_code,
        reason = "used by generated scope-setting setters if a waiter ever takes settings"
    )]
    pub(crate) fn try_edit(mut self, edit: impl FnOnce(&mut P) -> Result<(), Error>) -> Self {
        if let Kind::Call(call) = &mut self.kind
            && let Ok(params) = &mut call.params
            && let Err(error) = edit(params)
        {
            call.params = Err(error);
        }
        self
    }

    /// Maps the waiter's output through `map`.
    pub(crate) fn map<U>(self, map: impl Fn(T) -> U + Send + Sync + 'static) -> Waiter<U, P>
    where
        T: 'static,
        U: 'static,
    {
        let map = Arc::new(map);
        let kind = match self.kind {
            Kind::Call(call) => {
                let read = call.read;
                let mapper = Arc::clone(&map);
                Kind::Call(CallWaiter {
                    sender: call.sender,
                    redirect: call.redirect,
                    handle: call.handle,
                    method: call.method,
                    params: call.params,
                    wire: call.wire,
                    read: Arc::new(move |value| read(value).map(&*mapper)),
                })
            }
            Kind::Event(event) => {
                let open = event.open;
                let mapper = Arc::clone(&map);
                Kind::Event(EventWaiter {
                    handle: event.handle,
                    event_name: event.event_name,
                    open: Box::new(move |on_sent| open(on_sent).map(move |item| mapper(item))),
                })
            }
        };
        Waiter {
            kind,
            timeout: self.timeout,
            predicate: None,
        }
    }
}

impl<T: Send + 'static, P: Serialize + Send + 'static> Waiter<T, P> {
    /// Arms this waiter on the wire first, then drives `action` concurrently
    /// with waiting and returns both outcomes `(waited, acted)` (ADR 0080).
    ///
    /// If either the waiter or `action` fails, the other is cancelled by
    /// dropping its future (sending `$/cancel` without waiting) and the error
    /// is returned.
    ///
    /// # Errors
    ///
    /// Any error returned by the waiter (`deadline_exceeded`, `closed`,
    /// `setting_invalid`, engine errors) or by `action`.
    pub async fn during<A, R>(self, action: A) -> Result<(T, R), Error>
    where
        A: IntoFuture<Output = Result<R, Error>>,
    {
        let (armed_tx, armed_rx) = oneshot::channel();
        let mut waiter = std::pin::pin!(self.run(Some(armed_tx)));

        // Phase 1: drive the waiter until its request is enqueued on the wire.
        let early = tokio::select! {
            biased;
            res = &mut waiter => Some(res?),
            _ = armed_rx => None,
        };
        if let Some(waited) = early {
            let acted = action.into_future().await?;
            return Ok((waited, acted));
        }

        // Phase 2: waiter is armed on the wire; drive action and waiter concurrently.
        let mut action_fut = std::pin::pin!(action.into_future());
        let mut matched: Option<T> = None;
        let mut acted: Option<R> = None;
        loop {
            match (&matched, &acted) {
                (Some(_), Some(_)) => {
                    return Ok((
                        matched.take().expect("invariant: checked Some"),
                        acted.take().expect("invariant: checked Some"),
                    ));
                }
                (None, None) => {
                    tokio::select! {
                        res = &mut waiter => matched = Some(res?),
                        res = &mut action_fut => acted = Some(res?),
                    }
                }
                (Some(_), None) => acted = Some(action_fut.as_mut().await?),
                (None, Some(_)) => matched = Some(waiter.as_mut().await?),
            }
        }
    }

    /// Runs the waiter and signals `armed` on the blocking sync channel as
    /// soon as the arming request is enqueued on the wire.
    pub(crate) fn into_blocking_armed(self, armed: std::sync::mpsc::SyncSender<()>) -> Reply<T> {
        let (armed_tx, mut armed_rx) = oneshot::channel();
        let waiter = self.run(Some(armed_tx));
        Box::pin(async move {
            let mut waiter = std::pin::pin!(waiter);
            let notified = tokio::select! {
                biased;
                res = &mut waiter => return res,
                sent = &mut armed_rx => sent.is_ok(),
            };
            if notified {
                let _gone = armed.send(());
            }
            drop(armed);
            waiter.await
        })
    }

    fn run(self, on_sent: Option<oneshot::Sender<()>>) -> Reply<T> {
        let Self {
            kind,
            timeout,
            predicate,
        } = self;
        match kind {
            Kind::Call(call) => {
                let trace_context = call.sender.trace_context();
                Box::pin(run_call_waiter(
                    call,
                    trace_context,
                    timeout,
                    predicate,
                    on_sent,
                ))
            }
            Kind::Event(event) => Box::pin(run_event_waiter(event, timeout, predicate, on_sent)),
        }
    }
}

impl<T: Send + 'static, P: Serialize + Send + 'static> IntoFuture for Waiter<T, P> {
    type Output = Result<T, Error>;
    type IntoFuture = Reply<T>;

    fn into_future(self) -> Self::IntoFuture {
        self.run(None)
    }
}

async fn run_call_waiter<T: Send + 'static, P: Serialize>(
    call: CallWaiter<T, P>,
    trace_context: Option<TraceContext>,
    timeout: Timeout,
    predicate: Option<Predicate<T>>,
    mut on_sent: Option<oneshot::Sender<()>>,
) -> Result<T, Error> {
    call.sender
        .ensure_opener()
        .map_err(|forked| forked.in_call(&call.method))?;
    let params = call.params.map_err(|error| error.in_call(&call.method))?;
    let base_params = serde_json::to_value(params).map_err(Error::shape)?;

    let expiry = match timeout {
        Timeout::After(total) if !total.is_zero() => Some({
            let _entered = call.handle.enter();
            tokio::time::sleep(total).deadline()
        }),
        _ => None,
    };
    let mut current_timeout = timeout;

    loop {
        let mut params = if predicate.is_some() {
            base_params.clone()
        } else {
            // Single attempt when no predicate is attached; avoid cloning on the hot path.
            let mut single = base_params;
            if call.wire.is_some() {
                set_wire_timeout(&mut single, current_timeout);
            }
            trace_context::carry(&mut single, trace_context);
            let value = send_once(
                &call.sender,
                &call.redirect,
                Arc::clone(&call.method),
                single,
                deadline_for(current_timeout, call.wire),
                on_sent.take(),
            )
            .await?;
            return (call.read)(value);
        };

        if call.wire.is_some() {
            set_wire_timeout(&mut params, current_timeout);
        }
        trace_context::carry(&mut params, trace_context.clone());

        let value = send_once(
            &call.sender,
            &call.redirect,
            Arc::clone(&call.method),
            params,
            deadline_for(current_timeout, call.wire),
            on_sent.take(),
        )
        .await?;
        let parsed = (call.read)(value)?;
        if predicate.as_ref().is_none_or(|pred| pred(&parsed)) {
            return Ok(parsed);
        }

        // Predicate rejected this match: compute remaining deadline before re-arming.
        if let (Timeout::After(total), Some(expiry)) = (timeout, expiry) {
            let now = {
                let _entered = call.handle.enter();
                tokio::time::sleep(Duration::ZERO).deadline()
            };
            let rest = expiry.saturating_duration_since(now);
            if rest.is_zero() {
                return Err(wait_deadline_exceeded(
                    total,
                    wait_limit(timeout),
                    WaitedFor::ANSWER,
                ));
            }
            current_timeout = Timeout::After(rest);
        }
    }
}

fn deadline_for(timeout: Timeout, wire: Option<&'static str>) -> Option<Deadline> {
    match (timeout, wire) {
        (Timeout::After(after), None) => Some(kept_by_client(after)),
        // A zero timeout is sent on the wire so the engine refuses it with `setting_invalid`.
        (Timeout::After(after), Some(setting)) if !after.is_zero() => Some(Deadline {
            setting,
            after,
            kept_by: KeptBy::Engine,
        }),
        _ => None,
    }
}

async fn send_once(
    sender: &Sender,
    redirect: &RedirectSlot,
    method: Arc<str>,
    params: Value,
    timeout: Option<Deadline>,
    on_sent: Option<oneshot::Sender<()>>,
) -> Result<Value, Error> {
    let (reply, replied) = oneshot::channel();
    let (call_method, call_params, redirect_saved) = if redirect.is_enabled() {
        let shared = Arc::new(params);
        (
            Arc::clone(&method),
            OutgoingParams::Shared(Arc::clone(&shared)),
            Some((method, shared)),
        )
    } else {
        (method, OutgoingParams::Owned(params), None)
    };
    let engine_cancels = cancellable(&call_method);
    let call = Outgoing {
        method: call_method,
        params: call_params,
        timeout,
        reply,
        notified: None,
        on_sent,
        streams_itself: false,
    };
    let mut waiting = Waiting {
        call: sender.call_noted(call, engine_cancels),
        sender: sender.clone(),
        replied: false,
    };
    let answered = replied.await;
    waiting.replied = true;
    match answered.map_err(|_| Error::closed())? {
        Ok(value) => Ok(value),
        Err(error)
            if error.code() == ErrorCode::RUN_MOVED
                && let Some(advertise_url) =
                    error.detail_text("advertise_url").map(str::to_owned)
                && let Some((method, shared)) = redirect_saved =>
        {
            redirect
                .follow_once(
                    &advertise_url,
                    method,
                    OutgoingParams::Shared(shared),
                    timeout,
                    engine_cancels,
                    error,
                )
                .await
        }
        Err(error) => Err(error),
    }
}

async fn run_event_waiter<T: Send + 'static>(
    event: EventWaiter<T>,
    timeout: Timeout,
    predicate: Option<Predicate<T>>,
    on_sent: Option<oneshot::Sender<()>>,
) -> Result<T, Error> {
    if timeout == Timeout::After(Duration::ZERO) {
        return Err(zero_wait_timeout());
    }
    let budget = match timeout {
        Timeout::Default => Some((default_wait_duration(), wait_limit(timeout))),
        Timeout::After(after) => Some((after, wait_limit(timeout))),
        Timeout::Off => None,
    };
    let mut stream = (event.open)(on_sent);

    let mut sleep: Option<Pin<Box<tokio::time::Sleep>>> = budget.as_ref().map(|(after, _)| {
        let _entered = event.handle.enter();
        Box::pin(tokio::time::sleep(*after))
    });

    loop {
        let next = match sleep.as_mut() {
            Some(timer) => {
                tokio::select! {
                    biased;
                    item = stream.next() => item,
                    () = timer.as_mut() => {
                        let (elapsed, limit) = budget
                            .expect("invariant: timer exists iff budget is Some");
                        return Err(wait_deadline_exceeded(
                            elapsed,
                            limit,
                            WaitedFor::named(event.event_name),
                        ));
                    }
                }
            }
            None => stream.next().await,
        };
        match next {
            Some(Ok(item)) => {
                if predicate.as_ref().is_none_or(|pred| pred(&item)) {
                    return Ok(item);
                }
            }
            Some(Err(error)) => return Err(error),
            None => return Err(Error::closed()),
        }
    }
}

fn default_wait_duration() -> Duration {
    let millis = (TIMEOUT_WAIT.default)()
        .as_u64()
        .expect("invariant: `timeout.wait`'s default is whole milliseconds");
    Duration::from_millis(millis)
}

fn wait_limit(timeout: Timeout) -> SettingLimit {
    match timeout {
        Timeout::Default | Timeout::Off => SettingLimit {
            key: TIMEOUT_WAIT.name.to_owned(),
            value: (TIMEOUT_WAIT.default)(),
            layer: SettingsLayer::Default,
            origin: None,
        },
        Timeout::After(after) => SettingLimit {
            key: TIMEOUT_WAIT.name.to_owned(),
            value: Value::from(wire_millis(after)),
            layer: SettingsLayer::Run,
            origin: Some(RunOrigin::Argument),
        },
    }
}

fn zero_wait_timeout() -> Error {
    let reason = "a timeout of 0 ms would end the wait at once";
    let details = SettingInvalidDetails {
        key: TIMEOUT_WAIT.name.to_owned(),
        layer: Some(SettingsLayer::Run),
        reason: reason.to_owned(),
        limit: Some(SettingLimit {
            key: TIMEOUT_WAIT.name.to_owned(),
            value: Value::from(0_u64),
            layer: SettingsLayer::Run,
            origin: Some(RunOrigin::Argument),
        }),
        fix: Some(TIMEOUT_FIX.to_owned()),
    };
    failed(
        &SETTING_INVALID,
        format!(
            "The wait's `timeout`, its `{}`: {reason}; {TIMEOUT_FIX}.",
            TIMEOUT_WAIT.name
        ),
        &details,
    )
}

fn wait_deadline_exceeded(elapsed: Duration, limit: SettingLimit, waited_for: WaitedFor) -> Error {
    let message = format!(
        "`{}` ({} ms) passed while waiting for `{}`.",
        limit.key, limit.value, waited_for
    );
    let details = DeadlineExceededDetails {
        limit,
        elapsed: wire_millis(elapsed),
        waited_for,
        ended_by: None,
        observed: None,
    };
    failed(&DEADLINE_EXCEEDED, message, &details)
}

fn failed(code: &ErrorCodeDefinition, message: String, details: &impl Serialize) -> Error {
    let details: Map<String, Value> = serde_json::to_value(details)
        .and_then(serde_json::from_value)
        .expect("invariant: an Error code's details serialize as an object");
    Error::answered(ErrorObject {
        code: code.group.json_rpc_class(),
        message,
        data: ErrorData {
            code: code.name.to_owned(),
            retryable: code.retryable,
            details,
        },
    })
}

/// C-SEND-SYNC: a waiter and the future it becomes move between threads and
/// outlive the borrow that made them.
const _: () = {
    const fn send_static<T: Send + 'static>() {}
    send_static::<Waiter<Value>>();
};
