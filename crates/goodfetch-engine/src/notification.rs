//! Engine-emitted Notifications (ADRs 0027, 0041, 0056 and 0087): turns a
//! Usage ledger threshold crossing or a Saved identity's approaching cookie
//! expiry into an [`EngineNotification`], delivers it through the composition's
//! [`NotificationDispatcher`], and records delivery so each crossing or expiry
//! sends once.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::notifications::NotificationEvent;
use goodfetch_protocol::page::{PageId, SessionId};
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

/// Deterministic, Standard Webhooks-safe event ID: 1 to 128 ASCII letters,
/// digits, `_` or `-` (never `.`, which would make a webhook's signed text
/// ambiguous). When `middle` contains sanitized characters or the full ID
/// would exceed 128 bytes, hashes raw `middle` (12 hex chars of SHA-256) and
/// truncates the sanitized prefix *before* appending `_{hash}_{suffix}` so the
/// suffix (epoch or expiry timestamp) is never chopped and distinct long or
/// differently-punctuated inputs do not collide.
fn bounded_event_id(prefix: &str, middle: &str, suffix: &str) -> String {
    use std::fmt::Write as _;

    use sha2::{Digest as _, Sha256};

    const MAX_LEN: usize = 128;
    const HASH_HEX_LEN: usize = 12;

    let sanitized: String = middle
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let changed = sanitized != middle;
    let plain_len = prefix.len() + 1 + sanitized.len() + 1 + suffix.len();
    if !changed && plain_len <= MAX_LEN {
        return format!("{prefix}_{sanitized}_{suffix}");
    }
    let digest = Sha256::digest(middle.as_bytes());
    let mut hash = String::with_capacity(HASH_HEX_LEN);
    for byte in &digest[..(HASH_HEX_LEN / 2)] {
        let _ = write!(&mut hash, "{byte:02x}");
    }
    let fixed_len = prefix.len() + 1 + 1 + HASH_HEX_LEN + 1 + suffix.len();
    let max_middle = MAX_LEN.saturating_sub(fixed_len);
    let kept = if sanitized.len() <= max_middle {
        sanitized.as_str()
    } else {
        &sanitized[..max_middle]
    };
    if kept.is_empty() {
        format!("{prefix}_{hash}_{suffix}")
    } else {
        format!("{prefix}_{kept}_{hash}_{suffix}")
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
    let event_id = bounded_event_id(
        "run_incomplete_storage",
        run_id.as_str(),
        &epoch.to_string(),
    );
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

/// Builds ADR 0027's `human_pause_waiting` [`EngineNotification`] for a Human
/// pause waiting for a person (ADRs 0031, 0092 and 0149): names the exact CLI
/// command that answers the pause and carries no credential.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is one distinct field of the waiting Human pause"
)]
pub fn human_pause_waiting_notification(
    pause_id: &str,
    run_id: &RunId,
    product: Product,
    session: &SessionId,
    page: &PageId,
    reason: Option<&str>,
    until: Option<&str>,
    occurred_at: SystemTime,
) -> EngineNotification {
    let sanitized_pause: String = pause_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let raw_id = format!("human_pause_waiting_{sanitized_pause}");
    let event_id = if raw_id.len() <= 128 {
        raw_id
    } else {
        raw_id[..128].to_owned()
    };
    let executable = product.executable_name();
    let command = format!("{executable} needs-you answer {pause_id}");
    let title = match reason {
        Some(reason) if !reason.trim().is_empty() => format!("Human pause waiting: {reason}"),
        _ => format!("Human pause waiting in Run `{run_id}`"),
    };
    let mut parts = vec![format!(
        "Session `{}` (page `{}`) in Run `{run_id}` is waiting for a person.",
        session.0, page.0
    )];
    if let Some(reason) = reason.filter(|text| !text.trim().is_empty()) {
        parts.push(format!("Reason: {reason}."));
    }
    if let Some(until) = until.filter(|text| !text.trim().is_empty()) {
        parts.push(format!("Until: {until}."));
    }
    parts.push(format!("Run `{command}` to answer."));
    EngineNotification {
        event_id,
        event: NotificationEvent::HUMAN_PAUSE_WAITING,
        run_id: Some(run_id.clone()),
        schedule_id: None,
        product,
        title,
        text: parts.join(" "),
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

/// Upper bound between rescans of `saved-identities.sqlite` so a Daemon picks
/// up Saved identities written or refreshed by another process (such as CLI
/// `identity import` or an Attached engine), and so far-future cookie expiries
/// never overflow Tokio's timer wheel.
const CROSS_PROCESS_RESCAN: Duration = Duration::from_hours(1);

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
    let stamp = match earliest_expiry.duration_since(UNIX_EPOCH) {
        Ok(since) => since.as_secs().to_string(),
        Err(before) => format!("neg_{}", before.duration().as_secs()),
    };
    bounded_event_id("identity_cookie_expiry", name, &stamp)
}

async fn cookie_expiry_settings(context: &EngineContext) -> (Option<Duration>, Option<Duration>) {
    let snapshot = context.settings().snapshot().await;
    (
        snapshot.saved_identity_cookie_expiry_window(),
        snapshot.saved_identity_max_unused_age(),
    )
}

/// Splits `entries` into those whose earliest cookie expiry is already inside
/// `window` (sorted by earliest expiry, then name) and the shortest wait until
/// the next entry enters `window`. Returns empty and `None` when `window` is
/// `None` (`saved_identity.cookie_expiry_window = null`, ADR 0056).
fn due_cookie_expiries(
    mut entries: Vec<CookieExpiryEntry>,
    now: SystemTime,
    window: Option<Duration>,
) -> (Vec<CookieExpiryEntry>, Option<Duration>) {
    let Some(window) = window else {
        return (Vec::new(), None);
    };
    entries.sort_by(|left, right| {
        left.earliest_expiry
            .cmp(&right.earliest_expiry)
            .then_with(|| left.name.cmp(&right.name))
    });
    let mut due = Vec::new();
    let mut next_wait: Option<Duration> = None;
    for entry in entries {
        let remaining = entry
            .earliest_expiry
            .duration_since(now)
            .unwrap_or(Duration::ZERO);
        if remaining <= window {
            due.push(entry);
        } else {
            let until_window = remaining.saturating_sub(window);
            next_wait = min_duration(next_wait, Some(until_window));
        }
    }
    (due, next_wait)
}

/// Logs a run-start warning on an Attached engine for any Saved identity whose
/// earliest cookie expiry falls inside `saved_identity.cookie_expiry_window`
/// (ADR 0056). Does nothing and opens no store when `saved-identities.sqlite`
/// does not exist.
pub(crate) async fn warn_attached_cookie_expiries(context: &EngineContext) {
    let (window, max_unused_age) = cookie_expiry_settings(context).await;
    if window.is_none() {
        return;
    }
    let now = context.clock().wall();
    let entries = match context
        .saved_identities()
        .cookie_expiries(now, max_unused_age)
        .await
    {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(
                %error,
                "could not read Saved identity cookie expiries at run start"
            );
            return;
        }
    };
    let (due, _) = due_cookie_expiries(entries, now, window);
    for entry in due {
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
        let wait = next_wait.map_or(CROSS_PROCESS_RESCAN, |w| w.min(CROSS_PROCESS_RESCAN));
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
            () = clock.sleep(wait) => {}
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
    let (window, max_unused_age) = cookie_expiry_settings(context).await;
    window?;
    let now = clock.wall();
    let entries = match context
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
    let (due, mut next_wait) = due_cookie_expiries(entries, now, window);
    for entry in due {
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

#[cfg(test)]
mod tests {
    #![expect(
        clippy::doc_markdown,
        reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
    )]

    use super::*;

    /// Clearing `saved_identity.cookie_expiry_window` to `null` (`None`)
    /// suppresses both Daemon Notifications and Attached run-start warnings,
    /// even for already-expired cookies (ADR 0056).
    ///
    /// Covers: story:11-273, setting:saved_identity.cookie_expiry_window
    #[test]
    fn null_cookie_expiry_window_suppresses_all_due_expiries() {
        let now = UNIX_EPOCH + Duration::from_secs(1_750_000_000);
        let entries = vec![
            CookieExpiryEntry {
                name: "already-expired".to_owned(),
                domain: "expired.example".to_owned(),
                earliest_expiry: now - Duration::from_hours(1),
            },
            CookieExpiryEntry {
                name: "expiring-soon".to_owned(),
                domain: "soon.example".to_owned(),
                earliest_expiry: now + Duration::from_hours(1),
            },
        ];

        let (due, next_wait) = due_cookie_expiries(entries, now, None);
        assert!(
            due.is_empty(),
            "expected no due entries when window is None"
        );
        assert_eq!(next_wait, None);
    }

    /// A Human pause Notification names the exact CLI command to run and
    /// carries no URL or credential (ADRs 0027 and 0149).
    ///
    /// Covers: story:12-141
    #[test]
    fn human_pause_waiting_notification_names_command_without_credentials() {
        let run_id = RunId::parse("run-login").expect("valid run id");
        let notification = human_pause_waiting_notification(
            "human-pause:p1:7",
            &run_id,
            Product::Collie,
            &SessionId("s1".to_owned()),
            &PageId("p1".to_owned()),
            Some("finish 2FA"),
            Some("url: **/dashboard"),
            SystemTime::UNIX_EPOCH,
        );
        assert_eq!(notification.event, NotificationEvent::HUMAN_PAUSE_WAITING);
        assert_eq!(notification.link, None);
        assert!(
            notification
                .text
                .contains("goodfetch-collie needs-you answer human-pause:p1:7"),
            "notification text must name exact command: {}",
            notification.text
        );
        assert!(notification.text.contains("finish 2FA"));
        assert!(notification.text.contains("url: **/dashboard"));
        assert!(notification.event_id.len() <= 128);
        assert!(
            notification
                .event_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
    }
}
