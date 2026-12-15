//! Engine-side Notification dispatcher (ADRs 0027, 0041, 0087 and 0129):
//! reads `notifications.channels` from the engine's resolved machine settings,
//! resolves each channel's Secret references through the engine's driver, and
//! delivers [`EngineNotification`]s through the configured built-in channels.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_engine::EngineContext;
use goodfetch_engine::notification::{EngineNotification, NotificationDispatcher};
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use url::Url;

use crate::channels::{BuildInputs, BuildOutcome, ProviderEndpoints, build_channel};
use crate::dispatch::channel_entries;
use crate::message::{EventId, Message};
use crate::rate_limit::RateLimit;

pub(crate) fn new_dispatcher(endpoints: ProviderEndpoints) -> Arc<dyn NotificationDispatcher> {
    Arc::new(Dispatcher { endpoints })
}

struct Dispatcher {
    endpoints: ProviderEndpoints,
}

impl NotificationDispatcher for Dispatcher {
    fn dispatch(
        &self,
        context: EngineContext,
        notification: EngineNotification,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let endpoints = self.endpoints.clone();
        Box::pin(async move { deliver_to_channels(&context, &endpoints, notification).await })
    }
}

async fn deliver_to_channels(
    context: &EngineContext,
    endpoints: &ProviderEndpoints,
    notification: EngineNotification,
) -> bool {
    let snapshot = context.settings().snapshot().await;
    let Ok(resolved) = snapshot.resolved() else {
        tracing::warn!("the machine's settings could not be resolved for Notification delivery");
        return false;
    };
    let mut channels = channel_entries(resolved).peekable();
    if channels.peek().is_none() {
        return true;
    }
    let Ok(event_id) = EventId::new(notification.event_id) else {
        tracing::warn!("an engine Notification carried an invalid event ID");
        return false;
    };
    let link = notification
        .link
        .as_deref()
        .and_then(|raw| Url::parse(raw).ok());
    let message = Message {
        event_id,
        event: notification.event,
        run_id: notification.run_id,
        schedule_id: notification.schedule_id,
        product: notification.product,
        title: notification.title,
        text: notification.text,
        link,
        occurred_at: notification.occurred_at,
    };
    let endpoint = NotificationEndpoint::of(resolved, context.clock(), context.blocking_threads());
    let Some(secrets) = context.secret_driver().endpoint_keys(resolved) else {
        tracing::warn!("the Secret driver is not ready for Notification delivery");
        return false;
    };
    let inputs = BuildInputs {
        run_id: message.run_id.as_ref(),
        secrets: &secrets,
        endpoint: &endpoint,
        clock: context.clock(),
        overrides: endpoints,
        plugin: None,
    };
    let rate_limit = RateLimit::shared(context.notification_turns(), resolved);
    let mut all_ok = true;
    for (name, entry) in channels {
        let Some(settings) = entry else {
            tracing::warn!(
                channel = name,
                "skipping unreadable Notification channel entry"
            );
            continue;
        };
        if !settings.receives_for(message.event, message.product) {
            continue;
        }
        if message.run_id.is_none() && settings.runs.as_deref().is_some_and(|runs| runs != "all") {
            continue;
        }
        match build_channel(name, &settings, &inputs).await {
            BuildOutcome::Built(channel) => {
                if !channel.send_once(&message, &rate_limit).await {
                    all_ok = false;
                }
            }
            BuildOutcome::Skipped => {}
            BuildOutcome::Failed => all_ok = false,
        }
    }
    all_ok
}
