//! Delivering Notifications to configured `notifications.channels` (ADRs 0027
//! and 0129; issue 1527), plus the `records_changed` Notification builder.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::run_state::RunStateError;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::secrets::RunSecrets;
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::notifications::{
    ChannelSettings, NOTIFICATIONS_CHANNELS, NotificationEvent, WEBHOOK,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::schedule::ScheduleId;
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::channels::{BuildInputs, BuildOutcome, ProviderEndpoints, build_channel, matches_runs};
use crate::driver::Driver;
use crate::ledger::{Entry, Ledger, SinkOwner};
use crate::message::{EVENT_ID_MAX, EventId, Message};
use crate::rate_limit::RateLimit;

const RECORDS_CHANGED_EVENT: NotificationEvent = NotificationEvent::from_static("records_changed");

/// Per-Dataset Record change counts against a Run's Baseline (ADRs 0027 and
/// 0036; issue 1527). Carries counts only, never Records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatasetChangeCounts {
    /// The Dataset's name.
    pub dataset: String,
    /// Records present in this Run and absent from the Baseline.
    pub new: u64,
    /// Records whose content changed by `site` against the Baseline.
    pub changed_by_site: u64,
    /// Records present in the Baseline and absent from this Run.
    pub missing: u64,
}

impl DatasetChangeCounts {
    /// Whether this Dataset had at least one new, changed-by-`site` or missing
    /// Record.
    #[must_use]
    pub const fn has_changes(&self) -> bool {
        self.new > 0 || self.changed_by_site > 0 || self.missing > 0
    }
}

/// Summary of a Run whose Records changed against its Baseline, used to build
/// the `records_changed` Notification (ADRs 0027 and 0036; issue 1527).
///
/// Carries counts per Dataset, the Baseline Run ID, the Schedule and
/// occurrence when scheduled, and the link — never Records. Keyed in the
/// delivery ledger by `(run_id, ending)` so it is sent at most once per run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordsChanged {
    /// The Run whose Records changed.
    pub run_id: RunId,
    /// The Run's ending (e.g. `finished`, `stopped`), part of the ledger key.
    pub ending: String,
    /// The Baseline Run ID compared against.
    pub baseline_run_id: RunId,
    /// The Schedule that started this Run, if any.
    pub schedule_id: Option<ScheduleId>,
    /// The Schedule occurrence identifier, if any.
    pub occurrence: Option<String>,
    /// The Console or client link for following up, if any.
    pub link: Option<Url>,
    /// Counts per Dataset; Datasets with all-zero counts are omitted from the
    /// rendered message.
    pub datasets: Vec<DatasetChangeCounts>,
    /// When the Run ended.
    pub occurred_at: SystemTime,
}

impl RecordsChanged {
    /// Builds the `records_changed` [`Message`], or `None` when no Dataset had
    /// any new, changed-by-`site` or missing Records.
    #[must_use]
    pub fn into_message(self) -> Option<Message> {
        let changed: Vec<&DatasetChangeCounts> = self
            .datasets
            .iter()
            .filter(|counts| counts.has_changes())
            .collect();
        if changed.is_empty() {
            return None;
        }
        let event_id = deterministic_event_id(
            "rc",
            &[self.run_id.as_str(), self.ending.as_str()],
            RECORDS_CHANGED_EVENT.as_str(),
        );
        let title = format!(
            "Run {} records changed against baseline {}",
            self.run_id.as_str(),
            self.baseline_run_id.as_str()
        );
        let mut text = format!(
            "Run `{}` ({}) changed against baseline `{}`:",
            self.run_id.as_str(),
            self.ending,
            self.baseline_run_id.as_str()
        );
        for counts in &changed {
            let _ = write!(
                text,
                "\n- {}: {} new, {} changed by site, {} missing",
                counts.dataset, counts.new, counts.changed_by_site, counts.missing
            );
        }
        if let Some(schedule) = &self.schedule_id {
            let _ = write!(text, "\nSchedule: `{}`", schedule.as_str());
            if let Some(occurrence) = &self.occurrence {
                let _ = write!(text, " (occurrence `{occurrence}`)");
            }
        }
        if let Some(link) = &self.link {
            let _ = write!(text, "\nLink: {link}");
        }
        Some(Message {
            event_id,
            event: RECORDS_CHANGED_EVENT,
            run_id: Some(self.run_id),
            schedule_id: self.schedule_id,
            product: Product::Foxhound,
            title,
            text,
            link: self.link,
            occurred_at: self.occurred_at,
        })
    }
}

/// Builds a deterministic [`EventId`] from `prefix`, `parts` and `event` so
/// repeated deliveries across a resume hit the ledger and send at most once.
#[must_use]
pub fn deterministic_event_id(prefix: &str, parts: &[&str], event: &str) -> EventId {
    let mut candidate = String::from(prefix);
    for part in parts {
        candidate.push('_');
        for byte in part.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') {
                candidate.push(char::from(byte));
            } else {
                candidate.push('_');
            }
        }
    }
    candidate.push('_');
    candidate.push_str(event);
    if candidate.len() <= EVENT_ID_MAX
        && let Ok(id) = EventId::new(candidate)
    {
        return id;
    }
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    for part in parts {
        hasher.update(b":");
        hasher.update(part.as_bytes());
    }
    hasher.update(b":");
    hasher.update(event.as_bytes());
    let digest = data_encoding::HEXLOWER.encode(&hasher.finalize()[..16]);
    EventId::new(format!("{prefix}_{digest}_{event}"))
        .expect("invariant: hashed event ID fits EVENT_ID_MAX")
}

/// Parses every configured channel entry in `notifications.channels` from
/// `settings`.
#[must_use]
pub fn configured_channels(settings: &Resolved) -> Vec<(String, ChannelSettings)> {
    channel_entries(settings)
        .filter_map(|(name, entry)| entry.map(|channel| (name.to_owned(), channel)))
        .collect()
}

/// Retain unreadable entries so the engine dispatcher can warn by name.
/// Only an empty configuration bypasses its event and Secret checks.
pub(crate) fn channel_entries(
    settings: &Resolved,
) -> impl Iterator<Item = (&str, Option<ChannelSettings>)> {
    settings
        .value(&NOTIFICATIONS_CHANNELS)
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.as_str(), ChannelSettings::read(value).ok()))
}

/// Runtime dependencies for delivering a Notification to configured channels.
pub struct DeliveryContext<'a> {
    /// The Run's delivery ledger.
    pub ledger: &'a Ledger,
    /// Optional Run trace for counting failed delivery attempts.
    pub trace: Option<&'a RunTrace>,
    /// Secrets resolver for channel URLs and signing secrets.
    pub secrets: &'a RunSecrets,
    /// Notification HTTP endpoint.
    pub endpoint: &'a NotificationEndpoint,
    /// Per-destination rate limiter.
    pub rate_limit: &'a Arc<RateLimit>,
    /// Engine clock for retries and signatures.
    pub clock: &'a Clock,
}

fn matches_webhook(cfg: &ChannelSettings, message: &Message, run_tags: &[String]) -> bool {
    cfg.channel_type.as_deref() == Some(WEBHOOK)
        && cfg.receives_for(message.event, message.product)
        && matches_runs(cfg.runs.as_deref(), run_tags)
}

/// Queue the original set of eligible webhooks in the event's transaction.
/// Only channel names are stored, never URLs, signing keys or message text.
///
/// # Errors
///
/// Returns SQLite's error when a waiting attempt could not be recorded.
pub fn queue_webhook_channels(
    connection: &rusqlite::Connection,
    owner: SinkOwner,
    id: i64,
    channels: &[(String, ChannelSettings)],
    message: &Message,
    run_tags: &[String],
) -> rusqlite::Result<bool> {
    let mut queued = false;
    for (name, cfg) in channels {
        if matches_webhook(cfg, message, run_tags) {
            owner.enqueue(connection, id, &message.event_id, name)?;
            queued = true;
        }
    }
    Ok(queued)
}

/// Deliver a queued first attempt only if the channel is still eligible.
/// A channel added after the event has no waiting row.
///
/// # Errors
///
/// Returns a run-state error if the ledger cannot be read or written.
///
/// # Cancel safety
///
/// While waiting for a turn the attempt remains queued. As with
/// [`Driver::deliver_now`], a cancelled send leaves its durable claim.
pub async fn deliver_queued_webhook(
    (name, cfg): &(String, ChannelSettings),
    message: &Message,
    run_tags: &[String],
    context: &DeliveryContext<'_>,
) -> Result<(), RunStateError> {
    if !matches_webhook(cfg, message, run_tags)
        || !matches!(
            context.ledger.entry(&message.event_id, name).await?,
            Some(Entry::Waiting { attempt: 0, .. })
        )
    {
        return Ok(());
    }
    let inputs = BuildInputs {
        run_id: message.run_id.as_ref(),
        secrets: context.secrets,
        endpoint: context.endpoint,
        clock: *context.clock,
        overrides: &ProviderEndpoints::default(),
        plugin: None,
    };
    if let BuildOutcome::Built(channel) = build_channel(name, cfg, &inputs).await {
        let driver = Driver::new(
            context.ledger.clone(),
            Arc::clone(context.rate_limit),
            *context.clock,
        )
        .with_trace_opt(context.trace.cloned());
        channel.deliver_now(&driver, message).await?;
    }
    Ok(())
}
