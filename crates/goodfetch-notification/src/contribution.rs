//! The Notification channels and subscriptions installed together in each Product.

use goodfetch_engine::Contribution;

use crate::channels::ProviderEndpoints;
use crate::{dispatcher, subscriptions};

/// What `goodfetch-notification` contributes to an engine composition: its
/// [`NotificationDispatcher`](goodfetch_engine::notification::NotificationDispatcher),
/// Run-end Notification delivery for `notifications.channels`, and Integration
/// Notification subscriptions (`notification.subscribe` /
/// `notification.unsubscribe`, ADRs 0017, 0027 and 0087).
#[must_use]
pub fn contribution() -> Contribution {
    contribution_with_endpoints(ProviderEndpoints::default())
}

/// Same as [`contribution`], with optional [`ProviderEndpoints`]
/// overrides for fixed-endpoint hosted providers (for local stand-ins).
#[must_use]
pub fn contribution_with_endpoints(endpoints: ProviderEndpoints) -> Contribution {
    subscriptions::contribution_with(subscriptions::SubscriptionStore::new(), endpoints.clone())
        .with_notification_dispatcher(dispatcher::new_dispatcher(endpoints))
}
