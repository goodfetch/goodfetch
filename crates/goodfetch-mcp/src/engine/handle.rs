//! Single-flight reconnectable engine-link handle shared across stdio,
//! stateful Streamable HTTP, and server-global stateless HTTP MCP sessions
//! (ADR 0038, 2026-12-28 amendment; spec #5222, ticket #5223).
//!
//! Concurrent callers arriving while no live [`EngineLink`] is open coalesce
//! onto one reconnect attempt via a cancel-safe `watch`-backed single-flight
//! leader slot (zero lost wakeups, automatic leader-cancel handover, and
//! clean shutdown teardown). Calls already queued or in flight when a link
//! drops fail honestly with `connection_lost` and zero Effect replay
//! (ADR 0079); strictly pre-send rejections (`ClosedPreSend`, before entering
//! the actor inbox) trigger at most one transparent evict-and-reconnect.

use std::future::Future;
use std::sync::Arc;

use goodfetch_protocol::connection::CancelledBy;
use goodfetch_protocol::jsonrpc::{ErrorObject, TraceContext};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::admission::{CallMeta, cancelled_call_error};
use super::{
    EngineLink, EngineLinkError, LinkCallError, MAX_RECORDS_PER_CALL, ProgressUpdate,
    SharedEngineConnector,
};
use crate::sync::Mutex;

/// Callback invoked once when an active [`EngineLink`] is lost or evicted so
/// owning session/server state (such as `ContinuationStore`) transitions
/// running continuations to `lost` without importing `crate::continuation`
/// (`modules.toml`).
pub(crate) type LinkLossCallback = Arc<dyn Fn() + Send + Sync>;

/// Serializes link-loss notification for one [`EngineLink`] generation so
/// `on_link_lost` fires at most once per lost link and always finishes BEFORE
/// any replacement link is opened or handed to a caller.
struct LinkLossGate {
    fired: Mutex<bool>,
    callback: LinkLossCallback,
}

impl LinkLossGate {
    fn new(callback: LinkLossCallback) -> Arc<Self> {
        Arc::new(Self {
            fired: Mutex::new(false),
            callback,
        })
    }

    fn fire_once(&self) {
        let Some(mut fired) = self.fired.lock_on_drop() else {
            return;
        };
        if !*fired {
            *fired = true;
            (self.callback)();
        }
    }
}

/// An acquired [`EngineLink`] paired with its handle generation and whether
/// this acquisition already performed a reconnect after evicting a closed link.
#[derive(Clone)]
pub(crate) struct AcquiredLink {
    pub(crate) link: EngineLink,
    pub(crate) generation: u64,
    pub(crate) reconnected: bool,
}

/// Error returned by [`EngineLinkHandle`] operations, distinguishing link
/// open/reconnect failures ([`EngineLinkError`]) from per-call JSON-RPC errors
/// ([`ErrorObject`]) so `call_tool` projects typed tool-result errors while
/// `read_resource` preserves `McpError::internal_error`.
#[derive(Debug)]
pub(crate) enum HandleCallError {
    Connect(EngineLinkError),
    Call(ErrorObject),
}

impl HandleCallError {
    /// Projects this error into a JSON-RPC [`ErrorObject`] suitable for
    /// `error_tool_result` on `tools/call`.
    #[must_use]
    pub(crate) fn into_error_object(self) -> ErrorObject {
        match self {
            Self::Connect(err) => err.into_error_object(),
            Self::Call(err) => err,
        }
    }
}

#[derive(Clone)]
enum FlightOutcome {
    Pending,
    Done(Result<AcquiredLink, EngineLinkError>),
    Abandoned,
}

struct InFlight {
    id: u64,
    rx: watch::Receiver<FlightOutcome>,
}

struct ActiveLink {
    link: EngineLink,
    generation: u64,
    loss_gate: Option<Arc<LinkLossGate>>,
}

struct HandleState {
    active: Option<ActiveLink>,
    in_flight: Option<InFlight>,
    next_generation: u64,
    next_flight_id: u64,
    shutdown: bool,
}

enum AcquireStep {
    Ready(AcquiredLink),
    Wait {
        rx: watch::Receiver<FlightOutcome>,
        evicted: Option<ActiveLink>,
    },
    Lead {
        flight_id: u64,
        is_reconnect: bool,
        tx: watch::Sender<FlightOutcome>,
        evicted: Option<ActiveLink>,
    },
    Closed {
        evicted: Option<ActiveLink>,
    },
}

struct FlightGuard<'a> {
    handle: &'a EngineLinkHandle,
    flight_id: u64,
    tx: Option<watch::Sender<FlightOutcome>>,
}

impl FlightGuard<'_> {
    fn complete(mut self, outcome: Result<AcquiredLink, EngineLinkError>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(FlightOutcome::Done(outcome));
        }
    }
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            if let Some(mut state) = self.handle.state.lock_on_drop()
                && state
                    .in_flight
                    .as_ref()
                    .is_some_and(|flight| flight.id == self.flight_id)
            {
                state.in_flight = None;
            }
            let _ = tx.send(FlightOutcome::Abandoned);
        }
    }
}

/// Deep single-flight reconnectable [`EngineLink`] owner shared across stdio,
/// stateful Streamable HTTP, and stateless Streamable HTTP sessions.
pub(crate) struct EngineLinkHandle {
    connector: Option<SharedEngineConnector>,
    shared_across_callers: bool,
    on_link_lost: Option<LinkLossCallback>,
    state: Mutex<HandleState>,
}

impl EngineLinkHandle {
    /// Wraps a single-use pre-connected [`EngineLink`] with no connector
    /// (`McpServer::new`): once closed, subsequent calls fail closed with
    /// `connection_lost` and zero reconnect attempts.
    #[must_use]
    pub(crate) fn connected(link: EngineLink, on_link_lost: Option<LinkLossCallback>) -> Self {
        let loss_gate = on_link_lost.as_ref().map(|cb| {
            let gate = LinkLossGate::new(Arc::clone(cb));
            let gate_for_cb = Arc::clone(&gate);
            link.set_on_lost(move || gate_for_cb.fire_once());
            gate
        });
        Self {
            connector: None,
            shared_across_callers: false,
            on_link_lost,
            state: Mutex::new(HandleState {
                active: Some(ActiveLink {
                    link,
                    generation: 1,
                    loss_gate,
                }),
                in_flight: None,
                next_generation: 2,
                next_flight_id: 1,
                shutdown: false,
            }),
        }
    }

    /// Creates a lazy, single-flight reconnectable handle backed by
    /// `connector`. When `shared_across_callers` is `true` (stateless HTTP),
    /// every opened link is marked shared before publication so untargeted
    /// engine warnings never leak across callers.
    #[must_use]
    pub(crate) fn reconnectable(
        connector: SharedEngineConnector,
        shared_across_callers: bool,
        on_link_lost: Option<LinkLossCallback>,
    ) -> Self {
        Self {
            connector: Some(connector),
            shared_across_callers,
            on_link_lost,
            state: Mutex::new(HandleState {
                active: None,
                in_flight: None,
                next_generation: 1,
                next_flight_id: 1,
                shutdown: false,
            }),
        }
    }

    /// Acquires a live link and runs `op` with at most one transparent
    /// evict-and-reconnect on a strictly pre-send (`ClosedPreSend`) rejection
    /// while never replaying queued or in-flight calls.
    pub(crate) async fn try_with_presend_reconnect<F, T>(
        &self,
        cancel: &CancellationToken,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        mut op: F,
    ) -> Result<T, HandleCallError>
    where
        F: FnMut(EngineLink, Option<mpsc::Sender<ProgressUpdate>>) -> Result<T, LinkCallError>,
    {
        self.run_with_presend_reconnect(cancel, progress, move |link, prog| {
            std::future::ready(op(link, prog))
        })
        .await
    }

    async fn acquire_cancellable(
        &self,
        cancel: &CancellationToken,
    ) -> Result<AcquiredLink, HandleCallError> {
        self.acquire_with_eviction_cancellable(None, cancel).await
    }

    async fn reconnect_after_pre_send_cancellable(
        &self,
        stale_generation: u64,
        cancel: &CancellationToken,
    ) -> Result<AcquiredLink, HandleCallError> {
        self.acquire_with_eviction_cancellable(Some(stale_generation), cancel)
            .await
    }

    async fn acquire_with_eviction(
        &self,
        evict_generation: Option<u64>,
    ) -> Result<AcquiredLink, EngineLinkError> {
        loop {
            match self.plan_acquire(evict_generation) {
                AcquireStep::Ready(acquired) => return Ok(acquired),
                AcquireStep::Closed { evicted } => {
                    close_evicted(evicted);
                    return Err(EngineLinkError::Transport(
                        "The engine connection is closed.".to_owned(),
                    ));
                }
                AcquireStep::Wait { mut rx, evicted } => {
                    close_evicted(evicted);
                    if let Some(result) = wait_for_flight(&mut rx).await {
                        return result;
                    }
                }
                AcquireStep::Lead {
                    flight_id,
                    is_reconnect,
                    tx,
                    evicted,
                } => {
                    // Hold `FlightGuard` before running `close_evicted` so
                    // `state.in_flight` stays reserved while the evicted link
                    // closes and its `LinkLossGate` fires synchronously, and
                    // still releases cleanly on unwind.
                    let guard = FlightGuard {
                        handle: self,
                        flight_id,
                        tx: Some(tx),
                    };
                    close_evicted(evicted);
                    return self.drive_flight(guard, is_reconnect).await;
                }
            }
        }
    }

    /// Invokes a catalog operation, allowing at most one transparent
    /// evict-and-reconnect on a strictly pre-send (`ClosedPreSend`) rejection
    /// while never replaying queued or in-flight calls.
    pub(crate) async fn call(
        &self,
        method: &str,
        arguments: &Map<String, Value>,
        trace: &TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        meta: CallMeta,
        cancel: CancellationToken,
    ) -> Result<Value, HandleCallError> {
        self.run_with_presend_reconnect(&cancel, progress, |link, prog| {
            let cancel = cancel.clone();
            async move {
                link.call_typed(method, arguments, trace, prog, meta, cancel)
                    .await
            }
        })
        .await
    }

    /// Invokes `run.records`, preserving single pre-send reconnect semantics
    /// and zero replay once queued or in flight.
    pub(crate) async fn call_records(
        &self,
        arguments: &Map<String, Value>,
        trace: &TraceContext,
        progress: Option<mpsc::Sender<ProgressUpdate>>,
        meta: CallMeta,
        cancel: CancellationToken,
    ) -> Result<Value, HandleCallError> {
        self.run_with_presend_reconnect(&cancel, progress, |link, prog| {
            let cancel = cancel.clone();
            async move {
                link.call_records_with_cap_typed(
                    arguments,
                    trace,
                    prog,
                    meta,
                    cancel,
                    MAX_RECORDS_PER_CALL,
                )
                .await
            }
        })
        .await
    }

    /// Streams an Export's bytes via `export.stream`, preserving single
    /// pre-send reconnect semantics while allowing `read_resource` to map
    /// failures to `McpError::internal_error`.
    pub(crate) async fn stream_export(
        &self,
        export_id: &str,
        max_bytes: u64,
        trace: &TraceContext,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>, HandleCallError> {
        self.run_with_presend_reconnect(&cancel, None, |link, _prog| {
            let cancel = cancel.clone();
            async move {
                link.stream_export_typed(export_id, max_bytes, trace, cancel)
                    .await
            }
        })
        .await
    }

    /// Marks this handle permanently shut down, closes any active
    /// [`EngineLink`], and waits for its actor and writer tasks to exit.
    pub(crate) async fn close(&self) {
        let active = {
            let Some(mut state) = self.state.lock_if_live() else {
                return;
            };
            state.shutdown = true;
            state.active.take()
        };
        if let Some(active) = active {
            active.link.close().await;
            fire_gate(active.loss_gate);
        }
    }

    /// Non-blocking shutdown for `Drop`: marks the handle closed and signals
    /// any active [`EngineLink`] to stop immediately.
    pub(crate) fn close_now(&self) {
        let active = {
            let Some(mut state) = self.state.lock_on_drop() else {
                return;
            };
            state.shutdown = true;
            state.active.take()
        };
        if let Some(active) = active {
            active.link.close_now();
            fire_gate(active.loss_gate);
        }
    }

    async fn acquire_with_eviction_cancellable(
        &self,
        evict_generation: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<AcquiredLink, HandleCallError> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(HandleCallError::Call(cancelled_call_error(
                CancelledBy::Client,
                "The tool call was cancelled.",
            ))),
            outcome = self.acquire_with_eviction(evict_generation) => {
                outcome.map_err(HandleCallError::Connect)
            }
        }
    }

    async fn run_with_presend_reconnect<F, Fut, T>(
        &self,
        cancel: &CancellationToken,
        mut progress: Option<mpsc::Sender<ProgressUpdate>>,
        mut op: F,
    ) -> Result<T, HandleCallError>
    where
        F: FnMut(EngineLink, Option<mpsc::Sender<ProgressUpdate>>) -> Fut,
        Fut: Future<Output = Result<T, LinkCallError>>,
    {
        let mut acquired = self.acquire_cancellable(cancel).await?;
        let mut allow_presend_reconnect = self.connector.is_some() && !acquired.reconnected;
        loop {
            match op(acquired.link, progress).await {
                Ok(value) => return Ok(value),
                Err(LinkCallError::Terminal(err)) => return Err(HandleCallError::Call(err)),
                Err(LinkCallError::ClosedPreSend {
                    error,
                    progress: returned_progress,
                }) => {
                    if !allow_presend_reconnect || cancel.is_cancelled() {
                        return Err(HandleCallError::Call(error));
                    }
                    allow_presend_reconnect = false;
                    progress = returned_progress;
                    acquired = self
                        .reconnect_after_pre_send_cancellable(acquired.generation, cancel)
                        .await?;
                }
            }
        }
    }

    fn plan_acquire(&self, evict_generation: Option<u64>) -> AcquireStep {
        let mut state = self.state.lock();
        if state.shutdown {
            return AcquireStep::Closed { evicted: None };
        }
        let mut evicted = None;
        if let Some(active) = &state.active {
            let should_evict = active.link.is_closed()
                || evict_generation.is_some_and(|stale| active.generation == stale);
            if !should_evict {
                return AcquireStep::Ready(AcquiredLink {
                    link: active.link.clone(),
                    generation: active.generation,
                    reconnected: false,
                });
            }
            evicted = state.active.take();
        }
        if let Some(flight) = &state.in_flight {
            return AcquireStep::Wait {
                rx: flight.rx.clone(),
                evicted,
            };
        }
        if self.connector.is_none() {
            return AcquireStep::Closed { evicted };
        }
        let flight_id = state.next_flight_id;
        state.next_flight_id += 1;
        let is_reconnect = state.next_generation > 1;
        let (tx, rx) = watch::channel(FlightOutcome::Pending);
        state.in_flight = Some(InFlight { id: flight_id, rx });
        AcquireStep::Lead {
            flight_id,
            is_reconnect,
            tx,
            evicted,
        }
    }

    async fn drive_flight(
        &self,
        guard: FlightGuard<'_>,
        is_reconnect: bool,
    ) -> Result<AcquiredLink, EngineLinkError> {
        let flight_id = guard.flight_id;
        let Some(connector) = self.connector.as_ref() else {
            let err = EngineLinkError::Transport("The engine connection is closed.".to_owned());
            guard.complete(Err(err.clone()));
            return Err(err);
        };

        match connector.connect().await {
            Ok(link) => {
                if self.shared_across_callers {
                    link.mark_shared_across_callers();
                }
                let loss_gate = self.on_link_lost.as_ref().map(|cb| {
                    let gate = LinkLossGate::new(Arc::clone(cb));
                    let gate_for_cb = Arc::clone(&gate);
                    link.set_on_lost(move || gate_for_cb.fire_once());
                    gate
                });

                let published = {
                    let mut state = self.state.lock();
                    if state
                        .in_flight
                        .as_ref()
                        .is_some_and(|flight| flight.id == flight_id)
                    {
                        state.in_flight = None;
                    }
                    if state.shutdown {
                        None
                    } else {
                        let generation = state.next_generation;
                        state.next_generation += 1;
                        state.active = Some(ActiveLink {
                            link: link.clone(),
                            generation,
                            loss_gate,
                        });
                        Some(AcquiredLink {
                            link: link.clone(),
                            generation,
                            reconnected: is_reconnect,
                        })
                    }
                };

                if let Some(acquired) = published {
                    guard.complete(Ok(acquired.clone()));
                    Ok(acquired)
                } else {
                    let err =
                        EngineLinkError::Transport("The engine connection is closed.".to_owned());
                    guard.complete(Err(err.clone()));
                    link.close().await;
                    Err(err)
                }
            }
            Err(err) => {
                {
                    let mut state = self.state.lock();
                    if state
                        .in_flight
                        .as_ref()
                        .is_some_and(|flight| flight.id == flight_id)
                    {
                        state.in_flight = None;
                    }
                }
                guard.complete(Err(err.clone()));
                Err(err)
            }
        }
    }
}

fn close_evicted(evicted: Option<ActiveLink>) {
    if let Some(evicted) = evicted {
        evicted.link.close_now();
        fire_gate(evicted.loss_gate);
    }
}

async fn wait_for_flight(
    rx: &mut watch::Receiver<FlightOutcome>,
) -> Option<Result<AcquiredLink, EngineLinkError>> {
    loop {
        let current = rx.borrow_and_update().clone();
        match current {
            FlightOutcome::Pending => {
                if rx.changed().await.is_err() {
                    return None;
                }
            }
            FlightOutcome::Done(result) => return Some(result),
            FlightOutcome::Abandoned => return None,
        }
    }
}

fn fire_gate(gate: Option<Arc<LinkLossGate>>) {
    if let Some(gate) = gate {
        gate.fire_once();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::Arc;

    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, Message, Request, TraceContext};
    use serde_json::{Map, Value, json};
    use tokio::io::{
        AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf,
    };
    use tokio::sync::{Notify, mpsc};
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::TaskTracker;

    use super::*;
    use crate::engine::{EngineConnector, EngineLinkConfig};
    use crate::sync::{AtomicUsize, Ordering};

    impl EngineLinkHandle {
        async fn acquire(&self) -> Result<AcquiredLink, EngineLinkError> {
            self.acquire_with_eviction(None).await
        }
    }

    fn test_rt() -> tokio::runtime::Runtime {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime builds")
    }

    struct HandleFakeEngine {
        lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
        write: WriteHalf<DuplexStream>,
    }

    impl HandleFakeEngine {
        fn new(stream: DuplexStream) -> Self {
            let (read, write) = tokio::io::split(stream);
            Self {
                lines: BufReader::new(read).lines(),
                write,
            }
        }

        async fn read_request(&mut self) -> Request {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .expect("read line")
                    .expect("stream still open");
                if let Message::Request(req) = serde_json::from_str(&line).expect("json-rpc") {
                    return req;
                }
            }
        }

        async fn write_json(&mut self, value: &Value) {
            let mut bytes = serde_json::to_vec(value).expect("serialize");
            bytes.push(b'\n');
            self.write.write_all(&bytes).await.expect("write");
            self.write.flush().await.expect("flush");
        }

        async fn reply_hello(&mut self, max_calls_in_flight: Option<u64>) {
            let req = self.read_request().await;
            assert_eq!(req.method, "hello");
            let mut res = Map::new();
            res.insert("protocol_version".to_owned(), json!("0.1"));
            res.insert("product".to_owned(), json!("collie"));
            res.insert("product_version".to_owned(), json!("0.1.0"));
            res.insert(
                "engine_instance".to_owned(),
                json!("01handletestengine000000"),
            );
            if let Some(cap) = max_calls_in_flight {
                res.insert("max_calls_in_flight".to_owned(), json!(cap));
            }
            self.write_json(&json!({
                "jsonrpc": "2.0",
                "id": req.id,
                "result": Value::Object(res),
            }))
            .await;
        }
    }

    async fn open_live_pair(
        tasks: &TaskTracker,
        max_calls_in_flight: Option<u64>,
    ) -> (EngineLink, HandleFakeEngine) {
        let (mcp_io, eng_io) = tokio::io::duplex(64 * 1024);
        let mut engine = HandleFakeEngine::new(eng_io);
        let config = EngineLinkConfig {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            token: None,
            live_view_base_url: None,
            redirect_dialer: None,
            connect_timeout: None,
        };
        let connect_task = tasks.spawn(EngineLink::connect(mcp_io, config));
        engine.reply_hello(max_calls_in_flight).await;
        let (link, _) = connect_task
            .await
            .expect("connect task ok")
            .expect("hello ok");
        (link, engine)
    }

    enum ConnectStep {
        Ok {
            cap: Option<u64>,
            gate: Option<(Arc<Notify>, Arc<Notify>)>,
            pre_close: bool,
        },
        Err {
            error: EngineLinkError,
            gate: Option<(Arc<Notify>, Arc<Notify>)>,
        },
    }

    struct QueueConnector {
        steps: Mutex<VecDeque<ConnectStep>>,
        engines: Mutex<Vec<HandleFakeEngine>>,
        attempts: AtomicUsize,
        tasks: TaskTracker,
    }

    impl QueueConnector {
        fn new(tasks: TaskTracker, steps: Vec<ConnectStep>) -> Arc<Self> {
            Arc::new(Self {
                steps: Mutex::new(VecDeque::from(steps)),
                engines: Mutex::new(Vec::new()),
                attempts: AtomicUsize::new(0),
                tasks,
            })
        }

        fn attempts(&self) -> usize {
            self.attempts.load(Ordering::SeqCst)
        }

        fn take_engine(&self) -> HandleFakeEngine {
            self.engines.lock().remove(0)
        }
    }

    struct ArcQueueConnector(Arc<QueueConnector>);

    impl EngineConnector for ArcQueueConnector {
        fn connect(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>>
        {
            let inner = Arc::clone(&self.0);
            Box::pin(async move {
                inner.attempts.fetch_add(1, Ordering::SeqCst);
                let step = inner
                    .steps
                    .lock()
                    .pop_front()
                    .expect("scripted connect step present");
                match step {
                    ConnectStep::Ok {
                        cap,
                        gate,
                        pre_close,
                    } => {
                        if let Some((entered, release)) = gate {
                            entered.notify_waiters();
                            release.notified().await;
                        }
                        let (link, engine) = open_live_pair(&inner.tasks, cap).await;
                        if pre_close {
                            link.close().await;
                        }
                        inner.engines.lock().push(engine);
                        Ok(link)
                    }
                    ConnectStep::Err { error, gate } => {
                        if let Some((entered, release)) = gate {
                            entered.notify_waiters();
                            release.notified().await;
                        }
                        Err(error)
                    }
                }
            })
        }
    }

    fn refused_error(code: &str, message: &str) -> ErrorObject {
        ErrorObject {
            code: -32000,
            message: message.to_owned(),
            data: ErrorData {
                code: code.to_owned(),
                retryable: false,
                details: Map::new(),
            },
        }
    }

    #[test]
    fn single_flight_coalesces_concurrent_connect_success_and_failure() {
        test_rt().block_on(async {
            let tasks = TaskTracker::new();
            let entered_ok = Arc::new(Notify::new());
            let release_ok = Arc::new(Notify::new());
            let entered_err = Arc::new(Notify::new());
            let release_err = Arc::new(Notify::new());

            let connector = QueueConnector::new(
                tasks.clone(),
                vec![
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: Some((Arc::clone(&entered_ok), Arc::clone(&release_ok))),
                        pre_close: false,
                    },
                    ConnectStep::Err {
                        error: EngineLinkError::Transport("daemon restarting".to_owned()),
                        gate: Some((Arc::clone(&entered_err), Arc::clone(&release_err))),
                    },
                    ConnectStep::Err {
                        error: EngineLinkError::Refused(refused_error(
                            "protocol_version_unsupported",
                            "version mismatch",
                        )),
                        gate: None,
                    },
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: false,
                    },
                ],
            );
            let handle = Arc::new(EngineLinkHandle::reconnectable(
                SharedEngineConnector::new(ArcQueueConnector(Arc::clone(&connector))),
                false,
                None,
            ));

            // 1. Four concurrent callers coalesce onto ONE initial connect.
            let mut waiters = Vec::new();
            for _ in 0..4 {
                let h = Arc::clone(&handle);
                waiters.push(tasks.spawn(async move { h.acquire().await }));
            }
            entered_ok.notified().await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert_eq!(connector.attempts(), 1);
            release_ok.notify_waiters();

            let mut first_gen = None;
            for w in waiters {
                let acq = w.await.unwrap().expect("coalesced connect ok");
                assert_eq!(acq.generation, 1);
                assert!(!acq.reconnected);
                first_gen = Some(acq.link);
            }
            assert_eq!(connector.attempts(), 1);

            // 2. Close gen 1 -> 4 concurrent reconnect callers coalesce onto ONE failed attempt.
            first_gen.unwrap().close().await;
            let _eng1 = connector.take_engine();

            let mut err_waiters = Vec::new();
            for _ in 0..4 {
                let h = Arc::clone(&handle);
                err_waiters.push(tasks.spawn(async move { h.acquire().await }));
            }
            entered_err.notified().await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert_eq!(connector.attempts(), 2);
            release_err.notify_waiters();

            for w in err_waiters {
                let err = w.await.unwrap().err().expect("coalesced error");
                assert!(
                    matches!(err, EngineLinkError::Transport(ref m) if m == "daemon restarting"),
                    "unexpected coalesced err: {err:?}"
                );
            }
            assert_eq!(connector.attempts(), 2);

            // 3. Subsequent caller gets Refused untouched, then next call reconnects to gen 2.
            let refused = handle
                .acquire()
                .await
                .err()
                .expect("refused error surfaced");
            assert!(matches!(
                refused,
                EngineLinkError::Refused(ref obj) if obj.data.code == "protocol_version_unsupported"
            ));
            assert_eq!(connector.attempts(), 3);

            let reconnected = handle.acquire().await.expect("gen 2 reconnect ok");
            assert_eq!(reconnected.generation, 2);
            assert!(reconnected.reconnected);
            assert_eq!(connector.attempts(), 4);

            handle.close().await;
            let _eng2 = connector.take_engine();
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn leader_cancel_handover_promotes_waiting_caller() {
        test_rt().block_on(async {
            let tasks = TaskTracker::new();
            let entered = Arc::new(Notify::new());
            let never_release = Arc::new(Notify::new());
            let connector = QueueConnector::new(
                tasks.clone(),
                vec![
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: Some((Arc::clone(&entered), Arc::clone(&never_release))),
                        pre_close: false,
                    },
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: false,
                    },
                ],
            );
            let handle = Arc::new(EngineLinkHandle::reconnectable(
                SharedEngineConnector::new(ArcQueueConnector(Arc::clone(&connector))),
                false,
                None,
            ));

            let leader_cancel = CancellationToken::new();
            let h_leader = Arc::clone(&handle);
            let lc = leader_cancel.clone();
            let leader = tasks.spawn(async move {
                h_leader
                    .call(
                        "run.report",
                        &Map::new(),
                        &TraceContext::default(),
                        None,
                        CallMeta::default(),
                        lc,
                    )
                    .await
            });
            entered.notified().await;

            let h_waiter = Arc::clone(&handle);
            let waiter = tasks.spawn(async move { h_waiter.acquire().await });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert_eq!(connector.attempts(), 1);

            // Cancel leader: FlightGuard abandons flight 1 and promotes waiter to flight 2.
            leader_cancel.cancel();
            let leader_err = leader
                .await
                .unwrap()
                .expect_err("cancelled leader returns call_cancelled");
            assert_eq!(leader_err.into_error_object().data.code, "call_cancelled");

            let promoted = waiter
                .await
                .unwrap()
                .expect("waiter must promote to leader and connect");
            assert_eq!(promoted.generation, 1);
            assert_eq!(connector.attempts(), 2);

            handle.close().await;
            let _eng = connector.take_engine();
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn presend_closed_triggers_at_most_one_transparent_reconnect_and_flapping_fails_closed() {
        test_rt().block_on(async {
            let tasks = TaskTracker::new();
            let loss_count = Arc::new(AtomicUsize::new(0));
            let loss_cb_count = Arc::clone(&loss_count);
            let connector = QueueConnector::new(
                tasks.clone(),
                vec![
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: false,
                    },
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: false,
                    },
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: true,
                    },
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: true,
                    },
                ],
            );
            let handle = Arc::new(EngineLinkHandle::reconnectable(
                SharedEngineConnector::new(ArcQueueConnector(Arc::clone(&connector))),
                false,
                Some(Arc::new(move || {
                    loss_cb_count.fetch_add(1, Ordering::SeqCst);
                })),
            ));

            // Warm up gen 1 so subsequent call sees `reconnected == false`.
            let gen1 = handle.acquire().await.expect("gen 1 open");
            assert_eq!(gen1.generation, 1);
            let _eng1 = connector.take_engine();

            // Part A: race where gen 1 closes right after acquire, BEFORE Admission::reserve_slot.
            // Expect at most one transparent reconnect to gen 2, preserving `progress` sender.
            let (prog_tx, _prog_rx) = mpsc::channel(4);
            let h_call = Arc::clone(&handle);
            let call_task = tasks.spawn(async move {
                let mut attempt = 0_usize;
                let cancel = CancellationToken::new();
                h_call
                    .run_with_presend_reconnect(&cancel, Some(prog_tx), |link, prog| {
                        attempt += 1;
                        let cancel = cancel.clone();
                        async move {
                            assert!(
                                prog.is_some(),
                                "progress sender must survive pre-send reconnect (attempt {attempt})"
                            );
                            if attempt == 1 {
                                link.close().await;
                            }
                            link.call_typed(
                                "run.report",
                                &Map::new(),
                                &TraceContext::default(),
                                prog,
                                CallMeta::default(),
                                cancel,
                            )
                            .await
                        }
                    })
                    .await
            });

            // Wait for gen 2 to open and answer `run.report`.
            let mut eng2 = loop {
                if !connector.engines.lock().is_empty() {
                    break connector.take_engine();
                }
                tokio::task::yield_now().await;
            };
            let mut req = eng2.read_request().await;
            if req.method == "events.subscribe" {
                req = eng2.read_request().await;
            }
            assert_eq!(req.method, "run.report");
            eng2.write_json(&json!({
                "jsonrpc": "2.0",
                "id": req.id,
                "result": { "ok": true }
            }))
            .await;

            let value = call_task
                .await
                .unwrap()
                .expect("transparent pre-send reconnect succeeds");
            assert_eq!(value["ok"], true);
            assert_eq!(connector.attempts(), 2);
            assert_eq!(loss_count.load(Ordering::SeqCst), 1);

            // Part B: flapping gen 2 closes pre-send AND replacement gen 3 is ALSO closed ->
            // fails closed after ONE reconnect (never loops to attempt 4).
            let cancel = CancellationToken::new();
            let mut flap_attempt = 0_usize;
            let flap_err = handle
                .run_with_presend_reconnect(&cancel, None, |link, prog| {
                    flap_attempt += 1;
                    let cancel = cancel.clone();
                    async move {
                        if flap_attempt == 1 {
                            link.close().await;
                        }
                        link.call_typed(
                            "run.report",
                            &Map::new(),
                            &TraceContext::default(),
                            prog,
                            CallMeta::default(),
                            cancel,
                        )
                        .await
                    }
                })
                .await
                .expect_err("second ClosedPreSend must fail closed");
            assert_eq!(flap_attempt, 2);
            assert_eq!(connector.attempts(), 3);
            let flap_obj = flap_err.into_error_object();
            assert_eq!(flap_obj.data.code, "connection_lost");
            assert!(flap_obj.data.retryable);

            // Part C: gen 3 already closed -> acquire() itself reconnects (`reconnected = true`)
            // to pre-closed gen 4 -> fails closed with ZERO second reconnect!
            let post_evict_err = handle
                .call(
                    "run.report",
                    &Map::new(),
                    &TraceContext::default(),
                    None,
                    CallMeta::default(),
                    CancellationToken::new(),
                )
                .await
                .expect_err("flapping post-evict link must fail closed");
            assert_eq!(connector.attempts(), 4);
            let post_evict_obj = post_evict_err.into_error_object();
            assert_eq!(post_evict_obj.data.code, "connection_lost");
            assert!(post_evict_obj.data.retryable);

            handle.close().await;
            drop(eng2);
            connector.engines.lock().clear();
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn queued_and_in_flight_calls_fail_without_replay_while_next_call_reconnects() {
        test_rt().block_on(async {
            let tasks = TaskTracker::new();
            let loss_count = Arc::new(AtomicUsize::new(0));
            let loss_cb = Arc::clone(&loss_count);
            let connector = QueueConnector::new(
                tasks.clone(),
                vec![
                    ConnectStep::Ok {
                        cap: Some(1),
                        gate: None,
                        pre_close: false,
                    },
                    ConnectStep::Ok {
                        cap: Some(2),
                        gate: None,
                        pre_close: false,
                    },
                ],
            );
            let handle = Arc::new(EngineLinkHandle::reconnectable(
                SharedEngineConnector::new(ArcQueueConnector(Arc::clone(&connector))),
                false,
                Some(Arc::new(move || {
                    loss_cb.fetch_add(1, Ordering::SeqCst);
                })),
            ));

            let h1 = Arc::clone(&handle);
            let in_flight = tasks.spawn(async move {
                h1.call(
                    "run.start",
                    &Map::new(),
                    &TraceContext::default(),
                    None,
                    CallMeta::default(),
                    CancellationToken::new(),
                )
                .await
            });
            let mut eng1 = loop {
                if !connector.engines.lock().is_empty() {
                    break connector.take_engine();
                }
                tokio::task::yield_now().await;
            };
            let start_req = eng1.read_request().await;
            assert_eq!(start_req.method, "run.start");

            // Queue a second call behind the cap-1 in-flight call.
            let h2 = Arc::clone(&handle);
            let queued = tasks.spawn(async move {
                h2.call(
                    "page.goto",
                    &Map::new(),
                    &TraceContext::default(),
                    None,
                    CallMeta::default(),
                    CancellationToken::new(),
                )
                .await
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }

            // Drop engine 1: both calls fail with `connection_lost` (`retryable: true`) and ZERO replay.
            drop(eng1);
            let err1 = in_flight
                .await
                .unwrap()
                .expect_err("in-flight Effect fails")
                .into_error_object();
            let err2 = queued
                .await
                .unwrap()
                .expect_err("queued call fails")
                .into_error_object();
            assert_eq!(err1.data.code, "connection_lost");
            assert!(err1.data.retryable);
            assert_eq!(err2.data.code, "connection_lost");
            assert!(err2.data.retryable);
            assert_eq!(connector.attempts(), 1);
            assert_eq!(loss_count.load(Ordering::SeqCst), 1);

            // Next call reconnects to gen 2; engine 2 sees ONLY `run.report`.
            let h3 = Arc::clone(&handle);
            let next = tasks.spawn(async move {
                h3.call(
                    "run.report",
                    &Map::new(),
                    &TraceContext::default(),
                    None,
                    CallMeta::default(),
                    CancellationToken::new(),
                )
                .await
            });
            let mut eng2 = loop {
                if !connector.engines.lock().is_empty() {
                    break connector.take_engine();
                }
                tokio::task::yield_now().await;
            };
            let req2 = eng2.read_request().await;
            assert_eq!(req2.method, "run.report");
            eng2.write_json(&json!({
                "jsonrpc": "2.0",
                "id": req2.id,
                "result": { "reconnected": true }
            }))
            .await;
            assert_eq!(next.await.unwrap().expect("next ok")["reconnected"], true);
            assert_eq!(connector.attempts(), 2);

            handle.close().await;
            drop(eng2);
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn shutdown_racing_connect_closes_orphan_link_and_fails_waiters() {
        test_rt().block_on(async {
            let tasks = TaskTracker::new();
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let connector = QueueConnector::new(
                tasks.clone(),
                vec![ConnectStep::Ok {
                    cap: Some(4),
                    gate: Some((Arc::clone(&entered), Arc::clone(&release))),
                    pre_close: false,
                }],
            );
            let handle = Arc::new(EngineLinkHandle::reconnectable(
                SharedEngineConnector::new(ArcQueueConnector(Arc::clone(&connector))),
                false,
                None,
            ));

            let h1 = Arc::clone(&handle);
            let leader = tasks.spawn(async move { h1.acquire().await });
            entered.notified().await;
            let h2 = Arc::clone(&handle);
            let waiter = tasks.spawn(async move { h2.acquire().await });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }

            // Shut down handle while connect() is still blocked.
            handle.close().await;
            release.notify_waiters();

            assert!(matches!(
                leader.await.unwrap(),
                Err(EngineLinkError::Transport(_))
            ));
            assert!(matches!(
                waiter.await.unwrap(),
                Err(EngineLinkError::Transport(_))
            ));
            // Subsequent acquire fails closed without invoking connect again.
            assert!(matches!(
                handle.acquire().await,
                Err(EngineLinkError::Transport(_))
            ));
            assert_eq!(connector.attempts(), 1);

            let _eng = connector.take_engine();
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn connected_handle_fails_closed_and_shared_flag_persists_across_reconnects() {
        test_rt().block_on(async {
            let tasks = TaskTracker::new();
            let (link, engine) = open_live_pair(&tasks, Some(2)).await;
            let losses = Arc::new(AtomicUsize::new(0));
            let losses_cb = Arc::clone(&losses);
            let single = EngineLinkHandle::connected(
                link.clone(),
                Some(Arc::new(move || {
                    losses_cb.fetch_add(1, Ordering::SeqCst);
                })),
            );
            assert!(single.connector.is_none());
            assert_eq!(single.acquire().await.expect("open").generation, 1);

            drop(engine);
            while !link.is_closed() {
                tokio::task::yield_now().await;
            }
            assert_eq!(losses.load(Ordering::SeqCst), 1);
            let err = single
                .acquire()
                .await
                .err()
                .expect("connector-less handle must fail closed");
            assert_eq!(err.into_error_object().data.code, "connection_lost");
            assert_eq!(losses.load(Ordering::SeqCst), 1);

            // Shared flag persists on every reconnected link generation.
            let connector = QueueConnector::new(
                tasks.clone(),
                vec![
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: false,
                    },
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: false,
                    },
                ],
            );
            let shared = EngineLinkHandle::reconnectable(
                SharedEngineConnector::new(ArcQueueConnector(Arc::clone(&connector))),
                true,
                None,
            );
            let first = shared.acquire().await.expect("shared gen 1");
            assert!(first.link.admission.is_shared_across_callers());
            first.link.close().await;
            let _e1 = connector.take_engine();

            let second = shared.acquire().await.expect("shared gen 2");
            assert_eq!(second.generation, 2);
            assert!(second.link.admission.is_shared_across_callers());

            shared.close().await;
            let _e2 = connector.take_engine();
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn atomic_evict_fires_loss_gate_before_concurrent_acquire_opens_next_generation() {
        struct RecordingConnector {
            inner: Arc<QueueConnector>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl EngineConnector for RecordingConnector {
            fn connect(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>>
            {
                let inner = Arc::clone(&self.inner);
                let events = Arc::clone(&self.events);
                Box::pin(async move {
                    let attempt = inner.attempts.load(Ordering::SeqCst) + 1;
                    if attempt >= 2 {
                        events.lock().push("connect_gen2");
                    }
                    ArcQueueConnector(inner).connect().await
                })
            }
        }

        let rt = goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("multi-thread runtime builds");
        rt.block_on(async {
            let tasks = TaskTracker::new();
            let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
            let loss_entered = Arc::new(Notify::new());
            let (release_loss_tx, release_loss_rx) = std::sync::mpsc::channel::<()>();
            let release_loss_rx = Arc::new(Mutex::new(Some(release_loss_rx)));

            let events_for_loss = Arc::clone(&events);
            let loss_entered_cb = Arc::clone(&loss_entered);
            let release_loss_cb = Arc::clone(&release_loss_rx);

            let connector = QueueConnector::new(
                tasks.clone(),
                vec![
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: false,
                    },
                    ConnectStep::Ok {
                        cap: Some(4),
                        gate: None,
                        pre_close: false,
                    },
                ],
            );
            let handle = Arc::new(EngineLinkHandle::reconnectable(
                SharedEngineConnector::new(RecordingConnector {
                    inner: Arc::clone(&connector),
                    events: Arc::clone(&events),
                }),
                false,
                Some(Arc::new(move || {
                    events_for_loss.lock().push("loss_start");
                    loss_entered_cb.notify_one();
                    if let Some(rx) = release_loss_cb.lock().take() {
                        let _ = rx.recv();
                    }
                    events_for_loss.lock().push("loss_done");
                })),
            ));

            let gen1 = handle.acquire().await.expect("gen 1 opens");
            assert_eq!(gen1.generation, 1);
            assert_eq!(connector.attempts(), 1);
            let _eng1 = connector.take_engine();

            // Caller A atomically evicts gen 1 and begins single-flight reconnect.
            // While `on_link_lost` is paused inside `close_evicted`, Caller B invokes
            // `acquire()` concurrently; it MUST wait on Caller A's `in_flight` slot
            // instead of opening gen 2 before `LinkLossGate` completes.
            let h_a = Arc::clone(&handle);
            let caller_a = tasks.spawn(async move {
                h_a.reconnect_after_pre_send_cancellable(1, &CancellationToken::new())
                    .await
            });
            loss_entered.notified().await;

            let h_b = Arc::clone(&handle);
            let caller_b = tasks.spawn(async move { h_b.acquire().await });
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                connector.attempts(),
                1,
                "concurrent acquire must not start gen 2 while evicted LinkLossGate is still running"
            );
            assert_eq!(*events.lock(), vec!["loss_start"]);

            release_loss_tx.send(()).expect("release loss callback");

            let acq_a = caller_a.await.unwrap().expect("caller A reconnects to gen 2");
            let acq_b = caller_b
                .await
                .unwrap()
                .expect("caller B coalesces onto gen 2");
            assert_eq!(acq_a.generation, 2);
            assert_eq!(acq_b.generation, 2);
            assert_eq!(connector.attempts(), 2);
            assert_eq!(*events.lock(), vec!["loss_start", "loss_done", "connect_gen2"]);

            handle.close().await;
            let _eng2 = connector.take_engine();
            tasks.close();
            tasks.wait().await;
        });
    }
}
