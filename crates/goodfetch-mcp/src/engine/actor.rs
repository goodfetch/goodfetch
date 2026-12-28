//! Single-owner JSON-RPC correlation actor for an MCP [`super::EngineLink`]
//! (ADRs 0024, 0038, 0070, 0080): owns the inbound stream, FIFO dispatch queue,
//! queued deadline timers, in-flight cap, `events.subscribe` stream, and
//! progress/warning notification dispatch.

use std::collections::{BTreeMap, VecDeque, btree_map::Entry};
use std::fmt::Write as _;
use std::sync::Arc;

use goodfetch_protocol::connection::{
    CALL_CANCELLED, Form, HELLO, HelloParams, HelloResult, Surface, WaitedFor,
};
use goodfetch_protocol::events::{EVENTS, EVENTS_SUBSCRIBE, EventBatch, EventsSubscribeParams};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, Notification, RequestId};
use goodfetch_protocol::log::{LOG, LogEvent, LogLevel};
use goodfetch_protocol::needs_you::NEEDS_YOU_CHANGED;
use goodfetch_protocol::run::{RUN_PROGRESS, RunProgress};
use goodfetch_rpc_client::deadline::{ActiveDeadline, Deadlines, now};
use goodfetch_rpc_client::in_flight::InFlightCap;
use goodfetch_rpc_client::redirect::HELLO_ID;
use goodfetch_rpc_client::wire::encode_request_line;
use goodfetch_rpc_client::write_queue::{QueuedLines, WriteQueue, run_writer};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::time::delay_queue;

use super::admission::{
    ActorEvent, Admission, CallFailure, CancelReply, PendingCall, Permit, connection_closed_error,
};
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
    fn disarm_timer(&mut self, deadlines: &mut Deadlines<i64>) {
        deadlines.stop(self.delay_key.take());
    }
}

struct ActiveCall {
    reply: oneshot::Sender<Result<CallOutcome, CallFailure>>,
    run_id: Option<String>,
    progress: Option<mpsc::Sender<ProgressUpdate>>,
    sequence: Option<SequenceCollector>,
    seq: u64,
    cancellable: bool,
    cancel_sent: bool,
    caller_cancelled: bool,
    permit: Permit,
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
    in_flight: InFlightCap,
    queued: BTreeMap<i64, QueuedCall>,
    deadlines: Deadlines<i64>,
    active: BTreeMap<i64, ActiveCall>,
    subscription_id: Option<i64>,
    subscription_attempted: bool,
    initial_subscription_id: Option<i64>,
}

impl Actor {
    pub(super) fn new(
        config: EngineLinkConfig,
        admission: Arc<Admission>,
        wake_rx: mpsc::Receiver<()>,
        tasks: TaskTracker,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            config,
            admission,
            wake_rx,
            tasks,
            shutdown,
            in_flight: InFlightCap::Uncapped,
            queued: BTreeMap::new(),
            deadlines: Deadlines::new(),
            active: BTreeMap::new(),
            subscription_id: None,
            subscription_attempted: false,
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
                    if let Some(id) = expired {
                        self.expire_queued(id);
                    }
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
                    let id = submit.id;
                    let deadline = submit
                        .deadline
                        .and_then(|deadline| self.deadlines.resolve(deadline, now()));
                    self.queued.insert(
                        id,
                        QueuedCall {
                            call: submit.call,
                            cancellable: submit.meta.cancellable,
                            deadline,
                            delay_key: None,
                        },
                    );
                    if !self.drain_queue(writes) {
                        return false;
                    }
                    // Arm timer only if the call remained queued after drain.
                    if let Some(queued) = self.queued.get_mut(&id)
                        && queued.delay_key.is_none()
                        && let Some(active_deadline) = queued.deadline.as_ref()
                    {
                        queued.delay_key = self.deadlines.arm_resolved(id, active_deadline);
                    }
                }
                ActorEvent::Cancel { id, reply } => self.handle_cancel(id, reply, writes),
                ActorEvent::Close => return false,
            }
        }
        true
    }

    fn handle_cancel(&mut self, id: i64, reply: CancelReply, writes: &WriteQueue) {
        if let Some(mut queued) = self.queued.remove(&id) {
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
        // the connection ends. Only an abandoned wait releases its Permit now.
        if reply == CancelReply::Discard {
            entry.remove();
        }
    }

    fn expire_queued(&mut self, id: i64) {
        let Some(queued) = self.queued.remove(&id) else {
            return;
        };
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
            let Some((&id, front)) = self.queued.first_key_value() else {
                return true;
            };
            if front.call.reply.is_closed() {
                if let Some((_, mut cancelled)) = self.queued.pop_first() {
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
                if let Some(mut expired) = self.queued.remove(&id) {
                    expired.disarm_timer(&mut self.deadlines);
                    expired.call.fail(err);
                }
                continue;
            }
            if !self.in_flight.has_place() {
                return true;
            }
            if front.call.progress.is_some() && !self.subscription_attempted {
                self.subscription_attempted = true;
                if self.in_flight.is_single_slot() {
                    tracing::debug!(
                        "skipping persistent events.subscribe because max_calls_in_flight == 1"
                    );
                } else {
                    if !self.open_subscription(writes) {
                        return false;
                    }
                    continue;
                }
            }
            let Some((_, mut queued)) = self.queued.pop_first() else {
                return true;
            };
            queued.disarm_timer(&mut self.deadlines);
            if !self.dispatch_queued(id, queued, current, writes) {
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
        if let Some(deadline) = queued.deadline.as_ref()
            && let Err(err) = deadline.prepare_first_dispatch(
                &mut call.frame,
                current,
                WaitedFor::CALLS_IN_FLIGHT,
            )
        {
            call.fail(err.to_error_object());
            return true;
        }
        self.admission.dispatch_frame(&mut call.frame);
        if let Err(frame) = writes.send_frame(call.frame) {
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

    fn open_subscription(&mut self, writes: &WriteQueue) -> bool {
        let sub_id = self
            .initial_subscription_id
            .take()
            .unwrap_or_else(|| self.admission.alloc_id());
        let sub_params = serde_json::to_value(EventsSubscribeParams::default())
            .expect("invariant: EventsSubscribeParams serializes");
        let Ok(req_line) = encode_request_line(sub_id, EVENTS_SUBSCRIBE.name, &sub_params) else {
            return true;
        };
        if writes.send_control(req_line).is_err() {
            return false;
        }
        self.in_flight.sent(sub_id);
        self.subscription_id = Some(sub_id);
        writes.grant_credit(sub_id, EVENT_CREDITS);
        true
    }

    fn fail_all_remaining(&mut self, message: &str) {
        self.deadlines.clear();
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
                    if self.subscription_id == Some(id) {
                        self.subscription_id = None;
                        self.in_flight.answered(id);
                        return self.drain_queue(writes);
                    }
                    let released = self.in_flight.answered(id);
                    if let Some(active) = self.active.remove(&id) {
                        let settled = match active.sequence {
                            Some(collector) => {
                                let received_any = collector.received_any();
                                collector.finish_response(response.result).map_err(|error| {
                                    CallFailure {
                                        error,
                                        sequence_items_received: received_any,
                                    }
                                })
                            }
                            None => Ok(CallOutcome::Unary(response.result)),
                        };
                        let reply = active.reply;
                        drop(active.permit);
                        drop(active.progress);
                        let _ = reply.send(settled);
                    }
                    if released || !self.queued.is_empty() {
                        return self.drain_queue(writes);
                    }
                }
            }
            Message::Error(failure) => {
                if let Some(RequestId::Number(id)) = failure.id {
                    if self.subscription_id == Some(id) {
                        self.subscription_id = None;
                        self.in_flight.answered(id);
                        tracing::debug!(code = %failure.error.data.code, "events.subscribe ended");
                        return self.drain_queue(writes);
                    }
                    let released = self.in_flight.answered(id);
                    if let Some(active) = self.active.remove(&id) {
                        let settled =
                            settle_error(active.sequence, active.caller_cancelled, failure.error);
                        let reply = active.reply;
                        drop(active.permit);
                        drop(active.progress);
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
                if let RequestId::Number(id) = batch.id
                    && self.subscription_id == Some(id)
                {
                    let count = u32::try_from(batch.events.len()).unwrap_or(1).max(1);
                    writes.grant_credit(id, count);
                }
                for envelope in batch.events {
                    self.dispatch_event(&envelope.event, &envelope.data);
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
            self.dispatch_event(RUN_PROGRESS.name, &params);
        } else if notification.method == "warning" || notification.method == "$/warning" {
            self.dispatch_warning(&params);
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

    fn dispatch_event(&mut self, event_name: &str, data: &Value) {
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
            let run_id = data.get("run_id").and_then(Value::as_str);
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
        } else if event_name == "warning" {
            self.dispatch_warning(data);
        }
    }

    fn dispatch_warning(&mut self, data: &Value) {
        let run_id = data.get("run_id").and_then(Value::as_str);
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

/// Settles an inbound `Message::Error`, applying the sequence collector's
/// local outcome only when the engine answered `call_cancelled` after
/// collector-initiated cancellation (and not an earlier caller cancellation).
fn settle_error(
    sequence: Option<SequenceCollector>,
    caller_cancelled: bool,
    error: ErrorObject,
) -> Result<CallOutcome, CallFailure> {
    let Some(collector) = sequence else {
        return Err(CallFailure::new(error));
    };
    let sequence_items_received = collector.received_any();
    if error.data.code == CALL_CANCELLED.name
        && !caller_cancelled
        && let Some(settled) = collector.finish_cancelled()
    {
        return settled.map_err(|err| CallFailure {
            error: err,
            sequence_items_received,
        });
    }
    Err(CallFailure {
        error,
        sequence_items_received,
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
        let (mcp_io, engine_io) = tokio::io::duplex(64 * 1024);
        let (mcp_r, mcp_w) = tokio::io::split(mcp_io);
        let (eng_r, mut eng_w) = tokio::io::split(engine_io);
        let mut eng_lines = BufReader::new(eng_r).lines();

        let bounds = validate_bounds(EngineLinkBounds::default()).unwrap();
        let (writes, writer_rx) = write_queue();
        let (wake_tx, wake_rx) = mpsc::channel(1);
        let admission = Admission::new(bounds, Unwritten::new(), writes.unwritten(), wake_tx, 3);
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
                    "max_calls_in_flight": 4
                }
            }),
        )
        .await;
        let _ = hello_rx.await.unwrap().expect("hello ok");
        (admission, eng_lines, eng_w)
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
}
