//! Asynchronous Sink Notification delivery outside `Sink::delivering`
//! (ADRs 0026 and 0027; issue 1527): spawns webhook Notification deliveries on
//! the Daemon or Run task owner using the persisted `sink_notifications.id`
//! rowid so retries never stall Sink delivery or Run end and post-resume
//! events never collide in the delivery ledger.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::entropy::RunEntropy;
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::{RunState, RunStateError, run_row};
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::{RunEnd, RunKeys, RunParts, RunReader, Runs};
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_notification::dispatch::{
    DeliveryContext, deliver_queued_webhook, deterministic_event_id, queue_webhook_channels,
};
use goodfetch_notification::ledger::{Ledger, SinkOwner};
use goodfetch_notification::message::Message as NotificationMessage;
use goodfetch_notification::rate_limit::RateLimit as NotificationRateLimit;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::notifications::ChannelSettings;
use tokio::sync::{OnceCell, watch};

use crate::report;
use crate::schedule::SinkNotification;
use crate::sync::AsyncMutex;

/// Bounded wait at Run end (or start refusal) so fast first-attempt Sink
/// Notifications complete before the Run's state writer closes, without ever
/// blocking on multi-hour webhook retry schedules.
pub(super) const NOTIFICATION_FINISH_GRACE: Duration = Duration::from_secs(2);

/// One transfer of pending work per activation, including a resume with
/// no Sinks or channels. Constructing a view of a Run does not activate it.
pub(super) struct Activation {
    identity: RunIdentity,
    end: RunEnd,
    state: RunState,
    entropy: RunEntropy,
    channels: Vec<(String, ChannelSettings)>,
    owner: OnceCell<Option<SinkOwner>>,
}

impl Activation {
    pub(super) fn new(run: &RunParts, channels: Vec<(String, ChannelSettings)>) -> Self {
        Self {
            identity: run.identity.clone(),
            end: run.end.clone(),
            state: run.state.clone(),
            entropy: run.entropy.clone(),
            channels,
            owner: OnceCell::new(),
        }
    }

    fn unavailable(&self, error: &RunStateError) -> CallError {
        goodfetch_engine::run::state_unavailable(
            self.identity.id().clone(),
            self.identity.folder(),
            &error.to_string(),
        )
    }

    /// An ended Run can still read a ledger, even its replacement's at
    /// the same path and epoch. Only the original driver can activate.
    pub(super) fn ensure_live(&self) -> Result<(), CallError> {
        if self.end.is_decided() {
            return Err(self.unavailable(&RunStateError::Closed));
        }
        Ok(())
    }

    pub(super) async fn start(&self, has_sinks: bool) -> Result<(), CallError> {
        self.ensure_live()?;
        if self.state.epoch() == 1 && (!has_sinks || self.channels.is_empty()) {
            return Ok(());
        }
        self.owner
            .get_or_try_init(|| SinkOwner::activate(&self.state, &self.entropy))
            .await
            .map_err(|error| self.unavailable(&error))?;
        self.ensure_live()
    }

    pub(super) fn subscribed(&self) -> bool {
        !self.channels.is_empty() && self.owner().is_some()
    }

    fn owner(&self) -> Option<SinkOwner> {
        self.owner.get().copied().flatten()
    }

    /// Draws a 128-bit per-Run nonce from this Run's entropy stream (ADR 0059)
    /// to bind a post-Run Daemon backlog task to this Run instance.
    pub(super) async fn backlog_nonce(&self) -> [u8; 16] {
        let mut stream = self.entropy.fork().await;
        let mut nonce = [0; 16];
        nonce[..8].copy_from_slice(&stream.next_u64().to_le_bytes());
        nonce[8..].copy_from_slice(&stream.next_u64().to_le_bytes());
        nonce
    }
}

/// Self-contained asynchronous Sink Notification dispatcher owned by a Sink.
/// Holds only its own delivery dependencies (never a reference back to `Sink`)
/// so `run` depends on `run::notify` in one direction.
#[derive(Clone)]
pub(super) struct Notifier {
    pub(super) sink_name: String,
    pub(super) trace: RunTrace,
    pub(super) keys: RunKeys,
    pub(super) endpoint: NotificationEndpoint,
    pub(super) rate_limit: Arc<NotificationRateLimit>,
    pub(super) daemon: Option<Arc<TaskOwner>>,
    pub(super) runs: Runs,
    pub(super) reader: Arc<OnceCell<Arc<AsyncMutex<RunReader>>>>,
    pub(super) activation: Arc<Activation>,
    pub(super) pending: Arc<watch::Sender<Option<i64>>>,
}

impl Notifier {
    /// Capture this generation while it is live. A later resume can reuse
    /// the Run ID, but cannot extend this reader's wait for the writer.
    pub(super) async fn start(&self) -> Result<(), CallError> {
        if !self.activation.subscribed() {
            return Ok(());
        }
        if self.daemon.is_some()
            && let Err(error) = self
                .reader
                .get_or_try_init(|| async {
                    let reader = self
                        .runs
                        .reader(self.activation.identity.id().clone())
                        .await?;
                    Ok::<_, goodfetch_engine::runs::RunError>(Arc::new(AsyncMutex::new(reader)))
                })
                .await
        {
            tracing::warn!(%error, "could not follow the Run for post-Run Notifications");
        }
        self.activation.ensure_live()?;
        if self.activation.state.epoch() > 1 {
            self.spawn(Some(0));
        }
        Ok(())
    }

    pub(super) fn queue(
        &self,
        db: &rusqlite::Connection,
        id: i64,
        note: &SinkNotification,
    ) -> rusqlite::Result<bool> {
        let Some(owner) = self.activation.owner() else {
            return Ok(false);
        };
        queue_webhook_channels(
            db,
            owner,
            id,
            &self.activation.channels,
            &self.message(id, note),
            &run_row::tags(db)?,
        )
    }

    /// Keep a single drain per Sink. The database holds pending events,
    /// the watch holds just the most recent wakeup.
    pub(super) fn spawn(&self, first: Option<i64>) {
        let Some(first) = first else { return };
        let Some(activation) = self.activation.owner() else {
            return;
        };
        if self.pending.send_replace(Some(first)).is_some() {
            return;
        }
        let target = self.clone();
        let task = async move {
            let owner = target
                .daemon
                .as_deref()
                .map_or(target.activation.identity.owner(), |daemon| daemon);
            tokio::select! {
                biased;
                () = owner.cancelled() => {}
                result = target.drain(first, activation) => match result {
                    Ok(()) => return,
                    Err(error) => tracing::warn!(sink = %target.sink_name, %error, "could not read queued Sink Notifications"),
                }
            }
            target.pending.send_replace(None);
        };
        if let Some(daemon) = &self.daemon {
            daemon.spawn(task);
        } else {
            self.activation.identity.spawn(task);
        }
    }

    /// Wait briefly for fast first attempts before the Run closes its writer.
    pub(super) async fn wait_pending(&self) {
        if self.pending.borrow().is_none() {
            return;
        }
        let mut rx = self.pending.subscribe();
        let clock = self.activation.identity.clock();
        tokio::select! {
            _ = rx.wait_for(Option::is_none) => {}
            () = clock.sleep(NOTIFICATION_FINISH_GRACE) => {}
        }
    }

    async fn drain(&self, first: i64, owner: SinkOwner) -> Result<(), RunStateError> {
        let state = &self.activation.state;
        let identity = &self.activation.identity;
        let mut ledger = Ledger::new(state.clone());
        if let Some(reader) = self.reader.get() {
            ledger =
                ledger.with_daemon(self.runs.clone(), identity.id().clone(), Arc::clone(reader));
        }
        let clock = identity.clock();
        let tags = state.read(run_row::tags).await?;
        let mut after = first.saturating_sub(1);
        loop {
            let seen = *self.pending.borrow();
            let sink = self.sink_name.clone();
            let run_id = identity.id().clone();
            let next = state
                .read(move |db| report::next_notification(db, &sink, run_id.as_str(), owner, after))
                .await?;
            let Some((id, note)) = next else {
                // A commit raced the read only if a new wakeup arrived.
                if self.pending.send_if_modified(|pending| {
                    if *pending != seen {
                        return false;
                    }
                    *pending = None;
                    true
                }) {
                    return Ok(());
                }
                continue;
            };
            after = id;
            let message = self.message(id, &note);
            let delivery = DeliveryContext {
                ledger: &ledger.clone().for_sink(owner, id),
                trace: Some(&self.trace),
                secrets: self.keys.secrets(),
                endpoint: &self.endpoint,
                rate_limit: &self.rate_limit,
                clock: &clock,
            };
            let sends = self
                .activation
                .channels
                .iter()
                .map(|channel| deliver_queued_webhook(channel, &message, &tags, &delivery));
            for result in futures_util::future::join_all(sends).await {
                if let Err(error) = result {
                    tracing::warn!(sink = %self.sink_name, event = message.event.as_str(), %error,
                        "failed to deliver a queued Sink Notification");
                }
            }
        }
    }

    fn message(&self, id: i64, note: &SinkNotification) -> NotificationMessage {
        let run_id = self.activation.identity.id();
        let event = note.event.notification_event();
        NotificationMessage {
            event_id: deterministic_event_id(
                "sink",
                &[run_id.as_str(), &note.sink, &id.to_string()],
                event.as_str(),
            ),
            event,
            run_id: Some(run_id.clone()),
            schedule_id: None,
            product: Product::Foxhound,
            title: format!("Sink `{}` {}", note.sink, event.as_str()),
            text: format!(
                "Sink `{}` on run `{}` reported `{}`: {}",
                note.sink,
                run_id.as_str(),
                event.as_str(),
                note.reason
            ),
            link: None,
            occurred_at: note.occurred_at,
        }
    }
}
