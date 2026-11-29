//! Engine-emitted Notifications (ADRs 0027, 0041, 0056 and 0087): turns a
//! Usage ledger threshold crossing or a Saved identity's approaching cookie
//! expiry into an [`EngineNotification`], delivers it through the composition's
//! [`NotificationDispatcher`], and records delivery so each crossing or expiry
//! sends once.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::notifications::NotificationEvent;
use goodfetch_protocol::page::identity::{
    DEFAULT_COOKIE_EXPIRY_WINDOW_MS, DEFAULT_MAX_UNUSED_AGE_MS,
    SAVED_IDENTITY_COOKIE_EXPIRY_WINDOW, SAVED_IDENTITY_MAX_UNUSED_AGE,
};
use goodfetch_protocol::run::RunId;
use tokio_util::sync::CancellationToken;

use crate::clock::Clock;
use crate::engine_context::EngineContext;
pub use crate::engine_context::{EngineNotification, NotificationDispatcher};
use crate::ledger::{ThresholdCrossing, point_in_time};
use crate::saved_identities::CookieExpiryEntry;

/// Builds the `limit_threshold` [`EngineNotification`] for `crossing` on
/// `product`.
#[must_use]
pub fn threshold_crossing_notification(
    crossing: &ThresholdCrossing,
    product: Product,
) -> EngineNotification {
    let event_id = threshold_event_id(crossing);
    let scope = if crossing.limit.scope.id.is_empty() {
        crossing.limit.scope.kind.clone()
    } else {
        format!(
            "{} ({})",
            crossing.limit.scope.kind, crossing.limit.scope.id
        )
    };
    let unit = crossing
        .limit
        .currency
        .as_deref()
        .map_or_else(String::new, |currency| format!(" ({currency})"));
    let period = crossing
        .limit
        .known_period()
        .map_or_else(String::new, |period| {
            format!(" per {} ({})", period.every.as_str(), period.time_zone)
        });
    let title = format!(
        "Limit reached {} % ({} {})",
        crossing.threshold, scope, crossing.limit.usage_kind
    );
    let text = format!(
        "The {scope} Limit on {}{unit}{period} ({}) reached {} %.",
        crossing.limit.usage_kind, crossing.limit_amount, crossing.threshold
    );
    EngineNotification {
        event_id,
        event: NotificationEvent::LIMIT_THRESHOLD,
        run_id: None,
        schedule_id: None,
        product,
        title,
        text,
        link: None,
        occurred_at: point_in_time(crossing.crossed_at),
    }
}

/// Deterministic, Standard Webhooks-safe event ID for one threshold crossing:
/// 1 to 128 ASCII letters, digits, `_` or `-` (never `.`, which would make a
/// webhook's signed text ambiguous).
fn threshold_event_id(crossing: &ThresholdCrossing) -> String {
    let period = if crossing.period_start.is_empty() {
        "none".to_owned()
    } else {
        crossing
            .period_start
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '_'
                }
            })
            .collect()
    };
    let id = format!(
        "limit_threshold_{}_{}_{}_{}",
        crossing.limit.id, period, crossing.limit_amount, crossing.threshold
    );
    if id.len() <= 128 {
        id
    } else {
        id[..128].to_owned()
    }
}

/// Delivers each threshold crossing in ascending threshold order through
/// `context`'s [`NotificationDispatcher`], marking each sent in the Usage
/// ledger only after delivery succeeds (ADR 0041).
pub(crate) async fn dispatch_threshold_crossings(
    context: &EngineContext,
    product: Product,
    mut crossings: Vec<ThresholdCrossing>,
) {
    if crossings.is_empty() {
        return;
    }
    crossings.sort_by_key(|crossing| (crossing.limit.id, crossing.threshold));
    for crossing in crossings {
        let notification = threshold_crossing_notification(&crossing, product);
        let delivered = context.dispatch_notification(notification).await;
        if !delivered {
            tracing::warn!(
                limit = crossing.limit.id,
                threshold = crossing.threshold,
                "a Limit threshold Notification was not delivered; it remains unsent in the Usage ledger"
            );
            continue;
        }
        let ledger = context.ledger().clone();
        let now = context.now();
        let owner = Arc::clone(context.owner());
        if let Err(error) = owner
            .blocking(move || ledger.mark_threshold_sent(&crossing, now))
            .await
        {
            tracing::warn!(
                %error,
                "a delivered Limit threshold Notification could not be marked sent in the Usage ledger"
            );
        }
    }
}

/// Builds ADR 0027's `run_incomplete` [`EngineNotification`] for a Run stopped
/// at the `critical` storage level or by a failed essential write (ADR 0122).
#[must_use]
pub fn storage_critical_stop_notification(
    run_id: &RunId,
    epoch: u64,
    product: Product,
    folder: Option<&str>,
    occurred_at: SystemTime,
) -> EngineNotification {
    let sanitized_run_id: String = run_id
        .as_str()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let raw_id = format!("run_incomplete_storage_{sanitized_run_id}_{epoch}");
    let event_id = if raw_id.len() <= 128 {
        raw_id
    } else {
        raw_id[..128].to_owned()
    };
    let title = format!("Run `{run_id}` stopped: storage critical");
    let text = match folder {
        Some(folder) => format!(
            "Run `{run_id}` stopped resumably because storage on `{folder}` reached the critical level or failed a write. Free space and start with Run ID `{run_id}` to resume."
        ),
        None => format!(
            "Run `{run_id}` stopped resumably because storage reached the critical level or failed a write. Free space and start with Run ID `{run_id}` to resume."
        ),
    };
    EngineNotification {
        event_id,
        event: NotificationEvent::RUN_INCOMPLETE,
        run_id: Some(run_id.clone()),
        schedule_id: None,
        product,
        title,
        text,
        link: None,
        occurred_at,
    }
}

/// Retry backoff when a cookie-expiry Notification fails delivery or the store
/// cannot be read transiently.
const COOKIE_EXPIRY_RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// How often a non-lead Group member re-checks whether it has become the Lead
/// Daemon so it can take over cookie-expiry timers (ADR 0056).
const GROUP_LEAD_RECHECK: Duration = Duration::from_secs(30);

/// Upper bound on one monotonic timer sleep so far-future cookie expiries
/// (such as post-2106 cookies) never overflow Tokio's timer wheel.
const MAX_TIMER_SLEEP: Duration = Duration::from_hours(720);

/// Builds ADR 0056's `identity_cookie_expiry` [`EngineNotification`] for
/// `entry` on `product`.
#[must_use]
pub fn cookie_expiry_notification(
    entry: &CookieExpiryEntry,
    product: Product,
    occurred_at: SystemTime,
) -> EngineNotification {
    let event_id = cookie_expiry_event_id(&entry.name, entry.earliest_expiry);
    let expires_rfc3339 = crate::clock::rfc3339(entry.earliest_expiry);
    let expires_date = expires_rfc3339
        .split('T')
        .next()
        .unwrap_or(&expires_rfc3339);
    let title = format!(
        "Saved identity `{}` cookies expire on {expires_date}",
        entry.name
    );
    let text = format!(
        "Saved identity `{}` ({}) cookies expire on {expires_rfc3339}. A cookie's expiry is not the site's session expiry; re-import or refresh the login if needed.",
        entry.name, entry.domain
    );
    EngineNotification {
        event_id,
        event: NotificationEvent::IDENTITY_COOKIE_EXPIRY,
        run_id: None,
        schedule_id: None,
        product,
        title,
        text,
        link: None,
        occurred_at,
    }
}

/// Deterministic, Standard Webhooks-safe event ID for one Saved identity
/// cookie-expiry warning: 1 to 128 ASCII letters, digits, `_` or `-`.
fn cookie_expiry_event_id(name: &str, earliest_expiry: SystemTime) -> String {
    let sanitized_name: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let stamp = match earliest_expiry.duration_since(UNIX_EPOCH) {
        Ok(since) => since.as_secs().to_string(),
        Err(before) => format!("neg_{}", before.duration().as_secs()),
    };
    let raw = format!("identity_cookie_expiry_{sanitized_name}_{stamp}");
    if raw.len() <= 128 {
        raw
    } else {
        raw[..128].to_owned()
    }
}

/// Configured `saved_identity.cookie_expiry_window` from `context`'s resolved
/// machine settings (default 3 days; `None` when cleared to `null`, ADR 0056).
pub(crate) async fn cookie_expiry_window(context: &EngineContext) -> Option<Duration> {
    let snapshot = context.settings().snapshot().await;
    match snapshot.resolved() {
        Ok(resolved) => resolved.get::<Option<Duration>>(&SAVED_IDENTITY_COOKIE_EXPIRY_WINDOW),
        Err(_) => Some(Duration::from_millis(DEFAULT_COOKIE_EXPIRY_WINDOW_MS)),
    }
}

async fn saved_identity_max_unused_age(context: &EngineContext) -> Option<Duration> {
    let snapshot = context.settings().snapshot().await;
    match snapshot.resolved() {
        Ok(resolved) => resolved.get::<Option<Duration>>(&SAVED_IDENTITY_MAX_UNUSED_AGE),
        Err(_) => Some(Duration::from_millis(DEFAULT_MAX_UNUSED_AGE_MS)),
    }
}

/// Logs a run-start warning on an Attached engine for any Saved identity whose
/// earliest cookie expiry falls inside `saved_identity.cookie_expiry_window`
/// (ADR 0056). Does nothing and opens no store when `saved-identities.sqlite`
/// does not exist.
pub(crate) async fn warn_attached_cookie_expiries(context: &EngineContext) {
    let Some(window) = cookie_expiry_window(context).await else {
        return;
    };
    let max_unused_age = saved_identity_max_unused_age(context).await;
    let now = context.clock().wall();
    let Ok(entries) = context
        .saved_identities()
        .pending_cookie_expiries(now, max_unused_age)
        .await
    else {
        return;
    };
    for entry in entries {
        let remaining = entry
            .earliest_expiry
            .duration_since(now)
            .unwrap_or(Duration::ZERO);
        if remaining <= window {
            let expires_rfc3339 = crate::clock::rfc3339(entry.earliest_expiry);
            tracing::warn!(
                identity = %entry.name,
                domain = %entry.domain,
                earliest_expiry = %expires_rfc3339,
                "Saved identity `{}` ({}) cookies expire on {expires_rfc3339}",
                entry.name,
                entry.domain
            );
        }
    }
}

/// Daemon background task that schedules timers at each Saved identity's
/// `earliest_expiry - saved_identity.cookie_expiry_window` and dispatches one
/// `identity_cookie_expiry` Notification per identity expiry (ADR 0056).
///
/// In a Daemon group, only the Lead Daemon runs the timers and sends
/// Notifications; a standalone Daemon always runs them.
pub(crate) async fn run_cookie_expiry_monitor(
    context: EngineContext,
    product: Product,
    token: CancellationToken,
) {
    let mut identity_changes = context.saved_identities().subscribe_changes();
    let mut settings_changes = context.settings().subscribe_changes();
    let clock = context.clock();

    loop {
        if token.is_cancelled() {
            break;
        }
        let next_wait = cookie_expiry_tick(&context, product, clock).await;
        tokio::select! {
            () = token.cancelled() => break,
            changed = identity_changes.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            recv = settings_changes.recv() => {
                match recv {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            () = sleep_bounded(clock, next_wait), if next_wait.is_some() => {}
        }
    }
}

async fn cookie_expiry_tick(
    context: &EngineContext,
    product: Product,
    clock: Clock,
) -> Option<Duration> {
    if context.in_group() {
        let is_lead = match context.group_peer() {
            Some(peer) => peer.is_lead().await.unwrap_or(false),
            None => false,
        };
        if !is_lead {
            return Some(GROUP_LEAD_RECHECK);
        }
    }
    let window = cookie_expiry_window(context).await?;
    let max_unused_age = saved_identity_max_unused_age(context).await;
    let now = clock.wall();
    let mut entries = match context
        .saved_identities()
        .pending_cookie_expiries(now, max_unused_age)
        .await
    {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(
                %error,
                "could not read Saved identity cookie expiries for Notification scheduling"
            );
            return Some(COOKIE_EXPIRY_RETRY_BACKOFF);
        }
    };
    entries.sort_by(|left, right| {
        left.earliest_expiry
            .cmp(&right.earliest_expiry)
            .then_with(|| left.name.cmp(&right.name))
    });
    let mut next_wait: Option<Duration> = None;
    for entry in entries {
        let remaining = entry
            .earliest_expiry
            .duration_since(now)
            .unwrap_or(Duration::ZERO);
        if remaining <= window {
            let notification = cookie_expiry_notification(&entry, product, clock.point_in_time());
            let delivered = context.dispatch_notification(notification).await;
            if delivered {
                if let Err(error) = context
                    .saved_identities()
                    .mark_cookie_expiry_notified(entry.name.clone(), entry.earliest_expiry, now)
                    .await
                {
                    tracing::warn!(
                        %error,
                        identity = %entry.name,
                        "a delivered Saved identity cookie-expiry Notification could not be marked sent"
                    );
                }
            } else {
                tracing::warn!(
                    identity = %entry.name,
                    "a Saved identity cookie-expiry Notification was not delivered; it remains pending"
                );
                next_wait = min_duration(next_wait, Some(COOKIE_EXPIRY_RETRY_BACKOFF));
            }
        } else {
            let until_window = remaining.saturating_sub(window);
            next_wait = min_duration(next_wait, Some(until_window));
        }
    }
    next_wait
}

fn min_duration(current: Option<Duration>, candidate: Option<Duration>) -> Option<Duration> {
    match (current, candidate) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

async fn sleep_bounded(clock: Clock, wait: Option<Duration>) {
    if let Some(wait) = wait {
        clock.sleep(wait.min(MAX_TIMER_SLEEP)).await;
    }
}
