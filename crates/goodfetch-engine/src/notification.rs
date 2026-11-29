//! Engine-emitted Notifications (ADRs 0027, 0041 and 0087): turns a Usage
//! ledger threshold crossing into an [`EngineNotification`], delivers it
//! through the composition's [`NotificationDispatcher`], and marks it sent in
//! the ledger once delivered.

use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::notifications::NotificationEvent;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;

use crate::engine_context::EngineContext;
pub use crate::engine_context::{EngineNotification, NotificationDispatcher};
use crate::ledger::{ThresholdCrossing, point_in_time};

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

#[cfg(test)]
mod tests {
    use super::*;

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
