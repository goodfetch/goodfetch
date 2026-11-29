//! Delivering Notifications to configured `notifications.channels` (ADRs 0027
//! and 0129; issue 1527), plus the `records_changed` Notification builder.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::run_state::{RunState, RunStateError};
use goodfetch_engine::secrets::{Purpose, RunSecrets};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::webhook_signing::{Signer, SigningKey};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::notifications::{
    ChannelSettings, NOTIFICATIONS_CHANNELS, NotificationEvent, WEBHOOK,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::schedule::ScheduleId;
use goodfetch_protocol::secret_reference::SecretReference;
use secrecy::ExposeSecret as _;
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::driver::Driver;
use crate::ledger::{Entry, Ledger};
use crate::message::{EVENT_ID_MAX, EventId, Message};
use crate::rate_limit::RateLimit;
use crate::webhook::Webhook;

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
    settings
        .value(&NOTIFICATIONS_CHANNELS)
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| {
            ChannelSettings::read(value)
                .ok()
                .map(|channel| (name.clone(), channel))
        })
        .collect()
}

/// Whether a channel's `runs` filter (`all` or `tagged:<tag>`) matches
/// `run_tags`.
fn matches_runs(runs: Option<&str>, run_tags: &[String]) -> bool {
    match runs {
        None | Some("all") => true,
        Some(filter) => filter
            .strip_prefix("tagged:")
            .is_some_and(|tag| run_tags.iter().any(|candidate| candidate == tag)),
    }
}

/// Runtime dependencies for delivering a Notification to configured channels.
pub struct DeliveryContext<'a> {
    /// The Run's state holding the delivery ledger.
    pub run_state: &'a RunState,
    /// Secrets resolver for channel URLs and signing secrets.
    pub secrets: &'a RunSecrets,
    /// Notification HTTP endpoint.
    pub endpoint: &'a NotificationEndpoint,
    /// Per-destination rate limiter.
    pub rate_limit: &'a Arc<RateLimit>,
    /// Engine clock for retries and signatures.
    pub clock: &'a Clock,
}

/// Delivers `message` to every configured `webhook` channel in `channels` that
/// subscribes to `message.event` (or uses the default attention set) and
/// matches `run_tags`, recording each attempt in `context.run_state`'s
/// delivery ledger.
///
/// # Errors
///
/// Returns a run-state error if the delivery ledger cannot be read or written.
pub async fn deliver_webhook_channels(
    channels: &[(String, ChannelSettings)],
    message: &Message,
    run_tags: &[String],
    context: &DeliveryContext<'_>,
) -> Result<Vec<(String, Entry)>, RunStateError> {
    let matching: Vec<&(String, ChannelSettings)> = channels
        .iter()
        .filter(|(_, cfg)| {
            cfg.channel_type.as_deref() == Some(WEBHOOK)
                && cfg.receives_for(message.event, message.product)
                && matches_runs(cfg.runs.as_deref(), run_tags)
        })
        .collect();
    if matching.is_empty() {
        return Ok(Vec::new());
    }
    let ledger = Ledger::new(context.run_state.clone());
    let driver = Driver::new(ledger, Arc::clone(context.rate_limit), *context.clock);
    let mut outcomes = Vec::with_capacity(matching.len());
    for (name, cfg) in matching {
        let Some((url_ref, secret_ref, payload)) = cfg.webhook_delivery() else {
            tracing::warn!(channel = %name, "skipping webhook Notification channel: missing url or signing secret");
            continue;
        };
        let Ok(url_parsed_ref) = SecretReference::parse(url_ref) else {
            tracing::warn!(channel = %name, "skipping webhook Notification channel: invalid url secret reference");
            continue;
        };
        let url_placeholder = format!("{}.{name}.url", NOTIFICATIONS_CHANNELS.name);
        let url_purpose = Purpose {
            placeholder: &url_placeholder,
            domain: None,
            domains: &[],
            layer: None,
            run_id: message.run_id.as_ref(),
        };
        let Ok(resolved_url) = context.secrets.resolve(&url_parsed_ref, &url_purpose).await else {
            tracing::warn!(channel = %name, "failed to resolve webhook channel URL secret");
            continue;
        };
        let Ok(url) = Url::parse(resolved_url.expose_secret()) else {
            tracing::warn!(channel = %name, "resolved webhook channel URL is invalid");
            continue;
        };
        let Ok(secret_parsed_ref) = SecretReference::parse(secret_ref) else {
            tracing::warn!(channel = %name, "skipping webhook Notification channel: invalid signing secret reference");
            continue;
        };
        let secret_placeholder = format!("{}.{name}.webhook.secret", NOTIFICATIONS_CHANNELS.name);
        let secret_purpose = Purpose {
            placeholder: &secret_placeholder,
            domain: None,
            domains: &[],
            layer: None,
            run_id: message.run_id.as_ref(),
        };
        let Ok(resolved_secret) = context
            .secrets
            .resolve(&secret_parsed_ref, &secret_purpose)
            .await
        else {
            tracing::warn!(channel = %name, "failed to resolve webhook channel signing secret");
            continue;
        };
        let Ok(signing_key) = SigningKey::from_secret(&resolved_secret) else {
            tracing::warn!(channel = %name, "webhook channel signing secret is invalid");
            continue;
        };
        let Ok(signer) = Signer::new(vec![signing_key], None) else {
            tracing::warn!(channel = %name, "failed to build webhook channel signer");
            continue;
        };
        let Ok(channel) = Webhook::new(
            name.clone(),
            url,
            signer,
            payload,
            context.endpoint.clone(),
            *context.clock,
        ) else {
            tracing::warn!(channel = %name, "failed to construct webhook Notification channel");
            continue;
        };
        let entry = driver.deliver(&channel, message).await?;
        outcomes.push((name.clone(), entry));
    }
    Ok(outcomes)
}
