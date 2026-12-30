//! Call queue, transport-generation tracking, cancellation, and streaming
//! RPC execution for [`BrowserHostLink`].

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::client::Client;
use goodfetch_engine::framing::Received;
use goodfetch_engine::{CallContext, CallError, trace, wire};
use goodfetch_protocol::connection::{CANCEL, CancelParams, Form};
use goodfetch_protocol::events::{CREDIT, CreditParams, EVENTS};
use goodfetch_protocol::jsonrpc::{
    ErrorObject, META, ProtocolFailure, RequestId, RequestMeta, TraceContext,
};
use goodfetch_protocol::run::RUN_FINISH;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::sync::{Mutex as StdMutex, Ordering};

use super::{
    BrowserHostLink, CANCEL_SETTLE_TIMEOUT, RemoteSessions, cancelled_by_client, unreachable_error,
};

pub(super) type ReplySender = oneshot::Sender<Result<Received, ErrorObject>>;
pub(super) type ReplyReceiver = oneshot::Receiver<Result<Received, ErrorObject>>;
pub(super) type CallsMap = Arc<StdMutex<LinkCalls>>;
pub(super) type ReverseCancelMap =
    Arc<StdMutex<BTreeMap<(TransportGeneration, RequestId), CancellationToken>>>;

/// Monotonic counter identifying one attached transport connection on a
/// [`BrowserHostLink`], so EOF or writer exit on an older transport never
/// detaches or clears calls belonging to a reconnected transport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TransportGeneration(pub(super) u64);

/// Active transport half of a [`BrowserHostLink`], replaced in place when a
/// personal Browser host reconnects after going offline.
pub(super) struct ActiveTransport {
    pub(super) generation: TransportGeneration,
    pub(super) outgoing: mpsc::Sender<Outbound>,
    pub(super) transport_shutdown: CancellationToken,
    /// `false` until handshake/setup (`hello`, `run.start`, `events.subscribe`)
    /// completes on this generation so program calls never touch an unready peer.
    pub(super) ready: bool,
}

/// One in-flight remote JSON-RPC call tracked under [`LinkCalls`].
pub(super) struct PendingCall {
    pub(super) reply: ReplySender,
    /// Set by `spawn_writer` right before writing the request bytes to the
    /// transport so cancelled or dropped queued requests are skipped and
    /// never sent without a matching `$/cancel`.
    pub(super) sent: bool,
    pub(super) generation: TransportGeneration,
}

/// Synchronized transport and per-call maps for one [`BrowserHostLink`].
/// Never held across `.await`.
#[derive(Default)]
pub(super) struct LinkCalls {
    pub(super) next_generation: u64,
    pub(super) transport: Option<ActiveTransport>,
    pub(super) pending: BTreeMap<RequestId, PendingCall>,
    pub(super) streams: BTreeMap<RequestId, (TransportGeneration, mpsc::Sender<Vec<Value>>)>,
    /// Active `page.route` / `session.route` / `page.on_dialog` / `session.on_login`
    /// calls on this link: maps `remote_call_id` -> `(generation, local_call_id, local_client)`.
    pub(super) handler_calls: BTreeMap<RequestId, (TransportGeneration, RequestId, Client)>,
}

impl LinkCalls {
    pub(super) fn attach_transport(
        &mut self,
        outgoing: mpsc::Sender<Outbound>,
        transport_shutdown: CancellationToken,
    ) -> (TransportGeneration, Option<ActiveTransport>) {
        self.next_generation = self.next_generation.saturating_add(1);
        let generation = TransportGeneration(self.next_generation);
        let previous = self.transport.replace(ActiveTransport {
            generation,
            outgoing,
            transport_shutdown,
            ready: false,
        });
        if let Some(ref prev) = previous {
            self.clear_generation(prev.generation);
        }
        (generation, previous)
    }

    pub(super) fn insert_call(
        &mut self,
        id: RequestId,
        generation: TransportGeneration,
        reply: ReplySender,
        handler: Option<(RequestId, Client)>,
        stream: Option<mpsc::Sender<Vec<Value>>>,
    ) {
        self.pending.insert(
            id.clone(),
            PendingCall {
                reply,
                sent: false,
                generation,
            },
        );
        if let Some((local_id, client)) = handler {
            self.handler_calls
                .insert(id.clone(), (generation, local_id, client));
        }
        if let Some(tx) = stream {
            self.streams.insert(id, (generation, tx));
        }
    }

    /// Removes `id` from `pending`, `streams`, and `handler_calls`, returning
    /// whether `spawn_writer` had already committed to writing it.
    pub(super) fn remove_call(&mut self, id: &RequestId) -> bool {
        let was_sent = self.pending.remove(id).is_some_and(|entry| entry.sent);
        self.streams.remove(id);
        self.handler_calls.remove(id);
        was_sent
    }

    pub(super) fn clear_generation(&mut self, generation: TransportGeneration) {
        self.pending
            .retain(|_, entry| entry.generation != generation);
        self.streams.retain(|_, (g, _)| *g != generation);
        self.handler_calls.retain(|_, (g, _, _)| *g != generation);
    }

    pub(super) fn clear_unsent_for_generation(
        &mut self,
        generation: TransportGeneration,
        failed_id: Option<&RequestId>,
    ) {
        let mut removed = Vec::new();
        self.pending.retain(|id, entry| {
            let drop_entry =
                entry.generation == generation && (!entry.sent || failed_id == Some(id));
            if drop_entry {
                removed.push(id.clone());
            }
            !drop_entry
        });
        for id in &removed {
            self.streams.remove(id);
            self.handler_calls.remove(id);
        }
    }

    pub(super) fn detach_generation(
        &mut self,
        generation: TransportGeneration,
    ) -> Option<ActiveTransport> {
        if self
            .transport
            .as_ref()
            .is_some_and(|t| t.generation == generation)
        {
            self.transport.take()
        } else {
            None
        }
    }

    pub(super) fn has_newer_generation(&self, generation: TransportGeneration) -> bool {
        self.next_generation > generation.0
    }

    pub(super) fn is_generation_active(&self, generation: TransportGeneration) -> bool {
        self.transport
            .as_ref()
            .is_some_and(|active| active.generation == generation)
    }

    pub(super) fn mark_generation_ready(&mut self, generation: TransportGeneration) -> bool {
        if let Some(active) = self.transport.as_mut()
            && active.generation == generation
        {
            active.ready = true;
            true
        } else {
            false
        }
    }

    pub(super) fn is_generation_ready(&self, generation: TransportGeneration) -> bool {
        self.transport
            .as_ref()
            .is_some_and(|active| active.generation == generation && active.ready)
    }
}

#[derive(Clone, Copy)]
enum EnqueueMode {
    /// Ordinary program call: requires a ready transport on an online, open Session.
    Program {
        expected_generation: Option<TransportGeneration>,
        client_form: Option<Form>,
    },
    /// Connection setup RPC (`hello`, `run.start`): pinned to `generation` even
    /// while `!ready` or `tracker.is_offline()`, rejecting once `tracker.is_closed()`.
    Setup { generation: TransportGeneration },
    /// Teardown RPC (`run.finish`) sent by `finish_and_close` after
    /// `tracker.close()` on an already-ready transport before `shutdown.cancel()`.
    Teardown,
}

/// One message queued synchronously in strict arrival order onto a Browser host
/// link's writer task.
pub(super) enum Outbound {
    Bytes(Vec<u8>),
    Request { id: RequestId, bytes: Vec<u8> },
}

struct CancelOnDropState {
    link: Arc<BrowserHostLink>,
    id: RequestId,
    outgoing: mpsc::Sender<Outbound>,
}

/// Sends `$/cancel` (only if the writer already committed to sending the
/// request) and cleans up link maps if an enqueued remote call is dropped
/// before [`BrowserHostLink::await_call`] or
/// [`BrowserHostLink::await_streaming`] finishes settling it.
pub(super) struct CancelOnDrop {
    state: Option<CancelOnDropState>,
}

impl CancelOnDrop {
    pub(super) fn disarm(&mut self) {
        self.state = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some(CancelOnDropState { link, id, outgoing }) = self.state.take() else {
            return;
        };
        // Never call `.lock()` inside `Drop` (STYLE.md:85 / ADR 0148):
        // `lock_on_drop()` avoids double-panicking when unwinding past an
        // interrupted lock.
        let was_sent = match link.calls.lock_on_drop() {
            Some(mut calls) => calls.remove_call(&id),
            None => return,
        };
        if !was_sent || link.shutdown.is_cancelled() {
            return;
        }
        let cancel_line = wire::notification_line(CANCEL, &CancelParams { id });
        match outgoing.try_send(Outbound::Bytes(cancel_line)) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(item)) => {
                if tokio::runtime::Handle::try_current().is_ok() {
                    let owner_link = Arc::clone(&link);
                    link.owner.spawn(async move {
                        let deadline = owner_link.clock.sleep(CANCEL_SETTLE_TIMEOUT);
                        tokio::pin!(deadline);
                        tokio::select! {
                            biased;
                            () = owner_link.shutdown.cancelled() => {}
                            () = &mut deadline => {}
                            _ = outgoing.send(item) => {}
                        }
                    });
                }
            }
        }
    }
}

/// Handle returned by synchronously enqueueing one outbound JSON-RPC call.
pub(super) struct EnqueuedCall {
    pub(super) id: RequestId,
    pub(super) generation: TransportGeneration,
    pub(super) span: tracing::Span,
    pub(super) outgoing: mpsc::Sender<Outbound>,
    pub(super) reply_rx: ReplyReceiver,
    pub(super) stream_rx: Option<mpsc::Receiver<Vec<Value>>>,
    pub(super) cancel_on_drop: CancelOnDrop,
}

impl BrowserHostLink {
    /// Synchronously assigns an ID, attaches `_meta` Trace context and caller
    /// `client_form`, and queues one outbound JSON-RPC call in strict arrival
    /// order, optionally pinning enqueue atomically to `expected_generation`
    /// under `self.calls.lock()` so a stale lend close never crosses onto a
    /// reconnected transport generation.
    #[expect(
        clippy::too_many_arguments,
        reason = "forwards method, params, trace flag, handler registration, stream flag, transport generation pin, and caller form"
    )]
    pub(super) fn enqueue_call_for_generation(
        self: &Arc<Self>,
        method: &'static str,
        params: Value,
        with_trace: bool,
        handler: Option<(RequestId, Client)>,
        streaming: bool,
        expected_generation: Option<TransportGeneration>,
        client_form: Option<Form>,
    ) -> Result<EnqueuedCall, CallError> {
        self.enqueue_call_with_mode(
            method,
            params,
            with_trace,
            handler,
            streaming,
            EnqueueMode::Program {
                expected_generation,
                client_form,
            },
        )
    }

    fn enqueue_call_with_mode(
        self: &Arc<Self>,
        method: &'static str,
        mut params: Value,
        with_trace: bool,
        handler: Option<(RequestId, Client)>,
        streaming: bool,
        mode: EnqueueMode,
    ) -> Result<EnqueuedCall, CallError> {
        if let Some(negotiated) = self.negotiated.get() {
            negotiated.check_call(method, &params)?;
        }
        let span = if with_trace {
            trace::client_span(method)
        } else {
            tracing::Span::none()
        };
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed).cast_signed());
        let client_form = match mode {
            EnqueueMode::Program { client_form, .. } => client_form,
            EnqueueMode::Setup { .. } | EnqueueMode::Teardown => None,
        };
        if with_trace {
            trace::record_id(&span, &id);
        }
        if with_trace || client_form.is_some() {
            inject_meta(&span, &mut params, client_form);
        }
        let bytes = wire::request_line(&id, method, &params).map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        })?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let (stream_tx, stream_rx) = if streaming {
            let (tx, rx) = mpsc::channel(32);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (outgoing, generation) = {
            let mut calls = self.calls.lock();
            if self.shutdown.is_cancelled() {
                return Err(unreachable_error(
                    "the Browser host connection closed before the request was sent",
                ));
            }
            let active = match mode {
                EnqueueMode::Program {
                    expected_generation,
                    ..
                } => {
                    if self.tracker.is_offline() || self.tracker.is_closed() {
                        None
                    } else {
                        calls.transport.as_ref().filter(|active| {
                            active.ready
                                && expected_generation
                                    .is_none_or(|expected| active.generation == expected)
                        })
                    }
                }
                EnqueueMode::Setup { generation } => {
                    if self.tracker.is_closed() {
                        None
                    } else {
                        calls
                            .transport
                            .as_ref()
                            .filter(|active| active.generation == generation)
                    }
                }
                EnqueueMode::Teardown => calls.transport.as_ref().filter(|active| active.ready),
            };
            let Some(active) = active else {
                return Err(unreachable_error(
                    "the Browser host connection closed before the request was sent",
                ));
            };
            let outgoing = active.outgoing.clone();
            let generation = active.generation;
            calls.insert_call(id.clone(), generation, reply_tx, handler, stream_tx);
            if outgoing
                .try_send(Outbound::Request {
                    id: id.clone(),
                    bytes,
                })
                .is_err()
            {
                calls.remove_call(&id);
                return Err(unreachable_error(
                    "the Browser host connection closed or backpressured before the request was sent",
                ));
            }
            (outgoing, generation)
        };
        let cancel_on_drop = CancelOnDrop {
            state: Some(CancelOnDropState {
                link: Arc::clone(self),
                id: id.clone(),
                outgoing: outgoing.clone(),
            }),
        };
        Ok(EnqueuedCall {
            id,
            generation,
            span,
            outgoing,
            reply_rx,
            stream_rx,
            cancel_on_drop,
        })
    }

    /// Sends `$/cancel` for `id` and waits for the remote Browser host's
    /// settled reply, bounded by [`CANCEL_SETTLE_TIMEOUT`] and link shutdown.
    /// Returns `None` when the request was never written, or when the link is
    /// offline/closed, shutting down, or timed out waiting for the remote reply.
    pub(super) async fn settle_cancelled_call(
        &self,
        id: &RequestId,
        reply_rx: &mut ReplyReceiver,
        outgoing: &mpsc::Sender<Outbound>,
    ) -> Option<Result<Received, ErrorObject>> {
        enum PendingStatus {
            UnsentRemoved,
            Sent,
            AlreadyRemoved,
        }
        match reply_rx.try_recv() {
            Ok(reply) => return Some(reply),
            Err(oneshot::error::TryRecvError::Closed) => {
                self.calls.lock().remove_call(id);
                return None;
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
        let status = {
            let mut calls = self.calls.lock();
            match calls.pending.get(id) {
                Some(entry) if !entry.sent => {
                    calls.remove_call(id);
                    PendingStatus::UnsentRemoved
                }
                Some(_) => PendingStatus::Sent,
                None => PendingStatus::AlreadyRemoved,
            }
        };
        match status {
            PendingStatus::UnsentRemoved => return None,
            PendingStatus::AlreadyRemoved => {
                let deadline = self.clock.sleep(CANCEL_SETTLE_TIMEOUT);
                tokio::pin!(deadline);
                return tokio::select! {
                    biased;
                    reply = &mut *reply_rx => reply.ok(),
                    () = self.shutdown.cancelled() => None,
                    () = &mut deadline => None,
                };
            }
            PendingStatus::Sent => {}
        }
        let cancel_line = wire::notification_line(CANCEL, &CancelParams { id: id.clone() });
        let deadline = self.clock.sleep(CANCEL_SETTLE_TIMEOUT);
        tokio::pin!(deadline);
        let sent = tokio::select! {
            biased;
            reply = &mut *reply_rx => return reply.ok(),
            () = self.shutdown.cancelled() => false,
            () = &mut deadline => {
                tracing::warn!(
                    link_id = self.link_id,
                    "timed out queuing `$/cancel` for Browser host call"
                );
                false
            }
            res = outgoing.send(Outbound::Bytes(cancel_line)) => res.is_ok(),
        };
        if !sent {
            self.calls.lock().remove_call(id);
            return None;
        }
        let settled = tokio::select! {
            biased;
            reply = &mut *reply_rx => reply.ok(),
            () = self.shutdown.cancelled() => None,
            () = &mut deadline => {
                tracing::warn!(
                    link_id = self.link_id,
                    "timed out waiting for Browser host to settle cancelled call"
                );
                None
            }
        };
        if settled.is_none() {
            self.calls.lock().remove_call(id);
        }
        settled
    }

    /// Awaits an already-enqueued non-streaming request, forwarding `$/cancel`
    /// and awaiting the remote Browser host's settled reply on `cancel`.
    pub(super) async fn await_call(
        &self,
        enqueued: EnqueuedCall,
        cancel: CancellationToken,
        with_trace: bool,
        timeline_context: Option<&CallContext>,
    ) -> Result<Value, CallError> {
        let EnqueuedCall {
            id,
            span,
            outgoing,
            mut reply_rx,
            mut cancel_on_drop,
            ..
        } = enqueued;
        let outcome = async {
            let reply = tokio::select! {
                biased;
                reply = &mut reply_rx => Some(reply),
                () = cancel.cancelled() => None,
            };
            match reply {
                Some(Ok(answer)) => Ok(Ok(answer)),
                Some(Err(_)) if cancel.is_cancelled() => Err(cancelled_by_client()),
                Some(Err(closed)) => Ok(Err(closed)),
                None => match self
                    .settle_cancelled_call(&id, &mut reply_rx, &outgoing)
                    .await
                {
                    Some(answer) => Ok(Ok(answer)),
                    None => Err(cancelled_by_client()),
                },
            }
        }
        .instrument(span.clone())
        .await;

        self.calls.lock().remove_call(&id);
        cancel_on_drop.disarm();
        let answer = outcome?;
        let remote = self.remote.upgrade();
        decode_reply(
            answer,
            &span,
            with_trace,
            self.link_id,
            remote.as_deref(),
            timeline_context,
            || "the Browser host closed the connection before answering",
        )
    }

    /// Detaches and closes `stream_rx` before settling `$/cancel` so >32
    /// in-flight `$/events` batches cannot block `LinkReader` ahead of the
    /// settled remote reply (ADR 0038).
    async fn cancel_streaming_call(
        &self,
        id: &RequestId,
        reply_rx: &mut ReplyReceiver,
        stream_rx: &mut mpsc::Receiver<Vec<Value>>,
        outgoing: &mpsc::Sender<Outbound>,
    ) -> StreamOutcome {
        self.calls.lock().streams.remove(id);
        stream_rx.close();
        match self.settle_cancelled_call(id, reply_rx, outgoing).await {
            Some(answer) => Ok(Ok(answer)),
            None => Err(cancelled_by_client()),
        }
    }

    /// Awaits an already-enqueued streaming call, bridging credits and
    /// `$/events` batches and settling remote `$/cancel` replies cleanly.
    pub(super) async fn await_streaming(
        self: &Arc<Self>,
        enqueued: EnqueuedCall,
        context: &CallContext,
        remote: &Arc<RemoteSessions>,
    ) -> Result<Value, CallError> {
        let EnqueuedCall {
            id,
            span,
            outgoing,
            mut reply_rx,
            stream_rx,
            mut cancel_on_drop,
            ..
        } = enqueued;
        let mut stream_rx = stream_rx.expect("invariant: streaming call created stream channel");
        let stream = context.stream();
        let local_call_id = context.id();

        let (outcome, cancelled) = self
            .drive_streaming_loop(
                &id,
                &outgoing,
                &mut reply_rx,
                &mut stream_rx,
                context,
                remote,
                &local_call_id,
            )
            .instrument(span.clone())
            .await;

        self.calls.lock().remove_call(&id);
        stream_rx.close();
        cancel_on_drop.disarm();
        let answer = outcome?;
        if !cancelled || matches!(&answer, Ok(Ok(_))) {
            self.drain_buffered_stream_events(
                &mut stream_rx,
                remote,
                &local_call_id,
                stream,
                context,
                cancelled,
            )
            .await;
        }

        decode_reply(
            answer,
            &span,
            true,
            self.link_id,
            Some(remote.as_ref()),
            Some(context),
            || "the Browser host closed the connection while streaming",
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "streams remote events, credits, and cancel settlement across the active call channels"
    )]
    async fn drive_streaming_loop(
        self: &Arc<Self>,
        id: &RequestId,
        outgoing: &mpsc::Sender<Outbound>,
        reply_rx: &mut ReplyReceiver,
        stream_rx: &mut mpsc::Receiver<Vec<Value>>,
        context: &CallContext,
        remote: &RemoteSessions,
        local_call_id: &RequestId,
    ) -> (StreamOutcome, bool) {
        let stream = context.stream();
        let mut stream_open = true;
        let mut credit_open = true;
        loop {
            let link_live = !self.shutdown.is_cancelled();
            tokio::select! {
                biased;
                reply = &mut *reply_rx => {
                    return (stream_reply_outcome(reply, context), false);
                }
                () = context.cancelled() => {
                    let outcome = self
                        .cancel_streaming_call(id, reply_rx, stream_rx, outgoing)
                        .await;
                    return (outcome, true);
                }
                batch = stream_rx.recv(), if stream_open && link_live => {
                    let Some(batch) = batch else {
                        stream_open = false;
                        continue;
                    };
                    match self
                        .forward_stream_batch_raced(batch, remote, local_call_id, stream, context)
                        .await
                    {
                        StreamStep::Continue => {}
                        StreamStep::StopStream => {
                            self.calls.lock().streams.remove(id);
                            stream_rx.close();
                            stream_open = false;
                            credit_open = false;
                        }
                        StreamStep::Cancelled => {
                            let outcome = self
                                .cancel_streaming_call(id, reply_rx, stream_rx, outgoing)
                                .await;
                            return (outcome, true);
                        }
                    }
                }
                granted = stream.spend(256), if credit_open && link_live => {
                    if granted == 0 {
                        credit_open = false;
                        continue;
                    }
                    match self
                        .send_stream_credit_raced(id, granted, reply_rx, outgoing, context)
                        .await
                    {
                        CreditStep::Sent => {}
                        CreditStep::Closed => credit_open = false,
                        CreditStep::Replied(outcome) => return (outcome, false),
                        CreditStep::Cancelled => {
                            let outcome = self
                                .cancel_streaming_call(id, reply_rx, stream_rx, outgoing)
                                .await;
                            return (outcome, true);
                        }
                    }
                }
            }
        }
    }

    async fn forward_stream_batch_raced(
        self: &Arc<Self>,
        batch: Vec<Value>,
        remote: &RemoteSessions,
        local_call_id: &RequestId,
        stream: &goodfetch_engine::CallStream,
        context: &CallContext,
    ) -> StreamStep {
        tokio::select! {
            biased;
            () = context.cancelled() => StreamStep::Cancelled,
            () = self.shutdown.cancelled() => StreamStep::StopStream,
            sent = self.forward_event_batch(batch, remote, local_call_id, stream) => {
                if sent {
                    StreamStep::Continue
                } else {
                    StreamStep::StopStream
                }
            }
        }
    }

    async fn send_stream_credit_raced(
        &self,
        id: &RequestId,
        granted: usize,
        reply_rx: &mut ReplyReceiver,
        outgoing: &mpsc::Sender<Outbound>,
        context: &CallContext,
    ) -> CreditStep {
        let count = u32::try_from(granted).unwrap_or(u32::MAX);
        let msg = wire::notification_line(
            CREDIT,
            &CreditParams {
                id: id.clone(),
                credits: count,
            },
        );
        tokio::select! {
            biased;
            reply = &mut *reply_rx => CreditStep::Replied(stream_reply_outcome(reply, context)),
            () = context.cancelled() => CreditStep::Cancelled,
            () = self.shutdown.cancelled() => CreditStep::Closed,
            res = outgoing.send(Outbound::Bytes(msg)) => {
                if res.is_ok() {
                    CreditStep::Sent
                } else {
                    CreditStep::Closed
                }
            }
        }
    }

    async fn drain_buffered_stream_events(
        self: &Arc<Self>,
        stream_rx: &mut mpsc::Receiver<Vec<Value>>,
        remote: &RemoteSessions,
        local_call_id: &RequestId,
        stream: &goodfetch_engine::CallStream,
        context: &CallContext,
        already_cancelled: bool,
    ) {
        let deadline = self.clock.sleep(CANCEL_SETTLE_TIMEOUT);
        tokio::pin!(deadline);
        while let Ok(batch) = stream_rx.try_recv() {
            let sent = tokio::select! {
                biased;
                () = self.shutdown.cancelled() => false,
                () = context.cancelled(), if !already_cancelled => false,
                () = &mut deadline => false,
                sent = self.forward_event_batch(batch, remote, local_call_id, stream) => sent,
            };
            if !sent {
                break;
            }
        }
    }

    /// Sends one JSON-RPC request to the Browser host under a `CLIENT` span
    /// (ADR 0132), injecting `params._meta` with caller `client_form` and
    /// marking `timeline_context` recorded whenever the Browser host replies.
    pub(crate) async fn call(
        self: &Arc<Self>,
        method: &'static str,
        params: Value,
        cancel: CancellationToken,
        client_form: Option<Form>,
        timeline_context: Option<&CallContext>,
    ) -> Result<Value, CallError> {
        self.call_raw(method, params, cancel, true, client_form, timeline_context)
            .await
    }

    pub(super) async fn call_raw(
        self: &Arc<Self>,
        method: &'static str,
        params: Value,
        cancel: CancellationToken,
        with_trace: bool,
        client_form: Option<Form>,
        timeline_context: Option<&CallContext>,
    ) -> Result<Value, CallError> {
        let enqueued = self.enqueue_call_for_generation(
            method,
            params,
            with_trace,
            None,
            false,
            None,
            client_form,
        )?;
        self.await_call(enqueued, cancel, with_trace, timeline_context)
            .await
    }

    /// Sends one JSON-RPC request pinned atomically to `generation`, failing
    /// without enqueueing if `generation` is no longer active or the link is
    /// shutting down.
    pub(super) async fn call_for_generation(
        self: &Arc<Self>,
        generation: TransportGeneration,
        method: &'static str,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value, CallError> {
        let enqueued = self.enqueue_call_for_generation(
            method,
            params,
            true,
            None,
            false,
            Some(generation),
            None,
        )?;
        self.await_call(enqueued, cancel, true, None).await
    }

    /// Sends one connection-setup JSON-RPC request (`hello` or `run.start`)
    /// pinned atomically to `generation` while the transport is still `!ready`
    /// or `Offline`.
    pub(super) async fn call_setup_for_generation(
        self: &Arc<Self>,
        generation: TransportGeneration,
        method: &'static str,
        params: Value,
        with_trace: bool,
    ) -> Result<Value, CallError> {
        let enqueued = self.enqueue_call_with_mode(
            method,
            params,
            with_trace,
            None,
            false,
            EnqueueMode::Setup { generation },
        )?;
        self.await_call(enqueued, CancellationToken::new(), with_trace, None)
            .await
    }

    /// Finishes the remote Run and closes the connection so a listening
    /// Browser host wipes its profile and exits.
    pub(crate) async fn finish_and_close(self: &Arc<Self>) {
        self.tracker.close().await;
        self.transport_ready.notify_waiters();
        let dropped_permits = std::mem::take(&mut *self.page_permits.lock());
        drop(dropped_permits);
        let cleared_pauses = {
            let _calls = self.calls.lock();
            std::mem::take(&mut *self.mirrored_pauses.lock())
        };
        drop(cleared_pauses);
        if let Ok(enqueued) = self.enqueue_call_with_mode(
            RUN_FINISH.name,
            json!({ "run_id": self.run_id }),
            false,
            None,
            false,
            EnqueueMode::Teardown,
        ) {
            let _ = self
                .await_call(enqueued, CancellationToken::new(), false, None)
                .await;
        }
        self.shutdown().await;
    }

    /// Translates and routes over this link the pages `batch` announces, then
    /// forwards it to the program as `$/events` of `local_call_id` on `stream`.
    /// Returns `false` once the Client Connection's writer is gone.
    pub(super) async fn forward_event_batch(
        self: &Arc<Self>,
        mut batch: Vec<Value>,
        remote: &RemoteSessions,
        local_call_id: &RequestId,
        stream: &goodfetch_engine::CallStream,
    ) -> bool {
        for event in &mut batch {
            if let Some(data) = event.get_mut("data") {
                remote.translate_event_data(self, data);
            }
        }
        let payload = json!({
            "id": local_call_id,
            "events": batch,
        });
        stream.notify(EVENTS, &payload).await
    }
}

type StreamOutcome =
    Result<Result<Result<Received, ErrorObject>, oneshot::error::RecvError>, CallError>;

enum StreamStep {
    Continue,
    StopStream,
    Cancelled,
}

enum CreditStep {
    Sent,
    Closed,
    Replied(StreamOutcome),
    Cancelled,
}

fn stream_reply_outcome(
    reply: Result<Result<Received, ErrorObject>, oneshot::error::RecvError>,
    context: &CallContext,
) -> StreamOutcome {
    match reply {
        Ok(answer) => Ok(Ok(answer)),
        Err(_) if context.is_cancelled() => Err(cancelled_by_client()),
        Err(closed) => Ok(Err(closed)),
    }
}

fn inject_meta(span: &tracing::Span, params: &mut Value, client_form: Option<Form>) {
    let sent = trace::sent(span);
    let raw = trace::in_raw_call();
    let acting_for_model = trace::in_model_call();
    if (raw || acting_for_model || client_form.is_some() || sent.is_some())
        && let Value::Object(members) = params
    {
        let TraceContext {
            traceparent,
            tracestate,
        } = sent.unwrap_or_default();
        let meta = RequestMeta {
            traceparent,
            tracestate,
            raw,
            form: client_form,
            acting_for_model,
        };
        members.insert(
            META.to_owned(),
            serde_json::to_value(meta).expect("invariant: RequestMeta encodes as JSON"),
        );
    }
}

fn decode_reply(
    answer: Result<Result<Received, ErrorObject>, oneshot::error::RecvError>,
    span: &tracing::Span,
    with_trace: bool,
    link_id: u64,
    remote: Option<&RemoteSessions>,
    timeline_context: Option<&CallContext>,
    closed_message: impl FnOnce() -> &'static str,
) -> Result<Value, CallError> {
    match answer {
        Ok(Ok(received)) => {
            if let Some(ctx) = timeline_context {
                ctx.mark_timeline_recorded();
            }
            received.read::<Value>().map_err(|error| {
                CallError::protocol(ProtocolFailure::InternalError, error.to_string())
            })
        }
        Ok(Err(mut error)) => {
            if let Some(ctx) = timeline_context {
                ctx.mark_timeline_recorded();
            }
            if let Some(remote) = remote {
                remote.translate_error_object(link_id, &mut error);
            }
            if with_trace {
                trace::record_failure(span, &error.data.code, error.code);
            }
            Err(CallError::from_wire(error))
        }
        Err(_) => Err(unreachable_error(closed_message())),
    }
}
