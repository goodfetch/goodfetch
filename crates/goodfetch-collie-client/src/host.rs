//! What every handle a program holds reaches its engine through (ADR
//! 0099): the Run it belongs to, with that Run's Connection, and the ID
//! that names the handle's value. The members the catalog gives a handle,
//! which `xtask codegen` writes, build their calls here, so a call on any
//! handle of a closed Run, or of a value closed with its parent, fails
//! with `closed` before it is sent, and a reply that says the Run
//! ended notes it, which `close()` and the handle's drop read (ADR 0078).
//!
//! Size: `Host`, `ConnectionHost`, `HeldRun`, and `HeldValue` share the
//! single handle-lifecycle and close-propagation state machine.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use goodfetch_protocol::page::cdp_session::{
    CDP_SESSION_CLOSE, CdpSessionCloseParams, CdpSessionId,
};
use goodfetch_protocol::page::session::{SESSION_CLOSE, SessionParams};
use goodfetch_protocol::page::session_pages::{PAGE_CLOSE, PageCloseParams};
use goodfetch_protocol::page::{BodyHandle, Locator, PageAttempt, PageId, SessionId};
use goodfetch_protocol::run::{
    Checkpoint as WireCheckpoint, Lifecycle, RECORDING_SAVE_AS, RUN_ABORT, RecordingSaveAsParams,
    RecordingSaved, RunAbortParams, RunId, RunReport,
};
use goodfetch_protocol::run_trace::RunTrace as WireRunTrace;
use serde::de::DeserializeOwned;
use serde::{Deserialize as _, Serialize};
use serde_json::Value;

use crate::call::{Call, Note, Query};
use crate::connection::{BlockingRuntime, Closes, Core, SaveFile, close_timeout};
use crate::error::Error;
use crate::event_stream::{EventStream, Opens};
use crate::logging;
use crate::published::Interest;
use crate::raw_call::{RawCall, RawValue};
use crate::run_copies::{Checkpoint, RunTrace};
use crate::sync::{AtomicBool, Mutex, MutexGuard};
use crate::waiter::Waiter;

/// What a handle reaches its engine through: the Run it belongs to and its
/// own ID. Cloning it is cheap and every clone reaches the same value.
#[derive(Clone, Debug)]
pub(crate) struct Host<Id> {
    id: Id,
    run: Arc<HeldRun>,
    /// The value the handle names, which its last clone's drop closes;
    /// none for the Run's own handle, whose replies say whether the Run
    /// ended.
    value: Option<Arc<HeldValue>>,
    /// The crawl attempt bound to a handler's Session/Page handle, attached
    /// to page-opening calls (`session.new_page`, `run.new_page`).
    attempt: Option<PageAttempt>,
}

impl Host<RunId> {
    /// The host of the Run `run`, which its Connection closes first.
    pub(crate) fn run(run: HeldRun) -> Self {
        let run = Arc::new(run);
        run.register();
        Self {
            id: run.run_id.clone(),
            run,
            value: None,
            attempt: None,
        }
    }
}

impl<Id> Host<Id> {
    /// Binds `attempt` to this host so page-opening calls carry it.
    pub(crate) fn with_attempt(mut self, attempt: Option<PageAttempt>) -> Self {
        self.attempt = attempt;
        self
    }
    /// The ID that names the handle's value.
    pub(crate) fn id(&self) -> &Id {
        &self.id
    }

    /// Closes the Run this handle belongs to.
    pub(crate) async fn close_run(&self) -> Result<(), Error> {
        HeldRun::close(&self.run).await
    }

    /// The narrow runtime handle blocking twins use to wait on futures.
    pub(crate) fn runtime(&self) -> BlockingRuntime {
        self.run.runtime()
    }

    /// The Connection's Tokio runtime handle, used to anchor timers on any executor.
    pub(crate) fn handle(&self) -> tokio::runtime::Handle {
        self.run.handle()
    }

    /// Runs `future` on the Connection's runtime and blocks until it finishes.
    pub(crate) fn wait<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        self.run.wait(future)
    }

    /// Sends `method` with `params` without waiting for its reply, for
    /// best-effort cleanup on drop (such as a cancelled Effect's `cut_short`).
    pub(crate) fn send_and_forget(&self, method: &'static str, params: &impl Serialize) {
        self.run.connection.send_and_forget(method, params);
    }

    /// Saves a file from `method` with `params` to `path`.
    pub(crate) fn save_file<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        self.run.save_file(method, params, path, call)
    }

    /// Streams `event` notifications from `method` with `params`.
    pub(crate) fn stream<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
        event: &'static str,
    ) -> EventStream<T> {
        self.run.stream(method, params, event)
    }

    /// Reads the bytes of a page response body handle.
    pub(crate) async fn read_body(&self, handle: BodyHandle) -> Result<Vec<u8>, Error> {
        self.run.read_body(handle).await
    }

    /// Wraps a completed Checkpoint descriptor in a handle on this Run's Connection.
    pub(crate) fn checkpoint(&self, descriptor: WireCheckpoint) -> Checkpoint {
        self.run.checkpoint(descriptor)
    }

    /// Wraps a completed `RunTrace` descriptor in a handle on this Run's Connection.
    pub(crate) fn run_trace(&self, descriptor: WireRunTrace) -> RunTrace {
        self.run.run_trace(descriptor)
    }

    /// The host of a value this handle opened or built, named `id`, in the
    /// same Run: it closes with this handle's value.
    pub(crate) fn child<C: Held>(&self, id: C) -> Host<C> {
        let dropped = id.dropped();
        self.held(id, dropped)
    }

    /// The call of `method` with `params`, whose reply reads as `T`.
    pub(crate) fn call<T, P>(&self, method: &'static str, params: P) -> Call<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        let call = self.run.open_call(method, self.open(params));
        let call = if let Some(attempt) = &self.attempt
            && method == "session.new_page"
        {
            call.wire_attempt(attempt.clone())
        } else {
            call
        };
        let call = match self.note() {
            Some(note) => call.note(note),
            None => call,
        };
        if self.value.is_none() && matches!(method, "run.finish" | "run.stop" | "run.abort") {
            let run = Arc::clone(&self.run);
            call.on_settled(Box::new(move |outcome| {
                Box::pin(async move { run.save_recording_on_end(outcome).await })
            }))
        } else if self.value.is_none() && method == "run.report" {
            let run = Arc::clone(&self.run);
            call.on_settled(Box::new(move |outcome| {
                Box::pin(async move {
                    if outcome.is_ok() {
                        run.save_recording_on_end(outcome).await
                    } else {
                        outcome
                    }
                })
            }))
        } else {
            call
        }
    }

    /// What the handle notes of a reply: a Run's, that its Run ended; a
    /// value's, nothing.
    fn note(&self) -> Option<Note> {
        self.value.is_none().then(|| {
            let run = Arc::clone(&self.run);
            Box::new(move |reply: &Value| run.note(reply)) as Note
        })
    }

    /// The raw call of `operation` on the handle's value (ADR 0099), of
    /// the namespace `namespace`, its ID filling `param`. Whether the value
    /// is closed is read when it is awaited, and a reply that says the Run
    /// ended notes it, as for [`Host::call`].
    pub(crate) fn raw(
        &self,
        operation: &str,
        namespace: &'static str,
        param: &'static str,
    ) -> RawCall
    where
        Id: Serialize,
    {
        let (run, value) = (Arc::clone(&self.run), self.value.clone());
        let note = self.note();
        let value = RawValue {
            namespace,
            param,
            id: serde_json::to_value(&self.id).map_err(Error::shape),
            closed: Box::new(move || closed(&run, value.as_deref())),
            note,
        };
        self.run.open_raw(operation, Some(value))
    }

    /// The query of `method` with `params`, whose answer reads as `T`.
    pub(crate) fn query<T, P>(&self, method: &'static str, params: P) -> Query<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        self.run.open_query(method, self.open(params))
    }

    /// The app-state waiter of `method` with `params`, whose answer reads as `T`.
    pub(crate) fn waiter<T, P>(&self, method: &'static str, params: P) -> Waiter<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        self.run.open_waiter(method, self.open(params))
    }

    /// The stream of the events named `event` the call of `method` with
    /// `params` streams, which is sent now, firing `on_sent` right after the
    /// call's wire line is enqueued (ADR 0080); once the value is closed it
    /// sends nothing and the stream hands `closed` once.
    pub(crate) fn listen_with_sent<T, P>(
        &self,
        method: &str,
        params: P,
        event: &'static str,
        on_sent: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> EventStream<T>
    where
        T: DeserializeOwned,
        P: Serialize,
    {
        self.run.open_listen_with_sent(
            method,
            self.params(params),
            event,
            on_sent,
            Box::new(|data| serde_json::from_value(data).map_err(Error::shape)),
        )
    }

    /// The stream of the values that the events of the call of `method`
    /// with `params`, which is sent now, open as `opens` says, firing
    /// `on_sent` right after the call's wire line is enqueued (ADR 0080).
    /// Once the value is closed it sends nothing and the stream hands
    /// `closed` once.
    pub(crate) fn listen_opening_with_sent<T, D, U, P>(
        &self,
        method: &str,
        params: P,
        opens: Opens,
        on_sent: Option<tokio::sync::oneshot::Sender<()>>,
        build: impl Fn(D, EventStream<U>) -> T + Send + Sync + 'static,
    ) -> EventStream<T>
    where
        D: DeserializeOwned,
        U: DeserializeOwned + 'static,
        P: Serialize,
    {
        self.run.open_listen_opening_with_sent(
            method,
            self.params(params),
            opens,
            on_sent,
            Box::new(move |data, events| {
                let opened = serde_json::from_value(data).map_err(Error::shape)?;
                let events =
                    events.and_then(|event| serde_json::from_value(event).map_err(Error::shape));
                Ok(build(opened, events))
            }),
        )
    }

    /// The stream of the events named `event` the engine publishes on its
    /// event stream whose payload names this handle's value in `field`,
    /// read from the Connection's own Subscription, which it joins before
    /// the call of `method` with `params`, which arms them, is sent now.
    /// Each payload is built with `build`. Once the value is closed it
    /// sends and joins nothing, and the stream hands `closed` once.
    pub(crate) fn listen_published<T, P>(
        &self,
        method: &str,
        params: P,
        event: &'static str,
        field: &'static str,
        build: impl Fn(Value) -> Result<T, Error> + Send + Sync + 'static,
    ) -> EventStream<T>
    where
        Id: Serialize,
        P: Serialize,
    {
        let interest = Interest {
            event,
            field,
            id: serde_json::to_value(&self.id).expect("invariant: an ID serializes"),
        };
        self.run
            .open_listen_published(method, self.params(params), interest, Box::new(build))
    }

    /// The host of a value of the same Run, named `id`, that the engine
    /// opened and this handle's events told of, such as a page of its
    /// Session: it closes with this handle's value, and dropping its last
    /// handle closes nothing, since the program did not open it.
    pub(crate) fn reached<C>(&self, id: C) -> Host<C> {
        self.held(id, None)
    }

    /// The value `id` this one holds, which sends `dropped`, if any, once
    /// dropped.
    fn held<C>(&self, id: C, dropped: Option<Dropped>) -> Host<C> {
        let value = HeldValue {
            run: Arc::clone(&self.run),
            parent: self.value.clone(),
            closed: AtomicBool::new(false),
            dropped,
        };
        Host {
            id,
            run: Arc::clone(&self.run),
            value: Some(Arc::new(value)),
            attempt: self.attempt.clone(),
        }
    }

    /// `params` as a call sends them, or `closed` once the value is closed.
    fn params<P: Serialize>(&self, params: P) -> Result<Value, Error> {
        self.open(params)
            .and_then(|params| serde_json::to_value(params).map_err(Error::shape))
    }

    /// The call of `method` that closes the handle's value, whose reply
    /// says nothing more. Once the value is closed, by its own close or
    /// with its Run or a parent, it answers at once and sends nothing; a
    /// close that fails leaves the value open. It waits at most
    /// `timeout.close` unless the program sets its own timeout.
    pub(crate) fn close<P>(&self, method: &'static str, params: P) -> Call<(), P>
    where
        P: Serialize + Send + 'static,
    {
        let (run, value) = (Arc::clone(&self.run), self.value.clone());
        let marked = self.value.clone();
        self.run
            .open_close(method, params)
            .settled(move || closed(&run, value.as_deref()).then_some(Value::Null))
            .note(move |_| {
                if let Some(value) = marked {
                    value.closed.store(true, Ordering::Release);
                }
            })
            .timeout(close_timeout())
            .map(drop)
    }

    /// `params`, or `closed` once the value is closed.
    fn open<P>(&self, params: P) -> Result<P, Error> {
        if closed(&self.run, self.value.as_deref()) {
            Err(Error::closed())
        } else {
            Ok(params)
        }
    }
}

/// What a handle of a value the Connection holds rather than a Run, such as
/// a Schedule (spec 589), reaches its engine through: the Connection and
/// the value's ID. Its value outlives the program, so the handle opens,
/// closes and listens to nothing, and a call on it fails with `closed` once
/// the Connection is closed. Cloning it is cheap.
#[derive(Clone, Debug)]
pub(crate) struct ConnectionHost<Id> {
    id: Id,
    connection: Core,
}

impl<Id> ConnectionHost<Id> {
    /// The host of the value `id` names, whose calls go through
    /// `connection`.
    pub(crate) fn new(connection: Core, id: Id) -> Self {
        Self { id, connection }
    }

    /// The ID that names the handle's value.
    pub(crate) fn id(&self) -> &Id {
        &self.id
    }

    /// The narrow runtime handle blocking twins use to wait on futures.
    pub(crate) fn runtime(&self) -> BlockingRuntime {
        self.connection.runtime()
    }

    /// The call of `method` with `params`, whose reply reads as `T`.
    pub(crate) fn call<T, P>(&self, method: &'static str, params: P) -> Call<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        let params = if self.connection.is_closed() {
            Err(Error::closed())
        } else {
            Ok(params)
        };
        Call::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            params,
        )
    }

    /// The raw call of `operation` on the handle's value (ADR 0099), of
    /// the namespace `namespace`, its ID filling `param`. Whether the
    /// Connection is closed is read when it is awaited.
    pub(crate) fn raw(
        &self,
        operation: &str,
        namespace: &'static str,
        param: &'static str,
    ) -> RawCall
    where
        Id: Serialize,
    {
        let connection = self.connection.clone();
        let value = RawValue {
            namespace,
            param,
            id: serde_json::to_value(&self.id).map_err(Error::shape),
            closed: Box::new(move || connection.is_closed()),
            note: None,
        };
        RawCall::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            operation,
            Some(value),
        )
    }
}

/// Whether the value `value` names in `run`, or the Run itself when it
/// names none, is closed: by its own close, a parent's, or the Run's.
fn closed(run: &HeldRun, value: Option<&HeldValue>) -> bool {
    run.state() == State::Closed || value.is_some_and(HeldValue::closed)
}

/// A value of a Run a program holds, which every handle of it shares: a
/// Session, a page or a locator, each in the value that opened or built
/// it. Dropping its last handle while it is open and its Run runs fires
/// its close without waiting, and warns (ADR 0078).
#[derive(Debug)]
struct HeldValue {
    run: Arc<HeldRun>,
    /// The value it closes with, beside its Run.
    parent: Option<Arc<HeldValue>>,
    /// Whether its own close succeeded.
    closed: AtomicBool,
    /// What its drop sends while it is open, if anything.
    dropped: Option<Dropped>,
}

impl HeldValue {
    /// Whether it, or a value it closes with, is closed.
    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.parent.as_deref().is_some_and(Self::closed)
    }
}

impl Drop for HeldValue {
    fn drop(&mut self) {
        let Some(dropped) = self.dropped.take() else {
            return;
        };
        if self.closed() {
            return;
        }
        self.run.drop_unclosed(&dropped);
    }
}

/// A value's ID, which says what dropping its last handle unclosed sends.
pub(crate) trait Held {
    /// The close that dropping the value's last handle sends while it is
    /// open, or none for a value the engine keeps nothing of.
    fn dropped(&self) -> Option<Dropped>;
}

/// The close a value's drop sends.
#[derive(Debug)]
pub(crate) struct Dropped {
    /// What the value is, as the warning names it.
    value: &'static str,
    /// Its ID, as the warning names it.
    id: String,
    method: &'static str,
    params: Value,
}

impl Dropped {
    fn new(value: &'static str, id: String, method: &'static str, params: &impl Serialize) -> Self {
        let params = serde_json::to_value(params)
            .expect("invariant: a close's params are IDs, which serialize");
        Self {
            value,
            id,
            method,
            params,
        }
    }
}

impl Held for SessionId {
    fn dropped(&self) -> Option<Dropped> {
        let params = SessionParams {
            session_id: self.clone(),
        };
        Some(Dropped::new(
            "Session",
            self.0.clone(),
            SESSION_CLOSE.name,
            &params,
        ))
    }
}

impl Held for PageId {
    fn dropped(&self) -> Option<Dropped> {
        let params = PageCloseParams {
            page_id: self.clone(),
            run_before_unload: None,
        };
        Some(Dropped::new(
            "page",
            self.0.clone(),
            PAGE_CLOSE.name,
            &params,
        ))
    }
}

impl Held for Locator {
    fn dropped(&self) -> Option<Dropped> {
        None
    }
}

impl Held for CdpSessionId {
    fn dropped(&self) -> Option<Dropped> {
        let params = CdpSessionCloseParams {
            cdp_session_id: self.clone(),
        };
        Some(Dropped::new(
            "CDP session",
            self.0.clone(),
            CDP_SESSION_CLOSE.name,
            &params,
        ))
    }
}

/// The handles a handle keeps of the answers its calls get, each named by
/// its ID, such as the Run's default Session, which each `run.new_page`
/// answer names (ADRs 0078, 0092): the first answer that names one builds
/// it, and every later one shares it, so each of its pages answers the
/// same Session. Every clone keeps the same handles.
#[derive(Debug)]
pub(crate) struct Kept<Id, T>(Arc<Mutex<Vec<(Id, T)>>>);

impl<Id, T> Clone for Kept<Id, T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<Id, T> Default for Kept<Id, T> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }
}

impl<Id: PartialEq + Clone, T: Clone> Kept<Id, T> {
    /// The handle `id` names, which `build` builds when no answer named it
    /// before.
    pub(crate) fn share(&self, id: Id, build: impl FnOnce(Id) -> T) -> T {
        let mut kept = self.0.lock();
        if let Some((_, held)) = kept.iter().find(|(named, _)| *named == id) {
            return held.clone();
        }
        let held = build(id.clone());
        kept.push((id, held.clone()));
        held
    }
}

/// A Run a program holds, which every handle of it shares.
#[derive(Debug)]
pub(crate) struct HeldRun {
    connection: Core,
    run_id: RunId,
    state: Mutex<State>,
    /// Whether the Run outlives the program (ADR 0102): closing or
    /// dropping its value then sends no `run.abort`.
    detached: bool,
    /// When the Run records responses against a Daemon (`mode: "record"`),
    /// the path on the program's machine to stream and save atomically when
    /// the Run ends (`finish`, `stop`, `abort`, or `close`). Cleared once run
    /// so a second end call never re-runs it (ADRs 0105 and 0116).
    record_path: Mutex<Option<PathBuf>>,
}

/// Where a Run's value is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// The Run runs.
    Running,
    /// The Run ended; the value is open.
    Ended,
    /// The value is closed.
    Closed,
}

impl HeldRun {
    /// The Run its opener answered, on `connection`, `detached` when it
    /// outlives the program, with `record_path` set for Daemon `mode: "record"`
    /// Runs that stream their WARC on end.
    pub(crate) fn new(
        connection: Core,
        run_id: RunId,
        lifecycle: Lifecycle,
        detached: bool,
        record_path: Option<PathBuf>,
    ) -> Self {
        let state = if lifecycle == Lifecycle::Running {
            State::Running
        } else {
            State::Ended
        };
        Self {
            connection,
            run_id,
            state: Mutex::new(state),
            detached,
            record_path: Mutex::new(record_path),
        }
    }

    /// Registers this Run with its Connection so closing the Connection closes
    /// the Run first.
    fn register(self: &Arc<Self>) {
        self.connection.register(self);
    }

    /// The narrow runtime handle blocking twins use to wait on futures.
    fn runtime(&self) -> BlockingRuntime {
        self.connection.runtime()
    }

    fn wait<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        self.connection.wait(future)
    }

    fn open_call<T, P>(&self, method: &'static str, params: Result<P, Error>) -> Call<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        Call::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            params,
        )
    }

    fn open_raw(&self, operation: &str, value: Option<RawValue>) -> RawCall {
        RawCall::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            operation,
            value,
        )
    }

    fn open_query<T, P>(&self, method: &'static str, params: Result<P, Error>) -> Query<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        Query::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            params,
        )
    }

    fn open_waiter<T, P>(&self, method: &'static str, params: Result<P, Error>) -> Waiter<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        Waiter::call(
            self.connection.sender(),
            self.connection.redirect_slot(),
            self.connection.handle(),
            method,
            params,
        )
    }

    fn handle(&self) -> tokio::runtime::Handle {
        self.connection.handle()
    }

    fn open_listen_with_sent<T>(
        &self,
        method: &str,
        params: Result<Value, Error>,
        event: &'static str,
        on_sent: Option<tokio::sync::oneshot::Sender<()>>,
        decode: Box<dyn Fn(Value) -> Result<T, Error> + Send + Sync>,
    ) -> EventStream<T> {
        EventStream::open_with_sent(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            params,
            event,
            on_sent,
            decode,
        )
    }

    fn open_listen_opening_with_sent<T>(
        &self,
        method: &str,
        params: Result<Value, Error>,
        opens: Opens,
        on_sent: Option<tokio::sync::oneshot::Sender<()>>,
        build: Box<dyn Fn(Value, EventStream<Value>) -> Result<T, Error> + Send + Sync>,
    ) -> EventStream<T> {
        EventStream::opening_with_sent(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            params,
            opens,
            on_sent,
            build,
        )
    }

    fn open_listen_published<T>(
        &self,
        method: &str,
        params: Result<Value, Error>,
        interest: Interest,
        build: Box<dyn Fn(Value) -> Result<T, Error> + Send + Sync>,
    ) -> EventStream<T> {
        EventStream::published(self.connection.published(), method, params, interest, build)
    }

    fn open_close<P: Serialize + Send + 'static>(
        &self,
        method: &'static str,
        params: P,
    ) -> Call<Value, P> {
        Call::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            Ok(params),
        )
    }

    fn save_file<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        self.connection.save_file(method, params, path, call)
    }

    fn stream<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
        event: &'static str,
    ) -> EventStream<T> {
        self.connection.stream(method, params, event)
    }

    async fn read_body(&self, handle: BodyHandle) -> Result<Vec<u8>, Error> {
        self.connection.read_body(handle).await
    }

    fn checkpoint(&self, descriptor: WireCheckpoint) -> Checkpoint {
        Checkpoint::new(self.connection.clone(), descriptor)
    }

    fn run_trace(&self, descriptor: WireRunTrace) -> RunTrace {
        RunTrace::new(self.connection.clone(), descriptor)
    }

    /// Warns and sends a fire-and-forget close when a child handle is dropped
    /// while the Run is still running in the opening process.
    fn drop_unclosed(&self, dropped: &Dropped) {
        // In another process, such as the child of a `fork`, nothing
        // reaches the engine: the opener closes the value.
        if self.state() != State::Running || !self.connection.in_opener() {
            return;
        }
        tracing::warn!(
            target: logging::CLIENT,
            id = %dropped.id,
            "a {} was dropped without close(): it closes without waiting",
            dropped.value
        );
        self.connection
            .send_and_forget(dropped.method, &dropped.params);
    }

    /// Takes and clears the Daemon recording path so it runs at most once.
    fn take_record_path(&self) -> Option<PathBuf> {
        self.record_path.lock().take()
    }

    /// Streams and atomically writes the Daemon Run's recorded WARC when
    /// `record_path` is armed, clearing it so no later end call re-runs it.
    /// On a failed Run (`outcome` is `Err`), attempts the write and logs any
    /// write error while keeping the Run's own error (ADR 0105).
    async fn save_recording_on_end(&self, outcome: Result<Value, Error>) -> Result<Value, Error> {
        let Some(path) = self.take_record_path() else {
            return outcome;
        };
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        let saved = self
            .connection
            .save_file::<RecordingSaved>(
                RECORDING_SAVE_AS.name,
                &RecordingSaveAsParams {
                    run_id: self.run_id.clone(),
                    path: None,
                    filename,
                },
                &path,
                "save_recording",
            )
            .await;
        match outcome {
            Ok(reply) => {
                saved?;
                Ok(reply)
            }
            Err(run_error) => {
                if let Err(write_error) = saved {
                    tracing::warn!(
                        target: logging::CLIENT,
                        run_id = %self.run_id,
                        %write_error,
                        "could not write Response recording after Run failure"
                    );
                }
                Err(run_error)
            }
        }
    }

    /// Closes the Run for every handle, as [`crate::Run::close`] says: it
    /// is closed at once, and the future sends its abort if it still ran
    /// and is not detached, streaming any Daemon recording once ended.
    pub(crate) fn close(&self) -> impl Future<Output = Result<(), Error>> + Send + 'static {
        let was = std::mem::replace(&mut *self.lock(), State::Closed);
        let stops = was == State::Running && !self.detached;
        let record_path = stops.then(|| self.take_record_path()).flatten();
        let connection = self.connection.clone();
        let run_id = self.run_id.clone();
        let abort = stops.then(|| {
            let params = RunAbortParams {
                run_id: self.run_id.clone(),
                forwarded: false,
            };
            self.connection
                .call::<RunReport>(RUN_ABORT.name, &params)
                .timeout(close_timeout())
        });
        async move {
            let Some(abort) = abort else {
                return Ok(());
            };
            let result = match abort.await {
                Ok(_) => Ok(()),
                // The Connection's close ends the Run's work with it.
                Err(error) if error.is_ended_by_close() => Ok(()),
                Err(error) => Err(error),
            };
            if let Some(path) = record_path {
                let filename = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned());
                let saved = connection
                    .save_file::<RecordingSaved>(
                        RECORDING_SAVE_AS.name,
                        &RecordingSaveAsParams {
                            run_id: run_id.clone(),
                            path: None,
                            filename,
                        },
                        &path,
                        "save_recording",
                    )
                    .await;
                return match result {
                    Ok(()) => {
                        saved?;
                        Ok(())
                    }
                    Err(run_error) => {
                        if let Err(write_error) = saved {
                            tracing::warn!(
                                target: logging::CLIENT,
                                %run_id,
                                %write_error,
                                "could not write Response recording after Run abort failure"
                            );
                        }
                        Err(run_error)
                    }
                };
            }
            result
        }
    }

    /// Notes that the Run ended when `reply` says so: a Run report or a
    /// progress whose `lifecycle` is no longer `running`.
    fn note(&self, reply: &Value) {
        let lifecycle = reply
            .get("lifecycle")
            .and_then(|lifecycle| Lifecycle::deserialize(lifecycle).ok());
        if lifecycle.is_some_and(|lifecycle| lifecycle != Lifecycle::Running) {
            let mut state = self.lock();
            if *state == State::Running {
                *state = State::Ended;
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }

    fn state(&self) -> State {
        *self.lock()
    }
}

impl Closes for HeldRun {
    fn close(self: Arc<Self>) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>> {
        Box::pin(HeldRun::close(&self))
    }
}

impl Drop for HeldRun {
    fn drop(&mut self) {
        let Some(&state) = self.state.get_mut_on_drop().as_deref() else {
            return;
        };
        // In another process, such as the child of a `fork`, nothing
        // reaches the engine: the opener closes the Run.
        // A detached Run outlives its value.
        if state == State::Running && !self.detached && self.connection.in_opener() {
            tracing::warn!(
                target: logging::CLIENT,
                run_id = %self.run_id,
                "a running Run was dropped without close(): it is aborted without waiting"
            );
            self.connection.send_and_forget(
                RUN_ABORT.name,
                &RunAbortParams {
                    run_id: self.run_id.clone(),
                    forwarded: false,
                },
            );
        }
    }
}
