//! Asynchronous Sink Notification delivery outside `Sink::delivering`
//! (ADRs 0026 and 0027; issue 1527): spawns webhook Notification deliveries on
//! the Daemon or Run task owner using the persisted `sink_notifications.id`
//! rowid so retries never stall Sink delivery or Run end and post-resume
//! events never collide in the delivery ledger.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::RunKeys;
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_notification::dispatch::{
    DeliveryContext, deliver_webhook_channels, deterministic_event_id,
};
use goodfetch_notification::message::Message as NotificationMessage;
use goodfetch_notification::rate_limit::RateLimit as NotificationRateLimit;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::notifications::ChannelSettings;
use tokio::sync::watch;

use crate::schedule::SinkNotification;

/// Bounded wait at Run end (or start refusal) so fast first-attempt Sink
/// Notifications complete before the Run's state writer closes, without ever
/// blocking on multi-hour webhook retry schedules.
pub(super) const NOTIFICATION_FINISH_GRACE: Duration = Duration::from_secs(2);

/// Decrements a Sink's in-flight Notification count when a delivery task exits
/// or is cancelled.
struct PendingNotificationGuard(Arc<watch::Sender<usize>>);

impl Drop for PendingNotificationGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| {
            *count = count.saturating_sub(1);
        });
    }
}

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
    pub(super) pending: Arc<watch::Sender<usize>>,
}

impl Notifier {
    /// Spawns asynchronous delivery of `notifications` on the Daemon or Run
    /// task owner so webhook retries never block `Sink::delivering` or
    /// `Delivery::finish`.
    pub(super) fn spawn(&self, notifications: Vec<(i64, SinkNotification)>, run_tags: Vec<String>) {
        if notifications.is_empty() || self.channels.is_empty() {
            return;
        }
        let target = self.clone();
        self.pending.send_modify(|count| *count += 1);
        let guard = PendingNotificationGuard(Arc::clone(&self.pending));
        let task = async move {
            let _guard = guard;
            target.deliver_all(&notifications, &run_tags).await;
        };
        if let Some(daemon) = &self.daemon {
            daemon.spawn(task);
        } else {
            self.identity.spawn(task);
        }
    }

    /// Waits briefly for fast first-attempt Notification deliveries to settle
    /// before the Run closes its state writer, without blocking on retries.
    pub(super) async fn wait_pending(&self) {
        if *self.pending.borrow() == 0 {
            return;
        }
        let mut rx = self.pending.subscribe();
        let clock = self.identity.clock();
        tokio::select! {
            _ = rx.wait_for(|&count| count == 0) => {}
            () = clock.sleep(NOTIFICATION_FINISH_GRACE) => {}
        }
    }

    /// Delivers `notifications` to matching configured `webhook` Notification
    /// channels using the Run's delivery ledger (ADR 0027; issue 1527).
    async fn deliver_all(&self, notifications: &[(i64, SinkNotification)], run_tags: &[String]) {
        let clock = self.identity.clock();
        let run_id = self.identity.id().clone();
        for (row_id, note) in notifications {
            let seq_text = row_id.to_string();
            let event = note.event.notification_event();
            let event_id = deterministic_event_id(
                "sink",
                &[run_id.as_str(), &note.sink, &seq_text],
                event.as_str(),
            );
            let message = NotificationMessage {
                event_id,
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
            };
            let delivery_ctx = DeliveryContext {
                run_state: &self.state,
                trace: Some(&self.trace),
                secrets: self.keys.secrets(),
                endpoint: &self.endpoint,
                rate_limit: &self.rate_limit,
                clock: &clock,
            };
            if let Err(error) =
                deliver_webhook_channels(&self.channels, &message, run_tags, &delivery_ctx).await
            {
                tracing::warn!(
                    sink = %self.sink_name,
                    event = event.as_str(),
                    %error,
                    "failed to deliver Sink Notification to configured channels"
                );
            }
        }
    }
}
