//! Asynchronous Sink Notification delivery outside `Sink::delivering`
//! (ADRs 0026 and 0027; issue 1527): spawns webhook Notification deliveries on
//! the Daemon or Run task owner using the persisted `sink_notifications.id`
//! rowid so retries never stall Sink delivery or Run end and post-resume
//! events never collide in the delivery ledger.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::{RunState, RunStateError, run_row};
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::{RunKeys, RunReader, Runs};
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_notification::dispatch::{
    DeliveryContext, deliver_queued_webhook, deterministic_event_id, queue_webhook_channels,
};
use goodfetch_notification::ledger::Ledger;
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

/// Self-contained asynchronous Sink Notification dispatcher owned by a Sink.
/// Holds only its own delivery dependencies (never a reference back to `Sink`)
/// so `run` depends on `run::notify` in one direction.
#[derive(Clone)]
pub(super) struct Notifier {
    pub(super) sink_name: String,
    pub(super) identity: RunIdentity,
    pub(super) state: RunState,
    pub(super) trace: RunTrace,
    pub(super) keys: RunKeys,
    pub(super) endpoint: NotificationEndpoint,
    pub(super) channels: Arc<Vec<(String, ChannelSettings)>>,
    pub(super) rate_limit: Arc<NotificationRateLimit>,
    pub(super) daemon: Option<Arc<TaskOwner>>,
    pub(super) runs: Runs,
    pub(super) reader: Arc<OnceCell<Arc<AsyncMutex<RunReader>>>>,
    pub(super) pending: Arc<watch::Sender<Option<i64>>>,
}

impl Notifier {
    /// Capture this generation while it is live. A later resume can reuse
    /// the Run ID, but cannot extend this reader's wait for the writer.
    pub(super) async fn start(&self) {
        if self.channels.is_empty() {
            return;
        }
        if self.daemon.is_some()
            && let Err(error) = self
                .reader
                .get_or_try_init(|| async {
                    let reader = self.runs.reader(self.identity.id().clone()).await?;
                    Ok::<_, goodfetch_engine::runs::RunError>(Arc::new(AsyncMutex::new(reader)))
                })
                .await
        {
            tracing::warn!(%error, "could not follow the Run for post-Run Notifications");
        }
        if self.state.epoch() > 1 {
            self.spawn(Some(0));
        }
    }

    pub(super) fn queue(
        &self,
        db: &rusqlite::Connection,
        id: i64,
        note: &SinkNotification,
    ) -> rusqlite::Result<bool> {
        queue_webhook_channels(
            db,
            self.state.epoch(),
            &self.channels,
            &self.message(id, note),
            &run_row::tags(db)?,
        )
    }

    /// Keep a single drain per Sink. The database holds pending events,
    /// the watch holds just the most recent wakeup.
    pub(super) fn spawn(&self, first: Option<i64>) {
        let Some(first) = first else { return };
        if self.pending.send_replace(Some(first)).is_some() {
            return;
        }
        let target = self.clone();
        let task = async move {
            let owner = target
                .daemon
                .as_deref()
                .map_or(target.identity.owner(), |daemon| daemon);
            tokio::select! {
                biased;
                () = owner.cancelled() => {}
                result = target.drain(first) => match result {
                    Ok(()) => return,
                    Err(error) => tracing::warn!(sink = %target.sink_name, %error, "could not read queued Sink Notifications"),
                }
            }
            target.pending.send_replace(None);
        };
        if let Some(daemon) = &self.daemon {
            daemon.spawn(task);
        } else {
            self.identity.spawn(task);
        }
    }

    /// Wait briefly for fast first attempts before the Run closes its writer.
    pub(super) async fn wait_pending(&self) {
        if self.pending.borrow().is_none() {
            return;
        }
        let mut rx = self.pending.subscribe();
        let clock = self.identity.clock();
        tokio::select! {
            _ = rx.wait_for(Option::is_none) => {}
            () = clock.sleep(NOTIFICATION_FINISH_GRACE) => {}
        }
    }

    async fn drain(&self, first: i64) -> Result<(), RunStateError> {
        let mut ledger = Ledger::new(self.state.clone());
        if let Some(reader) = self.reader.get() {
            ledger = ledger.with_daemon(
                self.runs.clone(),
                self.identity.id().clone(),
                Arc::clone(reader),
            );
        }
        let clock = self.identity.clock();
        let delivery = DeliveryContext {
            ledger: &ledger,
            trace: Some(&self.trace),
            secrets: self.keys.secrets(),
            endpoint: &self.endpoint,
            rate_limit: &self.rate_limit,
            clock: &clock,
        };
        let tags = self.state.read(run_row::tags).await?;
        let mut after = first.saturating_sub(1);
        loop {
            let seen = *self.pending.borrow();
            let sink = self.sink_name.clone();
            let run_id = self.identity.id().clone();
            let next = self
                .state
                .read(move |db| report::next_notification(db, &sink, run_id.as_str(), after))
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
            let sends = self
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
        let run_id = self.identity.id();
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
