//! Single-owner JSON-RPC correlation actor for an MCP [`super::EngineLink`]
//! (ADRs 0024, 0038, 0070, 0080): owns the inbound stream, FIFO dispatch queue,
//! queued deadline timers, in-flight cap, `events.subscribe` stream, and
//! progress/warning notification dispatch.

use std::collections::{BTreeMap, VecDeque, btree_map::Entry};
use std::fmt::Write as _;
use std::sync::Arc;

use goodfetch_protocol::connection::{
    CALL_CANCELLED, EngineInstance, Form, HELLO, HelloParams, HelloResult, Surface, WaitedFor,
};
use goodfetch_protocol::events::{
    EVENTS, EVENTS_SUBSCRIBE, EventBatch, EventEnvelope, EventsSubscribeParams, LastRead, RESYNC,
    StreamRedirect, SubscriptionEnded,
};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, Notification, RequestId};
use goodfetch_protocol::log::{LOG, LogEvent, LogLevel};
use goodfetch_protocol::needs_you::NEEDS_YOU_CHANGED;
use goodfetch_protocol::run::{RUN_PROGRESS, RunId, RunProgress};
use goodfetch_rpc_client::deadline::{ActiveDeadline, Deadlines, now};
use goodfetch_rpc_client::in_flight::InFlightCap;
use goodfetch_rpc_client::redirect::{GreetedRedirect, HELLO_ID};
use goodfetch_rpc_client::wire::{encode_cancel_line, encode_credit_line, encode_request_line};
use goodfetch_rpc_client::write_queue::{QueuedLines, WriteQueue, run_writer};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::time::delay_queue;

use super::admission::{
    ActorEvent, Admission, CallFailure, CancelReply, PendingCall, Permit, QueueTicket,
    connection_closed_error,
};
use super::redirect::{RedirectContext, TrackerCloseGuard};
use super::sequence::{CallOutcome, SequenceAction, SequenceCollector};
use super::{
    CHUNK_NOTIFICATION, EVENT_CREDITS, EngineLinkConfig, EngineLinkError, HelloOutcome,
    ProgressUpdate, RECORD_NOTIFICATION, SEQUENCE_CREDITS, TimeoutMap, build_clean_link,
    format_human_pause,
};

struct QueuedCall {
    call: PendingCall,
    cancellable: bool,
    deadline: Option<ActiveDeadline>,
    delay_key: Option<delay_queue::Key>,
}

impl QueuedCall {
    fn disarm_timer(&mut self, deadlines: &mut Deadlines<QueueTicket>) {
        deadlines.stop(self.delay_key.take());
    }
}

/// Bounded channel capacity for events forwarded from single-hop redirected
/// per-Run `events.subscribe` tasks back to the primary correlation actor.
const REDIRECTED_SUB_CHANNEL_CAPACITY: usize = 64;

/// Request ID used for `events.subscribe` on a dedicated temporary redirected
/// WebSocket (`id = 1` is consumed by `hello`).
const REDIRECTED_SUB_ID: i64 = 2;

/// Scope key for a reference-counted `events.subscribe` Subscription.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SubscriptionKey {
    Global,
    Run(String),
}

impl SubscriptionKey {
    fn from_run_id(run_id: Option<String>) -> Self {
        match run_id {
            Some(id) => Self::Run(id),
            None => Self::Global,
        }
    }

    fn run_id(&self) -> Option<&str> {
        match self {
            Self::Global => None,
            Self::Run(id) => Some(id.as_str()),
        }
    }
}

struct ActiveCall {
    reply: oneshot::Sender<Result<CallOutcome, CallFailure>>,
    run_id: Option<String>,
    progress: Option<mpsc::Sender<ProgressUpdate>>,
    /// Key in `Actor.subscriptions` whose refcount this active call holds, if
    /// it acquired one on dispatch.
    subscribed_key: Option<SubscriptionKey>,
    /// Reduced explicit wire timeout written on first dispatch, if any
    /// (ADR 0038, 2026-12-28).
    first_dispatched_timeout_ms: Option<u64>,
    sequence: Option<SequenceCollector>,
    seq: u64,
    cancellable: bool,
    cancel_sent: bool,
    caller_cancelled: bool,
    permit: Permit,
}

struct ManagedSubscription {
    refs: usize,
    last_read: Option<LastRead>,
    state: SubscriptionState,
}

enum SubscriptionState {
    Local { sub_id: i64 },
    Redirected { stop: CancellationToken },
    Inactive,
}

enum RedirectedSubEvent {
    Events {
        key: SubscriptionKey,
        events: Vec<EventEnvelope>,
        last_read: Option<LastRead>,
    },
    Ended {
        key: SubscriptionKey,
        last_read: Option<LastRead>,
    },
}

/// Builds the canonical `Surface::Mcp` `hello` params shared between primary
/// connections and single-hop `run_moved` redirected connections (ADR 0055).
pub(super) fn build_hello_params(config: &EngineLinkConfig) -> HelloParams {
    HelloParams {
        form: Some(Form::Tool),
        token: config.token.clone(),
        needs: Some(config.product),
        log_level: Some(LogLevel::Warn),
        ..HelloParams::new(Surface::Mcp, config.product_version.clone())
    }
}

/// Indexes `hello.timeouts` by setting key for O(log n) lookup.
pub(super) fn hello_timeout_map(hello: &HelloResult) -> TimeoutMap {
    Arc::new(
        hello
            .timeouts
            .iter()
            .map(|limit| (limit.key.clone(), limit.clone()))
            .collect(),
    )
}

pub(super) struct Actor {
    config: EngineLinkConfig,
    admission: Arc<Admission>,
    wake_rx: mpsc::Receiver<()>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
    redirect: Option<Arc<RedirectContext>>,
    engine_instance: Option<EngineInstance>,
    in_flight: InFlightCap,
    queued: BTreeMap<QueueTicket, QueuedCall>,
    queued_by_id: BTreeMap<i64, QueueTicket>,
    deadlines: Deadlines<QueueTicket>,
    active: BTreeMap<i64, ActiveCall>,
    subscriptions: BTreeMap<SubscriptionKey, ManagedSubscription>,
    subscription_by_id: BTreeMap<i64, SubscriptionKey>,
    sub_events_tx: mpsc::Sender<RedirectedSubEvent>,
    sub_events_rx: mpsc::Receiver<RedirectedSubEvent>,
    initial_subscription_id: Option<i64>,
}

impl Actor {
    pub(super) fn new(
        config: EngineLinkConfig,
        admission: Arc<Admission>,
        wake_rx: mpsc::Receiver<()>,
        tasks: TaskTracker,
        shutdown: CancellationToken,
        redirect: Option<Arc<RedirectContext>>,
    ) -> Self {
        let (sub_events_tx, sub_events_rx) = mpsc::channel(REDIRECTED_SUB_CHANNEL_CAPACITY);
        Self {
            config,
            admission,
            wake_rx,
            tasks,
            shutdown,
            redirect,
            engine_instance: None,
            in_flight: InFlightCap::Uncapped,
            queued: BTreeMap::new(),
            queued_by_id: BTreeMap::new(),
            deadlines: Deadlines::new(),
            active: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            subscription_by_id: BTreeMap::new(),
            sub_events_tx,
            sub_events_rx,
            initial_subscription_id: Some(2),
        }
    }

    pub(super) async fn run<R, W>(
        mut self,
        read_half: R,
        mut write_half: W,
        writes: WriteQueue,
        writer_rx: QueuedLines,
        mut hello_tx: oneshot::Sender<HelloOutcome>,
    ) where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let mut lines = BufReader::new(read_half).lines();

        let hello_params = build_hello_params(&self.config);
        let hello_value =
            serde_json::to_value(&hello_params).expect("invariant: HelloParams serializes");
        let wrote = tokio::select! {
            result = write_request_direct(&mut write_half, HELLO_ID, HELLO, &hello_value) => result,
            () = hello_tx.closed() => {
                let _ = self.admission.mark_closed_and_drain();
                let _ = write_half.shutdown().await;
                return;
            }
        };
        if let Err(err) = wrote {
            let _ = self.admission.mark_closed_and_drain();
            let _ = hello_tx.send(Err(EngineLinkError::Transport(err)));
            return;
        }

        let hello_outcome = tokio::select! {
            outcome = await_hello(&mut lines, HELLO_ID) => outcome,
            () = hello_tx.closed() => {
                let _ = self.admission.mark_closed_and_drain();
                let _ = write_half.shutdown().await;
                return;
            }
        };
        let hello = match hello_outcome {
            Ok(result) => result,
            Err(err) => {
                let _ = self.admission.mark_closed_and_drain();
                let _ = hello_tx.send(Err(err));
                let _ = write_half.shutdown().await;
                return;
            }
        };

        let timeouts = self.configure_from_hello(&hello);
        let _ = hello_tx.send(Ok((hello, timeouts)));

        self.run_loop(lines, write_half, writes, writer_rx).await;
    }

    /// Runs the correlation actor on a stream whose `hello` (`id = 1`) has
    /// already been completed by `RedirectOrchestrator::open_greeted`.
    pub(super) async fn run_greeted<R, W>(
        mut self,
        read_half: R,
        write_half: W,
        hello: HelloResult,
        writes: WriteQueue,
        writer_rx: QueuedLines,
    ) where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let _timeouts = self.configure_from_hello(&hello);
        let lines = BufReader::new(read_half).lines();
        self.run_loop(lines, write_half, writes, writer_rx).await;
    }

    fn configure_from_hello(&mut self, hello: &HelloResult) -> TimeoutMap {
        self.engine_instance = Some(hello.engine_instance.clone());
        self.in_flight = InFlightCap::on_link(hello.max_calls_in_flight);
        self.deadlines.set_timeouts(hello.timeouts.clone());
        hello_timeout_map(hello)
    }

    async fn run_loop<R, W>(
        mut self,
        mut lines: tokio::io::Lines<BufReader<R>>,
        write_half: W,
        writes: WriteQueue,
        writer_rx: QueuedLines,
    ) where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        self.tasks.spawn(run_writer(
            writer_rx,
            write_half,
            Some(self.shutdown.clone()),
        ));

        let mut inbox_batch = VecDeque::new();
        loop {
            tokio::select! {
                wake = self.wake_rx.recv() => {
                    match wake {
                        Some(()) => {
                            if !self.process_inbox(&writes, &mut inbox_batch) {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                expired = self.deadlines.next_expired(), if !self.deadlines.is_empty() => {
                    if let Some(ticket) = expired {
                        self.expire_queued(ticket);
                    }
                }
                Some(sub_event) = self.sub_events_rx.recv() => {
                    self.handle_redirected_sub_event(sub_event);
                }
                line = lines.next_line() => {
                    match line {
                        Ok(Some(text)) => {
                            if text.trim().is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<Message>(&text) {
                                Ok(message) => {
                                    if !self.handle_message(message, &writes) {
                                        break;
                                    }
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "ignoring non-JSON-RPC line from engine");
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            tracing::debug!(%error, "engine stream read ended");
                            break;
                        }
                    }
                }
                () = writes.closed() => {
                    tracing::debug!("engine writer task stopped");
                    break;
                }
            }
        }

        self.fail_all_remaining("The engine connection closed.");
        drop(writes);
        self.shutdown.cancel();
    }

    fn process_inbox(&mut self, writes: &WriteQueue, batch: &mut VecDeque<ActorEvent>) -> bool {
        self.admission.drain_inbox(batch);
        while let Some(event) = batch.pop_front() {
            match event {
                ActorEvent::Submit(submit) => {
                    let ticket = submit.ticket;
                    let deadline = submit
                        .deadline
                        .and_then(|submitted| self.deadlines.resolve_submitted(submitted));
                    if let Some(active_deadline) = deadline.as_ref() {
                        let current = now();
                        if active_deadline.is_expired(current) {
                            let err = active_deadline
                                .expired_error(current, WaitedFor::CALLS_IN_FLIGHT)
                                .to_error_object();
                            submit.call.fail(err);
                            continue;
                        }
                    }
                    self.queued.insert(
                        ticket,
                        QueuedCall {
                            call: submit.call,
                            cancellable: submit.meta.cancellable,
                            deadline,
                            delay_key: None,
                        },
                    );
                    self.queued_by_id.insert(ticket.id, ticket);
                    if !self.drain_queue(writes) {
                        return false;
                    }
                    // Arm timer only if the call remained queued after drain.
                    if let Some(queued) = self.queued.get_mut(&ticket)
                        && queued.delay_key.is_none()
                        && let Some(active_deadline) = queued.deadline.as_ref()
                    {
                        queued.delay_key = self.deadlines.arm_resolved(ticket, active_deadline);
                    }
                }
                ActorEvent::Cancel { id, reply } => self.handle_cancel(id, reply, writes),
                ActorEvent::Close => return false,
            }
        }
        true
    }

    fn handle_cancel(&mut self, id: i64, reply: CancelReply, writes: &WriteQueue) {
        if let Some(ticket) = self.queued_by_id.remove(&id)
            && let Some(mut queued) = self.queued.remove(&ticket)
        {
            queued.disarm_timer(&mut self.deadlines);
            queued.call.cancel(reply);
            return;
        }
        let Entry::Occupied(mut entry) = self.active.entry(id) else {
            return;
        };
        let active = entry.get_mut();
        if active
            .sequence
            .as_ref()
            .is_none_or(|sequence| !sequence.locally_cancelled())
        {
            active.caller_cancelled = true;
        }
        if active.cancellable && !active.cancel_sent {
            active.cancel_sent = true;
            writes.send_cancel(id);
        }
        // Both policies retain the in-flight slot until the engine replies or
        // the connection ends. Only an abandoned wait releases its Permit and
        // Subscription refcount now.
        if reply == CancelReply::Discard {
            let removed = entry.remove();
            if let Some(sub_key) = removed.subscribed_key {
                self.release_subscription(&sub_key, writes);
            }
        }
    }

    fn expire_queued(&mut self, ticket: QueueTicket) {
        let Some(queued) = self.queued.remove(&ticket) else {
            return;
        };
        self.queued_by_id.remove(&ticket.id);
        let Some(deadline) = queued.deadline else {
            return;
        };
        let err = deadline
            .expired_error(now(), WaitedFor::CALLS_IN_FLIGHT)
            .to_error_object();
        queued.call.fail(err);
    }

    fn drain_queue(&mut self, writes: &WriteQueue) -> bool {
        loop {
            let Some((&ticket, front)) = self.queued.first_key_value() else {
                return true;
            };
            if front.call.reply.is_closed() {
                if let Some((removed_ticket, mut cancelled)) = self.queued.pop_first() {
                    self.queued_by_id.remove(&removed_ticket.id);
                    cancelled.disarm_timer(&mut self.deadlines);
                    // Withdraw unsent: drop Frame + Permit + progress, send NO $/cancel.
                    drop(cancelled);
                }
                continue;
            }
            let current = now();
            let expired_err = front
                .deadline
                .as_ref()
                .filter(|deadline| deadline.is_expired(current))
                .map(|deadline| {
                    deadline
                        .expired_error(current, WaitedFor::CALLS_IN_FLIGHT)
                        .to_error_object()
                });
            if let Some(err) = expired_err {
                if let Some(mut expired) = self.queued.remove(&ticket) {
                    self.queued_by_id.remove(&ticket.id);
                    expired.disarm_timer(&mut self.deadlines);
                    expired.call.fail(err);
                }
                continue;
            }
            if !self.in_flight.has_place() {
                return true;
            }
            let Some((popped_ticket, mut queued)) = self.queued.pop_first() else {
                return true;
            };
            self.queued_by_id.remove(&popped_ticket.id);
            queued.disarm_timer(&mut self.deadlines);
            if !self.dispatch_queued(popped_ticket.id, queued, current, writes) {
                return false;
            }
        }
    }

    fn dispatch_queued(
        &mut self,
        id: i64,
        queued: QueuedCall,
        current: tokio::time::Instant,
        writes: &WriteQueue,
    ) -> bool {
        let mut call = queued.call;
        let mut first_dispatched_timeout_ms = None;
        if let Some(deadline) = queued.deadline.as_ref() {
            match deadline.prepare_first_dispatch(
                &mut call.frame,
                current,
                WaitedFor::CALLS_IN_FLIGHT,
            ) {
                Ok(rewritten) => first_dispatched_timeout_ms = rewritten,
                Err(err) => {
                    call.fail(err.to_error_object());
                    return true;
                }
            }
        }
        let subscribed_key = if call.progress.is_some() {
            let Ok(key) = self
                .acquire_subscription(SubscriptionKey::from_run_id(call.run_id.clone()), writes)
            else {
                call.fail(connection_closed_error(
                    "The engine connection closed before opening events.subscribe.",
                ));
                return false;
            };
            key
        } else {
            None
        };
        self.admission.dispatch_frame(&mut call.frame);
        if let Err(frame) = writes.send_frame(call.frame) {
            if let Some(sub_key) = subscribed_key {
                self.release_subscription(&sub_key, writes);
            }
            call.frame = frame;
            call.fail(connection_closed_error(
                "The engine connection closed before dispatching the call.",
            ));
            return false;
        }
        self.in_flight.sent(id);
        let sequence = call.sequence.map(|spec| {
            writes.grant_credit(id, SEQUENCE_CREDITS);
            SequenceCollector::new(spec)
        });
        self.active.insert(
            id,
            ActiveCall {
                reply: call.reply,
                run_id: call.run_id,
                progress: call.progress,
                subscribed_key,
                first_dispatched_timeout_ms,
                sequence,
                seq: 0,
                cancellable: queued.cancellable,
                cancel_sent: false,
                caller_cancelled: false,
                permit: call.permit,
            },
        );
        true
    }

    /// Acquires a reference-counted `events.subscribe` Subscription for `key`
    /// (`SubscriptionKey::Run(run_id)` for Run-scoped calls,
    /// `SubscriptionKey::Global` for local non-Run calls).
    ///
    /// Preserves the `max_calls_in_flight == 1` local guard and requires at
    /// least two free slots before opening a new local `events.subscribe` so
    /// the subscription never starves the call currently dispatching.
    fn acquire_subscription(
        &mut self,
        key: SubscriptionKey,
        writes: &WriteQueue,
    ) -> Result<Option<SubscriptionKey>, ()> {
        if let Some(existing) = self.subscriptions.get_mut(&key) {
            existing.refs += 1;
            return Ok(Some(key));
        }
        if self.in_flight.is_single_slot() {
            tracing::debug!("skipping events.subscribe because max_calls_in_flight == 1");
            return Ok(None);
        }
        if !self.in_flight.has_places(2) {
            tracing::debug!(
                "skipping new events.subscribe because fewer than two in-flight slots are free"
            );
            return Ok(None);
        }
        let sub_id = self.open_subscription(key.run_id(), writes)?;
        let Some(sub_id) = sub_id else {
            return Ok(None);
        };
        self.subscription_by_id.insert(sub_id, key.clone());
        self.subscriptions.insert(
            key.clone(),
            ManagedSubscription {
                refs: 1,
                last_read: None,
                state: SubscriptionState::Local { sub_id },
            },
        );
        Ok(Some(key))
    }

    fn release_subscription(&mut self, key: &SubscriptionKey, writes: &WriteQueue) {
        let should_remove = match self.subscriptions.get_mut(key) {
            Some(entry) => {
                entry.refs = entry.refs.saturating_sub(1);
                // Keep the local global (`Global`) Subscription persistent for
                // non-Run progress calls without open/cancel churn; tear down
                // per-Run Subscriptions immediately once their last active
                // progress call completes (ADR 0055).
                matches!(key, SubscriptionKey::Run(_)) && entry.refs == 0
            }
            None => false,
        };
        if !should_remove {
            return;
        }
        let Some(removed) = self.subscriptions.remove(key) else {
            return;
        };
        match removed.state {
            SubscriptionState::Local { sub_id } => {
                self.subscription_by_id.remove(&sub_id);
                writes.send_cancel(sub_id);
            }
            SubscriptionState::Redirected { stop } => {
                stop.cancel();
            }
            SubscriptionState::Inactive => {}
        }
    }

    fn open_subscription(
        &mut self,
        run_id: Option<&str>,
        writes: &WriteQueue,
    ) -> Result<Option<i64>, ()> {
        let sub_id = self
            .initial_subscription_id
            .take()
            .unwrap_or_else(|| self.admission.alloc_id());
        let parsed_run_id = run_id.and_then(|id| RunId::parse(id).ok());
        let sub_params = serde_json::to_value(EventsSubscribeParams {
            after: None,
            system_info: false,
            run_id: parsed_run_id,
        })
        .expect("invariant: EventsSubscribeParams serializes");
        let Ok(req_line) = encode_request_line(sub_id, EVENTS_SUBSCRIBE.name, &sub_params) else {
            return Ok(None);
        };
        if writes.send_control(req_line).is_err() {
            return Err(());
        }
        self.in_flight.sent(sub_id);
        writes.grant_credit(sub_id, EVENT_CREDITS);
        Ok(Some(sub_id))
    }

    fn handle_redirected_sub_event(&mut self, event: RedirectedSubEvent) {
        match event {
            RedirectedSubEvent::Events {
                key,
                events,
                last_read,
            } => {
                if let Some(sub) = self.subscriptions.get_mut(&key)
                    && last_read.is_some()
                {
                    sub.last_read = last_read;
                }
                for envelope in events {
                    self.dispatch_event(key.run_id(), &envelope.event, &envelope.data);
                }
            }
            RedirectedSubEvent::Ended { key, last_read } => {
                if let Some(sub) = self.subscriptions.get_mut(&key) {
                    if last_read.is_some() {
                        sub.last_read = last_read;
                    }
                    if matches!(sub.state, SubscriptionState::Redirected { .. }) {
                        sub.state = SubscriptionState::Inactive;
                    }
                }
            }
        }
    }

    fn fail_all_remaining(&mut self, message: &str) {
        self.deadlines.clear();
        self.queued_by_id.clear();
        self.subscription_by_id.clear();
        for (_, sub) in std::mem::take(&mut self.subscriptions) {
            if let SubscriptionState::Redirected { stop } = sub.state {
                stop.cancel();
            }
        }
        for (_, active) in std::mem::take(&mut self.active) {
            let sequence_items_received = active
                .sequence
                .as_ref()
                .is_some_and(SequenceCollector::received_any);
            let reply = active.reply;
            drop(active.permit);
            drop(active.progress);
            let _ = reply.send(Err(CallFailure {
                error: connection_closed_error(message),
                sequence_items_received,
                first_dispatched_timeout_ms: active.first_dispatched_timeout_ms,
            }));
        }
        for (_, queued) in std::mem::take(&mut self.queued) {
            queued.call.fail(connection_closed_error(message));
        }
        for call in self.admission.mark_closed_and_drain() {
            call.fail(connection_closed_error(message));
        }
    }

    fn handle_message(&mut self, message: Message, writes: &WriteQueue) -> bool {
        match message {
            Message::Response(response) => {
                if let RequestId::Number(id) = response.id {
                    if let Some(key) = self.subscription_by_id.remove(&id) {
                        self.in_flight.answered(id);
                        self.handle_subscription_response(key, id, response.result);
                        return self.drain_queue(writes);
                    }
                    let released = self.in_flight.answered(id);
                    if let Some(active) = self.active.remove(&id) {
                        let first_dispatched_timeout_ms = active.first_dispatched_timeout_ms;
                        let subscribed_key = active.subscribed_key;
                        let settled = match active.sequence {
                            Some(collector) => {
                                let received_any = collector.received_any();
                                collector.finish_response(response.result).map_err(|error| {
                                    CallFailure {
                                        error,
                                        sequence_items_received: received_any,
                                        first_dispatched_timeout_ms,
                                    }
                                })
                            }
                            None => Ok(CallOutcome::Unary(response.result)),
                        };
                        let reply = active.reply;
                        drop(active.permit);
                        drop(active.progress);
                        if let Some(sub_key) = subscribed_key {
                            self.release_subscription(&sub_key, writes);
                        }
                        let _ = reply.send(settled);
                    }
                    if released || !self.queued.is_empty() {
                        return self.drain_queue(writes);
                    }
                }
            }
            Message::Error(failure) => {
                if let Some(RequestId::Number(id)) = failure.id {
                    if let Some(key) = self.subscription_by_id.remove(&id) {
                        self.in_flight.answered(id);
                        if let Some(sub) = self.subscriptions.get_mut(&key)
                            && matches!(sub.state, SubscriptionState::Local { sub_id } if sub_id == id)
                        {
                            sub.state = SubscriptionState::Inactive;
                        }
                        tracing::debug!(code = %failure.error.data.code, "events.subscribe ended");
                        return self.drain_queue(writes);
                    }
                    let released = self.in_flight.answered(id);
                    if let Some(active) = self.active.remove(&id) {
                        let subscribed_key = active.subscribed_key;
                        let settled = settle_error(
                            active.sequence,
                            active.caller_cancelled,
                            active.first_dispatched_timeout_ms,
                            failure.error,
                        );
                        let reply = active.reply;
                        drop(active.permit);
                        drop(active.progress);
                        if let Some(sub_key) = subscribed_key {
                            self.release_subscription(&sub_key, writes);
                        }
                        let _ = reply.send(settled);
                    }
                    if released || !self.queued.is_empty() {
                        return self.drain_queue(writes);
                    }
                }
            }
            Message::Notification(notification) => {
                self.handle_notification(notification, writes);
            }
            Message::Request(_) => {
                tracing::debug!("ignoring unexpected server-initiated request from engine");
            }
        }
        true
    }

    fn handle_subscription_response(&mut self, key: SubscriptionKey, id: i64, result: Value) {
        let Some(sub) = self.subscriptions.get_mut(&key) else {
            return;
        };
        if !matches!(sub.state, SubscriptionState::Local { sub_id } if sub_id == id) {
            return;
        }
        if let Ok(SubscriptionEnded {
            redirect: Some(StreamRedirect { url, owner }),
        }) = serde_json::from_value::<SubscriptionEnded>(result)
            && let Some(run_id) = key.run_id().and_then(|r| RunId::parse(r).ok())
            && let Some(redirect_ctx) = self.redirect.as_ref()
            && sub.refs > 0
        {
            let stop = CancellationToken::new();
            let after = sub.last_read.clone();
            sub.state = SubscriptionState::Redirected { stop: stop.clone() };
            let ctx = Arc::clone(redirect_ctx);
            let shutdown = self.shutdown.clone();
            let events_tx = self.sub_events_tx.clone();
            self.tasks.spawn(run_redirected_subscription(
                ctx, key, run_id, url, owner, after, stop, shutdown, events_tx,
            ));
            return;
        }
        sub.state = SubscriptionState::Inactive;
    }

    fn handle_notification(&mut self, notification: Notification, writes: &WriteQueue) {
        let Some(params) = notification.params else {
            return;
        };
        if notification.method == RECORD_NOTIFICATION || notification.method == CHUNK_NOTIFICATION {
            if let Some(id) = params.get("id").and_then(Value::as_i64)
                && let Some(active) = self.active.get_mut(&id)
                && let Some(sequence) = active.sequence.as_mut()
            {
                match sequence.ingest(&notification.method, params) {
                    SequenceAction::Ignore => {}
                    SequenceAction::GrantCredit => {
                        writes.grant_credit(id, 1);
                    }
                    SequenceAction::Cancel => {
                        if !active.cancel_sent {
                            active.cancel_sent = true;
                            writes.send_cancel(id);
                        }
                    }
                }
            }
            return;
        }
        if notification.method == EVENTS {
            if let Ok(batch) = serde_json::from_value::<EventBatch>(params) {
                let mut scope_run_id = None;
                if let RequestId::Number(id) = batch.id
                    && let Some(key) = self.subscription_by_id.get(&id).cloned()
                {
                    let count = u32::try_from(batch.events.len()).unwrap_or(1).max(1);
                    writes.grant_credit(id, count);
                    if let (Some(last), Some(instance), Some(sub)) = (
                        batch.events.last(),
                        self.engine_instance.as_ref(),
                        self.subscriptions.get_mut(&key),
                    ) {
                        sub.last_read = Some(LastRead {
                            engine_instance: instance.clone(),
                            position: last.position,
                        });
                    }
                    scope_run_id = key.run_id().map(str::to_owned);
                }
                for envelope in batch.events {
                    self.dispatch_event(scope_run_id.as_deref(), &envelope.event, &envelope.data);
                }
            }
        } else if notification.method == LOG {
            if let Ok(event) = serde_json::from_value::<LogEvent>(params)
                && event.level == LogLevel::Warn
            {
                let msg = format!("warning: {}", event.message);
                self.broadcast_progress(None, None, None, &msg);
            }
        } else if notification.method == RUN_PROGRESS.name {
            self.dispatch_event(None, RUN_PROGRESS.name, &params);
        } else if notification.method == "warning" || notification.method == "$/warning" {
            self.dispatch_warning(None, &params);
        } else if notification.method == "$/progress" || notification.method == "progress" {
            let text = params
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("progress");
            let run_id = params.get("run_id").and_then(Value::as_str);
            let call_id = params
                .get("call_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_i64);
            let position = params.get("position").and_then(Value::as_u64);
            self.broadcast_progress(run_id, call_id, position, text);
        }
    }

    fn dispatch_event(&mut self, scope_run_id: Option<&str>, event_name: &str, data: &Value) {
        if event_name == RUN_PROGRESS.name {
            if let Ok(progress) = serde_json::from_value::<RunProgress>(data.clone()) {
                let run_id = progress.run_id.as_str().to_owned();
                for pause in &progress.pauses {
                    let message = format_human_pause(
                        &run_id,
                        pause,
                        self.config.product,
                        self.config.live_view_base_url.as_deref(),
                    );
                    self.broadcast_progress(Some(&run_id), None, Some(progress.position), &message);
                }
                let summary = format_run_progress(&progress);
                self.broadcast_progress(Some(&run_id), None, Some(progress.position), &summary);
            }
        } else if event_name == NEEDS_YOU_CHANGED.name {
            let run_id = data
                .get("run_id")
                .and_then(Value::as_str)
                .or_else(|| data.pointer("/item/run_id").and_then(Value::as_str))
                .or(scope_run_id);
            let kind = data
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("confirmation");
            let link = build_clean_link(self.config.live_view_base_url.as_deref(), "/needs-you");
            let executable = self.config.product.executable_name();
            let message = format!(
                "Waiting for a person ({kind}): open {link} or run `{executable} needs-you answer`."
            );
            self.broadcast_progress(run_id, None, None, &message);
        } else if event_name == RESYNC.name {
            tracing::debug!(
                run_id = scope_run_id,
                "MCP events.subscribe received events.resync"
            );
        } else if event_name == "warning" {
            self.dispatch_warning(scope_run_id, data);
        }
    }

    fn dispatch_warning(&mut self, scope_run_id: Option<&str>, data: &Value) {
        let run_id = data.get("run_id").and_then(Value::as_str).or(scope_run_id);
        let call_id = data
            .get("call_id")
            .or_else(|| data.get("id"))
            .and_then(Value::as_i64);
        let text = data
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| data.to_string(), str::to_owned);
        self.broadcast_progress(run_id, call_id, None, &format!("warning: {text}"));
    }

    fn broadcast_progress(
        &mut self,
        run_id: Option<&str>,
        call_id: Option<i64>,
        position: Option<u64>,
        message: &str,
    ) {
        if let Some(target_id) = call_id {
            if let Some(active) = self.active.get_mut(&target_id) {
                deliver_progress(active, position, message);
            }
            return;
        }
        if let Some(ev_run) = run_id {
            for active in self.active.values_mut() {
                if active.run_id.as_deref() == Some(ev_run) {
                    deliver_progress(active, position, message);
                }
            }
            return;
        }
        // Untargeted notifications (such as `$/log` warnings) are never
        // broadcast across callers or concurrent invocations.
        if !self.admission.is_shared_across_callers()
            && self.active.len() == 1
            && let Some(active) = self.active.values_mut().next()
        {
            deliver_progress(active, position, message);
        }
    }
}

/// Runs one single-hop redirected `events.subscribe { run_id, after }` on a
/// temporary WebSocket opened via `RedirectOrchestrator::open_greeted`,
/// forwarding received events to the primary actor and closing the temporary
/// link immediately on refcount-0 cancellation, `EngineLink` shutdown, or any
/// fail-closed single-hop error (invalid/refused URL, `timeout.connect`,
/// second `StreamRedirect`, or `run_moved`; ADR 0055).
#[expect(
    clippy::too_many_arguments,
    reason = "task owns the redirected subscription's target, cursor, stop tokens, and actor sink"
)]
#[expect(
    clippy::too_many_lines,
    reason = "single select loop keeps handshake cancellation, credit replenishment, single-hop guardrails, and teardown together"
)]
async fn run_redirected_subscription(
    context: Arc<RedirectContext>,
    key: SubscriptionKey,
    run_id: RunId,
    url: String,
    owner: String,
    mut last_read: Option<LastRead>,
    stop: CancellationToken,
    shutdown: CancellationToken,
    events_tx: mpsc::Sender<RedirectedSubEvent>,
) {
    let hello_params = build_hello_params(&context.temp_config);
    let tracker_guard = TrackerCloseGuard::new(TaskTracker::new());
    let runtime = tokio::runtime::Handle::current();
    let greeted = tokio::select! {
        biased;
        () = stop.cancelled() => {
            tracker_guard.close_and_wait().await;
            return;
        }
        () = shutdown.cancelled() => {
            tracker_guard.close_and_wait().await;
            return;
        }
        res = context.orchestrator.open_greeted(
            &url,
            &hello_params,
            None,
            &runtime,
            tracker_guard.tracker(),
            None,
        ) => match res {
            Ok(greeted) => greeted,
            Err(error) => {
                tracing::debug!(
                    %owner,
                    %url,
                    %error,
                    "MCP StreamRedirect handshake failed closed"
                );
                tracker_guard.close_and_wait().await;
                let _ = events_tx
                    .send(RedirectedSubEvent::Ended { key, last_read })
                    .await;
                return;
            }
        }
    };
    tracker_guard.close_and_wait().await;

    let GreetedRedirect {
        reader,
        mut writer,
        hello,
    } = greeted;
    let target_instance = hello.engine_instance;
    let sub_params = serde_json::to_value(EventsSubscribeParams {
        after: last_read.clone(),
        system_info: false,
        run_id: Some(run_id),
    })
    .expect("invariant: EventsSubscribeParams serializes");
    if write_request_direct(
        &mut writer,
        REDIRECTED_SUB_ID,
        EVENTS_SUBSCRIBE.name,
        &sub_params,
    )
    .await
    .is_err()
        || write_bytes_direct(
            &mut writer,
            encode_credit_line(REDIRECTED_SUB_ID, EVENT_CREDITS),
        )
        .await
        .is_err()
    {
        let _ = writer.shutdown().await;
        let _ = events_tx
            .send(RedirectedSubEvent::Ended { key, last_read })
            .await;
        return;
    }

    let mut lines = BufReader::new(reader).lines();
    let expected_id = RequestId::Number(REDIRECTED_SUB_ID);
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                let _ = write_bytes_direct(&mut writer, encode_cancel_line(REDIRECTED_SUB_ID)).await;
                let _ = writer.shutdown().await;
                return;
            }
            () = shutdown.cancelled() => {
                let _ = write_bytes_direct(&mut writer, encode_cancel_line(REDIRECTED_SUB_ID)).await;
                let _ = writer.shutdown().await;
                return;
            }
            line = lines.next_line() => {
                let Ok(Some(text)) = line else {
                    break;
                };
                if text.trim().is_empty() {
                    continue;
                }
                let Ok(message) = serde_json::from_str::<Message>(&text) else {
                    continue;
                };
                match message {
                    Message::Notification(notification) if notification.method == EVENTS => {
                        let Some(params) = notification.params else {
                            continue;
                        };
                        let Ok(batch) = serde_json::from_value::<EventBatch>(params) else {
                            continue;
                        };
                        if batch.id != expected_id {
                            continue;
                        }
                        let count = u32::try_from(batch.events.len()).unwrap_or(1).max(1);
                        if write_bytes_direct(
                            &mut writer,
                            encode_credit_line(REDIRECTED_SUB_ID, count),
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                        if let Some(last) = batch.events.last() {
                            last_read = Some(LastRead {
                                engine_instance: target_instance.clone(),
                                position: last.position,
                            });
                        }
                        let send_fut = events_tx.send(RedirectedSubEvent::Events {
                            key: key.clone(),
                            events: batch.events,
                            last_read: last_read.clone(),
                        });
                        tokio::select! {
                            biased;
                            () = stop.cancelled() => {
                                let _ = write_bytes_direct(&mut writer, encode_cancel_line(REDIRECTED_SUB_ID)).await;
                                let _ = writer.shutdown().await;
                                return;
                            }
                            () = shutdown.cancelled() => {
                                let _ = write_bytes_direct(&mut writer, encode_cancel_line(REDIRECTED_SUB_ID)).await;
                                let _ = writer.shutdown().await;
                                return;
                            }
                            res = send_fut => {
                                if res.is_err() {
                                    let _ = writer.shutdown().await;
                                    return;
                                }
                            }
                        }
                    }
                    Message::Response(response) if response.id == expected_id => {
                        if let Ok(SubscriptionEnded {
                            redirect: Some(second),
                        }) = serde_json::from_value::<SubscriptionEnded>(response.result)
                        {
                            tracing::debug!(
                                owner = %second.owner,
                                url = %second.url,
                                "failing closed on second consecutive MCP StreamRedirect"
                            );
                        }
                        break;
                    }
                    Message::Error(failure)
                        if failure.id.is_none() || failure.id.as_ref() == Some(&expected_id) =>
                    {
                        tracing::debug!(
                            code = %failure.error.data.code,
                            "MCP redirected events.subscribe ended with error"
                        );
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    let _ = writer.shutdown().await;
    let _ = events_tx
        .send(RedirectedSubEvent::Ended { key, last_read })
        .await;
}

async fn write_bytes_direct<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: Result<Vec<u8>, goodfetch_rpc_client::error::WireError>,
) -> Result<(), String> {
    let bytes = bytes.map_err(|err| err.to_string())?;
    writer
        .write_all(&bytes)
        .await
        .map_err(|err| err.to_string())?;
    writer.flush().await.map_err(|err| err.to_string())
}

/// Settles an inbound `Message::Error`, applying the sequence collector's
/// local outcome only when the engine answered `call_cancelled` after
/// collector-initiated cancellation (and not an earlier caller cancellation).
fn settle_error(
    sequence: Option<SequenceCollector>,
    caller_cancelled: bool,
    first_dispatched_timeout_ms: Option<u64>,
    error: ErrorObject,
) -> Result<CallOutcome, CallFailure> {
    let Some(collector) = sequence else {
        return Err(CallFailure {
            error,
            sequence_items_received: false,
            first_dispatched_timeout_ms,
        });
    };
    let sequence_items_received = collector.received_any();
    if error.data.code == CALL_CANCELLED.name
        && !caller_cancelled
        && let Some(settled) = collector.finish_cancelled()
    {
        return settled.map_err(|err| CallFailure {
            error: err,
            sequence_items_received,
            first_dispatched_timeout_ms,
        });
    }
    Err(CallFailure {
        error,
        sequence_items_received,
        first_dispatched_timeout_ms,
    })
}

fn deliver_progress(active: &mut ActiveCall, position: Option<u64>, message: &str) {
    if let Some(sink) = &active.progress {
        active.seq += 1;
        #[expect(
            clippy::cast_precision_loss,
            reason = "MCP progress is an f64 counter; sequence counts stay well within 53-bit precision"
        )]
        let progress_value = position.map_or(active.seq as f64, |p| p.max(active.seq) as f64);
        let _ = sink.try_send(ProgressUpdate {
            progress: progress_value,
            total: None,
            message: message.to_owned(),
        });
    }
}

async fn await_hello<R: AsyncRead + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    hello_id: i64,
) -> Result<HelloResult, EngineLinkError> {
    let expected = RequestId::Number(hello_id);
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| EngineLinkError::Transport(err.to_string()))?
    {
        if line.trim().is_empty() {
            continue;
        }
        let message: Message = serde_json::from_str(&line)
            .map_err(|err| EngineLinkError::Transport(format!("invalid hello reply: {err}")))?;
        match message {
            Message::Response(response) if response.id == expected => {
                return serde_json::from_value(response.result)
                    .map_err(|err| EngineLinkError::Transport(format!("bad hello result: {err}")));
            }
            Message::Error(failure)
                if failure.id.is_none() || failure.id.as_ref() == Some(&expected) =>
            {
                return Err(EngineLinkError::Refused(failure.error));
            }
            _ => {}
        }
    }
    Err(EngineLinkError::Transport(
        "engine closed connection during hello".to_owned(),
    ))
}

async fn write_request_direct<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: i64,
    method: &str,
    params: &Value,
) -> Result<(), String> {
    let bytes = encode_request_line(id, method, params).map_err(|err| err.to_string())?;
    writer
        .write_all(&bytes)
        .await
        .map_err(|err| err.to_string())?;
    writer.flush().await.map_err(|err| err.to_string())
}

/// Formats a [`RunProgress`] snapshot as a concise progress message.
fn format_run_progress(progress: &RunProgress) -> String {
    let mut text = format!(
        "run {} {:?} (position {})",
        progress.run_id.as_str(),
        progress.lifecycle,
        progress.position
    );
    if let Some(msg) = &progress.message {
        let _ = write!(text, ": {}", msg.as_str());
    }
    if let Some(storage) = &progress.storage {
        let _ = write!(
            text,
            " [storage {:?}: {} ({} bytes free)]",
            storage.level, storage.folder, storage.free_bytes
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{CancelledBy, ProductVersion, cancelled_call};
    use goodfetch_protocol::jsonrpc::TraceContext;
    use goodfetch_rpc_client::write_queue::{Unwritten, write_queue};
    use serde_json::{Map, json};

    use super::*;
    use crate::engine::admission::{CallMeta, EngineLinkBounds, validate_bounds};
    use crate::engine::sequence::SequenceSpec;

    type EngLines = tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>;
    type EngWrite = tokio::io::WriteHalf<tokio::io::DuplexStream>;

    async fn read_msg(lines: &mut EngLines) -> Message {
        let line = lines
            .next_line()
            .await
            .expect("read ok")
            .expect("stream open");
        serde_json::from_str(&line).expect("valid JSON-RPC")
    }

    async fn send_msg(writer: &mut EngWrite, value: &Value) {
        let mut bytes = serde_json::to_vec(value).expect("serializes");
        bytes.push(b'\n');
        writer.write_all(&bytes).await.expect("write ok");
        writer.flush().await.expect("flush ok");
    }

    async fn start_actor(tasks: &TaskTracker) -> (Arc<Admission>, EngLines, EngWrite) {
        start_actor_with_cap(tasks, 4, Vec::new()).await
    }

    async fn submit_records_cap_one(
        admission: &Arc<Admission>,
        eng_lines: &mut EngLines,
        eng_w: &mut EngWrite,
    ) -> (i64, oneshot::Receiver<Result<CallOutcome, CallFailure>>) {
        let (id, rx) = admission
            .submit(
                "run.records",
                Map::new(),
                TraceContext::default(),
                CallMeta {
                    cancellable: true,
                    timeout_setting: None,
                },
                None,
                Some(SequenceSpec::Records { max_records: 1 }),
            )
            .expect("submit");
        let Message::Request(req) = read_msg(eng_lines).await else {
            panic!("expected run.records request");
        };
        assert_eq!(req.id, RequestId::Number(id));
        let _ = read_msg(eng_lines).await; // initial $/credit
        send_msg(
            eng_w,
            &json!({ "jsonrpc": "2.0", "method": "$/record", "params": { "id": id, "record": { "number": 1 } } }),
        )
        .await;
        let _ = read_msg(eng_lines).await; // replenish $/credit
        (id, rx)
    }

    #[test]
    fn await_terminal_cancel_distinguishes_caller_cancel_before_and_after_local_truncation() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("paused runtime builds");
        rt.block_on(async {
            let tasks = TaskTracker::new();
            let (admission, mut eng_lines, mut eng_w) = start_actor(&tasks).await;

            // Case 1: Caller cancels (AwaitTerminal) BEFORE local cap; a subsequent buffered
            // record crosses the cap without emitting a second $/cancel, and call_cancelled propagates.
            let (id1, rx1) = submit_records_cap_one(&admission, &mut eng_lines, &mut eng_w).await;
            admission.cancel(id1, CancelReply::AwaitTerminal);
            let Message::Notification(cancel1) = read_msg(&mut eng_lines).await else {
                panic!("expected $/cancel for id1");
            };
            assert_eq!(cancel1.method, "$/cancel");
            assert_eq!(cancel1.params.unwrap()["id"], id1);

            send_msg(
                &mut eng_w,
                &json!({ "jsonrpc": "2.0", "method": "$/record", "params": { "id": id1, "record": { "number": 2 } } }),
            )
            .await;
            send_msg(
                &mut eng_w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id1,
                    "error": cancelled_call(CancelledBy::Client, "caller won")
                }),
            )
            .await;
            let err1 = rx1
                .await
                .unwrap()
                .expect_err("caller cancel before cap must propagate call_cancelled");
            assert_eq!(err1.error.data.code, "call_cancelled");
            assert!(err1.sequence_items_received);

            // Case 2: Local truncation fires FIRST, then concurrent AwaitTerminal caller cancel
            // arrives -> no duplicate $/cancel, and call_cancelled settles with truncated records.
            let (id2, rx2) = submit_records_cap_one(&admission, &mut eng_lines, &mut eng_w).await;
            send_msg(
                &mut eng_w,
                &json!({ "jsonrpc": "2.0", "method": "$/record", "params": { "id": id2, "record": { "number": 2 } } }),
            )
            .await;
            let Message::Notification(cancel2) = read_msg(&mut eng_lines).await else {
                panic!("expected local $/cancel for id2");
            };
            assert_eq!(cancel2.method, "$/cancel");
            assert_eq!(cancel2.params.unwrap()["id"], id2);

            admission.cancel(id2, CancelReply::AwaitTerminal);
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            send_msg(
                &mut eng_w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id2,
                    "error": cancelled_call(CancelledBy::Client, "local truncation abort")
                }),
            )
            .await;

            let outcome2 = rx2
                .await
                .unwrap()
                .expect("local truncation must settle ok even with concurrent AwaitTerminal cancel")
                .into_value()
                .expect("records value");
            assert_eq!(outcome2["count"], 1);
            assert_eq!(outcome2["last"], 1);
            assert_eq!(outcome2["truncated"], true);

            admission.close();
            tasks.close();
            tasks.wait().await;
        });
    }

    async fn start_actor_with_cap(
        tasks: &TaskTracker,
        cap: u64,
        timeouts: Vec<Value>,
    ) -> (Arc<Admission>, EngLines, EngWrite) {
        let (mcp_io, engine_io) = tokio::io::duplex(64 * 1024);
        let (mcp_r, mcp_w) = tokio::io::split(mcp_io);
        let (eng_r, mut eng_w) = tokio::io::split(engine_io);
        let mut eng_lines = BufReader::new(eng_r).lines();

        let bounds = validate_bounds(EngineLinkBounds::default()).unwrap();
        let (writes, writer_rx) = write_queue();
        let (wake_tx, wake_rx) = mpsc::channel(1);
        let admission = Admission::new(
            bounds,
            Unwritten::new(),
            writes.unwritten(),
            wake_tx,
            3,
            tokio::runtime::Handle::current(),
        );
        let (hello_tx, hello_rx) = oneshot::channel();
        let config = EngineLinkConfig {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            token: None,
            live_view_base_url: None,
            redirect_dialer: None,
            connect_timeout: None,
        };
        let actor = Actor::new(
            config,
            Arc::clone(&admission),
            wake_rx,
            tasks.clone(),
            CancellationToken::new(),
            None,
        );
        tasks.spawn(actor.run(mcp_r, mcp_w, writes, writer_rx, hello_tx));

        let Message::Request(hello) = read_msg(&mut eng_lines).await else {
            panic!("expected hello");
        };
        send_msg(
            &mut eng_w,
            &json!({
                "jsonrpc": "2.0",
                "id": hello.id,
                "result": {
                    "protocol_version": "0.1",
                    "product": "foxhound",
                    "product_version": "0.1.0",
                    "engine_instance": "01actortest00000000000",
                    "max_calls_in_flight": cap,
                    "timeouts": timeouts,
                }
            }),
        )
        .await;
        let _ = hello_rx.await.unwrap().expect("hello ok");
        (admission, eng_lines, eng_w)
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test verifies Admission::submit from a non-Tokio OS thread"
    )]
    fn inbox_wait_counts_toward_expiry_and_wire_timeout_subtraction() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("paused runtime builds");
        rt.block_on(async {
            let tasks = TaskTracker::new();
            let (admission, mut eng_lines, mut eng_w) = start_actor_with_cap(
                &tasks,
                4,
                vec![json!({
                    "key": "timeout.navigation",
                    "value": 300,
                    "layer": "default",
                })],
            )
            .await;

            // Submit both calls synchronously without yielding to the actor, then advance 350 ms
            // while both wait in Admission's inbox.
            let (_id_def, rx_def) = admission
                .submit(
                    "page.goto",
                    json!({"page": "p1", "url": "https://example.com/default"})
                        .as_object()
                        .cloned()
                        .unwrap(),
                    TraceContext::default(),
                    CallMeta {
                        cancellable: true,
                        timeout_setting: Some("timeout.navigation"),
                    },
                    None,
                    None,
                )
                .expect("default submit");

            let (id_exp, rx_exp) = admission
                .submit(
                    "page.goto",
                    json!({"page": "p1", "url": "https://example.com/explicit", "timeout": 500})
                        .as_object()
                        .cloned()
                        .unwrap(),
                    TraceContext::default(),
                    CallMeta {
                        cancellable: true,
                        timeout_setting: Some("timeout.navigation"),
                    },
                    None,
                    None,
                )
                .expect("explicit submit");

            // Advance 350 ms BEFORE yielding to the actor task.
            tokio::time::advance(std::time::Duration::from_millis(350)).await;

            let err_def = rx_def
                .await
                .unwrap()
                .expect_err("default-timeout call expired in inbox");
            assert_eq!(err_def.error.data.code, "deadline_exceeded");
            assert_eq!(err_def.error.data.details["waited_for"], "calls_in_flight");

            let Message::Request(req_exp) = read_msg(&mut eng_lines).await else {
                panic!("expected explicit page.goto request");
            };
            assert_eq!(req_exp.id, RequestId::Number(id_exp));
            assert_eq!(
                req_exp.params.as_ref().unwrap()["timeout"],
                150,
                "explicit wire timeout must subtract 350ms inbox wait"
            );
            send_msg(
                &mut eng_w,
                &json!({"jsonrpc": "2.0", "id": id_exp, "result": {}}),
            )
            .await;
            assert!(rx_exp.await.unwrap().is_ok());

            // 1 ms floor on 499.6 ms inbox wait + non-Tokio OS thread timed submit.
            let adm_bg = Arc::clone(&admission);
            let (id_floor, rx_floor) = std::thread::spawn(move || {
                adm_bg
                    .submit(
                        "page.goto",
                        json!({"page": "p1", "url": "https://example.com/floor", "timeout": 500})
                            .as_object()
                            .cloned()
                            .unwrap(),
                        TraceContext::default(),
                        CallMeta {
                            cancellable: true,
                            timeout_setting: Some("timeout.navigation"),
                        },
                        None,
                        None,
                    )
                    .expect("non-Tokio submit succeeds without panicking")
            })
            .join()
            .expect("non-Tokio thread must not panic");
            tokio::time::advance(std::time::Duration::from_micros(499_600)).await;
            let Message::Request(req_floor) = read_msg(&mut eng_lines).await else {
                panic!("expected floored page.goto");
            };
            assert_eq!(req_floor.id, RequestId::Number(id_floor));
            assert_eq!(req_floor.params.as_ref().unwrap()["timeout"], 1);
            send_msg(
                &mut eng_w,
                &json!({"jsonrpc": "2.0", "id": id_floor, "result": {}}),
            )
            .await;
            assert!(rx_floor.await.unwrap().is_ok());

            admission.close();
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn out_of_order_commit_submission_dispatches_in_commit_time_fifo_on_saturated_path() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("paused runtime builds");
        rt.block_on(async {
            let tasks = TaskTracker::new();

            // 1) Free-slot path (`cap = 4`): higher ID committed first dispatches first.
            {
                let (admission, mut eng_lines, mut eng_w) =
                    start_actor_with_cap(&tasks, 4, Vec::new()).await;
                let (id_low, permit_low) = admission.reserve_slot().expect("reserve low");
                let (id_high, permit_high) = admission.reserve_slot().expect("reserve high");
                assert!(id_low < id_high);
                let enc_high = goodfetch_rpc_client::wire::encode_line(
                    &goodfetch_rpc_client::wire::BorrowedRequest::new(
                        id_high,
                        "engine.info",
                        &json!({"which": "free_high"}),
                    ),
                )
                .unwrap();
                let enc_low = goodfetch_rpc_client::wire::encode_line(
                    &goodfetch_rpc_client::wire::BorrowedRequest::new(
                        id_low,
                        "engine.info",
                        &json!({"which": "free_low"}),
                    ),
                )
                .unwrap();
                let (_, rx_high) = admission
                    .commit_submission(
                        id_high,
                        permit_high,
                        enc_high,
                        CallMeta::default(),
                        None,
                        None,
                        None,
                        None,
                    )
                    .expect("commit high first");
                let (_, rx_low) = admission
                    .commit_submission(
                        id_low,
                        permit_low,
                        enc_low,
                        CallMeta::default(),
                        None,
                        None,
                        None,
                        None,
                    )
                    .expect("commit low second");

                let Message::Request(r1) = read_msg(&mut eng_lines).await else {
                    panic!("expected free-slot first");
                };
                let Message::Request(r2) = read_msg(&mut eng_lines).await else {
                    panic!("expected free-slot second");
                };
                assert_eq!(r1.id, RequestId::Number(id_high));
                assert_eq!(r2.id, RequestId::Number(id_low));
                send_msg(
                    &mut eng_w,
                    &json!({"jsonrpc": "2.0", "id": id_high, "result": {}}),
                )
                .await;
                send_msg(
                    &mut eng_w,
                    &json!({"jsonrpc": "2.0", "id": id_low, "result": {}}),
                )
                .await;
                assert!(rx_high.await.unwrap().is_ok());
                assert!(rx_low.await.unwrap().is_ok());
                admission.close();
            }

            // 2) Saturated path (`cap = 1`): FIFO dispatch, queued cancellation, and queued expiry.
            let (admission, mut eng_lines, mut eng_w) =
                start_actor_with_cap(&tasks, 1, Vec::new()).await;

            // Occupy the single max_calls_in_flight=1 slot.
            let (blocker_id, blocker_rx) = admission
                .submit(
                    "engine.info",
                    Map::new(),
                    TraceContext::default(),
                    CallMeta::default(),
                    None,
                    None,
                )
                .expect("blocker submit");
            let Message::Request(blocker_req) = read_msg(&mut eng_lines).await else {
                panic!("expected blocker");
            };
            assert_eq!(blocker_req.id, RequestId::Number(blocker_id));

            // Reserve 4 slots in ascending ID order, commit in out-of-order commit sequence:
            //   order 1: id_cancel (highest ID, will be cancelled while queued)
            //   order 2: id_expire (3rd ID, 100ms timeout, will expire while queued)
            //   order 3: id_high   (2nd ID, must dispatch before id_low)
            //   order 4: id_low    (1st ID, dispatches last)
            let (id_low, permit_low) = admission.reserve_slot().unwrap();
            let (id_high, permit_high) = admission.reserve_slot().unwrap();
            let (id_expire, permit_expire) = admission.reserve_slot().unwrap();
            let (id_cancel, permit_cancel) = admission.reserve_slot().unwrap();
            assert!(id_low < id_high && id_high < id_expire && id_expire < id_cancel);

            let encode = |id: i64, tag: &str| {
                goodfetch_rpc_client::wire::encode_line(
                    &goodfetch_rpc_client::wire::BorrowedRequest::new(
                        id,
                        "engine.info",
                        &json!({"tag": tag}),
                    ),
                )
                .unwrap()
            };

            let (_, rx_cancel) = admission
                .commit_submission(
                    id_cancel,
                    permit_cancel,
                    encode(id_cancel, "cancel"),
                    CallMeta {
                        cancellable: true,
                        timeout_setting: None,
                    },
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
            let (_, rx_expire) = admission
                .commit_submission(
                    id_expire,
                    permit_expire,
                    encode(id_expire, "expire"),
                    CallMeta {
                        cancellable: true,
                        timeout_setting: Some("timeout.navigation"),
                    },
                    Some(goodfetch_rpc_client::deadline::Deadline::ExplicitEngine {
                        setting: "timeout.navigation",
                        after: std::time::Duration::from_millis(100),
                    }),
                    None,
                    None,
                    None,
                )
                .unwrap();
            let (_, rx_high) = admission
                .commit_submission(
                    id_high,
                    permit_high,
                    encode(id_high, "high"),
                    CallMeta::default(),
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
            let (_, rx_low) = admission
                .commit_submission(
                    id_low,
                    permit_low,
                    encode(id_low, "low"),
                    CallMeta::default(),
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();

            // Let the paused-clock current_thread runtime poll the actor task to idle
            // (draining inbox into Actor.queued and arming id_expire's 100 ms timer)
            // before advancing virtual time by 1 ms.
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;

            // Cancel id_cancel while queued in Actor.queued (must not write a frame or $/cancel).
            admission.cancel(id_cancel, CancelReply::AwaitTerminal);
            let cancel_err = rx_cancel
                .await
                .unwrap()
                .expect_err("queued out-of-order cancel must fail unsent");
            assert_eq!(cancel_err.error.data.code, "call_cancelled");

            // Expire id_expire while queued in Actor.queued.
            tokio::time::advance(std::time::Duration::from_millis(110)).await;
            let expire_err = rx_expire
                .await
                .unwrap()
                .expect_err("queued out-of-order deadline must expire unsent");
            assert_eq!(expire_err.error.data.code, "deadline_exceeded");
            assert_eq!(
                expire_err.error.data.details["waited_for"],
                "calls_in_flight"
            );

            // Release blocker: remaining calls must dispatch in commit-time FIFO (id_high then id_low).
            send_msg(
                &mut eng_w,
                &json!({"jsonrpc": "2.0", "id": blocker_id, "result": {}}),
            )
            .await;
            assert!(blocker_rx.await.unwrap().is_ok());

            let Message::Request(first_queued) = read_msg(&mut eng_lines).await else {
                panic!("expected first queued request");
            };
            assert_eq!(
                first_queued.id,
                RequestId::Number(id_high),
                "higher request ID committed earlier must dispatch before lower request ID"
            );
            send_msg(
                &mut eng_w,
                &json!({"jsonrpc": "2.0", "id": id_high, "result": {}}),
            )
            .await;
            assert!(rx_high.await.unwrap().is_ok());

            let Message::Request(second_queued) = read_msg(&mut eng_lines).await else {
                panic!("expected second queued request");
            };
            assert_eq!(second_queued.id, RequestId::Number(id_low));
            send_msg(
                &mut eng_w,
                &json!({"jsonrpc": "2.0", "id": id_low, "result": {}}),
            )
            .await;
            assert!(rx_low.await.unwrap().is_ok());

            admission.close();
            tasks.close();
            tasks.wait().await;
        });
    }
}
