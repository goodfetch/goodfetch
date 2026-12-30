//! Streaming RPC execution, credit flow control, and event batch forwarding
//! for [`BrowserHostLink`].

use std::sync::Arc;

use goodfetch_engine::framing::Received;
use goodfetch_engine::{CallContext, CallError, wire};
use goodfetch_protocol::events::{CREDIT, CreditParams, EVENTS};
use goodfetch_protocol::jsonrpc::{ErrorObject, RequestId};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument as _;

use super::{EnqueuedCall, Outbound, ReplyReceiver, decode_reply};
use crate::browser_host::{
    BrowserHostLink, CANCEL_SETTLE_TIMEOUT, RemoteSessions, cancelled_by_client,
};

impl BrowserHostLink {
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
    pub(in crate::browser_host) async fn await_streaming(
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

    /// Translates and routes over this link the pages `batch` announces, then
    /// forwards it to the program as `$/events` of `local_call_id` on `stream`.
    /// Returns `false` once the Client Connection's writer is gone.
    async fn forward_event_batch(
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
