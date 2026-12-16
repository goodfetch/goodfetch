//! Async JSON-RPC engine connection owned by an MCP session (ADRs 0024, 0038,
//! 0070, 0080, 0132): one actor task owns the inbound stream and FIFO queue,
//! one tracked writer task drains byte-counted outbound frames without blocking
//! timers or cancellation, and synchronous caller-side admission enforces
//! `connection.max_pending_calls` and `connection.max_queued_write_bytes`.

mod actor;
mod admission;
mod write_queue;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use actor::Actor;
use admission::{
    Admission, ExplicitTimeout, ValidatedBounds, cancelled_call_error, connection_closed_error,
};
pub use admission::{CallMeta, EngineLinkBounds};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{CancelledBy, HelloResult, ProductVersion};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, META, RequestMeta, TraceContext};
use goodfetch_protocol::run::HumanPause;
use goodfetch_protocol::settings::SettingLimit;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use url::Url;
use write_queue::Unwritten;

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
}

impl fmt::Debug for EngineLinkConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EngineLinkConfig")
            .field("product", &self.product)
            .field("product_version", &self.product_version)
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .field("live_view_base_url", &self.live_view_base_url)
            .finish()
    }
}

/// Errors opening or shutting down an [`EngineLink`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EngineLinkError {
    /// The engine refused `hello` or local connection bounds were invalid.
    #[error("engine refused hello: {}", .0.message)]
    Refused(ErrorObject),
    /// The underlying transport closed or failed during handshake.
    #[error("engine connection failed: {0}")]
    Transport(String),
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

#[derive(Debug)]
struct HelloMetadata {
    timeouts: BTreeMap<String, SettingLimit>,
}

/// An active handle to a Goodfetch engine JSON-RPC Connection.
///
/// Cheap to clone; callers submit calls synchronously through [`Admission`]
/// (enforcing local pending-call and queued-write-byte bounds) while the
/// single actor task manages engine concurrency, deadlines, and replies.
#[derive(Clone, Debug)]
pub struct EngineLink {
    admission: Arc<Admission>,
    tasks: TaskTracker,
    hello: Arc<HelloMetadata>,
}

/// Cloneable cancellation trigger for a [`SupervisedEngineCall`].
#[derive(Clone, Debug)]
pub struct SupervisedCancelHandle {
    req_id: i64,
    admission: Arc<Admission>,
}

impl SupervisedCancelHandle {
    /// Requests cancellation of the bound invocation without discarding its
    /// engine reply channel (preserving `#4870` place-holding and resolving
    /// cancel-vs-delivery races accurately).
    pub fn request_cancel(&self) {
        self.admission.request_cancel(self.req_id);
    }
}

/// An admitted engine call owned by a supervised continuation task rather than
/// a single MCP request future.
pub struct SupervisedEngineCall {
    req_id: i64,
    admission: Arc<Admission>,
    reply_rx: oneshot::Receiver<Result<CallOutcome, ErrorObject>>,
}

impl SupervisedEngineCall {
    /// Returns a cloneable cancellation handle bound strictly to this
    /// invocation's JSON-RPC request ID.
    #[must_use]
    pub fn cancel_handle(&self) -> SupervisedCancelHandle {
        SupervisedCancelHandle {
            req_id: self.req_id,
            admission: Arc::clone(&self.admission),
        }
    }

    /// Awaits the engine's terminal response or error for this invocation.
    ///
    /// # Errors
    ///
    /// Returns the engine's [`ErrorObject`], `deadline_exceeded`,
    /// `call_cancelled`, `engine_panicked`, or `connection_lost`.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future withdraws/cancels the call on the engine link.
    pub async fn wait(self) -> Result<Value, ErrorObject> {
        let mut drop_guard = CancelOnDrop::new(Arc::clone(&self.admission), self.req_id);
        let reply = self.reply_rx.await;
        drop_guard.disarm();
        let outcome = reply.unwrap_or_else(|_| {
            Err(connection_closed_error(
                "The engine connection closed before answering.",
            ))
        })?;
        Ok(outcome.result)
    }
}

pub(crate) struct SequenceSpec {
    pub(super) item_method: &'static str,
    pub(super) max_items: usize,
}

pub(crate) struct CallOutcome {
    pub(super) result: Value,
    pub(super) items: Vec<Value>,
    pub(super) truncated: bool,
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
            self.admission.cancel(id);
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
        let validated = ValidatedBounds::from_config(bounds).map_err(EngineLinkError::Refused)?;
        let unwritten = Unwritten::new();
        let (wake_tx, wake_rx) = mpsc::channel(1);
        // Request ID 1 is reserved for `hello` and 2 for `events.subscribe`;
        // admitted tool calls start at 3.
        let admission = Admission::new(validated, unwritten, wake_tx, 3);
        let tasks = TaskTracker::new();
        let (hello_tx, hello_rx) = oneshot::channel();

        let actor = Actor::new(
            config,
            Arc::clone(&admission),
            wake_rx,
            tasks.clone(),
            CancellationToken::new(),
        );
        tasks.spawn(actor.run(read_half, write_half, hello_tx));

        let hello_result = hello_rx.await.map_err(|_| {
            EngineLinkError::Transport("engine link stopped before hello".to_owned())
        })??;

        let timeouts = hello_result
            .timeouts
            .iter()
            .map(|limit| (limit.key.clone(), limit.clone()))
            .collect();
        let hello = Arc::new(HelloMetadata { timeouts });

        Ok((
            Self {
                admission,
                tasks,
                hello,
            },
            hello_result,
        ))
    }

    /// Returns the positive millisecond timeout resolved by the engine for
    /// `setting_key` during `hello`, if finite and `>= 1`.
    #[must_use]
    pub fn resolved_timeout_ms(&self, setting_key: &str) -> Option<u64> {
        self.hello
            .timeouts
            .get(setting_key)
            .and_then(|limit| limit.value.as_u64())
            .filter(|&ms| ms >= 1)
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
        let explicit_timeout = ExplicitTimeout::parse(&arguments);
        let run_id = arguments
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let params = attach_trace_meta(arguments, trace);
        let (req_id, reply_rx) = self.admission.submit(
            method,
            params,
            explicit_timeout,
            meta,
            run_id,
            progress,
            None,
        )?;
        Ok(SupervisedEngineCall {
            req_id,
            admission: Arc::clone(&self.admission),
            reply_rx,
        })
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
        let outcome = self
            .call_inner(method, arguments, trace, progress, None, meta, cancel)
            .await?;
        Ok(outcome.result)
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
        let outcome = self
            .call_inner(
                "run.records",
                arguments,
                trace,
                progress,
                Some(SequenceSpec {
                    item_method: RECORD_NOTIFICATION,
                    max_items: MAX_RECORDS_PER_CALL,
                }),
                meta,
                cancel,
            )
            .await?;
        let mut object = match outcome.result {
            Value::Object(map) => map,
            other => {
                let mut map = Map::new();
                map.insert("result".to_owned(), other);
                map
            }
        };
        if !object.contains_key("records") {
            let records: Vec<Value> = outcome
                .items
                .into_iter()
                .filter_map(|mut item| {
                    item.as_object_mut()
                        .and_then(|map| map.remove("record"))
                        .or(Some(item))
                })
                .collect();
            if !object.contains_key("count") {
                object.insert("count".to_owned(), json!(records.len()));
            }
            object.insert("records".to_owned(), Value::Array(records));
        }
        if outcome.truncated {
            object.insert("truncated".to_owned(), Value::Bool(true));
        }
        Ok(Value::Object(object))
    }

    /// Streams an Export's bytes via `export.stream`, enforcing `max_bytes`.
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
        let max_chunks = usize::try_from(
            max_bytes
                .div_ceil(goodfetch_protocol::page::CHUNK_BYTES as u64)
                .saturating_add(4),
        )
        .unwrap_or(1024);
        let mut arguments = Map::new();
        arguments.insert("export_id".to_owned(), Value::String(export_id.to_owned()));
        let outcome = self
            .call_inner(
                "export.stream",
                arguments,
                trace,
                None,
                Some(SequenceSpec {
                    item_method: CHUNK_NOTIFICATION,
                    max_items: max_chunks,
                }),
                CallMeta {
                    cancellable: true,
                    timeout_setting: None,
                },
                cancel,
            )
            .await?;
        let mut bytes = Vec::new();
        for item in outcome.items {
            let Some(data) = item.get("data").and_then(Value::as_str) else {
                continue;
            };
            let decoded = data_encoding::BASE64
                .decode(data.as_bytes())
                .map_err(|err| {
                    connection_closed_error(&format!("invalid base64 in export chunk: {err}"))
                })?;
            let next_len =
                u64::try_from(bytes.len().saturating_add(decoded.len())).unwrap_or(u64::MAX);
            if next_len > max_bytes {
                return Err(ErrorObject {
                    code: -32001,
                    message: format!("Export exceeds MCP resource size cap ({max_bytes} bytes)."),
                    data: ErrorData {
                        code: "invalid_params".to_owned(),
                        retryable: false,
                        details: Map::new(),
                    },
                });
            }
            bytes.extend_from_slice(&decoded);
        }
        if outcome.truncated {
            return Err(ErrorObject {
                code: -32001,
                message: format!("Export exceeds MCP resource size cap ({max_bytes} bytes)."),
                data: ErrorData {
                    code: "invalid_params".to_owned(),
                    retryable: false,
                    details: Map::new(),
                },
            });
        }
        Ok(bytes)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper unifies unary and sequence engine calls"
    )]
    async fn call_inner(
        &self,
        method: &str,
        arguments: Map<String, Value>,
        trace: TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        sequence: Option<SequenceSpec>,
        meta: CallMeta,
        cancel: CancellationToken,
    ) -> Result<CallOutcome, ErrorObject> {
        if cancel.is_cancelled() {
            return Err(cancelled_call_error(
                CancelledBy::Client,
                "The tool call was cancelled.",
            ));
        }
        let explicit_timeout = ExplicitTimeout::parse(&arguments);
        let run_id = arguments
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let params = attach_trace_meta(arguments, trace);
        let (req_id, mut reply_rx) = self.admission.submit(
            method,
            params,
            explicit_timeout,
            meta,
            run_id,
            progress,
            sequence,
        )?;
        let mut drop_guard = CancelOnDrop::new(Arc::clone(&self.admission), req_id);

        tokio::select! {
            biased;
            reply = &mut reply_rx => {
                drop_guard.disarm();
                reply.unwrap_or_else(|_| Err(connection_closed_error("The engine connection closed before answering.")))
            }
            () = cancel.cancelled() => {
                drop_guard.disarm();
                drop(reply_rx);
                self.admission.cancel(req_id);
                Err(cancelled_call_error(
                    CancelledBy::Client,
                    "The tool call was cancelled.",
                ))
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
