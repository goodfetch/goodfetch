//! The API for a program that does not use async (ADR 0081), under the same
//! names: a call ends in `send()`, and every handle the catalog gives is
//! the twin of the async one, which `xtask codegen` writes (ADR 0099) into
//! `generated/blocking.rs`, a submodule of this one. Each call is handed to
//! the Connection's runtime, which the Connection owns, and the calling
//! thread waits for its end on a channel. It never enters a runtime, so it
//! works inside one too, where it blocks only the thread that calls it.

use std::collections::BTreeMap;
use std::future::IntoFuture;
use std::path::Path;
use std::time::Duration;

use goodfetch_protocol::convert::{ConvertParams, ConvertResult};
use goodfetch_protocol::page::events::PageRequest;
use goodfetch_protocol::page::read::{PageRead, PageReadParams};
use goodfetch_protocol::run::{CatalogTarget, RunId, RunProgress, RunReport};
use goodfetch_protocol::settings::{ConfigExplainParams, SettingsExplanation};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::answer::Answer;
use crate::connection::BlockingRuntime;
use crate::error::Error;
use crate::field_values::FieldValues;
pub use effect::DeclareEffect;
pub use identities::Identities;
pub use key_value_store::{KeyValueStore, KeyValueStoreView};
pub use run_copies::{Checkpoint, RunTrace};
pub use run_view::RunView;
pub use schedules::{CreatedSchedule, Schedules};
pub use selection::{BlockingStartRunOutcome, inspect_runs, start_selection, stop_runs};
pub use start::{HandlerlessStart, Start};
pub use twins::{Locator, Page, Run, Schedule, Session, WebSocket, events};

mod effect;
mod identities;
mod key_value_store;
mod locator;
mod run_copies;
mod run_view;
mod schedules;
mod selection;
mod start;
/// The blocking twins of the handles, which `xtask codegen` writes.
#[path = "generated/blocking.rs"]
mod twins;

/// A Connection to one engine, whose calls block. Cloning it is cheap and
/// every clone is the same Connection.
#[derive(Clone, Debug)]
pub struct ClientConnection(pub(crate) crate::ClientConnection);

impl From<crate::ClientConnection> for ClientConnection {
    /// The blocking face of `connection`, whose runtime it owns or some
    /// other thread drives.
    fn from(connection: crate::ClientConnection) -> Self {
        Self(connection)
    }
}

impl ClientConnection {
    /// The call of `method` with `params`, whose reply reads as `T`.
    pub fn call<T: DeserializeOwned>(&self, method: &str, params: &impl Serialize) -> Call<T> {
        Call {
            call: self.0.call(method, params),
            runtime: self.0.core().runtime(),
        }
    }

    /// Sends the call of `method` with `params`, a sequence that streams
    /// one item in each `item` notification, as
    /// [`crate::ClientConnection::stream`] does, and returns its items as
    /// an iterator that blocks the calling thread until the next one.
    pub fn stream<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
        item: &'static str,
    ) -> EventIter<T> {
        EventIter::new(self.0.stream(method, params, item), self.0.core().runtime())
    }

    /// The blocking face of `stream`, a stream on this Connection that a
    /// Product builds of its own, such as Foxhound's Records read as their
    /// Dataset's type: an iterator that blocks the calling thread until
    /// its next item.
    pub fn iter<T: Send + 'static>(&self, stream: crate::EventStream<T>) -> EventIter<T> {
        EventIter::new(stream, self.0.core().runtime())
    }

    /// The raw call of `operation`, as
    /// [`crate::ClientConnection::raw_call`]'s, which `send()` sends.
    pub fn raw_call(&self, operation: &str) -> RawCall {
        RawCall::new(self.0.raw_call(operation), self.0.core().runtime())
    }

    /// The engine's `secrets.resolve` requests as a blocking iterator, as
    /// [`crate::ClientConnection::secret_requests`] reads them.
    ///
    /// # Errors
    ///
    /// As [`crate::ClientConnection::secret_requests`].
    pub fn secret_requests(&self) -> Result<EventIter<crate::secrets::SecretRequest>, Error> {
        Ok(EventIter::new(
            self.0.secret_requests()?,
            self.0.core().runtime(),
        ))
    }

    /// Leaving the scope or `close()` stops the Run with a Checkpoint.
    /// `finish()` ends it.
    ///
    /// In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK
    /// installs no signal handler, and a signal the program does not handle
    /// ends it as a crash would (ADRs 0078, 0093).
    ///
    /// Starts a Run its program drives, and answers once it is started. A
    /// Run ID names the Run for good, and a start under one acts on what
    /// the Run index holds (ADR 0102): no such Run begins it, `new`; an
    /// interrupted Run, stopped, failed, or running with no live writer,
    /// resumes from its committed state at the next run epoch, `resumed`,
    /// as `run.resume` does; a finished Run is answered as it ended with no
    /// handler called, `ended`. A Run live with a writer, in this engine or
    /// another, fails with `run_in_use`; a Run started with other inputs or
    /// by another caller with `run_conflict` listing each difference; a Run
    /// the Run index lists whose state is missing or unreadable with
    /// `run_state_unavailable`, never starting afresh.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a Run this Connection drives (`run.start`), which
    /// `send()` sends.
    pub fn start(&self) -> Start {
        Start(self.0.start(), self.0.core().clone())
    }

    /// Starts a Recipe's run, a Run with no handler in the program, and
    /// answers once it is started. Its Run ID works as `run.start`'s. With
    /// `detached`, the Run outlives the program that started it: closing
    /// its value frees only the value, `run.finish` waits for its end and
    /// `run.stop` stops it.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a Recipe's run, as
    /// [`crate::ClientConnection::start_recipe`]'s, which `send()` sends.
    pub fn start_recipe(&self, recipe: &str) -> HandlerlessStart {
        HandlerlessStart(self.0.start_recipe(recipe), self.0.core().clone())
    }

    /// Starts a code-free catalog run, a Run with no handler in the program
    /// whose verbs come from the catalog (ADR 0036): an Extraction of a
    /// page by a schema, `extract`, an Agent task, `agent`, or a Plan
    /// replayed with no model call, `plan_replay`; and answers once it is
    /// started. Its Run ID works as `run.start`'s. With `detached`, the Run
    /// outlives the program that started it: closing its value frees only
    /// the value, `run.finish` waits for its end and `run.stop` stops it.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a code-free catalog run, as
    /// [`crate::ClientConnection::start_catalog_run`]'s, which `send()`
    /// sends.
    pub fn start_catalog_run(&self, target: CatalogTarget) -> HandlerlessStart {
        HandlerlessStart(self.0.start_catalog_run(target), self.0.core().clone())
    }

    /// Opens a view of the Run `run_id` names, as
    /// [`crate::ClientConnection::open_run`] does, with no round trip, so
    /// nothing blocks.
    ///
    /// # Errors
    ///
    /// As [`crate::ClientConnection::open_run`].
    pub fn open_run(&self, run_id: &RunId) -> Result<RunView, Error> {
        self.0.open_run(run_id).map(RunView::new)
    }

    /// Shows each setting's effective value, the layer that set it and the
    /// layer that locked it, from the built-in defaults, the Operator
    /// policy, user configuration, the project configuration given and the
    /// run layer: the Connection's own settings with the run values given
    /// over them, a live Run's as it opened when `run_id` names one, or an
    /// open Session's over its Run's and Connection's when `session_id`
    /// names one; and lists the keys only the other Product honours as that
    /// Product's.
    ///
    /// What the Connection runs with, as
    /// [`crate::ClientConnection::explain_settings`] says, which `send()`
    /// asks.
    pub fn explain_settings(&self) -> Query<SettingsExplanation, ConfigExplainParams> {
        Query::new(self.0.explain_settings(), self.0.core().runtime())
    }

    /// Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
    /// Markdown, fields, or per-page/layout views with zero network, browser,
    /// Run, or persistence.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn convert(&self, params: &ConvertParams) -> Call<ConvertResult> {
        Call {
            call: self.0.convert(params),
            runtime: self.0.core().runtime(),
        }
    }

    /// The save of a file to the program's `path`, as
    /// [`crate::ClientConnection::save_file`]'s, which `send()` sends.
    pub fn save_file<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        SaveFile::new(self.0.save_file(method, params, path, call))
    }

    /// The save of a folder to the program's `path`, as
    /// [`crate::ClientConnection::save_folder`]'s, which `send()` sends.
    pub fn save_folder<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        SaveFile::new(self.0.save_folder(method, params, path, call))
    }

    /// Closes the Connection as [`crate::ClientConnection::close`] does, and
    /// returns once it is closed.
    ///
    /// # Errors
    ///
    /// As [`crate::ClientConnection::close`].
    pub fn close(&self) -> Result<(), Error> {
        let connection = self.0.clone();
        self.0.wait(async move { connection.close().await })
    }

    /// Runs `future` on the Connection's runtime and blocks the calling
    /// thread, and only it, until it ends, as every `send()` does: the way
    /// down a Product's blocking API takes for a future of its own, such as
    /// Foxhound's blocking `serve` (ADR 0081). It never enters a runtime,
    /// so it works inside one, where it blocks that worker.
    ///
    /// # Errors
    ///
    /// What `future` returns, `closed` once the Connection's runtime has
    /// shut down, and `connection_forked` in a process other than the one
    /// that opened it.
    pub fn wait<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        self.0.wait(future)
    }
}

crate::impl_blocking_client_plugin_streams!(ClientConnection, EventIter);

/// The blocking face of `run`, whose calls block: the twin a Product's
/// blocking API hands out of a Run it holds, such as Foxhound's blocking
/// crawl Run's.
impl From<crate::Run> for Run {
    fn from(inner: crate::Run) -> Self {
        Self { inner }
    }
}

/// The blocking face of `page`, whose calls block: the twin a Product's
/// blocking API hands out of a page it holds, such as a blocking crawl
/// handler's page.
impl From<crate::Page> for Page {
    fn from(inner: crate::Page) -> Self {
        Self { inner }
    }
}

/// The blocking twin of [`crate::Connection`]: a helper a library serving
/// both Products writes takes `&impl blocking::Connection`, so it accepts
/// either Product's blocking connection.
///
/// ```
/// use goodfetch_collie_client::{Answer, Error, blocking};
/// use goodfetch_protocol::run::RunReport;
///
/// /// A library's helper, written once for either Product.
/// fn start_and_finish(
///     connection: &impl blocking::Connection,
/// ) -> Result<Answer<RunReport>, Error> {
///     connection.start().send()?.finish().send()
/// }
/// ```
pub trait Connection {
    /// Leaving the scope or `close()` stops the Run with a Checkpoint.
    /// `finish()` ends it.
    ///
    /// In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK
    /// installs no signal handler, and a signal the program does not handle
    /// ends it as a crash would (ADRs 0078, 0093).
    ///
    /// Starts a Run its program drives, and answers once it is started. A
    /// Run ID names the Run for good, and a start under one acts on what
    /// the Run index holds (ADR 0102): no such Run begins it, `new`; an
    /// interrupted Run, stopped, failed, or running with no live writer,
    /// resumes from its committed state at the next run epoch, `resumed`,
    /// as `run.resume` does; a finished Run is answered as it ended with no
    /// handler called, `ended`. A Run live with a writer, in this engine or
    /// another, fails with `run_in_use`; a Run started with other inputs or
    /// by another caller with `run_conflict` listing each difference; a Run
    /// the Run index lists whose state is missing or unreadable with
    /// `run_state_unavailable`, never starting afresh.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a Run, as [`crate::Connection::start`]'s, which
    /// `send()` sends.
    fn start(&self) -> Start;

    /// Starts a Recipe's run, a Run with no handler in the program, and
    /// answers once it is started. Its Run ID works as `run.start`'s. With
    /// `detached`, the Run outlives the program that started it: closing
    /// its value frees only the value, `run.finish` waits for its end and
    /// `run.stop` stops it.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a Recipe's run, as
    /// [`crate::Connection::start_recipe`]'s, which `send()` sends.
    fn start_recipe(&self, recipe: &str) -> HandlerlessStart;

    /// Starts a code-free catalog run, a Run with no handler in the program
    /// whose verbs come from the catalog (ADR 0036): an Extraction of a
    /// page by a schema, `extract`, an Agent task, `agent`, or a Plan
    /// replayed with no model call, `plan_replay`; and answers once it is
    /// started. Its Run ID works as `run.start`'s. With `detached`, the Run
    /// outlives the program that started it: closing its value frees only
    /// the value, `run.finish` waits for its end and `run.stop` stops it.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a code-free catalog run, as
    /// [`crate::Connection::start_catalog_run`]'s, which `send()` sends.
    fn start_catalog_run(&self, target: CatalogTarget) -> HandlerlessStart;

    /// Opens a view of the Run `run_id` names, as
    /// [`crate::Connection::open_run`] does.
    ///
    /// # Errors
    ///
    /// As [`crate::Connection::open_run`].
    fn open_run(&self, run_id: &RunId) -> Result<RunView, Error>;

    /// The Connection's Schedules, as [`crate::Connection::schedules`]'s,
    /// reached without I/O.
    fn schedules(&self) -> Schedules;

    /// The Connection's Saved identities, as
    /// [`crate::Connection::identities`]'s, reached without I/O.
    fn identities(&self) -> Identities;

    /// The raw call of `operation`, as [`crate::Connection::call`]'s,
    /// which `send()` sends.
    fn call(&self, operation: &str) -> RawCall;

    /// Shows each setting's effective value, the layer that set it and the
    /// layer that locked it, from the built-in defaults, the Operator
    /// policy, user configuration, the project configuration given and the
    /// run layer: the Connection's own settings with the run values given
    /// over them, a live Run's as it opened when `run_id` names one, or an
    /// open Session's over its Run's and Connection's when `session_id`
    /// names one; and lists the keys only the other Product honours as that
    /// Product's.
    ///
    /// What the connection runs with, as
    /// [`crate::Connection::explain_settings`] says, which `send()` asks.
    fn explain_settings(&self) -> Query<SettingsExplanation, ConfigExplainParams>;

    /// Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
    /// Markdown, fields, or per-page/layout views with zero network, browser,
    /// Run, or persistence.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    fn convert(&self, params: &ConvertParams) -> Call<ConvertResult>;

    /// Closes the connection as [`crate::Connection::close`] does, and
    /// returns once it is closed.
    ///
    /// # Errors
    ///
    /// As [`crate::Connection::close`].
    fn close(&self) -> Result<(), Error>;
}

/// A call that waits for its reply, `T`, with its params, `P`. Nothing is
/// sent until [`Call::send`].
#[must_use = "a call is sent only by send()"]
pub struct Call<T, P = Value> {
    call: crate::Call<T, P>,
    runtime: BlockingRuntime,
}

impl<T, P> Call<T, P> {
    /// The blocking face of `call`, sent on `runtime`.
    pub(crate) fn new(call: crate::Call<T, P>, runtime: BlockingRuntime) -> Self {
        Self { call, runtime }
    }

    /// Changes the params before they are sent: an option's builder
    /// method.
    pub(crate) fn edit(self, edit: impl FnOnce(&mut P)) -> Self {
        Self {
            call: self.call.edit(edit),
            ..self
        }
    }

    /// Changes the params before they are sent, or fails the call with
    /// the error `edit` returns, as [`crate::Call`]'s does.
    pub(crate) fn try_edit(self, edit: impl FnOnce(&mut P) -> Result<(), Error>) -> Self {
        Self {
            call: self.call.try_edit(edit),
            ..self
        }
    }

    /// Fails the call if its reply has not come within `timeout`, as
    /// [`crate::Call::timeout`] does.
    pub fn timeout(self, timeout: Duration) -> Self {
        Self {
            call: self.call.timeout(timeout),
            ..self
        }
    }

    /// Waits for the reply as long as the Connection lasts.
    pub fn no_timeout(self) -> Self {
        Self {
            call: self.call.no_timeout(),
            ..self
        }
    }

    /// Suppresses automatic transport replay on reconnect (ADR 0081).
    #[doc(hidden)]
    pub fn no_resend(self) -> Self {
        Self {
            call: self.call.no_resend(),
            ..self
        }
    }

    /// Polls the future returned by `start` once the request has been written
    /// to the connection, stopping as soon as the call's reply arrives.
    #[doc(hidden)]
    pub fn while_waiting<F>(self, start: impl FnOnce() -> F + Send + 'static) -> Self
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        Self {
            call: self.call.while_waiting(start),
            ..self
        }
    }
}

impl<T: Send + 'static, P: Serialize + Send + 'static> Call<T, P> {
    /// Sends the call and blocks the calling thread until its reply.
    ///
    /// # Errors
    ///
    /// `closed` once its handle or the Connection is closed,
    /// the engine's error, `deadline_exceeded` once
    /// its timeout runs out, and `internal` when its reply does not
    /// fit `T`.
    pub fn send(self) -> Result<T, Error> {
        self.runtime.wait(self.call.into_future())
    }
}

impl<P> Call<Answer<RunReport>, P> {
    /// The call whose Run report is read into `R`, as
    /// [`crate::Call::typed`].
    ///
    /// # Errors
    ///
    /// Once sent, as [`crate::Call::typed`].
    pub fn typed<R: DeserializeOwned + Send + 'static>(self) -> Call<Answer<R>, P> {
        Call {
            call: self.call.typed(),
            runtime: self.runtime,
        }
    }
}

/// A raw call of an operation, as [`crate::RawCall`], its params and its
/// result the wire's JSON. Nothing is sent until [`RawCall::send`].
#[must_use = "a call is sent only by send()"]
pub struct RawCall {
    raw: crate::RawCall,
    runtime: BlockingRuntime,
}

impl RawCall {
    /// The blocking face of `raw`, sent on `runtime`.
    pub(crate) fn new(raw: crate::RawCall, runtime: BlockingRuntime) -> Self {
        Self { raw, runtime }
    }

    /// Sends `params`, as [`crate::RawCall::params`] does.
    pub fn params(self, params: Value) -> Self {
        Self {
            raw: self.raw.params(params),
            ..self
        }
    }

    /// Sends `timeout` as the operation's own, as
    /// [`crate::RawCall::timeout`] does.
    pub fn timeout(self, timeout: Duration) -> Self {
        Self {
            raw: self.raw.timeout(timeout),
            ..self
        }
    }

    /// Sends the operation's own `timeout` as `null`, as
    /// [`crate::RawCall::no_timeout`] does.
    pub fn no_timeout(self) -> Self {
        Self {
            raw: self.raw.no_timeout(),
            ..self
        }
    }

    /// Sends the call and blocks the calling thread until its reply.
    ///
    /// # Errors
    ///
    /// As awaiting [`crate::RawCall`]: `invalid_params` when it is refused
    /// before it is sent (an operation of another namespace than its
    /// value's, params that are no object, name the value's own parameter
    /// or give `timeout` beside the option), `closed` once its value or the
    /// Connection is closed, the engine's error, and `deadline_exceeded`
    /// once its timeout runs out.
    pub fn send(self) -> Result<Value, Error> {
        self.runtime.wait(self.raw.into_future())
    }
}

/// A question the engine answers at once, `T`, with its params, `P`.
/// Nothing is sent until [`Query::send`].
#[must_use = "a query is sent only by send()"]
pub struct Query<T, P = Value> {
    query: crate::Query<T, P>,
    runtime: BlockingRuntime,
}

impl<T, P> Query<T, P> {
    /// The blocking face of `query`, sent on `runtime`.
    pub(crate) fn new(query: crate::Query<T, P>, runtime: BlockingRuntime) -> Self {
        Self { query, runtime }
    }

    /// Changes the params before they are sent, as the async query's
    /// option builder methods do.
    #[expect(
        dead_code,
        reason = "no query of the catalog takes an option yet; `xtask codegen` writes its builder methods through this one"
    )]
    pub(crate) fn edit(self, edit: impl FnOnce(&mut P)) -> Self {
        Self {
            query: self.query.edit(edit),
            ..self
        }
    }
}

impl<T: Send + 'static, P: Serialize + Send + 'static> Query<T, P> {
    /// Sends the query and blocks the calling thread until its answer.
    ///
    /// # Errors
    ///
    /// `closed` once its handle or the Connection is closed,
    /// the engine's error, and `internal` when
    /// its answer does not fit `T`.
    pub fn send(self) -> Result<T, Error> {
        self.runtime.wait(self.query.into_future())
    }
}

/// The events a handle's `events` reads, as an iterator that blocks the
/// calling thread until the next one: the blocking face of
/// [`crate::EventStream`], whose call is sent already. Dropping it cancels
/// the call, without blocking and without a warning.
#[must_use = "its call is sent when it is made; dropping it cancels the call"]
#[derive(Debug)]
pub struct EventIter<T> {
    /// The stream, which a read takes to the Connection's runtime and
    /// brings back; none once it ended or the runtime shut down.
    stream: Option<crate::EventStream<T>>,
    runtime: BlockingRuntime,
}

impl<T> EventIter<T> {
    /// The blocking face of `stream`, read on `runtime`.
    pub(crate) fn new(stream: crate::EventStream<T>, runtime: BlockingRuntime) -> Self {
        Self {
            stream: Some(stream),
            runtime,
        }
    }
}

impl EventIter<Answer<RunProgress>> {
    /// The iterator whose progress values are read into `R`, as
    /// [`crate::EventStream::typed`].
    ///
    /// # Errors
    ///
    /// An item fails as [`crate::EventStream::typed`]'s does.
    pub fn typed<R: DeserializeOwned + Send + Sync + 'static>(self) -> EventIter<Answer<R>> {
        EventIter {
            stream: self.stream.map(crate::EventStream::typed),
            runtime: self.runtime,
        }
    }
}

impl<T: Send + 'static> Iterator for EventIter<T> {
    type Item = Result<T, Error>;

    /// The next event, blocking until it comes, or `None` once the stream
    /// ended; its items are [`crate::EventStream::next`]'s.
    fn next(&mut self) -> Option<Self::Item> {
        let mut stream = self.stream.take()?;
        match self.runtime.wait(async move {
            let item = stream.next().await;
            Ok((item, stream))
        }) {
            Ok((item, stream)) => {
                if item.is_some() {
                    self.stream = Some(stream);
                }
                item
            }
            // The Connection's runtime shut down with the stream.
            Err(error) => Some(Err(error)),
        }
    }
}

/// The save of a file to the program's path, whose reply reads as `T`.
/// Nothing is sent until [`SaveFile::send`].
#[must_use = "a save is sent only by send()"]
pub struct SaveFile<T> {
    save: crate::SaveFile<T>,
}

impl<T> SaveFile<T> {
    pub(super) fn new(save: crate::SaveFile<T>) -> Self {
        Self { save }
    }
}

impl<T: DeserializeOwned + Send + 'static> SaveFile<T> {
    /// Fails the save with `deadline_exceeded` if its reply has not come
    /// within `timeout`, the file it was writing removed.
    pub fn timeout(self, timeout: Duration) -> Self {
        Self {
            save: self.save.timeout(timeout),
        }
    }

    /// Waits for the reply as long as the Connection lasts.
    pub fn no_timeout(self) -> Self {
        Self {
            save: self.save.no_timeout(),
        }
    }

    /// Sends the save and blocks the calling thread until the file is
    /// saved.
    ///
    /// # Errors
    ///
    /// As awaiting [`crate::SaveFile`].
    pub fn send(self) -> Result<T, Error> {
        self.save.send_blocking()
    }
}

impl<T> Query<T, ConfigExplainParams> {
    /// Explains only `keys`, as [`crate::Query::keys`] does.
    pub fn keys(self, keys: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            query: self.query.keys(keys),
            ..self
        }
    }
}

impl Query<Answer<PageRead>, PageReadParams> {
    /// The read whose values are read into `T`, as
    /// [`crate::Query::typed`] reads them.
    ///
    /// # Errors
    ///
    /// Once sent, `internal` when the values do not fit `T`, and
    /// the errors of the read.
    pub fn typed<T: DeserializeOwned + Send + 'static>(
        self,
    ) -> Query<FieldValues<T>, PageReadParams> {
        Query {
            query: self.query.typed(),
            runtime: self.runtime,
        }
    }
}

/// The response a page's request got, as [`crate::Response`], its body
/// read by blocking the calling thread.
#[derive(Clone, Debug)]
pub struct Response {
    inner: crate::Response,
}

impl Response {
    /// The blocking face of `inner`.
    pub(crate) fn new(inner: crate::Response) -> Self {
        Self { inner }
    }

    /// Its final URL.
    #[must_use]
    pub fn url(&self) -> &str {
        self.inner.url()
    }

    /// Its HTTP status.
    #[must_use]
    pub fn status(&self) -> u16 {
        self.inner.status()
    }

    /// Its status text.
    #[must_use]
    pub fn status_text(&self) -> &str {
        self.inner.status_text()
    }

    /// Whether its status is a success, as [`crate::Response::ok`] says:
    /// a login page answered with a 200 is `ok`.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.inner.ok()
    }

    /// Its headers, their names lower-cased, as the browser received them.
    #[must_use]
    pub fn headers(&self) -> &BTreeMap<String, String> {
        self.inner.headers()
    }

    /// For a navigation's document, the encoding the browser decoded it
    /// with, as [`crate::Response::encoding`].
    #[must_use]
    pub fn encoding(&self) -> Option<&str> {
        self.inner.encoding()
    }

    /// The engine's ID for its request's hop.
    #[must_use]
    pub fn request_id(&self) -> &str {
        self.inner.request_id()
    }

    /// Whether a site's service worker supplied it (ADR 0121).
    #[must_use]
    pub fn from_service_worker(&self) -> bool {
        self.inner.from_service_worker()
    }

    /// Redirect hops followed to reach this response, in order, each refresh
    /// hop marked (`refresh: true`; ADR 0118).
    #[must_use]
    pub fn redirect_chain(&self) -> &[goodfetch_protocol::page::ResponseRedirect] {
        self.inner.redirect_chain()
    }

    /// Reads the body of the response a page's request got, once the
    /// request finished, as a page body's handle: kept already for a
    /// response `page.wait_for_request_finished` answered, and otherwise
    /// read from the browser, on the session of the frame that loaded it. A
    /// body the browser no longer holds, or a redirect's, which has none,
    /// raises `body_unavailable`, whose fix names
    /// `page.wait_for_request_finished`; one that broke off raises
    /// `response_truncated`, never returned as whole. Past its `timeout`,
    /// `timeout.wait` when the call gives none, a request that has not
    /// ended fails it with `deadline_exceeded`; a page that ends under it
    /// raises what ended it, as a call on the page does.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// Its body's bytes, as [`crate::Response::body`] reads them, blocking
    /// the calling thread until they are read.
    ///
    /// # Errors
    ///
    /// As [`crate::Response::body`]: `response_truncated` for a body that
    /// broke off and `body_unavailable` for one the browser no longer
    /// holds, whose fix names `page.wait_for_request_finished`.
    pub fn body(&self) -> Result<Vec<u8>, Error> {
        self.inner.wait(self.inner.body())
    }

    /// Its body as text, decoded with the response's own encoding (ADR
    /// 0119), as [`crate::Response::text`] decodes it: a legacy charset is
    /// honoured, a BOM left out, unlike Playwright's `text()`, which decodes
    /// every body as UTF-8.
    ///
    /// # Errors
    ///
    /// As [`crate::Response::text`]: `response_truncated` for a body that
    /// broke off, never decoded as whole.
    pub fn text(&self) -> Result<String, Error> {
        self.inner.wait(self.inner.text())
    }

    /// The blocking face of `inner`.
    #[doc(hidden)]
    #[must_use]
    pub fn from_async(inner: crate::Response) -> Self {
        Self::new(inner)
    }

    /// Its body parsed as JSON into `T`, as [`crate::Response::json`]
    /// parses it: UTF-8 whatever its charset, a leading BOM ignored.
    ///
    /// # Errors
    ///
    /// As [`crate::Response::json`]: `response_truncated` for a body that
    /// broke off, and `response_not_json` for one that is not JSON.
    pub fn json<T: DeserializeOwned + Send + 'static>(&self) -> Result<T, Error> {
        self.inner.wait(self.inner.json())
    }
}

/// A request a page sent and the response it got, as
/// [`crate::Exchange`], its response's body read by blocking the calling
/// thread.
#[derive(Clone, Debug)]
pub struct Exchange {
    request: PageRequest,
    response: Response,
}

impl Exchange {
    /// The blocking face of `inner`.
    pub(crate) fn new(inner: crate::Exchange) -> Self {
        let (request, response) = inner.into_parts();
        Self {
            request,
            response: Response::new(response),
        }
    }

    /// The request, as the browser sent it.
    #[must_use]
    pub fn request(&self) -> &PageRequest {
        &self.request
    }

    /// The response it got.
    #[must_use]
    pub fn response(&self) -> &Response {
        &self.response
    }
}

impl Run {
    /// Shows each setting's effective value, the layer that set it and the
    /// layer that locked it, from the built-in defaults, the Operator
    /// policy, user configuration, the project configuration given and the
    /// run layer: the Connection's own settings with the run values given
    /// over them, a live Run's as it opened when `run_id` names one, or an
    /// open Session's over its Run's and Connection's when `session_id`
    /// names one; and lists the keys only the other Product honours as that
    /// Product's.
    ///
    /// What the Run runs with, as [`crate::Run::explain_settings`] says,
    /// which `send()` asks.
    pub fn explain_settings(&self) -> Query<SettingsExplanation, ConfigExplainParams> {
        Query::new(self.inner.explain_settings(), self.inner.host.runtime())
    }

    /// Saves a Run's recorded Response recording as a WARC 1.1 file, whole or
    /// not at all (ADRs 0105 and 0116). An Attached engine given the program's
    /// path writes it through a hidden temporary file beside it, synced and
    /// renamed over it, creating missing folders and replacing a file there;
    /// any other engine writes nothing on its own machine and sends the file
    /// in `$/chunk` notifications of at most 64 KiB, one per credit granted
    /// with `$/credit`, for the SDK to write. A Run that recorded no responses
    /// raises `recording_invalid`. Before replacement, a path that cannot be
    /// written raises `path_not_writable` and full or failing storage
    /// `file_write_failed`, leaving the path as it was; if folder
    /// synchronization fails after replacement, raises `file_write_failed`
    /// with `replaced: true` and `durability: "uncertain"`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn save_recording(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> SaveFile<goodfetch_protocol::run::RecordingSaved> {
        SaveFile::new(self.inner.save_recording(path))
    }

    /// Reads a Run's progress: what it does and why it waits. Without
    /// `after`, it answers at once; given `after`, the position of the value
    /// the reader last read, it waits for a change and answers the latest
    /// value, so values in between are coalesced. The value whose `last` is
    /// true ends the sequence: the Run ended, and its `lifecycle` and
    /// `stop_reason` say how, or no engine works it (`writer: none`) until a
    /// start with its Run ID resumes it. A Run another engine works is read
    /// through that engine, the owner the Run index names, and one no engine
    /// works from its committed state; a read never takes the Run's writer
    /// lock. A Run ID the Run index does not list fails with
    /// `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The Run's progress, as [`crate::Run::progress`] says, as an iterator
    /// that blocks the calling thread until the next value. Dropping it
    /// cancels its read in flight.
    pub fn progress(&self) -> EventIter<Answer<RunProgress>> {
        EventIter::new(self.inner.progress(), self.inner.host.runtime())
    }

    /// Undeclared calls run again whenever the code runs again (ADR 0003). Name
    /// the Run with a fixed Run ID when declaring Effects so a restart finds
    /// them in the Effect journal.
    ///
    /// Declares an Effect (ADR 0106): writes its entry in the Run's Effect
    /// journal before its body starts and answers `perform` with the entry and
    /// an `idempotency_key`, or the journal's answer, `journal` with the output
    /// an earlier attempt or start returned or `reconciled` after a person's
    /// "it happened", when the body must not run. An uncertain Effect raises
    /// `effect_uncertain`; a key declared again in one attempt while its body
    /// runs or after its answer raises `effect_key_reused`; across attempts of
    /// one namespace, the call waits until a body still running under its key
    /// is judged. Called by the SDKs' `run.effect` only.
    ///
    /// Records how an Effect's body ended (ADR 0106), judged by whether the
    /// engine sent anything for it: a body that returned a value the Effect
    /// journal keeps is `done` and never runs again; one that did not, with
    /// nothing sent or repeatable, is `dropped`, and runs at its next
    /// declaration; one that sent something and is not repeatable is
    /// `uncertain` until a person reconciles it. A returned value larger than
    /// `effect.output.max_size` with nothing sent raises
    /// `effect_output_invalid`. Called by the SDKs' `run.effect` only.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn effect<F, T, E>(&self, key: impl Into<String>, body: F) -> DeclareEffect<'_, F, T, E>
    where
        F: FnOnce(crate::Effect) -> Result<T, E>,
        T: Serialize + DeserializeOwned + Send + 'static,
        E: From<Error> + Into<crate::BoxError> + 'static,
    {
        DeclareEffect::new(&self.inner, key.into(), body)
    }

    /// Leaving the scope or `close()` stops the Run with a Checkpoint.
    /// `finish()` ends it.
    ///
    /// Closes the Run for every clone, as [`crate::Run::close`] does, and
    /// returns once it is closed.
    ///
    /// Stops a Run at its next safe point, `stopped` and `incomplete`: no
    /// attempt in flight commits, and its work items return to pending.
    /// Answers its Run report; an ended Run's report is answered as it is.
    /// A Run whose engine died is stopped by this engine, which takes its
    /// writer role at the next run epoch; a Run another engine writes is
    /// stopped by that engine, the owner the Run index names.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// As [`crate::Run::close`].
    pub fn close(&self) -> Result<(), Error> {
        let run = self.inner.clone();
        self.inner.host.wait(async move { run.close().await })
    }
}

/// C-SEND-SYNC: the blocking handles move between threads, are shared
/// between them and outlive the borrow that made them (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    const fn send_static<T: Send + 'static>() {}
    send_sync_static::<ClientConnection>();
    send_sync_static::<Run>();
    send_sync_static::<Page>();
    send_sync_static::<Response>();
    send_sync_static::<Exchange>();
    send_static::<Call<RunReport>>();
    send_static::<Query<Value>>();
    send_static::<Start>();
    send_static::<HandlerlessStart>();
    send_static::<RawCall>();
    send_static::<SaveFile<serde_json::Value>>();
};
