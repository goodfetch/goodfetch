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
        evicted_gate: Option<Arc<LinkLossGate>>,
    },
    Lead {
        flight_id: u64,
        is_reconnect: bool,
        tx: watch::Sender<FlightOutcome>,
        evicted_gate: Option<Arc<LinkLossGate>>,
    },
    Closed {
        evicted_gate: Option<Arc<LinkLossGate>>,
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

    /// Returns whether this handle has a connector capable of reconnecting.
    #[must_use]
    pub(crate) const fn is_reconnectable(&self) -> bool {
        self.connector.is_some()
    }

    /// Acquires a live [`EngineLink`], coalescing concurrent callers onto a
    /// single connect/reconnect attempt when no open link is active.
    pub(crate) async fn acquire(&self) -> Result<AcquiredLink, EngineLinkError> {
        loop {
            match self.plan_acquire() {
                AcquireStep::Ready(acquired) => return Ok(acquired),
                AcquireStep::Closed { evicted_gate } => {
                    fire_gate(evicted_gate);
                    return Err(EngineLinkError::Transport(
                        "The engine connection is closed.".to_owned(),
                    ));
                }
                AcquireStep::Wait {
                    mut rx,
                    evicted_gate,
                } => {
                    fire_gate(evicted_gate);
                    if let Some(result) = wait_for_flight(&mut rx).await {
                        return result;
                    }
                }
                AcquireStep::Lead {
                    flight_id,
                    is_reconnect,
                    tx,
                    evicted_gate,
                } => {
                    fire_gate(evicted_gate);
                    return self.drive_flight(flight_id, is_reconnect, tx).await;
                }
            }
        }
    }

    /// Evicts `stale_generation` if it is still the active link and opens a
    /// fresh link via single-flight reconnect (used after a strictly pre-send
    /// `ClosedPreSend` rejection).
    pub(crate) async fn reconnect_after_pre_send(
        &self,
        stale_generation: u64,
    ) -> Result<AcquiredLink, EngineLinkError> {
        self.evict_if_generation(stale_generation);
        self.acquire().await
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

    async fn acquire_cancellable(
        &self,
        cancel: &CancellationToken,
    ) -> Result<AcquiredLink, HandleCallError> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(HandleCallError::Call(cancelled_call_error(
                CancelledBy::Client,
                "The tool call was cancelled.",
            ))),
            outcome = self.acquire() => outcome.map_err(HandleCallError::Connect),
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
                    self.evict_if_generation(acquired.generation);
                    acquired = self.acquire_cancellable(cancel).await?;
                }
            }
        }
    }

    fn plan_acquire(&self) -> AcquireStep {
        let mut state = self.state.lock();
        if state.shutdown {
            return AcquireStep::Closed { evicted_gate: None };
        }
        let mut evicted_gate = None;
        if let Some(active) = &state.active {
            if !active.link.is_closed() {
                return AcquireStep::Ready(AcquiredLink {
                    link: active.link.clone(),
                    generation: active.generation,
                    reconnected: false,
                });
            }
            evicted_gate = state.active.take().and_then(|evicted| evicted.loss_gate);
        }
        if let Some(flight) = &state.in_flight {
            return AcquireStep::Wait {
                rx: flight.rx.clone(),
                evicted_gate,
            };
        }
        if self.connector.is_none() {
            return AcquireStep::Closed { evicted_gate };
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
            evicted_gate,
        }
    }

    async fn drive_flight(
        &self,
        flight_id: u64,
        is_reconnect: bool,
        tx: watch::Sender<FlightOutcome>,
    ) -> Result<AcquiredLink, EngineLinkError> {
        let guard = FlightGuard {
            handle: self,
            flight_id,
            tx: Some(tx),
        };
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

    fn evict_if_generation(&self, stale_generation: u64) {
        let evicted = {
            let mut state = self.state.lock();
            if state
                .active
                .as_ref()
                .is_some_and(|active| active.generation == stale_generation)
            {
                state.active.take()
            } else {
                None
            }
        };
        if let Some(evicted) = evicted {
            evicted.link.close_now();
            fire_gate(evicted.loss_gate);
        }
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
