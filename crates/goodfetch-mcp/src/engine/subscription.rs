//! Reference-counted per-Run and global progress subscriptions. Only a
//! local stream can redirect, carrying its last read position to the Run
//! owner (ADR 0055).

use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::Arc;

use goodfetch_protocol::connection::EngineInstance;
use goodfetch_protocol::events::{
    EVENTS, EVENTS_SUBSCRIBE, EventBatch, EventEnvelope, EventsSubscribeParams, LastRead,
    StreamRedirect, SubscriptionEnded,
};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, RequestId};
use goodfetch_protocol::run::RunId;
use goodfetch_rpc_client::error::WireError;
use goodfetch_rpc_client::in_flight::InFlightCap;
use goodfetch_rpc_client::redirect::GreetedRedirect;
use goodfetch_rpc_client::wire::{encode_cancel_line, encode_credit_line, encode_request_line};
use goodfetch_rpc_client::write_queue::WriteQueue;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use super::admission::Admission;
use super::redirect::{RedirectContext, TrackerCloseGuard};
use super::{FIRST_SUBSCRIPTION_ID, write_direct};

const EVENT_CREDITS: u32 = 16;
const REDIRECTED_SUB_CHANNEL_CAPACITY: usize = 64;

/// `None` names the persistent global subscription.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SubscriptionKey(Option<String>);

struct Subscription {
    refs: usize,
    stream: Stream,
}

enum Stream {
    Local(i64),
    /// Dropping the last reference or closing the link stops a redirected
    /// stream, including a dial in progress or a blocked event send.
    Redirected {
        _stop: DropGuard,
    },
    Inactive,
}

pub(super) struct ScopedEvents {
    pub(super) run_id: Option<RunId>,
    pub(super) events: Vec<EventEnvelope>,
}

pub(super) struct Subscriptions {
    scopes: BTreeMap<SubscriptionKey, Subscription>,
    local: BTreeMap<i64, EventsSubscribeParams>,
    initial_id: Option<i64>,
    instance: EngineInstance,
    redirect: Option<Arc<RedirectContext>>,
    tasks: TaskTracker,
    events_tx: mpsc::Sender<ScopedEvents>,
    events_rx: mpsc::Receiver<ScopedEvents>,
}

impl Subscriptions {
    pub(super) fn new(
        instance: EngineInstance,
        redirect: Option<Arc<RedirectContext>>,
        tasks: TaskTracker,
    ) -> Self {
        let (events_tx, events_rx) = mpsc::channel(REDIRECTED_SUB_CHANNEL_CAPACITY);
        Self {
            scopes: BTreeMap::new(),
            local: BTreeMap::new(),
            initial_id: Some(FIRST_SUBSCRIPTION_ID),
            instance,
            redirect,
            tasks,
            events_tx,
            events_rx,
        }
    }

    pub(super) fn acquire(
        &mut self,
        run_id: Option<&str>,
        in_flight: &mut InFlightCap,
        admission: &Admission,
        writes: &WriteQueue,
    ) -> Result<Option<SubscriptionKey>, ()> {
        let key = SubscriptionKey(run_id.map(str::to_owned));
        if let Some(existing) = self.scopes.get_mut(&key) {
            existing.refs += 1;
            return Ok(Some(key));
        }
        // Reserve a slot for the progress-bearing call even on a single-slot link.
        if !in_flight.has_places(2) {
            tracing::debug!(
                "skipping new events.subscribe because fewer than two in-flight slots are free"
            );
            return Ok(None);
        }

        let id = self
            .initial_id
            .take()
            .unwrap_or_else(|| admission.alloc_id());
        let run_id = match run_id.map(RunId::parse).transpose() {
            Ok(valid) => valid,
            Err(error) => {
                tracing::warn!(%error, run_id, "skipping events.subscribe for invalid run_id");
                return Ok(None);
            }
        };
        let params = EventsSubscribeParams {
            after: None,
            system_info: false,
            run_id,
        };
        let Ok(line) = subscription_line(id, &params) else {
            return Ok(None);
        };
        writes.send_control(line).map_err(|_| ())?;
        in_flight.sent(id);
        writes.grant_credit(id, EVENT_CREDITS);
        self.local.insert(id, params);
        self.scopes.insert(
            key.clone(),
            Subscription {
                refs: 1,
                stream: Stream::Local(id),
            },
        );
        Ok(Some(key))
    }

    pub(super) fn release(&mut self, key: SubscriptionKey, writes: &WriteQueue) {
        let Entry::Occupied(mut entry) = self.scopes.entry(key) else {
            return;
        };
        let sub = entry.get_mut();
        sub.refs = sub.refs.saturating_sub(1);
        // Keep the global stream open between calls to avoid cancel/reopen churn.
        if sub.refs != 0 || entry.key().0.is_none() {
            return;
        }
        if let Stream::Local(id) = entry.remove().stream {
            self.local.remove(&id);
            writes.send_cancel(id);
        }
    }

    pub(super) fn close(&mut self) {
        self.local.clear();
        self.scopes.clear();
    }

    pub(super) fn receive(&mut self, batch: EventBatch, writes: &WriteQueue) -> ScopedEvents {
        let run_id = if let RequestId::Number(id) = batch.id
            && let Some(params) = self.local.get_mut(&id)
        {
            writes.grant_credit(id, credits(&batch.events));
            if let Some(last) = batch.events.last() {
                params.after = Some(LastRead {
                    engine_instance: self.instance.clone(),
                    position: last.position,
                });
            }
            params.run_id.clone()
        } else {
            None
        };
        ScopedEvents {
            run_id,
            events: batch.events,
        }
    }

    pub(super) async fn next_redirected(&mut self) -> Option<ScopedEvents> {
        self.events_rx.recv().await
    }

    pub(super) fn finish(&mut self, id: i64, result: Result<Value, ErrorObject>) {
        let Some(params) = self.local.remove(&id) else {
            return;
        };
        let key = SubscriptionKey(params.run_id.as_ref().map(ToString::to_string));
        let Some(sub) = self.scopes.get_mut(&key) else {
            return;
        };
        sub.stream = Stream::Inactive;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                tracing::debug!(code = %error.data.code, "events.subscribe ended");
                return;
            }
        };
        if params.run_id.is_some()
            && let Some(context) = &self.redirect
            && let Ok(SubscriptionEnded {
                redirect: Some(target),
            }) = serde_json::from_value::<SubscriptionEnded>(result)
        {
            let stop = CancellationToken::new();
            sub.stream = Stream::Redirected {
                _stop: stop.clone().drop_guard(),
            };
            self.tasks.spawn(run_redirected(
                Arc::clone(context),
                target,
                params,
                stop,
                self.events_tx.clone(),
            ));
        }
    }
}

fn subscription_line(id: i64, params: &EventsSubscribeParams) -> Result<Vec<u8>, WireError> {
    let params = serde_json::to_value(params).expect("invariant: EventsSubscribeParams serializes");
    encode_request_line(id, EVENTS_SUBSCRIBE.name, &params)
}

fn credits(events: &[EventEnvelope]) -> u32 {
    u32::try_from(events.len()).unwrap_or(1).max(1)
}

async fn run_redirected(
    context: Arc<RedirectContext>,
    target: StreamRedirect,
    params: EventsSubscribeParams,
    stop: CancellationToken,
    events: mpsc::Sender<ScopedEvents>,
) {
    let hello = context.temp_config.hello_params();
    let tracker = TrackerCloseGuard::new(TaskTracker::new());
    let runtime = tokio::runtime::Handle::current();
    let opened = tokio::select! {
        biased;
        () = stop.cancelled() => None,
        result = context.orchestrator.open_greeted(
            &target.url,
            &hello,
            None,
            &runtime,
            tracker.tracker(),
            None,
        ) => Some(result),
    };
    tracker.close_and_wait().await;
    let Some(opened) = opened else {
        return;
    };
    let mut link = match opened {
        Ok(link) => link,
        Err(error) => {
            tracing::debug!(owner = %target.owner, url = %target.url, %error,
                "MCP StreamRedirect handshake failed closed");
            return;
        }
    };
    forward(&mut link, params, &stop, &events).await;
    let _ = link.writer.shutdown().await;
}

async fn forward(
    link: &mut GreetedRedirect,
    params: EventsSubscribeParams,
    stop: &CancellationToken,
    events: &mpsc::Sender<ScopedEvents>,
) {
    let id = FIRST_SUBSCRIPTION_ID;
    let writer = &mut link.writer;
    if write_direct(writer, subscription_line(id, &params))
        .await
        .is_err()
        || write_direct(writer, encode_credit_line(id, EVENT_CREDITS))
            .await
            .is_err()
    {
        return;
    }

    let mut lines = BufReader::new(&mut link.reader).lines();
    let expected = RequestId::Number(id);
    loop {
        // Only interrupt between frames. Cancelling a partial write would
        // corrupt the following cancel notification.
        let batch = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            batch = next_batch(&mut lines, &expected) => batch,
        };
        let Some(batch) = batch else {
            return;
        };
        if write_direct(writer, encode_credit_line(id, credits(&batch)))
            .await
            .is_err()
        {
            return;
        }
        let update = ScopedEvents {
            run_id: params.run_id.clone(),
            events: batch,
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            sent = events.send(update) => if sent.is_err() {
                return;
            }
        }
    }
    let _ = write_direct(writer, encode_cancel_line(id)).await;
}

async fn next_batch<R: AsyncBufRead + Unpin>(
    lines: &mut Lines<R>,
    expected: &RequestId,
) -> Option<Vec<EventEnvelope>> {
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Message>(&line) else {
            continue;
        };
        match message {
            Message::Notification(notification) if notification.method == EVENTS => {
                if let Some(params) = notification.params
                    && let Ok(batch) = serde_json::from_value::<EventBatch>(params)
                    && batch.id == *expected
                {
                    return Some(batch.events);
                }
            }
            Message::Response(response) if response.id == *expected => {
                if let Ok(SubscriptionEnded {
                    redirect: Some(second),
                }) = serde_json::from_value::<SubscriptionEnded>(response.result)
                {
                    tracing::debug!(owner = %second.owner, url = %second.url,
                        "failing closed on second consecutive MCP StreamRedirect");
                }
                break;
            }
            Message::Error(failure)
                if failure.id.is_none() || failure.id.as_ref() == Some(expected) =>
            {
                tracing::debug!(code = %failure.error.data.code,
                    "MCP redirected events.subscribe ended with error");
                break;
            }
            _ => {}
        }
    }
    None
}
