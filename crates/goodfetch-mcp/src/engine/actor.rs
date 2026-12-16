//! Single-owner JSON-RPC correlation actor for an MCP [`super::EngineLink`]
//! (ADRs 0024, 0038, 0070, 0080): owns the inbound stream, FIFO dispatch queue,
//! queued deadline timers, in-flight cap, `events.subscribe` stream, and
//! progress/warning notification dispatch.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;

use goodfetch_protocol::connection::{
    CANCEL, CancelParams, CancelledBy, Form, HELLO, HelloParams, HelloResult, Surface, WaitedFor,
};
use goodfetch_protocol::events::{
    CREDIT, CreditParams, EVENTS, EVENTS_SUBSCRIBE, EventBatch, EventsSubscribeParams,
};
use goodfetch_protocol::jsonrpc::{Message, Notification, Request, RequestId, Version};
use goodfetch_protocol::log::{LOG, LogEvent, LogLevel};
use goodfetch_protocol::needs_you::NEEDS_YOU_CHANGED;
use goodfetch_protocol::run::{RUN_PROGRESS, RunProgress};
use goodfetch_protocol::settings::SettingLimit;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::time::{DelayQueue, delay_queue};

use super::admission::{
    ActiveDeadline, ActorEvent, Admission, InFlightCap, Permit, cancelled_call_error,
    connection_closed_error, deadline_exceeded_error, now,
};
use super::write_queue::{self, Frame, WriteQueue};
use super::{
    CHUNK_NOTIFICATION, CallOutcome, EVENT_CREDITS, EngineLinkConfig, EngineLinkError,
    ProgressUpdate, RECORD_NOTIFICATION, SEQUENCE_CREDITS, SequenceSpec, build_clean_link,
    format_human_pause,
};

struct SequenceState {
    item_method: &'static str,
    max_items: usize,
    items: Vec<Value>,
    truncated: bool,
}

struct QueuedCall {
    frame: Frame,
    reply: oneshot::Sender<Result<CallOutcome, goodfetch_protocol::jsonrpc::ErrorObject>>,
    run_id: Option<String>,
    progress: Option<mpsc::Sender<ProgressUpdate>>,
    sequence: Option<SequenceSpec>,
    cancellable: bool,
    deadline: Option<ActiveDeadline>,
    delay_key: Option<delay_queue::Key>,
    permit: Permit,
}

struct ActiveCall {
    reply: oneshot::Sender<Result<CallOutcome, goodfetch_protocol::jsonrpc::ErrorObject>>,
    run_id: Option<String>,
    progress: Option<mpsc::Sender<ProgressUpdate>>,
    sequence: Option<SequenceState>,
    seq: u64,
    cancellable: bool,
    cancel_sent: bool,
    permit: Permit,
}

pub(super) struct Actor {
    config: EngineLinkConfig,
    admission: Arc<Admission>,
    wake_rx: mpsc::Receiver<()>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
    in_flight: InFlightCap,
    timeouts: BTreeMap<String, SettingLimit>,
    queued: BTreeMap<i64, QueuedCall>,
    deadlines: DelayQueue<i64>,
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
            timeouts: BTreeMap::new(),
            queued: BTreeMap::new(),
            deadlines: DelayQueue::new(),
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
        hello_tx: oneshot::Sender<Result<HelloResult, EngineLinkError>>,
    ) where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let mut lines = BufReader::new(read_half).lines();

        let hello_params = HelloParams {
            form: Some(Form::Tool),
            token: self.config.token.clone(),
            needs: Some(self.config.product),
            log_level: Some(LogLevel::Warn),
            ..HelloParams::new(Surface::Mcp, self.config.product_version.clone())
        };
        let hello_id = 1;
        let hello_value =
            serde_json::to_value(&hello_params).expect("invariant: HelloParams serializes");
        if let Err(err) = write_request_direct(&mut write_half, hello_id, HELLO, hello_value).await
        {
            let _ = self.admission.mark_closed_and_drain();
            let _ = hello_tx.send(Err(EngineLinkError::Transport(err)));
            return;
        }

        let hello_outcome = await_hello(&mut lines, hello_id).await;
        let hello = match hello_outcome {
            Ok(result) => result,
            Err(err) => {
                let _ = self.admission.mark_closed_and_drain();
                let _ = hello_tx.send(Err(err));
                let _ = write_half.shutdown().await;
                return;
            }
        };

        self.in_flight = InFlightCap::from_hello(hello.max_calls_in_flight);
        self.timeouts = hello
            .timeouts
            .iter()
            .map(|limit| (limit.key.clone(), limit.clone()))
            .collect();

        let (writes, writer_rx) = write_queue::channel();
        self.tasks.spawn(write_queue::run_writer(
            writer_rx,
            write_half,
            self.shutdown.clone(),
        ));

        let _ = hello_tx.send(Ok(hello));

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
                expired = std::future::poll_fn(|cx| self.deadlines.poll_expired(cx)), if !self.deadlines.is_empty() => {
                    if let Some(item) = expired {
                        self.expire_queued(item.into_inner());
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
                    let deadline = ActiveDeadline::resolve(
                        submit.meta,
                        submit.explicit_timeout,
                        &self.timeouts,
                        now(),
                    );
                    self.queued.insert(
                        id,
                        QueuedCall {
                            frame: submit.frame,
                            reply: submit.reply,
                            run_id: submit.run_id,
                            progress: submit.progress,
                            sequence: submit.sequence,
                            cancellable: submit.meta.cancellable,
                            deadline,
                            delay_key: None,
                            permit: submit.permit,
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
                        if self.deadlines.is_empty() {
                            self.deadlines = DelayQueue::new();
                        }
                        let key = self.deadlines.insert_at(id, active_deadline.expires_at);
                        queued.delay_key = Some(key);
                    }
                }
                ActorEvent::Cancel { id } => {
                    self.handle_cancel(id, writes);
                }
                ActorEvent::RequestCancel { id } => {
                    self.handle_request_cancel(id, writes);
                }
                ActorEvent::Close => return false,
            }
        }
        true
    }

    fn handle_cancel(&mut self, id: i64, writes: &WriteQueue) {
        if let Some(mut queued) = self.queued.remove(&id) {
            if let Some(key) = queued.delay_key.take() {
                let _ = self.deadlines.try_remove(&key);
            }
            // Withdraw unsent: drop Frame + Permit + progress, send NO $/cancel.
            drop(queued);
            return;
        }
        if let Some(active) = self.active.remove(&id) {
            // Send $/cancel only if the catalog marks the operation cancellable;
            // retain the in_flight slot until the engine replies or link ends.
            if active.cancellable && !active.cancel_sent {
                let cancel_params = serde_json::to_value(CancelParams {
                    id: RequestId::Number(id),
                })
                .expect("invariant: CancelParams serializes");
                if let Ok(line) = encode_notification(CANCEL, cancel_params) {
                    let _ = writes.send_control(line);
                }
            }
            drop(active);
        }
    }

    fn handle_request_cancel(&mut self, id: i64, writes: &WriteQueue) {
        if let Some(mut queued) = self.queued.remove(&id) {
            if let Some(key) = queued.delay_key.take() {
                let _ = self.deadlines.try_remove(&key);
            }
            let reply = queued.reply;
            drop(queued.frame);
            drop(queued.permit);
            drop(queued.progress);
            let _ = reply.send(Err(cancelled_call_error(
                CancelledBy::Client,
                "The continued call was cancelled before dispatch.",
            )));
            return;
        }
        if let Some(active) = self.active.get_mut(&id)
            && active.cancellable
            && !active.cancel_sent
        {
            active.cancel_sent = true;
            let cancel_params = serde_json::to_value(CancelParams {
                id: RequestId::Number(id),
            })
            .expect("invariant: CancelParams serializes");
            if let Ok(line) = encode_notification(CANCEL, cancel_params) {
                let _ = writes.send_control(line);
            }
        }
    }

    fn expire_queued(&mut self, id: i64) {
        let Some(queued) = self.queued.remove(&id) else {
            return;
        };
        let Some(deadline) = queued.deadline else {
            return;
        };
        let elapsed = deadline.elapsed_ms(now());
        let err = deadline_exceeded_error(deadline.limit, elapsed, WaitedFor::CALLS_IN_FLIGHT);
        let reply = queued.reply;
        // Release Frame bytes and Permit before waking the caller.
        drop(queued.frame);
        drop(queued.permit);
        drop(queued.progress);
        let _ = reply.send(Err(err));
    }

    fn drain_queue(&mut self, writes: &WriteQueue) -> bool {
        loop {
            let Some((&id, front)) = self.queued.first_key_value() else {
                return true;
            };
            if front.reply.is_closed() {
                if let Some((_, mut cancelled)) = self.queued.pop_first() {
                    if let Some(key) = cancelled.delay_key.take() {
                        let _ = self.deadlines.try_remove(&key);
                    }
                    // Withdraw unsent: drop Frame + Permit + progress, send NO $/cancel.
                    drop(cancelled);
                }
                continue;
            }
            let current = now();
            let expired_limit = front
                .deadline
                .as_ref()
                .filter(|deadline| current >= deadline.expires_at)
                .map(|deadline| (deadline.limit.clone(), deadline.elapsed_ms(current)));
            if let Some((limit, elapsed)) = expired_limit {
                if let Some(mut expired) = self.queued.remove(&id) {
                    if let Some(key) = expired.delay_key.take() {
                        let _ = self.deadlines.try_remove(&key);
                    }
                    let reply = expired.reply;
                    drop(expired.frame);
                    drop(expired.permit);
                    drop(expired.progress);
                    let _ = reply.send(Err(deadline_exceeded_error(
                        limit,
                        elapsed,
                        WaitedFor::CALLS_IN_FLIGHT,
                    )));
                }
                continue;
            }
            if !self.in_flight.has_place() {
                return true;
            }
            if front.progress.is_some() && !self.subscription_attempted {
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
            if let Some(key) = queued.delay_key.take() {
                let _ = self.deadlines.try_remove(&key);
            }
            if !self.dispatch_queued(id, queued, current, writes) {
                return false;
            }
        }
    }

    fn dispatch_queued(
        &mut self,
        id: i64,
        mut queued: QueuedCall,
        current: tokio::time::Instant,
        writes: &WriteQueue,
    ) -> bool {
        if let Some(deadline) = queued.deadline.as_ref()
            && let Err(err) = deadline.prepare_first_dispatch(&mut queued.frame, current)
        {
            let reply = queued.reply;
            drop(queued.frame);
            drop(queued.permit);
            drop(queued.progress);
            let _ = reply.send(Err(err));
            return true;
        }
        if writes.send_frame(queued.frame).is_err() {
            let reply = queued.reply;
            drop(queued.permit);
            drop(queued.progress);
            let _ = reply.send(Err(connection_closed_error(
                "The engine connection closed before dispatching the call.",
            )));
            return false;
        }
        self.in_flight.occupy(id);
        let sequence_state = if let Some(spec) = queued.sequence {
            let credit = serde_json::to_value(CreditParams {
                id: RequestId::Number(id),
                credits: SEQUENCE_CREDITS,
            })
            .expect("invariant: CreditParams serializes");
            if let Ok(line) = encode_notification(CREDIT, credit) {
                let _ = writes.send_control(line);
            }
            Some(SequenceState {
                item_method: spec.item_method,
                max_items: spec.max_items,
                items: Vec::new(),
                truncated: false,
            })
        } else {
            None
        };
        self.active.insert(
            id,
            ActiveCall {
                reply: queued.reply,
                run_id: queued.run_id,
                progress: queued.progress,
                sequence: sequence_state,
                seq: 0,
                cancellable: queued.cancellable,
                cancel_sent: false,
                permit: queued.permit,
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
        let Ok(req_line) = encode_request(sub_id, EVENTS_SUBSCRIBE.name, sub_params) else {
            return true;
        };
        if !writes.send_control(req_line) {
            return false;
        }
        self.in_flight.occupy(sub_id);
        self.subscription_id = Some(sub_id);
        let credit = serde_json::to_value(CreditParams {
            id: RequestId::Number(sub_id),
            credits: EVENT_CREDITS,
        })
        .expect("invariant: CreditParams serializes");
        if let Ok(credit_line) = encode_notification(CREDIT, credit) {
            let _ = writes.send_control(credit_line);
        }
        true
    }

    fn fail_all_remaining(&mut self, message: &str) {
        self.deadlines.clear();
        for (_, active) in std::mem::take(&mut self.active) {
            let reply = active.reply;
            drop(active.permit);
            drop(active.progress);
            let _ = reply.send(Err(connection_closed_error(message)));
        }
        for (_, queued) in std::mem::take(&mut self.queued) {
            let reply = queued.reply;
            drop(queued.frame);
            drop(queued.permit);
            drop(queued.progress);
            let _ = reply.send(Err(connection_closed_error(message)));
        }
        for submit in self.admission.mark_closed_and_drain() {
            let reply = submit.reply;
            drop(submit.frame);
            drop(submit.permit);
            drop(submit.progress);
            let _ = reply.send(Err(connection_closed_error(message)));
        }
    }

    fn handle_message(&mut self, message: Message, writes: &WriteQueue) -> bool {
        match message {
            Message::Response(response) => {
                if let RequestId::Number(id) = response.id {
                    if self.subscription_id == Some(id) {
                        self.subscription_id = None;
                        self.in_flight.release(id);
                        return self.drain_queue(writes);
                    }
                    let released = self.in_flight.release(id);
                    if let Some(active) = self.active.remove(&id) {
                        let (items, truncated) = match active.sequence {
                            Some(state) => (state.items, state.truncated),
                            None => (Vec::new(), false),
                        };
                        let reply = active.reply;
                        drop(active.permit);
                        drop(active.progress);
                        let _ = reply.send(Ok(CallOutcome {
                            result: response.result,
                            items,
                            truncated,
                        }));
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
                        self.in_flight.release(id);
                        tracing::debug!(code = %failure.error.data.code, "events.subscribe ended");
                        return self.drain_queue(writes);
                    }
                    let released = self.in_flight.release(id);
                    if let Some(active) = self.active.remove(&id) {
                        let reply = active.reply;
                        drop(active.permit);
                        drop(active.progress);
                        let _ = reply.send(Err(failure.error));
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
                && sequence.item_method == notification.method
            {
                if sequence.items.len() < sequence.max_items {
                    sequence.items.push(params);
                    let credit = serde_json::to_value(CreditParams {
                        id: RequestId::Number(id),
                        credits: 1,
                    })
                    .expect("invariant: CreditParams serializes");
                    if let Ok(line) = encode_notification(CREDIT, credit) {
                        let _ = writes.send_control(line);
                    }
                } else if !sequence.truncated {
                    sequence.truncated = true;
                    let cancel = serde_json::to_value(CancelParams {
                        id: RequestId::Number(id),
                    })
                    .expect("invariant: CancelParams serializes");
                    if let Ok(line) = encode_notification(CANCEL, cancel) {
                        let _ = writes.send_control(line);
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
                    let credit = serde_json::to_value(CreditParams {
                        id: RequestId::Number(id),
                        credits: count,
                    })
                    .expect("invariant: CreditParams serializes");
                    if let Ok(line) = encode_notification(CREDIT, credit) {
                        let _ = writes.send_control(line);
                    }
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
            let text = params
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| params.to_string(), str::to_owned);
            let run_id = params.get("run_id").and_then(Value::as_str);
            let call_id = params
                .get("call_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_i64);
            self.broadcast_progress(run_id, call_id, None, &format!("warning: {text}"));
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

fn encode_request(id: i64, method: &str, params: Value) -> Result<Vec<u8>, String> {
    let request = Request {
        jsonrpc: Version,
        id: RequestId::Number(id),
        method: method.to_owned(),
        params: Some(params),
    };
    encode_json_line(&request)
}

fn encode_notification(method: &str, params: Value) -> Result<Vec<u8>, String> {
    let notification = Notification {
        jsonrpc: Version,
        method: method.to_owned(),
        params: Some(params),
    };
    encode_json_line(&notification)
}

fn encode_json_line<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let mut bytes = serde_json::to_vec(value).map_err(|err| err.to_string())?;
    bytes.push(b'\n');
    Ok(bytes)
}

async fn write_request_direct<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: i64,
    method: &str,
    params: Value,
) -> Result<(), String> {
    let bytes = encode_request(id, method, params)?;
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
