//! The Connection: what a program holds to talk to one engine (ADR 0081).
//! It takes its runtime as a value, opens its transport and says `hello` on
//! that runtime, and hands out the call builders and the Runs it starts.
//! Its handles are cheap clones, `Send + Sync + 'static`; closing it closes
//! its Runs first (ADR 0078), and dropping its last handle shuts a runtime
//! it owns down in the background, never on the async worker that drops
//! it. It saves a file to the program's path (ADR 0116): it hands the
//! engine the path, or writes the bytes the engine streams. A remote
//! Daemon's Connection reaches its engine again by itself once the link
//! drops, within `timeout.connect` (spec 606; see `relink`).
//!
//! Size: one concern, the Connection lifecycle (opening, `hello`, relink,
//! closing, file saving, handler request streams and call/stream dispatch),
//! kept in one module so its private `Inner` state stays encapsulated behind
//! `ClientConnection`.

use std::fmt::Debug;
use std::future::{Future, IntoFuture};
use std::io;
use std::marker::PhantomData;
use std::panic;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_protocol::connection::{HELLO, HelloParams, HelloResult};
use goodfetch_protocol::convert::{ConvertParams, ConvertResult, DOCUMENT_CONVERT};
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::jsonrpc::META;
use goodfetch_protocol::log::{CONNECTION_SET_LOG_LEVEL, LogLevel, LogLevelSet, SetLogLevelParams};
use goodfetch_protocol::page::{BodyHandle, CHUNK, Chunk};
use goodfetch_protocol::settings::{ProjectSettings, TIMEOUT_CLOSE};
use serde::Serialize;
use serde::de::{DeserializeOwned, Error as _};
use serde_json::Value;
use tokio::runtime::{Handle, Runtime};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinError;
use tokio_util::task::TaskTracker;

use crate::call::{self, Call, Query, Reply};
use crate::call_bounds::CallBounds;
use crate::connect_timeout::{self, ConnectTimeout};
use crate::error::Error;
use crate::event_stream::EventStream;
use crate::file_saving::{self, FileSaving, FolderSaving};
use crate::handler::{HandlerCall, HandlerRequests, Streams};
use crate::listener_queue::ListenerQueue;
use crate::logging;
use crate::published::Published;
use crate::raw_call::RawCall;
use crate::redirect::{RedirectConfig, RedirectSlot};
use crate::relink::Relinking;
use crate::rpc::{self, CallId, Heard, Outgoing, OutgoingParams, Sender};
use crate::sync::{AtomicBool, Mutex, MutexGuard};
use crate::trace_context::{self, TraceContextSource};
use crate::transport::{self, Endpoint, Network};

/// How many `$/chunk` notifications a save takes ahead of those it has
/// written: the credits it grants when its call is sent, then one more for
/// each chunk written.
const CHUNKS_AHEAD: u32 = 16;

/// Bounds `future` to `expiry` on `handle`'s timer so it runs on any
/// executor (ADR 0081).
fn timeout_on<F: IntoFuture>(
    handle: &Handle,
    expiry: tokio::time::Instant,
    future: F,
) -> tokio::time::Timeout<F::IntoFuture> {
    let _entered = handle.enter();
    tokio::time::timeout_at(expiry, future.into_future())
}

/// Extension on `tokio::runtime::Handle` to compute a sleep deadline under
/// `handle`'s reactor from any executor.
trait HandleTimerExt {
    fn enter_sleep_deadline(&self, after: Duration) -> tokio::time::Instant;
}

impl HandleTimerExt for Handle {
    fn enter_sleep_deadline(&self, after: Duration) -> tokio::time::Instant {
        let _entered = self.enter();
        tokio::time::sleep(after).deadline()
    }
}

/// The runtime a Connection's tasks run on. Cloning it shares the runtime:
/// one the Connection owns shuts down once every clone, and every
/// Connection opened on it, is dropped, so an opening that failed can open
/// another Connection on the same runtime.
#[derive(Clone, Debug)]
pub struct ConnectionRuntime(Kind);

#[derive(Clone, Debug)]
enum Kind {
    /// One the Connection owns and shuts down with its last handle.
    Owned(Arc<Owned>),
    /// One the program drives, which outlives the Connection.
    Driven(Handle),
}

impl ConnectionRuntime {
    /// A runtime the Connection owns, which `goodfetch-runtime` builds. It
    /// runs its tasks on its own worker threads, so it must be a
    /// multi-thread one: nothing drives a current-thread runtime the
    /// Connection owns. Dropping the Connection's last handle, and this
    /// value's last clone, shuts it down in the background.
    pub fn owned(runtime: Runtime) -> Self {
        Self(Kind::Owned(Arc::new(Owned(Some(runtime)))))
    }

    /// The runtime behind `handle`, which the program drives and which
    /// outlives the Connection: an executable's own, or the test helper's
    /// paused current-thread runtime, whose `block_on` drives the
    /// Connection's tasks with the test's.
    pub fn driven(handle: Handle) -> Self {
        Self(Kind::Driven(handle))
    }

    /// Its handle, and the runtime itself when the Connection owns it.
    fn split(self) -> (Handle, Option<Arc<Owned>>) {
        match self.0 {
            Kind::Owned(owned) => (owned.handle(), Some(owned)),
            Kind::Driven(handle) => (handle, None),
        }
    }
}

/// The runtime a Connection owns, if any, shut down in the background
/// when it is dropped: dropping a runtime on an async worker would panic.
#[derive(Debug)]
struct Owned(Option<Runtime>);

impl Owned {
    /// The runtime's handle.
    fn handle(&self) -> Handle {
        self.0
            .as_ref()
            .expect("invariant: an owned runtime is taken only when it is dropped")
            .handle()
            .clone()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// The crate-internal core of a [`ClientConnection`]: holds the transport,
/// runtime, tasks, subscriptions and file-saving machinery without referencing
/// any higher-level handle (`Run`, `RunView`, `Start`, `Schedules`).
#[derive(Clone, Debug)]
pub(crate) struct Core(Arc<Inner>);

/// A Connection to one engine. Cloning it is cheap and every clone is the
/// same Connection.
///
/// It belongs to the process that opened it: in another, such as the child
/// of a `fork`, each use of it or of a value under it fails with
/// `connection_forked` before anything reaches its engine, and that
/// process opens a Connection of its own (ADR 0078).
///
/// After `hello`, the Connection paces calls to the engine's
/// `max_calls_in_flight`, queues excess calls in admission order under
/// their explicit or `hello.timeouts` deadlines, and enforces the Client's
/// own `connection.max_pending_calls` and
/// `connection.max_queued_write_bytes` bounds (`connection_overloaded`,
/// distinct from the engine's `too_many_calls`). Each event stream on its
/// Subscription holds up to `max_listener_queue` unread events before
/// ending with `listener_events_lost`.
#[derive(Clone, Debug)]
pub struct ClientConnection(Core);

#[derive(Debug)]
struct Inner {
    sender: Sender,
    /// Shared slot for the `run_moved` redirect follower attached after `hello`
    /// on Daemon connections (ADR 0055).
    redirect: RedirectSlot,
    /// The streams of the engine's requests the program serves.
    streams: Streams,
    /// Its own Subscription, which the streams of the events the engine
    /// publishes share.
    published: Published,
    /// The runtime its tasks run on.
    handle: Handle,
    tasks: TaskTracker,
    /// The calls `blocking` hands to the runtime, which `close()` never
    /// waits for, as one of them may be that `close()`.
    handed: TaskTracker,
    /// The Runs it started, which `close()` closes first. A Run holds its
    /// Connection, so the Connection only refers to it.
    runs: Mutex<Vec<Weak<dyn Closes>>>,
    /// The level its engine was last told to send its logs at (ADR 0078):
    /// `hello`'s, then each one a start told it, which a remote Daemon
    /// reached again is greeted with.
    log_level: Arc<Mutex<LogLevel>>,
    /// The project file its program read (ADR 0083), which each Run's
    /// start and its own `config.explain` carry, if it read one.
    project: Option<ProjectSettings>,
    /// Whether this Connection reaches a Daemon (`Endpoint::Daemon` or
    /// `Endpoint::Exposed`) rather than an Attached or in-memory Linked engine.
    is_daemon: bool,
    /// Whether this Connection reaches an Exposed (remote) Daemon rather than
    /// a local engine (`Endpoint::Exposed`).
    is_exposed: bool,
    /// Whether a close has returned, after which closing again does
    /// nothing, even when that close timed out with a task still running.
    closed: AtomicBool,
    /// Whether `ConnectOptions::resolve_secret()` declared a caller secret
    /// resolver on this Connection (ADRs 0092 and 0104).
    resolve_secret_declared: AtomicBool,
    /// Whether Runs started without `recording` replay an empty recording (`TestEngine`, ADR 0105).
    default_empty_replay: AtomicBool,
    /// Held only to be dropped with the Connection's last handle.
    _runtime: Option<Arc<Owned>>,
}

impl ClientConnection {
    /// Opens a Connection to the engine at `endpoint` over `network`, on
    /// `runtime`, and says `hello`, waiting for its answer as long as it
    /// takes. The Connection holds its calls within the bounds `hello`'s
    /// own settings give, `connection.max_pending_calls` and
    /// `connection.max_queued_write_bytes` (refusing excess calls unsent
    /// with `connection_overloaded`, distinct from the engine's
    /// `too_many_calls`), and sends at most the `max_calls_in_flight` its
    /// engine answers at once, queuing the rest under their explicit
    /// `timeout` or resolved `hello.timeouts` deadlines (failing with
    /// `deadline_exceeded` and `waited_for: calls_in_flight`, or `hello`
    /// while reconnecting; issue 3189).
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a bound that is no whole number of 1 or more,
    /// before the engine is reached, `connection_lost` when the transport
    /// cannot reach the engine, and whatever `hello`'s call fails with.
    pub async fn open(
        runtime: ConnectionRuntime,
        network: &Network,
        endpoint: &Endpoint,
        hello: HelloParams,
    ) -> Result<(Self, HelloResult), Error> {
        Self::open_within(
            runtime,
            network,
            endpoint,
            hello,
            ConnectTimeout::Off,
            ListenerQueue::DEFAULT,
            None,
            None,
        )
        .await
    }

    /// Opens a Connection as [`ClientConnection::open`] does, waiting for
    /// `hello`'s answer within `timeout` (ADR 0083); past it, the
    /// Connection is closed. Each stream of its own Subscription, such as a
    /// Session's, holds at most `listener_queue` (`max_listener_queue`,
    /// 1,024 by default) unread events before losing further events and
    /// ending with `listener_events_lost`. Each Run it starts and its own
    /// `config.explain` carry `project`, the project file its program read,
    /// if any (ADR 0083). Each call, `hello`'s included, carries the Trace
    /// context `trace_context_source` reads on the thread that makes it,
    /// and none without it (ADR 0132).
    ///
    /// # Errors
    ///
    /// As [`ClientConnection::open`], [`ConnectTimeout::check`]'s refusal,
    /// and `deadline_exceeded` when the transport's opening, such as an
    /// Exposed Daemon's WebSocket handshake, and `hello`'s answer did not
    /// both come within `timeout`, its `limit` naming `timeout.connect`
    /// and the layer that set it, and `waited_for` `hello`.
    #[expect(
        clippy::too_many_arguments,
        reason = "what a Product's connect() opens a Connection with, each the program's own or the opening's: bundled, they would only travel together to this one call"
    )]
    pub async fn open_within(
        runtime: ConnectionRuntime,
        network: &Network,
        endpoint: &Endpoint,
        hello: HelloParams,
        timeout: ConnectTimeout,
        listener_queue: ListenerQueue,
        project: Option<ProjectSettings>,
        trace_context_source: Option<Arc<dyn TraceContextSource>>,
    ) -> Result<(Self, HelloResult), Error> {
        timeout.check()?;
        let bounds = CallBounds::of(&hello.settings)?;
        let (handle, owned) = runtime.split();
        let tasks = TaskTracker::new();
        let (network, endpoint) = (network.clone(), endpoint.clone());
        let deadline = timeout.deadline();
        // One expiry for the transport's opening and `hello`'s answer: an
        // Exposed Daemon's WebSocket handshake can hang as `hello` can.
        // Enter the Connection's runtime so the timer works on any executor
        // (ADR 0081).
        let expiry = deadline
            .as_ref()
            .map(|(after, _)| handle.enter_sleep_deadline(*after));
        let opened = open_transport(
            &tasks,
            &handle,
            &network,
            &endpoint,
            expiry,
            deadline.as_ref(),
        )
        .await?;
        if let Some(process) = opened.process {
            logging::spawn_under_opener(process.watch(), &handle, &tasks);
        }
        let streams = Streams::new(trace_context_source.clone(), hello.handlers.clone());
        let sender = rpc::start(
            opened.link,
            &handle,
            &tasks,
            streams.clone(),
            bounds,
            trace_context_source,
        );
        let published = Published::new(
            sender.clone(),
            handle.clone(),
            tasks.clone(),
            listener_queue,
        );
        let is_daemon = matches!(endpoint, Endpoint::Daemon(_) | Endpoint::Exposed(_));
        let is_exposed = matches!(endpoint, Endpoint::Exposed(_));
        let log_level = Arc::new(Mutex::new(hello.log_level.unwrap_or_default()));
        let connection = Self(Core(Arc::new(Inner {
            sender,
            redirect: RedirectSlot::new(),
            streams,
            published,
            handle,
            tasks,
            handed: TaskTracker::new(),
            runs: Mutex::new(Vec::new()),
            log_level: Arc::clone(&log_level),
            project,
            is_daemon,
            is_exposed,
            closed: AtomicBool::new(false),
            resolve_secret_declared: AtomicBool::new(false),
            default_empty_replay: AtomicBool::new(false),
            _runtime: owned,
        })));
        let said = connection.call::<HelloResult>(HELLO, &hello).no_timeout();
        let said = match expiry {
            Some(expiry) => timeout_on(&connection.0.0.handle, expiry, said)
                .await
                .unwrap_or_else(|_| Err(Error::timed_out())),
            None => said.await,
        };
        match said {
            Ok(said) => {
                connection.finish_opening(
                    network,
                    endpoint,
                    hello,
                    log_level,
                    bounds,
                    deadline.as_ref().map(|(after, _)| *after),
                    &said,
                );
                Ok((connection, said))
            }
            Err(error) => {
                connection.close().await?;
                Err(match (error, deadline) {
                    (error, Some((after, limit)))
                        if !error.is_answer() && error.code() == ErrorCode::DEADLINE_EXCEEDED =>
                    {
                        connect_timeout::exceeded(after, limit)
                    }
                    (error, _) => error,
                })
            }
        }
    }

    /// Configures call cap, `run_moved` redirector, and relinking after `hello`.
    #[expect(
        clippy::too_many_arguments,
        reason = "post-hello setup fields moved directly from open_within"
    )]
    fn finish_opening(
        &self,
        network: Network,
        endpoint: Endpoint,
        hello: HelloParams,
        log_level: Arc<Mutex<LogLevel>>,
        bounds: CallBounds,
        connect_timeout: Option<Duration>,
        said: &HelloResult,
    ) {
        let sender = &self.0.0.sender;
        sender.greeted(said.max_calls_in_flight, said.timeouts.clone());
        // Follow `run_moved` redirects to a Group member's
        // `advertise_url` once on Daemon connections (ADR 0055).
        if self.0.0.is_daemon {
            self.attach_redirector(
                &endpoint,
                network.clone(),
                hello.clone(),
                bounds,
                connect_timeout,
            );
        }
        // A remote Daemon is reached again once its link drops (spec 606).
        if matches!(endpoint, Endpoint::Exposed(_)) {
            let relinking = Relinking::new(
                network,
                endpoint,
                hello,
                log_level,
                connect_timeout,
                self.0.0.handle.clone(),
                self.0.0.tasks.clone(),
            );
            sender.relink_with(relinking, said.engine_instance.clone());
        }
    }

    /// Attaches the `run_moved` redirect follower to this Connection's sender.
    fn attach_redirector(
        &self,
        endpoint: &Endpoint,
        network: Network,
        hello: HelloParams,
        bounds: CallBounds,
        connect_timeout: Option<Duration>,
    ) {
        let ca_file = match endpoint {
            Endpoint::Exposed(exposed) => exposed.ca_file.clone(),
            _ => None,
        };
        let log_level = Arc::clone(&self.0.0.log_level);
        self.0.0.redirect.attach(RedirectConfig {
            network,
            hello,
            log_level: Arc::new(move || *log_level.lock()),
            streams: self.0.0.streams.clone(),
            bounds,
            ca_file,
            connect_timeout,
            runtime: self.0.0.handle.clone(),
            tracker: self.0.0.tasks.clone(),
        });
    }

    /// The call of `method` with `params`, whose reply reads as `T`.
    pub fn call<T: DeserializeOwned>(&self, method: &str, params: &impl Serialize) -> Call<T> {
        Call::new(
            self.sender(),
            self.redirect_slot(),
            method,
            typed_params(method, params),
        )
    }

    /// The raw call of `operation` (ADR 0099), its params and its result
    /// the wire's JSON, which awaiting sends: the Products' `call`.
    pub fn raw_call(&self, operation: &str) -> RawCall {
        RawCall::new(self.sender(), self.redirect_slot(), operation, None)
    }

    /// Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
    /// Markdown, fields, or per-page/layout views with zero network, browser,
    /// Run, or persistence.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn convert(&self, params: &ConvertParams) -> Call<ConvertResult> {
        self.call(DOCUMENT_CONVERT.name, params)
    }

    /// The query of `method` with `params`, whose answer reads as `T`.
    pub fn query<T: DeserializeOwned>(&self, method: &str, params: &impl Serialize) -> Query<T> {
        Query::new(
            self.sender(),
            self.redirect_slot(),
            method,
            typed_params(method, params),
        )
    }

    /// Sends the call of `method` with `params`, a sequence that streams
    /// one item in each `item` notification, and returns the stream of
    /// those items, each notification's params read as `T`: the way down
    /// for a Product's sequence whose items are not event batches, such as
    /// Foxhound's `run.records` and its `$/record` (ADR 0103). The stream
    /// grants its credits and cancels its call on drop as an
    /// [`EventStream`] of events does, and ends when the call answers.
    pub fn stream<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
        item: &'static str,
    ) -> EventStream<T> {
        EventStream::open(
            self.sender(),
            self.redirect_slot(),
            method,
            typed_params(method, params),
            item,
            Box::new(|data| serde_json::from_value(data).map_err(Error::shape)),
        )
    }

    /// Sends the call of `method` with `params`, a sequence whose items
    /// arrive in `$/chunk` notifications carrying Base64-encoded bytes (such
    /// as `export.stream`), decoded in order under `$/credit` backpressure.
    pub fn stream_chunks(&self, method: &str, params: &impl Serialize) -> EventStream<Vec<u8>> {
        self.0.stream_chunks(method, params)
    }

    /// Opens a bidirectional streaming call of `method` with `params` (such as
    /// Foxhound's `run.add_seeds`), letting the caller observe incoming
    /// notifications (`$/credit`, `$/enqueued`) and send notifications
    /// (`$/seeds`) until the call answers.
    pub fn feed(&self, method: &str, params: &impl Serialize) -> crate::Feed {
        crate::Feed::open(self.sender(), method, typed_params(method, params))
    }

    /// Fails unless the calling process opened the Connection, as each
    /// use of it does: a Product crate's connection checks it before it
    /// waits on tasks of its own.
    ///
    /// # Errors
    ///
    /// `connection_forked` in another process, such as the child of a
    /// `fork`.
    pub fn ensure_opener(&self) -> Result<(), Error> {
        self.0.ensure_opener()
    }

    /// Whether the Connection's `close()` has ended.
    pub(crate) fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    /// The crate-internal core shared with handles, views and copies.
    pub(crate) fn core(&self) -> &Core {
        &self.0
    }

    /// The handle the calls of the Connection's handles go through.
    pub(crate) fn sender(&self) -> Sender {
        self.0.sender()
    }

    /// The Connection's `run_moved` redirect slot (ADR 0055).
    pub(crate) fn redirect_slot(&self) -> RedirectSlot {
        self.0.redirect_slot()
    }

    /// The save of a file to the program's `path` through the call of
    /// `method` with `params`, whose reply reads as `T`, which awaiting it
    /// sends; `call` names the call the program made, which a failure's fix
    /// names. A relative path resolves against the working directory. Every
    /// engine a Connection reaches is on the program's machine, linked,
    /// Attached or a Daemon on a local socket, so the call carries the
    /// absolute path and the engine writes it under ADR 0116's rule; an
    /// engine that cannot reach the path streams the file in `$/chunk`
    /// notifications under `$/credit`, and answers `written: false`, and
    /// the Connection writes the chunks to the path, whole or not at all,
    /// on its tracker.
    pub fn save_file<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        self.0.save_file(method, params, path, call)
    }

    /// The save of a static folder to the program's `path` through the call of
    /// `method` with `params`, whose reply reads as `T`, which awaiting it
    /// sends; `call` names the call the program made, which a failure's fix
    /// names. An Attached engine receives the absolute path and switches it
    /// directly under ADR 0116; a Daemon streams a `GFSE` framed folder bundle
    /// in `$/chunk` notifications under `$/credit` and answers `written: false`,
    /// which the Connection unpacks into a hidden sibling staging folder and
    /// switches into place atomically on its tracker.
    pub fn save_folder<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        self.0.save_folder(method, params, path, call)
    }

    /// Runs the blocking `work` on one of the Connection's tracked blocking
    /// threads (ADR 0060), never on its runtime's workers, such as the
    /// handlers a Product's blocking API calls (ADR 0081), and returns what
    /// it returns.
    ///
    /// # Errors
    ///
    /// What `work` returns, `closed` once the Connection's runtime has
    /// shut down, and `connection_forked` in a process other than the one
    /// that opened it.
    ///
    /// # Panics
    ///
    /// A panic in `work` resumes in the awaiting future.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not stop `work`: it runs to its end on its
    /// thread, and what it returns is dropped.
    pub async fn run_blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.0.run_blocking(work).await
    }

    /// The engine's requests of `method`, such as the Crawl requests a
    /// crawl's handlers answer (ADR 0093), from now until the Connection
    /// ends or the stream is dropped. The engine's requests of a method no
    /// stream serves are answered with the protocol's method error.
    ///
    /// # Errors
    ///
    /// `internal` while another stream serves `method`, and
    /// `closed` once the Connection has ended.
    pub fn handler_requests(&self, method: &str) -> Result<HandlerRequests, Error> {
        self.0.0.streams.open(method)
    }

    pub(crate) fn mark_resolve_secret_declared(&self) {
        self.0
            .0
            .resolve_secret_declared
            .store(true, Ordering::Release);
    }

    pub(crate) fn is_resolve_secret_declared(&self) -> bool {
        self.0.0.resolve_secret_declared.load(Ordering::Acquire)
    }

    /// Opens the one typed [`EventStream`] for a declared SDK handler `name`
    /// of Plugin kind `kind` (ADRs 0081 and 0104). Spawns no task; dropping a
    /// call unanswered fails it with the kind's unreachable code, and dropping
    /// the stream fails every held call with that code.
    ///
    /// # Errors
    ///
    /// `setting_invalid` when `name` was not declared for `kind` or another
    /// stream is already open for `name`, and `closed` once the Connection has
    /// ended.
    pub(crate) fn open_typed_handler_stream<T: Send + 'static>(
        &self,
        kind: &'static str,
        name: &str,
        decode: fn(HandlerCall) -> Result<T, Error>,
    ) -> Result<EventStream<T>, Error> {
        let stream = self.0.0.streams.open_named(kind, name)?;
        Ok(EventStream::from_items(
            crate::handler::MappedHandlerStream::new(stream, decode),
        ))
    }

    /// Registers a Product-specific Plugin kind's wire methods and
    /// `<kind>_unavailable` error builder so incoming engine calls route to
    /// [`ClientConnection::named_handler_requests`] without `goodfetch-collie-client`
    /// naming Product-specific kinds (ADRs 0087 and 0104).
    ///
    /// ```no_run
    /// # use goodfetch_collie_client::ClientConnection;
    /// # use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
    /// # fn register(connection: &ClientConnection) {
    /// connection.register_handler_kind("custom", &["custom.call"], |handler| ErrorObject {
    ///     code: -32000,
    ///     message: format!("SDK handler `{handler}` left its call unanswered"),
    ///     data: ErrorData {
    ///         code: "custom_unavailable".to_owned(),
    ///         retryable: true,
    ///         details: Default::default(),
    ///     },
    /// });
    /// # }
    /// ```
    pub fn register_handler_kind(
        &self,
        kind: &'static str,
        methods: &'static [&'static str],
        unavailable: fn(&str) -> goodfetch_protocol::jsonrpc::ErrorObject,
    ) {
        self.0.0.streams.register_kind(kind, methods, unavailable);
    }

    /// Opens the one [`EventStream`] of Plugin-kind calls for a handler `name`
    /// of kind `kind` declared in `hello.handlers` (ADR 0104).
    ///
    /// ```no_run
    /// # use goodfetch_collie_client::{ClientConnection, Error};
    /// # fn open_stream(connection: &ClientConnection) -> Result<(), Error> {
    /// let _stream = connection.named_handler_requests("custom", "mine")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// `setting_invalid` when `name` was not declared for `kind` or another
    /// stream is already open for `name`, and `closed` once the Connection has
    /// ended.
    pub fn named_handler_requests(
        &self,
        kind: &'static str,
        name: &str,
    ) -> Result<EventStream<HandlerCall>, Error> {
        let stream = self.0.0.streams.open_named(kind, name)?;
        Ok(EventStream::from_items(stream))
    }

    /// Closes the Connection: first every Run it started that is still
    /// open, as [`crate::Run::close`] does, each closed at once even when
    /// `timeout.close` runs out before its abort, then every call in flight fails with
    /// `call_cancelled`, `by: program` and `closed: connection`, and every
    /// later one with `closed`; the engine reads the end
    /// of its input, and an Attached engine exits. Returns once the
    /// Connection's tasks have ended, or once `timeout.close` has run out.
    /// Closing again does nothing. A Connection to a Daemon only
    /// disconnects: the Daemon goes on.
    ///
    /// # Errors
    ///
    /// The first error a Run's close failed with, and `deadline_exceeded`
    /// when `timeout.close` ran out first; the Connection closes all the
    /// same. `connection_forked` in a process other than the one that
    /// opened it, where it closes nothing.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after its first poll leaves every Run it
    /// started closed, the aborts it had not sent unsent, and the
    /// Connection open.
    pub async fn close(&self) -> Result<(), Error> {
        self.ensure_opener()?;
        if self.0.0.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        // The timer is the Connection's runtime's, so the close runs on
        // any executor (ADR 0081).
        let bounded = {
            let _entered = self.0.0.handle.enter();
            tokio::time::timeout(close_timeout(), self.close_unbounded())
        };
        let closed = match bounded.await {
            Ok(closed) => closed,
            Err(_elapsed) => {
                self.0.0.sender.close();
                self.0.0.tasks.close();
                Err(Error::timed_out())
            }
        };
        self.0.0.closed.store(true, Ordering::Release);
        closed
    }

    /// Closes the Connection as [`ClientConnection::close`] says, however
    /// long it takes.
    async fn close_unbounded(&self) -> Result<(), Error> {
        // Every Run is closed before the first abort is sent, so one the
        // close's timeout cut short before its abort is closed all the same.
        let closing: Vec<_> = std::mem::take(&mut *self.0.runs())
            .iter()
            .filter_map(Weak::upgrade)
            .map(Closes::close)
            .collect();
        let mut closed = Ok(());
        for run in closing {
            let result = run.await;
            closed = closed.and(result);
        }
        self.0.0.sender.close();
        self.0.0.tasks.close();
        self.0.0.tasks.wait().await;
        closed
    }

    /// Runs `future` on the Connection's runtime and blocks the calling
    /// thread, and only it, until it ends: `blocking`'s every call.
    pub(crate) fn wait<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        self.0.wait(future)
    }

    /// Marks this Connection as belonging to a `TestEngine` (ADR 0105): every
    /// Run started without `recording` replays an empty recording.
    #[doc(hidden)]
    pub fn enable_empty_replay_by_default(&self) {
        self.0.0.default_empty_replay.store(true, Ordering::Relaxed);
    }

    /// Runs blocking test-kit work on this Connection's blocking thread pool,
    /// tracked by the Connection's task tracker (ADR 0105).
    ///
    /// # Errors
    ///
    /// Returns any error produced by `work`, `connection_forked` in a child
    /// process, or `internal` if the blocking task failed to join.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future stops awaiting the result while the
    /// already-started closure finishes on the blocking pool.
    #[cfg(feature = "test-util")]
    #[doc(hidden)]
    pub async fn run_blocking_in_test<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.0.run_blocking(work).await
    }

    /// The project file it carries (ADR 0083), the one its program read,
    /// as layer 3 of each Run it starts and of its own `config.explain`,
    /// if it read one.
    #[must_use]
    pub fn project(&self) -> Option<&ProjectSettings> {
        self.0.project()
    }
}

impl Core {
    /// Sends the call of `method` with `params`, whose reply reads as `T`.
    pub(crate) fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
    ) -> Call<T> {
        Call::new(
            self.sender(),
            self.redirect_slot(),
            method,
            typed_params(method, params),
        )
    }

    /// Sends the call of `method` with `params`, a sequence streaming `item` notifications.
    pub(crate) fn stream<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
        item: &'static str,
    ) -> EventStream<T> {
        EventStream::open(
            self.sender(),
            self.redirect_slot(),
            method,
            typed_params(method, params),
            item,
            Box::new(|data| serde_json::from_value(data).map_err(Error::shape)),
        )
    }

    /// Sends the call of `method` with `params`, streaming `$/chunk` bytes.
    pub(crate) fn stream_chunks(
        &self,
        method: &str,
        params: &impl Serialize,
    ) -> EventStream<Vec<u8>> {
        EventStream::open(
            self.sender(),
            self.redirect_slot(),
            method,
            typed_params(method, params),
            CHUNK,
            Box::new(decode_chunk),
        )
    }

    pub(crate) fn ensure_opener(&self) -> Result<(), Error> {
        self.0.sender.ensure_opener()
    }

    pub(crate) fn in_opener(&self) -> bool {
        self.0.sender.in_opener()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::Acquire)
    }

    pub(crate) fn is_daemon(&self) -> bool {
        self.0.is_daemon
    }

    pub(crate) fn is_exposed(&self) -> bool {
        self.0.is_exposed
    }

    pub(crate) fn default_empty_replay(&self) -> bool {
        self.0.default_empty_replay.load(Ordering::Relaxed)
    }

    pub(crate) fn project(&self) -> Option<&ProjectSettings> {
        self.0.project.as_ref()
    }

    pub(crate) fn sender(&self) -> Sender {
        self.0.sender.clone()
    }

    pub(crate) fn redirect_slot(&self) -> RedirectSlot {
        self.0.redirect.clone()
    }

    pub(crate) fn published(&self) -> &Published {
        &self.0.published
    }

    pub(crate) fn save_file<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        self.save_with_kind(method, params, path, call, SaveKind::File)
    }

    pub(crate) fn save_folder<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        self.save_with_kind(method, params, path, call, SaveKind::Folder)
    }

    fn save_with_kind<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
        kind: SaveKind,
    ) -> SaveFile<T> {
        SaveFile {
            core: self.clone(),
            method: method.to_owned(),
            params: typed_params(method, params),
            path: path.to_owned(),
            call: call.to_owned(),
            kind,
            timeout: None,
            reply: PhantomData,
        }
    }

    /// Tells the engine `level` when it differs from the last one told.
    pub(crate) async fn follow_log_level(&self, level: LogLevel) -> Result<(), Error> {
        let told = std::mem::replace(&mut *self.log_level(), level);
        if told == level {
            return Ok(());
        }
        let params = SetLogLevelParams { log_level: level };
        match self
            .call::<LogLevelSet>(CONNECTION_SET_LOG_LEVEL.name, &params)
            .await
        {
            Ok(LogLevelSet {}) => Ok(()),
            Err(error) if error.is_ended_by_close() => Err(error),
            Err(error) => {
                let mut current = self.log_level();
                if *current == level {
                    *current = told;
                }
                drop(current);
                tracing::warn!(
                    target: logging::CLIENT,
                    log_level = level.as_str(),
                    %error,
                    "The engine did not take the log level `{}`; it keeps sending its logs at `{}`.",
                    level.as_str(),
                    told.as_str(),
                );
                Ok(())
            }
        }
    }

    async fn saved(
        &self,
        method: String,
        params: Value,
        timeout: Option<Duration>,
        mut saving: Saving,
    ) -> Result<Value, Error> {
        let method_arc: Arc<str> = Arc::from(method);
        let deadline = timeout.map(call::kept_by_client);
        let (call_params, redirect_saved) = if self.0.redirect.is_enabled() {
            let shared = Arc::new(params);
            (
                OutgoingParams::Shared(Arc::clone(&shared)),
                Some((Arc::clone(&method_arc), shared)),
            )
        } else {
            (OutgoingParams::Owned(params), None)
        };
        let (notified, mut heard) = mpsc::channel(CHUNKS_AHEAD as usize + 1);
        let (reply, mut replied) = oneshot::channel();
        saving.id = self.0.sender.stream(Outgoing {
            method: method_arc,
            params: call_params,
            timeout: deadline,
            reply,
            notified: Some(notified),
            on_sent: None,
            streams_itself: true,
            resend: true,
        });
        let result = loop {
            tokio::select! {
                biased;
                Some(heard) = heard.recv() => self.hear(heard, &mut saving).await?,
                result = &mut replied => break result.map_err(|_| Error::closed()),
            }
        };
        let result = match result? {
            Ok(value) => value,
            Err(error)
                if saving.sink.is_none()
                    && error.code() == ErrorCode::RUN_MOVED
                    && let Some(advertise_url) =
                        error.detail_text("advertise_url").map(str::to_owned)
                    && let Some((redir_method, shared)) = redirect_saved =>
            {
                let guard = self
                    .0
                    .redirect
                    .open_channel(&advertise_url, deadline, error)
                    .await?;
                saving.sender = guard.sender().clone();
                let (notified, mut redir_heard) = mpsc::channel(CHUNKS_AHEAD as usize + 1);
                let (reply, mut redir_replied) = oneshot::channel();
                saving.id = guard.sender().stream(Outgoing {
                    method: redir_method,
                    params: OutgoingParams::Shared(shared),
                    timeout: deadline,
                    reply,
                    notified: Some(notified),
                    on_sent: None,
                    streams_itself: true,
                    resend: true,
                });
                let redir_result = loop {
                    tokio::select! {
                        biased;
                        Some(heard) = redir_heard.recv() => self.hear(heard, &mut saving).await?,
                        result = &mut redir_replied => break result.map_err(|_| Error::closed()),
                    }
                };
                let value = redir_result??;
                while let Ok(heard) = redir_heard.try_recv() {
                    self.hear(heard, &mut saving).await?;
                }
                if value.get("written").and_then(Value::as_bool) != Some(true) {
                    self.finish(saving).await?;
                }
                return Ok(value);
            }
            Err(error) => return Err(error),
        };
        while let Ok(heard) = heard.try_recv() {
            self.hear(heard, &mut saving).await?;
        }
        if result.get("written").and_then(Value::as_bool) != Some(true) {
            self.finish(saving).await?;
        }
        Ok(result)
    }

    async fn hear(&self, heard: Heard, saving: &mut Saving) -> Result<(), Error> {
        match heard {
            Heard::Sent(id) => {
                saving.sender.credit(id, CHUNKS_AHEAD);
                Ok(())
            }
            Heard::Notified { method, params } if method == CHUNK => {
                let bytes = decode_chunk(params)?;
                let (given, path, call, kind, sink) = (
                    saving.given.clone(),
                    saving.path.clone(),
                    saving.call.clone(),
                    saving.kind,
                    saving.sink.take(),
                );
                let sink = self
                    .run_blocking(move || {
                        let mut sink = match sink {
                            Some(sink) => sink,
                            None => SavingSink::create_at(kind, &given, path, &call)?,
                        };
                        sink.write(&bytes)?;
                        Ok(sink)
                    })
                    .await?;
                saving.sink = Some(sink);
                if let Some(id) = saving.id.get() {
                    saving.sender.credit(id, 1);
                }
                Ok(())
            }
            Heard::Notified { .. } => Ok(()),
        }
    }

    async fn finish(&self, mut saving: Saving) -> Result<(), Error> {
        let (given, path, call, kind, sink) = (
            saving.given.clone(),
            saving.path.clone(),
            saving.call.clone(),
            saving.kind,
            saving.sink.take(),
        );
        self.run_blocking(move || {
            let sink = match sink {
                Some(sink) => sink,
                None => SavingSink::create_at(kind, &given, path, &call)?,
            };
            sink.finish()
        })
        .await
    }

    pub(crate) async fn read_body(&self, handle: BodyHandle) -> Result<Vec<u8>, Error> {
        self.run_blocking(move || {
            let path = PathBuf::from(handle.path);
            let unreadable = |source| Error::body_unreadable(&path, source);
            #[expect(
                clippy::disallowed_methods,
                reason = "a blocking task on the Connection's tracker reads the file"
            )]
            let bytes = std::fs::read(&path).map_err(unreadable)?;
            if u64::try_from(bytes.len()).ok() != Some(handle.size) {
                return Err(unreadable(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the file holds {} bytes where the body has {}",
                        bytes.len(),
                        handle.size
                    ),
                )));
            }
            Ok(bytes)
        })
        .await
    }

    pub(crate) async fn run_blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.ensure_opener()?;
        joined(self.0.tasks.spawn_blocking_on(work, &self.0.handle).await)?
    }

    pub(crate) fn register<R: Closes + 'static>(&self, run: &Arc<R>) {
        let run: Weak<R> = Arc::downgrade(run);
        let mut runs = self.runs();
        runs.retain(|known| known.strong_count() > 0);
        runs.push(run);
    }

    pub(crate) fn send_and_forget(&self, method: &str, params: &impl Serialize) {
        let Ok(mut params) = serde_json::to_value(params) else {
            return;
        };
        trace_context::carry(&mut params, self.0.sender.trace_context());
        let (reply, _dropped) = oneshot::channel();
        self.0.sender.call(Outgoing {
            method: Arc::from(method),
            params: OutgoingParams::Owned(params),
            timeout: None,
            reply,
            notified: None,
            on_sent: None,
            streams_itself: false,
            resend: true,
        });
    }
}

/// The narrow handle `blocking` needs to drive a future on a Connection's
/// runtime without holding the full Connection core.
#[derive(Clone, Debug)]
pub(crate) struct BlockingRuntime {
    handle: Handle,
    handed: TaskTracker,
    sender: Sender,
}

impl BlockingRuntime {
    pub(crate) fn wait<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        if !self.sender.in_opener() {
            let _runtime = self.handle.enter();
            let mut context = Context::from_waker(Waker::noop());
            return match pin!(future).poll(&mut context) {
                Poll::Ready(answer) => answer,
                Poll::Pending => Err(Error::connection_forked()),
            };
        }
        let (done, ended) = std::sync::mpsc::sync_channel(1);
        let callers = self.sender.trace_context();
        self.handed.spawn_on(
            trace_context::as_callers(callers, async move {
                let _gone = done.send(future.await);
            }),
            &self.handle,
        );
        ended.recv().unwrap_or_else(|_| Err(Error::closed()))
    }
}

impl Core {
    pub(crate) fn runtime(&self) -> BlockingRuntime {
        BlockingRuntime {
            handle: self.0.handle.clone(),
            handed: self.0.handed.clone(),
            sender: self.0.sender.clone(),
        }
    }

    pub(crate) fn wait<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        self.runtime().wait(future)
    }

    fn log_level(&self) -> MutexGuard<'_, LogLevel> {
        self.0.log_level.lock()
    }

    fn runs(&self) -> MutexGuard<'_, Vec<Weak<dyn Closes>>> {
        self.0.runs.lock()
    }
}

/// Opens the transport on `handle` under `tasks`, bounding it by `expiry`.
async fn open_transport(
    tasks: &TaskTracker,
    handle: &Handle,
    network: &Network,
    endpoint: &Endpoint,
    expiry: Option<tokio::time::Instant>,
    deadline: Option<&(Duration, goodfetch_protocol::settings::SettingLimit)>,
) -> Result<transport::Opened, Error> {
    let (opened_network, opened_endpoint) = (network.clone(), endpoint.clone());
    let deadline_owned = deadline.cloned();
    let opening = tasks.spawn_on(
        async move {
            let fut = transport::open(&opened_network, &opened_endpoint);
            match (expiry, deadline_owned) {
                (Some(expiry), Some((after, limit))) => {
                    let Ok(opened) = tokio::time::timeout_at(expiry, fut).await else {
                        return Err(connect_timeout::exceeded(after, limit));
                    };
                    opened.map_err(Error::unreachable)
                }
                _ => fut.await.map_err(Error::unreachable),
            }
        },
        handle,
    );
    joined(opening.await)?
}

#[derive(Clone, Copy, Debug)]
enum SaveKind {
    File,
    Folder,
}

#[derive(Debug)]
enum SavingSink {
    File(FileSaving),
    Folder(FolderSaving),
}

impl SavingSink {
    fn create_at(kind: SaveKind, given: &Path, path: PathBuf, call: &str) -> Result<Self, Error> {
        match kind {
            SaveKind::File => FileSaving::create_at(given, path, call).map(Self::File),
            SaveKind::Folder => FolderSaving::create_at(given, &path, call).map(Self::Folder),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        match self {
            Self::File(file) => file.write(bytes),
            Self::Folder(folder) => folder.write(bytes),
        }
    }

    fn finish(self) -> Result<(), Error> {
        match self {
            Self::File(file) => file.finish(),
            Self::Folder(folder) => folder.finish(),
        }
    }
}

/// The save of a file or folder to the program's path, whose reply reads as
/// `T`. Nothing is sent until it is awaited.
///
/// Awaiting it fails with `path_not_writable` or
/// `file_write_failed` when the Connection cannot write the path,
/// and with whatever the call fails with; none leaves a partial beside the
/// path or changes it before replacement.
///
/// # Cancel safety
///
/// Dropping the future removes the partial it was writing and stops the
/// engine's call with `$/cancel`; the path holds what it held before.
#[must_use = "a save is sent only when it is awaited"]
pub struct SaveFile<T> {
    core: Core,
    method: String,
    params: Result<Value, Error>,
    path: PathBuf,
    call: String,
    kind: SaveKind,
    timeout: Option<Duration>,
    reply: PhantomData<fn() -> T>,
}

impl<T> SaveFile<T> {
    /// Fails the save with `deadline_exceeded` if its reply has not come
    /// within `timeout`, the file it was writing removed.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Waits for the reply as long as the Connection lasts.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = None;
        self
    }
}

impl<T: DeserializeOwned + Send + 'static> SaveFile<T> {
    /// Sends the save on the Connection's runtime and blocks the calling
    /// thread until the file is saved.
    pub(crate) fn send_blocking(self) -> Result<T, Error> {
        let core = self.core.clone();
        core.wait(self.into_future())
    }
}

impl<T: DeserializeOwned + Send + 'static> IntoFuture for SaveFile<T> {
    type Output = Result<T, Error>;
    type IntoFuture = Reply<T>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            core,
            method,
            params,
            path: given,
            call,
            kind,
            timeout,
            reply: _,
        } = self;
        let trace_context = core.0.sender.trace_context();
        Box::pin(async move {
            let path = file_saving::absolute(&given, &call)?;
            let mut params = params?;
            let Value::Object(fields) = &mut params else {
                return Err(Error::shape(serde_json::Error::custom(
                    "a save's params are an object",
                )));
            };
            if !core.is_daemon() {
                fields.insert("path".to_owned(), to_value(&path)?);
            }
            trace_context::carry(&mut params, trace_context);
            let saving = Saving {
                given,
                path,
                call,
                kind,
                id: CallId::default(),
                sink: None,
                sender: core.0.sender.clone(),
            };
            let result = core.saved(method, params, timeout, saving).await?;
            serde_json::from_value(result).map_err(Error::shape)
        })
    }
}

/// Decodes one `$/chunk` notification's Base64 payload into its bytes.
fn decode_chunk(params: Value) -> Result<Vec<u8>, Error> {
    let chunk: Chunk = serde_json::from_value(params).map_err(Error::shape)?;
    BASE64.decode(chunk.data.as_bytes()).map_err(|error| {
        Error::shape(serde_json::Error::custom(format!(
            "a chunk's data is no Base64: {error}"
        )))
    })
}

/// A save under way: the path as given and resolved, the call that writes
/// it, its target kind, its id once admitted and the partial it has started,
/// if any chunk came. The Connection retires the id before delivering a reply.
struct Saving {
    given: PathBuf,
    path: PathBuf,
    call: String,
    kind: SaveKind,
    id: CallId,
    sink: Option<SavingSink>,
    sender: Sender,
}

impl Drop for Saving {
    fn drop(&mut self) {
        self.sender.cancel_call(&self.id);
    }
}

/// What a Connection closes before itself: a Run it started. The `host`
/// module, above the Connection, implements it (ADR 0126).
pub(crate) trait Closes: Debug + Send + Sync {
    /// Closes it at once, as [`crate::Run::close`] does; the future sends
    /// what the engine is told.
    fn close(self: Arc<Self>) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>;
}

impl Drop for Inner {
    fn drop(&mut self) {
        // In another process, such as the child of a `fork`, the tasks are
        // the opener's, which closes them.
        if !self.tasks.is_closed() && self.sender.in_opener() {
            tracing::warn!(
                target: logging::CLIENT,
                "a Connection was dropped without close(): it closes without waiting"
            );
            self.sender.close();
            self.tasks.close();
        }
    }
}

/// How long a close waits: `timeout.close`'s default (ADR 0078).
pub(crate) fn close_timeout() -> Duration {
    let millis = (TIMEOUT_CLOSE.default)()
        .as_u64()
        .expect("invariant: `timeout.close` defaults to a duration in milliseconds");
    Duration::from_millis(millis)
}

/// `params` as the call sends them.
fn to_value(params: &impl Serialize) -> Result<serde_json::Value, Error> {
    serde_json::to_value(params).map_err(Error::shape)
}

/// The params of a typed call of `method` as the wire's JSON. A `_meta`
/// among them is refused: the SDK writes a request's envelope, so a typed
/// call is never marked raw (ADR 0099).
fn typed_params(method: &str, params: &impl Serialize) -> Result<serde_json::Value, Error> {
    let params = to_value(params)?;
    if params
        .as_object()
        .is_some_and(|fields| fields.contains_key(META))
    {
        return Err(Error::own_meta(method));
    }
    Ok(params)
}

/// What a task on the Connection's runtime returned. A panic in it carries
/// on in the caller; a task cancelled because its runtime shut down means
/// the Connection is closed.
fn joined<T>(result: Result<T, JoinError>) -> Result<T, Error> {
    result.map_err(|error| {
        if error.is_panic() {
            panic::resume_unwind(error.into_panic());
        }
        Error::closed()
    })
}

/// C-SEND-SYNC: a Connection's handles move between threads, are shared
/// between them and outlive the borrow that made them (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<ClientConnection>();
    send_sync_static::<ConnectionRuntime>();
};
