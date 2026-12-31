//! Reference-counted per-Run and global `events.subscribe` subscription
//! lifecycle and single-hop `StreamRedirect` forwarding for [`Actor`]
//! (ADR 0055).

use std::sync::Arc;

use goodfetch_protocol::events::{
    EVENTS, EVENTS_SUBSCRIBE, EventBatch, EventEnvelope, EventsSubscribeParams, LastRead,
    StreamRedirect, SubscriptionEnded,
};
use goodfetch_protocol::jsonrpc::{Message, RequestId};
use goodfetch_protocol::run::RunId;
use goodfetch_rpc_client::redirect::GreetedRedirect;
use goodfetch_rpc_client::wire::{encode_cancel_line, encode_credit_line, encode_request_line};
use goodfetch_rpc_client::write_queue::WriteQueue;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::EVENT_CREDITS;
use super::actor::{Actor, build_hello_params};
use super::redirect::{RedirectContext, TrackerCloseGuard};

/// Bounded channel capacity for events forwarded from single-hop redirected
/// per-Run `events.subscribe` tasks back to the primary correlation actor.
pub(super) const REDIRECTED_SUB_CHANNEL_CAPACITY: usize = 64;

/// Request ID used for `events.subscribe` on a dedicated temporary redirected
/// WebSocket (`id = 1` is consumed by `hello`).
const REDIRECTED_SUB_ID: i64 = 2;

/// Scope key for a reference-counted `events.subscribe` Subscription.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SubscriptionKey {
    Global,
    Run(String),
}

impl SubscriptionKey {
    pub(super) fn from_run_id(run_id: Option<String>) -> Self {
        match run_id {
            Some(id) => Self::Run(id),
            None => Self::Global,
        }
    }

    pub(super) fn run_id(&self) -> Option<&str> {
        match self {
            Self::Global => None,
            Self::Run(id) => Some(id.as_str()),
        }
    }
}

pub(super) struct ManagedSubscription {
    pub(super) refs: usize,
    pub(super) last_read: Option<LastRead>,
    pub(super) state: SubscriptionState,
}

pub(super) enum SubscriptionState {
    Local { sub_id: i64 },
    Redirected { stop: CancellationToken },
    Inactive,
}

pub(super) enum RedirectedSubEvent {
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

struct RedirectedSubscriptionArgs {
    context: Arc<RedirectContext>,
    key: SubscriptionKey,
    run_id: RunId,
    url: String,
    owner: String,
    last_read: Option<LastRead>,
    stop: CancellationToken,
    shutdown: CancellationToken,
    events_tx: mpsc::Sender<RedirectedSubEvent>,
}

impl Actor {
    /// Acquires a reference-counted `events.subscribe` Subscription for `key`
    /// (`SubscriptionKey::Run(run_id)` for Run-scoped calls,
    /// `SubscriptionKey::Global` for local non-Run calls).
    ///
    /// Preserves the `max_calls_in_flight == 1` local guard and requires at
    /// least two free slots before opening a new local `events.subscribe` so
    /// the subscription never starves the call currently dispatching.
    pub(super) fn acquire_subscription(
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

    pub(super) fn release_subscription(&mut self, key: &SubscriptionKey, writes: &WriteQueue) {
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
        let parsed_run_id = match run_id {
            Some(id) => match RunId::parse(id) {
                Ok(parsed) => Some(parsed),
                Err(error) => {
                    tracing::warn!(%error, run_id = id, "skipping events.subscribe for invalid run_id");
                    return Ok(None);
                }
            },
            None => None,
        };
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

    pub(super) fn handle_subscription_response(
        &mut self,
        key: SubscriptionKey,
        id: i64,
        result: Value,
    ) {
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
            let last_read = sub.last_read.clone();
            sub.state = SubscriptionState::Redirected { stop: stop.clone() };
            self.tasks
                .spawn(run_redirected_subscription(RedirectedSubscriptionArgs {
                    context: Arc::clone(redirect_ctx),
                    key,
                    run_id,
                    url,
                    owner,
                    last_read,
                    stop,
                    shutdown: self.shutdown.clone(),
                    events_tx: self.sub_events_tx.clone(),
                }));
            return;
        }
        sub.state = SubscriptionState::Inactive;
    }

    pub(super) fn handle_redirected_sub_event(&mut self, event: RedirectedSubEvent) {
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
}

/// Runs one single-hop redirected `events.subscribe { run_id, after }` on a
/// temporary WebSocket opened via `RedirectOrchestrator::open_greeted`,
/// forwarding received events to the primary actor and closing the temporary
/// link immediately on refcount-0 cancellation, `EngineLink` shutdown, or any
/// fail-closed single-hop error (invalid/refused URL, `timeout.connect`,
/// second `StreamRedirect`, or `run_moved`; ADR 0055).
#[expect(
    clippy::too_many_lines,
    reason = "single select loop keeps handshake cancellation, credit replenishment, single-hop guardrails, and teardown together"
)]
async fn run_redirected_subscription(args: RedirectedSubscriptionArgs) {
    let RedirectedSubscriptionArgs {
        context,
        key,
        run_id,
        url,
        owner,
        mut last_read,
        stop,
        shutdown,
        events_tx,
    } = args;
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

pub(super) async fn write_request_direct<W: AsyncWrite + Unpin>(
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
