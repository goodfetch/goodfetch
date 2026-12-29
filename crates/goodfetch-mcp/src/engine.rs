//! Async JSON-RPC engine connection owned by an MCP session (ADRs 0024, 0038,
//! 0070, 0080, 0132): one actor task owns the inbound stream and FIFO queue,
//! one tracked writer task drains byte-counted outbound frames without blocking
//! timers or cancellation, and synchronous caller-side admission enforces
//! `connection.max_pending_calls` and `connection.max_queued_write_bytes`.

mod actor;
mod admission;
mod handle;
mod redirect;
mod sequence;
mod subscription;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use actor::{Actor, build_hello_params, hello_timeout_map};
pub(crate) use admission::invalid_params_error;
use admission::{
    Admission, CallFailure, CancelReply, SubmitError, cancelled_call_error,
    connection_closed_error, validate_bounds,
};
pub use admission::{CallMeta, EngineLinkBounds};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{CancelledBy, HelloResult, ProductVersion};
use goodfetch_protocol::jsonrpc::{ErrorObject, TraceContext};
use goodfetch_protocol::run::HumanPause;
use goodfetch_protocol::settings::SettingLimit;
use goodfetch_rpc_client::call_bounds::CallBounds;
use goodfetch_rpc_client::deadline::{Deadline, redirect_engine_deadline};
pub use goodfetch_rpc_client::error::RedirectDialError;
pub use goodfetch_rpc_client::redirect::{
    BoxedRead, BoxedWrite, DialFuture, RedirectDialer, SharedRedirectDialer,
};
use goodfetch_rpc_client::redirect::{
    GreetedRedirect, RedirectOrchestrator, run_moved_advertise_url,
};
use goodfetch_rpc_client::wire::patch_map_timeout;
use goodfetch_rpc_client::write_queue::{Unwritten, write_queue};
pub(crate) use handle::{AcquiredLink, EngineLinkHandle, HandleCallError, LinkLossCallback};
pub use redirect::{ExpiryBudget, SupervisedCancelHandle, SupervisedEngineCall};
use redirect::{RedirectContext, SupervisedRedirectPayload, TempLinkGuard, TrackerCloseGuard};
use sequence::{CallOutcome, SequenceSpec};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use url::Url;

/// Initial credits granted to `events.subscribe`.
pub(super) const EVENT_CREDITS: u32 = 16;

/// Initial credits granted to sequence calls (`run.records`, `export.stream`).
pub(super) const SEQUENCE_CREDITS: u32 = 32;

/// Maximum Records collected in a single MCP `run_records` call so a huge
/// Dataset cannot exhaust server memory (STYLE.md).
pub const MAX_RECORDS_PER_CALL: usize = 10_000;

/// Wire notification carrying one Record for `run.records`.
pub(super) const RECORD_NOTIFICATION: &str = "$/record";

/// Wire notification carrying one chunk for `export.stream`.
pub(super) const CHUNK_NOTIFICATION: &str = goodfetch_protocol::page::CHUNK;

/// Progress update forwarded from the engine to an MCP `notifications/progress`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressUpdate {
    /// Monotonically increasing progress value.
    pub progress: f64,
    /// Optional total if known.
    pub total: Option<f64>,
    /// Human-readable progress, warning or Human pause message.
    pub message: String,
}

/// Configuration for opening an [`EngineLink`].
#[derive(Clone)]
pub struct EngineLinkConfig {
    /// The Product this MCP server announces in `hello`.
    pub product: Product,
    /// The executable's Product version.
    pub product_version: ProductVersion,
    /// Optional Daemon bearer token (never logged or forwarded to tools).
    pub token: Option<String>,
    /// Optional base URL for Human pause links (credentials are always stripped).
    pub live_view_base_url: Option<String>,
    /// Optional transport-agnostic dialer for single-hop `run_moved` redirects
    /// (ADR 0055). Leave `None` on in-process / Attached engine links so zero
    /// redirects are attempted.
    pub redirect_dialer: Option<SharedRedirectDialer>,
    /// Optional `timeout.connect` bounding redirect dial + `hello` handshakes.
    pub connect_timeout: Option<Duration>,
}

impl fmt::Debug for EngineLinkConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EngineLinkConfig")
            .field("product", &self.product)
            .field("product_version", &self.product_version)
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .field("live_view_base_url", &self.live_view_base_url)
            .field("redirect_dialer", &self.redirect_dialer)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

/// Errors opening or shutting down an [`EngineLink`].
#[derive(Clone, Debug, thiserror::Error)]
pub enum EngineLinkError {
    /// The engine refused `hello` or local connection bounds were invalid.
    #[error("engine refused hello: {}", .0.message)]
    Refused(ErrorObject),
    /// The underlying transport closed or failed during handshake.
    #[error("engine connection failed: {0}")]
    Transport(String),
}

impl EngineLinkError {
    /// Projects this link-open error into a JSON-RPC [`ErrorObject`] for
    /// `tools/call` responses: [`Self::Refused`] preserves the engine's exact
    /// [`ErrorObject`], while [`Self::Transport`] maps to canonical
    /// `connection_lost` (`retryable: true`).
    #[must_use]
    pub fn into_error_object(self) -> ErrorObject {
        match self {
            Self::Refused(error) => error,
            Self::Transport(message) => connection_closed_error(&message),
        }
    }
}

/// Internal call outcome error distinguishing strictly pre-send rejection
/// (`unsent`, eligible for at most one transparent reconnect) from any
/// terminal error (including queued or in-flight `connection_lost`).
pub(crate) enum LinkCallError {
    ClosedPreSend {
        error: ErrorObject,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
    },
    Terminal(ErrorObject),
}

impl LinkCallError {
    fn from_submit(err: SubmitError) -> Self {
        match err {
            SubmitError::ClosedPreSend { error, progress } => {
                Self::ClosedPreSend { error, progress }
            }
            SubmitError::Rejected(error) => Self::Terminal(error),
        }
    }

    pub(crate) fn into_error(self) -> ErrorObject {
        match self {
            Self::ClosedPreSend { error, .. } | Self::Terminal(error) => error,
        }
    }
}

enum LinkCallFailure {
    ClosedPreSend {
        error: ErrorObject,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
    },
    Terminal(CallFailure),
}

/// Async factory that opens one fresh [`EngineLink`] per MCP session so each
/// Streamable HTTP session gets its own engine Connection, per-Connection
/// Limits (ADR 0041) and independent cancellation (ADR 0070).
pub trait EngineConnector: Send + Sync + 'static {
    /// Opens a fresh engine Connection and completes its `hello` handshake.
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>>;
}

/// Newtype hiding dynamic dispatch for an [`EngineConnector`] (STYLE.md).
#[derive(Clone)]
pub struct SharedEngineConnector(Arc<dyn EngineConnector>);

impl SharedEngineConnector {
    /// Wraps `connector` in a cheaply cloneable [`SharedEngineConnector`].
    #[must_use]
    pub fn new(connector: impl EngineConnector) -> Self {
        Self(Arc::new(connector))
    }

    /// Opens a fresh engine Connection through the wrapped connector.
    ///
    /// # Errors
    ///
    /// Returns [`EngineLinkError`] when the transport or `hello` handshake fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the in-flight connect attempt.
    pub async fn connect(&self) -> Result<EngineLink, EngineLinkError> {
        self.0.connect().await
    }
}

pub(super) type TimeoutMap = Arc<BTreeMap<String, SettingLimit>>;
pub(super) type HelloOutcome = Result<(HelloResult, TimeoutMap), EngineLinkError>;

/// An active handle to a Goodfetch engine JSON-RPC Connection.
///
/// Cheap to clone; callers submit calls synchronously through [`Admission`]
/// (enforcing local pending-call and queued-write-byte bounds) while the
/// single actor task manages engine concurrency, deadlines, and replies.
#[derive(Clone, Debug)]
pub struct EngineLink {
    admission: Arc<Admission>,
    tasks: TaskTracker,
    hello_timeouts: TimeoutMap,
    redirect: Option<Arc<RedirectContext>>,
}

struct CancelOnDrop {
    admission: Arc<Admission>,
    id: Option<i64>,
}

impl CancelOnDrop {
    fn new(admission: Arc<Admission>, id: i64) -> Self {
        Self {
            admission,
            id: Some(id),
        }
    }

    fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.admission.cancel(id, CancelReply::Discard);
        }
    }
}

impl EngineLink {
    /// Connects to an engine over `stream`, completes the `hello` handshake as
    /// `Surface::Mcp`, and starts the correlation actor and writer on tracked
    /// tasks with default local admission bounds.
    ///
    /// # Errors
    ///
    /// Returns [`EngineLinkError::Refused`] if the engine refuses `hello`, or
    /// [`EngineLinkError::Transport`] if the stream closes or fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future before `hello` finishes stops the actor
    /// task when its wakeup channel drops.
    pub async fn connect<S>(
        stream: S,
        config: EngineLinkConfig,
    ) -> Result<(Self, HelloResult), EngineLinkError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_with_bounds(stream, config, EngineLinkBounds::default()).await
    }

    /// Connects to an engine over `stream` with explicit local admission
    /// [`EngineLinkBounds`].
    ///
    /// # Errors
    ///
    /// Returns [`EngineLinkError::Refused`] with `setting_invalid` when a bound
    /// is `0`, or if the engine refuses `hello`; returns
    /// [`EngineLinkError::Transport`] if the stream closes or fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future before `hello` finishes stops the actor
    /// task when its wakeup channel drops.
    pub async fn connect_with_bounds<S>(
        stream: S,
        config: EngineLinkConfig,
        bounds: EngineLinkBounds,
    ) -> Result<(Self, HelloResult), EngineLinkError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (read_half, write_half) = tokio::io::split(stream);
        Self::connect_split_with_bounds(read_half, write_half, config, bounds).await
    }

    /// Connects to an engine over separate `read` and `write` halves (such as
    /// `goodfetch_engine::transport::Connection::split`), completes the `hello`
    /// handshake as `Surface::Mcp`, and starts the correlation actor and writer
    /// on tracked tasks with default local admission bounds.
    ///
    /// # Errors
    ///
    /// Returns [`EngineLinkError::Refused`] if the engine refuses `hello`, or
    /// [`EngineLinkError::Transport`] if the stream closes or fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future before `hello` finishes stops the actor
    /// task when its wakeup channel drops.
    pub async fn connect_split<R, W>(
        read_half: R,
        write_half: W,
        config: EngineLinkConfig,
    ) -> Result<(Self, HelloResult), EngineLinkError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_split_with_bounds(read_half, write_half, config, EngineLinkBounds::default())
            .await
    }

    /// Connects to an engine over separate `read` and `write` halves with
    /// explicit local admission [`EngineLinkBounds`].
    ///
    /// # Errors
    ///
    /// Returns [`EngineLinkError::Refused`] with `setting_invalid` when a bound
    /// is `0`, or if the engine refuses `hello`; returns
    /// [`EngineLinkError::Transport`] if the stream closes or fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future before `hello` finishes stops the actor
    /// task when its wakeup channel drops.
    pub async fn connect_split_with_bounds<R, W>(
        read_half: R,
        write_half: W,
        config: EngineLinkConfig,
        bounds: EngineLinkBounds,
    ) -> Result<(Self, HelloResult), EngineLinkError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let validated = validate_bounds(bounds).map_err(EngineLinkError::Refused)?;
        let redirect = config.redirect_dialer.clone().map(|dialer| {
            let temp_config = EngineLinkConfig {
                product: config.product,
                product_version: config.product_version.clone(),
                token: config.token.clone(),
                live_view_base_url: config.live_view_base_url.clone(),
                redirect_dialer: None,
                connect_timeout: None,
            };
            Arc::new(RedirectContext {
                orchestrator: RedirectOrchestrator::new(dialer, config.connect_timeout),
                temp_config,
                bounds: validated,
            })
        });
        let queued_unwritten = Unwritten::new();
        let (writes, writer_rx) = write_queue();
        let writer_unwritten = writes.unwritten();
        let (wake_tx, wake_rx) = mpsc::channel(1);
        // Request ID 1 is reserved for `hello` and 2 for `events.subscribe`;
        // admitted tool calls start at 3.
        let admission = Admission::new(
            validated,
            queued_unwritten,
            writer_unwritten,
            wake_tx,
            3,
            tokio::runtime::Handle::current(),
        );
        let tasks = TaskTracker::new();
        let (hello_tx, hello_rx) = oneshot::channel();

        let actor = Actor::new(
            config,
            Arc::clone(&admission),
            wake_rx,
            tasks.clone(),
            CancellationToken::new(),
            redirect.clone(),
        );
        tasks.spawn(actor.run(read_half, write_half, writes, writer_rx, hello_tx));

        let (hello_result, hello_timeouts) = hello_rx.await.map_err(|_| {
            EngineLinkError::Transport("engine link stopped before hello".to_owned())
        })??;

        Ok((
            Self {
                admission,
                tasks,
                hello_timeouts,
                redirect,
            },
            hello_result,
        ))
    }

    /// Constructs a temporary non-redirecting [`EngineLink`] from an already
    /// `hello`-greeted redirect stream (`id = 1` consumed by `hello`, `id = 2`
    /// reserved for `events.subscribe`, calls starting at `id = 3`).
    pub(super) fn from_greeted(
        greeted: GreetedRedirect,
        config: EngineLinkConfig,
        bounds: CallBounds,
        shared_across_callers: bool,
        tasks: TaskTracker,
    ) -> Self {
        let hello_timeouts = hello_timeout_map(&greeted.hello);
        let queued_unwritten = Unwritten::new();
        let (writes, writer_rx) = write_queue();
        let writer_unwritten = writes.unwritten();
        let (wake_tx, wake_rx) = mpsc::channel(1);
        let admission = Admission::new(
            bounds,
            queued_unwritten,
            writer_unwritten,
            wake_tx,
            3,
            tokio::runtime::Handle::current(),
        );
        if shared_across_callers {
            admission.mark_shared_across_callers();
        }
        let actor = Actor::new(
            config,
            Arc::clone(&admission),
            wake_rx,
            tasks.clone(),
            CancellationToken::new(),
            None,
        );
        tasks.spawn(actor.run_greeted(
            greeted.reader,
            greeted.writer,
            greeted.hello,
            writes,
            writer_rx,
        ));
        Self {
            admission,
            tasks,
            hello_timeouts,
            redirect: None,
        }
    }

    /// Returns the positive millisecond timeout resolved by the engine for
    /// `setting_key` during `hello`, if finite and `>= 1`.
    #[must_use]
    pub fn resolved_timeout_ms(&self, setting_key: &str) -> Option<u64> {
        self.hello_timeouts
            .get(setting_key)
            .and_then(|limit| limit.value.as_u64())
            .filter(|&ms| ms >= 1)
    }

    /// Returns whether this link has already been closed or disconnected.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.admission.is_closed()
    }

    /// Registers a one-shot callback fired outside the admission mutex when
    /// this link closes, or immediately if it is already closed.
    pub(super) fn set_on_lost(&self, callback: impl FnOnce() + Send + 'static) {
        self.admission.set_on_closed(Box::new(callback));
    }

    /// Marks this link as shared across independent callers so untargeted
    /// engine warnings are never broadcast across callers.
    pub fn mark_shared_across_callers(&self) {
        self.admission.mark_shared_across_callers();
    }

    /// Submits a catalog operation synchronously to the engine actor and
    /// returns a [`SupervisedEngineCall`] whose lifetime is detached from the
    /// initiating MCP request future (spec #4770, issue 4834).
    ///
    /// Preserves `#4870`'s local admission bounds, FIFO queueing, queued
    /// deadline subtraction, and `max_calls_in_flight` place-holding verbatim.
    ///
    /// # Errors
    ///
    /// Returns `connection_overloaded` past local bounds or `connection_lost`
    /// once closed.
    pub fn start_supervised_call(
        &self,
        method: &str,
        arguments: Map<String, Value>,
        trace: TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        meta: CallMeta,
    ) -> Result<SupervisedEngineCall, ErrorObject> {
        let redirect_progress = self.redirect.as_ref().and_then(|_| progress.clone());
        let (req_id, reply_rx) = self
            .admission
            .submit(method, &arguments, &trace, meta, progress, None)
            .map_err(SubmitError::into_error)?;
        let redirect = self.redirect.as_ref().map(|context| {
            Box::new(SupervisedRedirectPayload {
                context: Arc::clone(context),
                shared_across_callers: self.admission.is_shared_across_callers(),
                method: method.to_owned(),
                arguments,
                trace,
                progress: redirect_progress,
                meta,
            })
        });
        Ok(SupervisedEngineCall::new(
            req_id,
            Arc::clone(&self.admission),
            reply_rx,
            redirect,
        ))
    }

    /// Internal variant of [`Self::start_supervised_call`] that borrows
    /// `arguments` and `trace` and distinguishes strictly pre-send link
    /// closure ([`LinkCallError::ClosedPreSend`]) from terminal errors.
    pub(crate) fn start_supervised_call_typed(
        &self,
        method: &str,
        arguments: &Map<String, Value>,
        trace: &TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        meta: CallMeta,
    ) -> Result<SupervisedEngineCall, LinkCallError> {
        let redirect_progress = self.redirect.as_ref().and_then(|_| progress.clone());
        let (req_id, reply_rx) = self
            .admission
            .submit(method, arguments, trace, meta, progress, None)
            .map_err(LinkCallError::from_submit)?;
        // Clone payload ONLY after submission succeeds and ONLY when a
        // redirect dialer is configured so non-redirecting or closed links
        // incur zero extra allocations.
        let redirect = self.redirect.as_ref().map(|context| {
            Box::new(SupervisedRedirectPayload {
                context: Arc::clone(context),
                shared_across_callers: self.admission.is_shared_across_callers(),
                method: method.to_owned(),
                arguments: arguments.clone(),
                trace: trace.clone(),
                progress: redirect_progress,
                meta,
            })
        });
        Ok(SupervisedEngineCall::new(
            req_id,
            Arc::clone(&self.admission),
            reply_rx,
            redirect,
        ))
    }

    /// Invokes a catalog operation on the engine.
    ///
    /// Injects `_meta` with `traceparent` and `tracestate` when present (never
    /// `baggage`). Enforces local admission bounds synchronously, queues in
    /// FIFO order under `hello.max_calls_in_flight`, enforces queued call
    /// deadlines, and translates cancellation according to `meta.cancellable`.
    ///
    /// # Errors
    ///
    /// Returns the engine's JSON-RPC [`ErrorObject`], `connection_overloaded`
    /// past local bounds, `deadline_exceeded` on queue expiry, `call_cancelled`
    /// on cancellation, or `connection_lost` if the engine link closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future cancels the queued or in-flight call cleanly and
    /// leaves the actor intact.
    pub async fn call(
        &self,
        method: &str,
        arguments: Map<String, Value>,
        trace: TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        meta: CallMeta,
        cancel: CancellationToken,
    ) -> Result<Value, ErrorObject> {
        self.call_typed(method, &arguments, &trace, progress, meta, cancel)
            .await
            .map_err(LinkCallError::into_error)
    }

    pub(super) async fn call_typed(
        &self,
        method: &str,
        arguments: &Map<String, Value>,
        trace: &TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        meta: CallMeta,
        cancel: CancellationToken,
    ) -> Result<Value, LinkCallError> {
        let outcome = self
            .call_inner(method, arguments, trace, progress, None, meta, cancel)
            .await?;
        outcome.into_value().map_err(LinkCallError::Terminal)
    }

    /// Invokes `run.records`, granting credits for `$/record` notifications and
    /// collecting committed Records into `{ records, count, last }` (with
    /// `truncated: true` if [`MAX_RECORDS_PER_CALL`] was reached).
    ///
    /// # Errors
    ///
    /// Returns the engine's JSON-RPC [`ErrorObject`], or a client-side error
    /// object (`connection_overloaded`, `deadline_exceeded`, `call_cancelled`,
    /// or `connection_lost`).
    ///
    /// # Cancel safety
    ///
    /// Dropping this future cancels the queued or in-flight call cleanly and
    /// leaves the actor intact.
    pub async fn call_records(
        &self,
        arguments: Map<String, Value>,
        trace: TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        meta: CallMeta,
        cancel: CancellationToken,
    ) -> Result<Value, ErrorObject> {
        self.call_records_with_cap(
            arguments,
            trace,
            progress,
            meta,
            cancel,
            MAX_RECORDS_PER_CALL,
        )
        .await
    }

    /// Internal `run.records` helper with an explicit Record cap (used by
    /// [`Self::call_records`] with [`MAX_RECORDS_PER_CALL`] and by paused-clock
    /// sequence tests).
    pub(crate) async fn call_records_with_cap(
        &self,
        arguments: Map<String, Value>,
        trace: TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        meta: CallMeta,
        cancel: CancellationToken,
        max_records: usize,
    ) -> Result<Value, ErrorObject> {
        self.call_records_with_cap_typed(&arguments, &trace, progress, meta, cancel, max_records)
            .await
            .map_err(LinkCallError::into_error)
    }

    pub(super) async fn call_records_with_cap_typed(
        &self,
        arguments: &Map<String, Value>,
        trace: &TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        meta: CallMeta,
        cancel: CancellationToken,
        max_records: usize,
    ) -> Result<Value, LinkCallError> {
        let outcome = self
            .call_inner(
                "run.records",
                arguments,
                trace,
                progress,
                Some(SequenceSpec::Records { max_records }),
                meta,
                cancel,
            )
            .await?;
        outcome.into_value().map_err(LinkCallError::Terminal)
    }

    /// Streams an Export's bytes via `export.stream`, enforcing `max_bytes`
    /// incrementally as `$/chunk` notifications decode into one byte buffer.
    ///
    /// # Errors
    ///
    /// Returns an [`ErrorObject`] if the engine refuses `export.stream`, if a
    /// chunk is invalid Base64, or if the stream exceeds `max_bytes`.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future cancels the queued or in-flight stream cleanly and
    /// leaves the actor intact.
    pub async fn stream_export(
        &self,
        export_id: &str,
        max_bytes: u64,
        trace: TraceContext,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>, ErrorObject> {
        self.stream_export_typed(export_id, max_bytes, &trace, cancel)
            .await
            .map_err(LinkCallError::into_error)
    }

    pub(super) async fn stream_export_typed(
        &self,
        export_id: &str,
        max_bytes: u64,
        trace: &TraceContext,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>, LinkCallError> {
        let mut arguments = Map::new();
        arguments.insert("export_id".to_owned(), Value::String(export_id.to_owned()));
        let outcome = self
            .call_inner(
                "export.stream",
                &arguments,
                trace,
                None,
                Some(SequenceSpec::ExportBytes { max_bytes }),
                CallMeta {
                    cancellable: true,
                    timeout_setting: None,
                },
                cancel,
            )
            .await?;
        outcome.into_export_bytes().map_err(LinkCallError::Terminal)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper unifies unary and sequence engine calls"
    )]
    async fn call_inner(
        &self,
        method: &str,
        arguments: &Map<String, Value>,
        trace: &TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        sequence: Option<SequenceSpec>,
        meta: CallMeta,
        cancel: CancellationToken,
    ) -> Result<CallOutcome, LinkCallError> {
        // Clone progress sender ONLY when a redirect dialer is attached;
        // `arguments` and `trace` are borrowed so nominal calls copy nothing.
        let saved_progress = self.redirect.as_ref().and_then(|_| progress.clone());
        let failure = match self
            .call_once(method, arguments, trace, progress, sequence, meta, &cancel)
            .await
        {
            Ok(outcome) => return Ok(outcome),
            Err(LinkCallFailure::ClosedPreSend { error, progress }) => {
                return Err(LinkCallError::ClosedPreSend { error, progress });
            }
            Err(LinkCallFailure::Terminal(failure)) => failure,
        };

        let Some(context) = self.redirect.as_ref() else {
            return Err(LinkCallError::Terminal(failure.error));
        };
        if failure.sequence_items_received || run_moved_advertise_url(&failure.error).is_none() {
            return Err(LinkCallError::Terminal(failure.error));
        }
        if cancel.is_cancelled() {
            return Err(LinkCallError::Terminal(cancelled_call_error(
                CancelledBy::Client,
                "The tool call was cancelled.",
            )));
        }

        let mut saved_args = arguments.clone();
        let initial_deadline = meta
            .timeout_setting
            .and_then(|key| Deadline::from_wire_params(key, saved_args.get("timeout")));
        let (_, call_timeout) =
            redirect_engine_deadline(initial_deadline, failure.first_dispatched_timeout_ms);
        if let Some(reduced_ms) = failure.first_dispatched_timeout_ms {
            patch_map_timeout(&mut saved_args, reduced_ms);
        }
        let hello_params = build_hello_params(&context.temp_config);
        let tracker_guard = TrackerCloseGuard::new(TaskTracker::new());
        let runtime = tokio::runtime::Handle::current();
        let greeted = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(tracker_guard);
                return Err(LinkCallError::Terminal(cancelled_call_error(
                    CancelledBy::Client,
                    "The tool call was cancelled.",
                )));
            }
            res = context.orchestrator.open_for_run_moved(
                failure.error,
                &hello_params,
                call_timeout,
                &runtime,
                tracker_guard.tracker(),
                None,
            ) => match res {
                Ok(greeted) => greeted,
                Err(err) => {
                    tracker_guard.close_and_wait().await;
                    return Err(LinkCallError::Terminal(err));
                }
            }
        };

        let temp_link = Self::from_greeted(
            greeted,
            context.temp_config.clone(),
            context.bounds,
            self.admission.is_shared_across_callers(),
            tracker_guard.take(),
        );
        // Declared before `call_once` so dropping this future mid-redirect
        // runs `CancelOnDrop` (queuing `$/cancel`) BEFORE `TempLinkGuard::drop`
        // closes the temporary link.
        let temp_guard = TempLinkGuard::new(temp_link);
        // Preserve the exact first-dispatched wire timeout already stamped in
        // `saved_args` instead of re-subtracting task-wakeup jitter on the
        // single-call temporary link (ADR 0038 / #5219).
        let redirect_meta = CallMeta {
            timeout_setting: None,
            ..meta
        };
        let redirected = temp_guard
            .link()
            .call_once(
                method,
                &saved_args,
                trace,
                saved_progress,
                sequence,
                redirect_meta,
                &cancel,
            )
            .await
            .map_err(|err| match err {
                LinkCallFailure::ClosedPreSend { error, .. } => LinkCallError::Terminal(error),
                LinkCallFailure::Terminal(call_err) => LinkCallError::Terminal(call_err.error),
            });
        temp_guard.close().await;
        redirected
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal single-attempt helper shared between primary and redirected links"
    )]
    async fn call_once(
        &self,
        method: &str,
        arguments: &Map<String, Value>,
        trace: &TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        sequence: Option<SequenceSpec>,
        meta: CallMeta,
        cancel: &CancellationToken,
    ) -> Result<CallOutcome, LinkCallFailure> {
        if cancel.is_cancelled() {
            return Err(LinkCallFailure::Terminal(CallFailure::new(
                cancelled_call_error(CancelledBy::Client, "The tool call was cancelled."),
            )));
        }
        let (req_id, mut reply_rx) = self
            .admission
            .submit(method, arguments, trace, meta, progress, sequence)
            .map_err(|err| match err {
                SubmitError::ClosedPreSend { error, progress } => {
                    LinkCallFailure::ClosedPreSend { error, progress }
                }
                SubmitError::Rejected(error) => LinkCallFailure::Terminal(CallFailure::new(error)),
            })?;
        let mut drop_guard = CancelOnDrop::new(Arc::clone(&self.admission), req_id);

        tokio::select! {
            biased;
            reply = &mut reply_rx => {
                drop_guard.disarm();
                match reply {
                    Ok(Ok(outcome)) => Ok(outcome),
                    Ok(Err(failure)) => Err(LinkCallFailure::Terminal(failure)),
                    Err(_) => Err(LinkCallFailure::Terminal(CallFailure::new(
                        connection_closed_error("The engine connection closed before answering."),
                    ))),
                }
            }
            () = cancel.cancelled() => {
                drop_guard.disarm();
                drop(reply_rx);
                self.admission.cancel(req_id, CancelReply::Discard);
                Err(LinkCallFailure::Terminal(CallFailure::new(
                    cancelled_call_error(CancelledBy::Client, "The tool call was cancelled."),
                )))
            }
        }
    }

    /// Closes the engine connection and waits for the actor and writer tasks to
    /// finish.
    ///
    /// # Cancel safety
    ///
    /// Safe to cancel; closing is idempotent.
    pub async fn close(&self) {
        self.admission.close();
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Signals the engine actor to close without waiting, for use in `Drop`
    /// when a Streamable HTTP session ends.
    pub fn close_now(&self) {
        self.admission.close();
        self.tasks.close();
    }
}

/// Formats a [`HumanPause`] notification message with a credential-free link
/// and `needs-you answer` hint (#1359, #1708, #1940).
#[must_use]
pub fn format_human_pause(
    run_id: &str,
    pause: &HumanPause,
    product: Product,
    base_url: Option<&str>,
) -> String {
    let path = format!(
        "/runs/{run_id}/sessions/{}/pages/{}",
        pause.session, pause.page
    );
    let link = build_clean_link(base_url, &path);
    let reason = pause
        .reason
        .as_deref()
        .unwrap_or("Human pause waiting for a person");
    let executable = product.executable_name();
    format!(
        "Human pause waiting ({reason}): open {link} or run `{executable} needs-you answer` to continue."
    )
}

/// Constructs a link carrying no credentials (strips username, password, query
/// parameters and fragments from `base_url`).
#[must_use]
pub fn build_clean_link(base_url: Option<&str>, path: &str) -> String {
    let raw = base_url.unwrap_or("http://127.0.0.1:7601");
    let mut url = Url::parse(raw).unwrap_or_else(|_| {
        Url::parse("http://127.0.0.1:7601").expect("invariant: fallback URL is valid")
    });
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.set_path(path);
    url.to_string()
}
