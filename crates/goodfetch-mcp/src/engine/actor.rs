//! Single-owner JSON-RPC correlation actor for an MCP [`super::EngineLink`]
//! (ADRs 0024, 0038, 0070, 0080): owns the inbound stream, FIFO dispatch queue,
//! queued deadline timers, in-flight cap, `events.subscribe` stream, and
//! progress/warning notification dispatch.

use std::collections::{BTreeMap, VecDeque, btree_map::Entry};
use std::fmt::Write as _;
use std::sync::Arc;

use goodfetch_protocol::connection::{CALL_CANCELLED, HELLO, HelloResult};
use goodfetch_protocol::events::{EVENTS, EventBatch, RESYNC};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, Notification, RequestId};
use goodfetch_protocol::log::{LOG, LogEvent, LogLevel};
use goodfetch_protocol::needs_you::NEEDS_YOU_CHANGED;
use goodfetch_protocol::run::{RUN_PROGRESS, RunProgress};
use goodfetch_rpc_client::call_bounds::CallBounds;
use goodfetch_rpc_client::in_flight::InFlightCap;
use goodfetch_rpc_client::redirect::{HELLO_ID, HelloLine, classify_hello_line};
use goodfetch_rpc_client::wire::encode_request_line;
use goodfetch_rpc_client::write_queue::{Unwritten, WriteQueue, run_writer, write_queue};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::admission::{
    ActorEvent, Admission, CallFailure, CancelReply, Permit, connection_closed_error,
};
use super::queue::{CallQueue, ReadyCall};
use super::sequence::{CallOutcome, SequenceAction, SequenceCollector};
use super::subscription::{ScopedEvents, SubscriptionKey, Subscriptions};
use super::{
    CHUNK_NOTIFICATION, EngineLink, EngineLinkConfig, EngineLinkError, LinkGuard, ProgressUpdate,
    RECORD_NOTIFICATION, SEQUENCE_CREDITS, build_clean_link, format_human_pause, write_direct,
};

struct ActiveCall {
    reply: oneshot::Sender<Result<CallOutcome, CallFailure>>,
    run_id: Option<String>,
    progress: Option<mpsc::Sender<ProgressUpdate>>,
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

impl ActiveCall {
    fn finish(self, result: Result<Value, ErrorObject>, release: impl FnOnce(SubscriptionKey)) {
        let sequence_items_received = self
            .sequence
            .as_ref()
            .is_some_and(SequenceCollector::received_any);
        let outcome = match (self.sequence, result) {
            (None, Ok(value)) => Ok(CallOutcome::Unary(value)),
            (Some(collector), Ok(value)) => collector.finish_response(value),
            // Only a collector that cancelled first can turn call_cancelled
            // into a local outcome, such as a truncated set of Records.
            (Some(collector), Err(error))
                if !self.caller_cancelled && error.data.code == CALL_CANCELLED.name =>
            {
                collector.finish_cancelled().unwrap_or(Err(error))
            }
            (_, Err(error)) => Err(error),
        }
        .map_err(|error| CallFailure {
            error,
            sequence_items_received,
            first_dispatched_timeout_ms: self.first_dispatched_timeout_ms,
        });

        drop(self.permit);
        drop(self.progress);
        if let Some(key) = self.subscribed_key {
            release(key);
        }
        let _ = self.reply.send(outcome);
    }
}

pub(super) struct Actor {
    config: EngineLinkConfig,
    admission: Arc<Admission>,
    wake_rx: mpsc::Receiver<()>,
    shutdown: CancellationToken,
    writes: WriteQueue,
    in_flight: InFlightCap,
    queue: CallQueue,
    active: BTreeMap<i64, ActiveCall>,
    subscriptions: Subscriptions,
}

impl Actor {
    pub(super) async fn connect<R, W>(
        reader: R,
        mut writer: W,
        config: EngineLinkConfig,
        bounds: CallBounds,
        tasks: &TaskTracker,
    ) -> Result<(EngineLink, HelloResult), EngineLinkError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (mut send, receive) = oneshot::channel();
        let owner = tasks.clone();
        tasks.spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            let hello = tokio::select! {
                outcome = greet(&mut lines, &mut writer, &config) => match outcome {
                    Ok(hello) => hello,
                    Err(error) => {
                        let _ = send.send(Err(error));
                        let _ = writer.shutdown().await;
                        return;
                    }
                },
                () = send.closed() => {
                    let _ = writer.shutdown().await;
                    return;
                }
            };
            let (actor, link) = Self::pair(writer, config, bounds, &hello, &owner);
            let _ = send.send(Ok((LinkGuard::new(link), hello)));
            actor.run(lines).await;
        });
        let (link, hello) = receive.await.map_err(|_| {
            EngineLinkError::Transport("engine link stopped before hello".to_owned())
        })??;
        Ok((link.into_link(), hello))
    }

    /// The handle, writer and actor must account for the same bytes and
    /// resolve deadlines against the same settings on every connection.
    pub(super) fn pair<W: AsyncWrite + Unpin + Send + 'static>(
        writer: W,
        mut config: EngineLinkConfig,
        bounds: CallBounds,
        hello: &HelloResult,
        tasks: &TaskTracker,
    ) -> (Self, EngineLink) {
        let (writes, writer_rx) = write_queue();
        let (wake_tx, wake_rx) = mpsc::channel(1);
        let admission = Admission::new(
            bounds,
            Unwritten::new(),
            writes.unwritten(),
            wake_tx,
            tokio::runtime::Handle::current(),
        );
        let shutdown = CancellationToken::new();
        tasks.spawn(run_writer(writer_rx, writer, Some(shutdown.clone())));
        let mut queue = CallQueue::default();
        let link = EngineLink {
            admission: Arc::clone(&admission),
            tasks: tasks.clone(),
            hello_timeouts: queue.set_timeouts(hello.timeouts.clone()),
            redirect: config.take_redirect(bounds),
        };
        let actor = Self {
            config,
            admission,
            wake_rx,
            shutdown,
            writes,
            in_flight: InFlightCap::on_link(hello.max_calls_in_flight),
            queue,
            active: BTreeMap::new(),
            subscriptions: Subscriptions::new(
                hello.engine_instance.clone(),
                link.redirect.clone(),
                tasks.clone(),
            ),
        };
        (actor, link)
    }

    pub(super) async fn run<R: AsyncRead + Unpin>(
        mut self,
        mut lines: tokio::io::Lines<BufReader<R>>,
    ) {
        let mut inbox_batch = VecDeque::new();
        loop {
            tokio::select! {
                wake = self.wake_rx.recv() => {
                    match wake {
                        Some(()) => {
                            if !self.process_inbox(&mut inbox_batch) {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                Some(()) = self.queue.expire_next() => {}
                Some(events) = self.subscriptions.next_redirected() => {
                    self.dispatch_events(events);
                }
                line = lines.next_line() => {
                    match line {
                        Ok(Some(text)) => {
                            if text.trim().is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<Message>(&text) {
                                Ok(message) => {
                                    if !self.handle_message(message) {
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
                () = self.writes.closed() => {
                    tracing::debug!("engine writer task stopped");
                    break;
                }
            }
        }

        self.fail_all_remaining("The engine connection closed.");
        drop(self.writes);
        self.shutdown.cancel();
    }

    fn process_inbox(&mut self, batch: &mut VecDeque<ActorEvent>) -> bool {
        self.admission.drain_inbox(batch);
        while let Some(event) = batch.pop_front() {
            match event {
                ActorEvent::Submit(submit) => {
                    if let Some(ready) = self.queue.submit(*submit, &self.in_flight)
                        && !self.dispatch(ready)
                    {
                        return false;
                    }
                }
                ActorEvent::Cancel { id, reply } => self.handle_cancel(id, reply),
                ActorEvent::Close => return false,
            }
        }
        true
    }

    fn handle_cancel(&mut self, id: i64, reply: CancelReply) {
        if self.queue.cancel(id, reply) {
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
            self.writes.send_cancel(id);
        }
        // Both policies retain the in-flight slot until the engine replies or
        // the connection ends. Only an abandoned wait releases its Permit and
        // Subscription refcount now.
        if reply == CancelReply::Discard {
            let removed = entry.remove();
            if let Some(sub_key) = removed.subscribed_key {
                self.subscriptions.release(sub_key, &self.writes);
            }
        }
    }

    fn drain_queue(&mut self) -> bool {
        while let Some(ready) = self.queue.next_ready(&self.in_flight) {
            if !self.dispatch(ready) {
                return false;
            }
        }
        true
    }

    fn dispatch(&mut self, ready: ReadyCall) -> bool {
        let ReadyCall {
            id,
            mut call,
            first_dispatched_timeout_ms,
        } = ready;
        let subscribed_key = if call.progress.is_some() {
            let Ok(key) = self.subscriptions.acquire(
                call.run_id.as_deref(),
                &mut self.in_flight,
                &self.admission,
                &self.writes,
            ) else {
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
        if let Err(frame) = self.writes.send_frame(call.frame) {
            if let Some(sub_key) = subscribed_key {
                self.subscriptions.release(sub_key, &self.writes);
            }
            call.frame = frame;
            call.fail(connection_closed_error(
                "The engine connection closed before dispatching the call.",
            ));
            return false;
        }
        self.in_flight.sent(id);
        let sequence = call.sequence.map(|spec| {
            self.writes.grant_credit(id, SEQUENCE_CREDITS);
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
                cancellable: call.cancellable,
                cancel_sent: false,
                caller_cancelled: false,
                permit: call.permit,
            },
        );
        true
    }

    fn fail_all_remaining(&mut self, message: &str) {
        // Mark the admission gate closed and invoke its one-shot loss callback
        // BEFORE failing active/queued calls so callers woken by
        // `connection_lost` immediately see `link.is_closed() == true` and
        // active continuations have already transitioned to `lost`.
        let drained = self.admission.mark_closed_and_drain();
        self.subscriptions.close();
        for (_, active) in std::mem::take(&mut self.active) {
            active.finish(Err(connection_closed_error(message)), |_| {});
        }
        self.queue.fail_all(message);
        for call in drained {
            call.fail(connection_closed_error(message));
        }
    }

    fn handle_message(&mut self, message: Message) -> bool {
        let (id, result) = match message {
            Message::Response(response) => (Some(response.id), Ok(response.result)),
            Message::Error(failure) => (failure.id, Err(failure.error)),
            Message::Notification(notification) => {
                self.handle_notification(notification);
                return true;
            }
            Message::Request(_) => {
                tracing::debug!("ignoring unexpected server-initiated request from engine");
                return true;
            }
        };
        let Some(RequestId::Number(id)) = id else {
            return true;
        };
        self.in_flight.answered(id);
        if let Some(active) = self.active.remove(&id) {
            active.finish(result, |key| self.subscriptions.release(key, &self.writes));
        } else {
            self.subscriptions.finish(id, result);
        }
        self.drain_queue()
    }

    fn handle_notification(&mut self, notification: Notification) {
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
                        self.writes.grant_credit(id, 1);
                    }
                    SequenceAction::Cancel => {
                        if !active.cancel_sent {
                            active.cancel_sent = true;
                            self.writes.send_cancel(id);
                        }
                    }
                }
            }
            return;
        }
        if notification.method == EVENTS {
            if let Ok(batch) = serde_json::from_value::<EventBatch>(params) {
                let events = self.subscriptions.receive(batch, &self.writes);
                self.dispatch_events(events);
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

    fn dispatch_events(&mut self, events: ScopedEvents) {
        let scope = events
            .run_id
            .as_ref()
            .map(goodfetch_protocol::run::RunId::as_str);
        for envelope in events.events {
            self.dispatch_event(scope, &envelope.event, &envelope.data);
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

async fn greet<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    config: &EngineLinkConfig,
) -> Result<HelloResult, EngineLinkError> {
    let params =
        serde_json::to_value(config.hello_params()).expect("invariant: HelloParams serializes");
    write_direct(writer, encode_request_line(HELLO_ID, HELLO, &params))
        .await
        .map_err(EngineLinkError::Transport)?;
    let expected = RequestId::Number(HELLO_ID);
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| EngineLinkError::Transport(err.to_string()))?
    {
        match classify_hello_line(&line, &expected) {
            HelloLine::Greeted(said) => return Ok(said),
            HelloLine::Refused(error) => return Err(EngineLinkError::Refused(*error)),
            HelloLine::InvalidResult(err) => {
                return Err(EngineLinkError::Transport(format!(
                    "bad hello result: {err}"
                )));
            }
            HelloLine::Log(_) | HelloLine::Ignored => {}
        }
    }
    Err(EngineLinkError::Transport(
        "engine closed connection during hello".to_owned(),
    ))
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
    use serde_json::{Map, json};

    use super::*;
    use crate::engine::admission::{CallMeta, EngineLinkBounds, validate_bounds};
    use crate::engine::sequence::SequenceSpec;
    use crate::test_harness::{FakeEngine, paused_runtime};

    async fn start_actor(tasks: &TaskTracker) -> (Arc<Admission>, FakeEngine) {
        start_actor_with_cap(tasks, 4, Vec::new()).await
    }

    async fn submit_records_cap_one(
        admission: &Arc<Admission>,
        engine: &mut FakeEngine,
    ) -> (i64, oneshot::Receiver<Result<CallOutcome, CallFailure>>) {
        let (id, rx) = admission
            .submit(
                "run.records",
                &Map::new(),
                &TraceContext::default(),
                CallMeta {
                    cancellable: true,
                    timeout_setting: None,
                },
                None,
                Some(SequenceSpec::Records { max_records: 1 }),
            )
            .expect("submit");
        let Message::Request(req) = engine.read_message_blocking().await else {
            panic!("expected run.records request");
        };
        assert_eq!(req.id, RequestId::Number(id));
        let _ = engine.read_message_blocking().await; // initial $/credit
        engine
            .send_record(&RequestId::Number(id), json!({ "number": 1 }))
            .await;
        let _ = engine.read_message_blocking().await; // replenish $/credit
        (id, rx)
    }

    #[test]
    fn await_terminal_cancel_distinguishes_caller_cancel_before_and_after_local_truncation() {
        let rt = paused_runtime();
        rt.block_on(async {
            let tasks = TaskTracker::new();
            let (admission, mut engine) = start_actor(&tasks).await;

            // Case 1: Caller cancels (AwaitTerminal) BEFORE local cap; a subsequent buffered
            // record crosses the cap without emitting a second $/cancel, and call_cancelled propagates.
            let (id1, rx1) = submit_records_cap_one(&admission, &mut engine).await;
            admission.cancel(id1, CancelReply::AwaitTerminal);
            let Message::Notification(cancel1) = engine.read_message_blocking().await else {
                panic!("expected $/cancel for id1");
            };
            assert_eq!(cancel1.method, "$/cancel");
            assert_eq!(cancel1.params.unwrap()["id"], id1);

            engine
                .send_record(&RequestId::Number(id1), json!({ "number": 2 }))
                .await;
            engine
                .reply_error_object(
                    &RequestId::Number(id1),
                    &cancelled_call(CancelledBy::Client, "caller won"),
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
            let (id2, rx2) = submit_records_cap_one(&admission, &mut engine).await;
            engine
                .send_record(&RequestId::Number(id2), json!({ "number": 2 }))
                .await;
            let Message::Notification(cancel2) = engine.read_message_blocking().await else {
                panic!("expected local $/cancel for id2");
            };
            assert_eq!(cancel2.method, "$/cancel");
            assert_eq!(cancel2.params.unwrap()["id"], id2);

            admission.cancel(id2, CancelReply::AwaitTerminal);
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            engine
                .reply_error_object(
                    &RequestId::Number(id2),
                    &cancelled_call(CancelledBy::Client, "local truncation abort"),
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
    ) -> (Arc<Admission>, FakeEngine) {
        let (mcp_io, mut engine) = FakeEngine::duplex_pair();
        let (mcp_r, mcp_w) = tokio::io::split(mcp_io);

        let bounds = validate_bounds(EngineLinkBounds::default()).unwrap();
        let config = EngineLinkConfig {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            token: None,
            live_view_base_url: None,
            redirect_dialer: None,
            connect_timeout: None,
        };
        let (connected, ()) = tokio::join!(
            Actor::connect(mcp_r, mcp_w, config, bounds, tasks),
            engine.accept_hello_blocking(
                Product::Foxhound,
                "01actortest00000000000",
                Some(cap),
                &timeouts,
            )
        );
        let (link, _) = connected.expect("hello ok");
        (link.admission, engine)
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test verifies Admission::submit from a non-Tokio OS thread"
    )]
    fn inbox_wait_counts_toward_expiry_and_wire_timeout_subtraction() {
        let rt = paused_runtime();
        rt.block_on(async {
            let tasks = TaskTracker::new();
            let (admission, mut engine) = start_actor_with_cap(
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
                        .unwrap(),
                    &TraceContext::default(),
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
                        .unwrap(),
                    &TraceContext::default(),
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

            let Message::Request(req_exp) = engine.read_message_blocking().await else {
                panic!("expected explicit page.goto request");
            };
            assert_eq!(req_exp.id, RequestId::Number(id_exp));
            assert_eq!(
                req_exp.params.as_ref().unwrap()["timeout"],
                150,
                "explicit wire timeout must subtract 350ms inbox wait"
            );
            engine.reply_ok(&RequestId::Number(id_exp), json!({})).await;
            assert!(rx_exp.await.unwrap().is_ok());

            // 1 ms floor on 499.6 ms inbox wait + non-Tokio OS thread timed submit.
            let adm_bg = Arc::clone(&admission);
            let (id_floor, rx_floor) = std::thread::spawn(move || {
                adm_bg
                    .submit(
                        "page.goto",
                        json!({"page": "p1", "url": "https://example.com/floor", "timeout": 500})
                            .as_object()
                            .unwrap(),
                        &TraceContext::default(),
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
            let Message::Request(req_floor) = engine.read_message_blocking().await else {
                panic!("expected floored page.goto");
            };
            assert_eq!(req_floor.id, RequestId::Number(id_floor));
            assert_eq!(req_floor.params.as_ref().unwrap()["timeout"], 1);
            engine
                .reply_ok(&RequestId::Number(id_floor), json!({}))
                .await;
            assert!(rx_floor.await.unwrap().is_ok());

            admission.close();
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies free-slot and saturated commit-time FIFO ordering, queued cancel, and expiry"
    )]
    fn out_of_order_commit_submission_dispatches_in_commit_time_fifo_on_saturated_path() {
        let rt = paused_runtime();
        rt.block_on(async {
            let tasks = TaskTracker::new();

            // 1) Free-slot path (`cap = 4`): higher ID committed first dispatches first.
            {
                let (admission, mut engine) = start_actor_with_cap(&tasks, 4, Vec::new()).await;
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

                let Message::Request(r1) = engine.read_message_blocking().await else {
                    panic!("expected free-slot first");
                };
                let Message::Request(r2) = engine.read_message_blocking().await else {
                    panic!("expected free-slot second");
                };
                assert_eq!(r1.id, RequestId::Number(id_high));
                assert_eq!(r2.id, RequestId::Number(id_low));
                engine
                    .reply_ok(&RequestId::Number(id_high), json!({}))
                    .await;
                engine.reply_ok(&RequestId::Number(id_low), json!({})).await;
                assert!(rx_high.await.unwrap().is_ok());
                assert!(rx_low.await.unwrap().is_ok());
                admission.close();
            }

            // 2) Saturated path (`cap = 1`): FIFO dispatch, queued cancellation, and queued expiry.
            let (admission, mut engine) = start_actor_with_cap(&tasks, 1, Vec::new()).await;

            // Occupy the single max_calls_in_flight=1 slot.
            let (blocker_id, blocker_rx) = admission
                .submit(
                    "engine.info",
                    &Map::new(),
                    &TraceContext::default(),
                    CallMeta::default(),
                    None,
                    None,
                )
                .expect("blocker submit");
            let Message::Request(blocker_req) = engine.read_message_blocking().await else {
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
            engine
                .reply_ok(&RequestId::Number(blocker_id), json!({}))
                .await;
            assert!(blocker_rx.await.unwrap().is_ok());

            let Message::Request(first_queued) = engine.read_message_blocking().await else {
                panic!("expected first queued request");
            };
            assert_eq!(
                first_queued.id,
                RequestId::Number(id_high),
                "higher request ID committed earlier must dispatch before lower request ID"
            );
            engine
                .reply_ok(&RequestId::Number(id_high), json!({}))
                .await;
            assert!(rx_high.await.unwrap().is_ok());

            let Message::Request(second_queued) = engine.read_message_blocking().await else {
                panic!("expected second queued request");
            };
            assert_eq!(second_queued.id, RequestId::Number(id_low));
            engine.reply_ok(&RequestId::Number(id_low), json!({})).await;
            assert!(rx_low.await.unwrap().is_ok());

            admission.close();
            tasks.close();
            tasks.wait().await;
        });
    }
}
