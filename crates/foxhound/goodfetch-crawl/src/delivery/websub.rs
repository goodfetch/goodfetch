//! `WebSub` subscription lifecycle for a Continuous crawl's syndication sources
//! (W3C `WebSub`; ADR 0139, issue 1880).
//!
//! Owns per-source subscriptions registered on the engine's [`WebSubRegistry`],
//! outbound `POST` subscription and lease-renewal requests through the Run's
//! [`HttpTier`], private-hub refusal warnings, bad-signature warnings, and
//! push notifications that bring a source's next read forward without ever
//! replacing the read.

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::settings::Resolved;
use goodfetch_engine::websub::{
    SecretString, SubscriptionGuard, WebSubEvent, WebSubRegistry, encode_subscribe_form,
    generate_secret, is_private_hub_url,
};
use goodfetch_fetch_tier::HttpTier;
use goodfetch_frontier::Url;
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_SYNDICATION_WEBSUB_MODE, CRAWL_SYNDICATION_WEBSUB_POLL_FACTOR,
    WEBSUB_DEFAULT_POLL_FACTOR, WebSubMode,
};
use goodfetch_protocol::http_listener::{PUBLIC_URL as HTTP_LISTENER_PUBLIC_URL, WEBSUB_PATH};
use goodfetch_protocol::run::RunWarning;
use tokio::sync::mpsc;

use crate::crawl_run::CrawlRun;

/// Default requested `WebSub` lease duration in seconds (24 hours).
const DEFAULT_LEASE_SECONDS: u64 = 86_400;

/// Minimum remaining lease time before renewing (60 seconds).
const MIN_RENEWAL_LEAD_MS: u64 = 60_000;

/// Warning code emitted when `crawl.syndication.websub.mode: auto` starts
/// without a configured `http_listener.public_url`.
pub(crate) const WEBSUB_LISTENER_UNAVAILABLE: &str = "websub_listener_unavailable";

/// Warning code emitted when a feed advertises a `WebSub` hub on a private
/// address.
pub(crate) const WEBSUB_PRIVATE_HUB: &str = "websub_private_hub";

/// Warning code emitted when a `WebSub` delivery carries a bad `X-Hub-Signature`.
pub(crate) const WEBSUB_BAD_SIGNATURE: &str = "websub_bad_signature";

struct ActiveSubscription {
    work_item: String,
    hub: Url,
    _guard: SubscriptionGuard,
    callback_url: String,
    secret: SecretString,
    verified: bool,
    lease_ms: u64,
    lease_expires_at_ms: Option<u64>,
    renewal_in_flight: bool,
}

/// Manages `WebSub` subscriptions for one Continuous crawl Run.
pub(crate) struct WebSubManager {
    mode: WebSubMode,
    poll_factor: u64,
    public_url: Option<String>,
    registry: Arc<WebSubRegistry>,
    subscriptions: BTreeMap<String, ActiveSubscription>,
    events_tx: mpsc::Sender<WebSubEvent>,
    events_rx: mpsc::Receiver<WebSubEvent>,
}

impl WebSubManager {
    /// Builds a [`WebSubManager`] when `continuous` is true and
    /// `crawl.syndication.websub.mode` is `auto` or `on`; returns `None` when
    /// `off` or on batch crawls so they pay zero overhead.
    pub(crate) fn of(
        continuous: bool,
        resolved: &Resolved,
        registry: Arc<WebSubRegistry>,
    ) -> Option<Box<Self>> {
        if !continuous {
            return None;
        }
        let mode = WebSubMode::from_setting(resolved.get::<&str>(&CRAWL_SYNDICATION_WEBSUB_MODE));
        if mode == WebSubMode::Off {
            return None;
        }
        let poll_factor = resolved
            .value(&CRAWL_SYNDICATION_WEBSUB_POLL_FACTOR)
            .as_u64()
            .filter(|&f| f >= 1)
            .unwrap_or(WEBSUB_DEFAULT_POLL_FACTOR);
        let public_url = resolved
            .get::<Option<&str>>(&HTTP_LISTENER_PUBLIC_URL)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.trim_end_matches('/').to_owned());
        let (events_tx, events_rx) = mpsc::channel(256);
        Some(Box::new(Self {
            mode,
            poll_factor,
            public_url,
            registry,
            subscriptions: BTreeMap::new(),
            events_tx,
            events_rx,
        }))
    }

    /// Emits `websub_listener_unavailable` when started in `auto` mode without
    /// a public listener address (issue 1880).
    pub(crate) async fn warn_if_auto_without_listener(&self, run: &CrawlRun) {
        if self.mode != WebSubMode::Auto || self.public_url.is_some() {
            return;
        }
        let _ = run
            .warnings
            .warn_once_deferred(RunWarning {
                code: WEBSUB_LISTENER_UNAVAILABLE.to_owned(),
                message: "`crawl.syndication.websub.mode: auto` started without `http_listener.public_url`; syndication sources will poll until a public HTTP listener address is configured.".to_owned(),
                sessions: Vec::new(),
                folder: None,
            })
            .await;
    }

    /// Returns the `poll_factor` to apply to `topic`'s next revisit interval
    /// when `topic` has a verified `WebSub` subscription; `None` otherwise.
    #[must_use]
    pub(crate) fn poll_factor_for(&self, topic: &str) -> Option<u64> {
        self.subscriptions
            .get(topic)
            .filter(|sub| sub.verified)
            .map(|_| self.poll_factor)
    }

    /// Handles a discovered `WebSub` `hub` for a syndication source (`work_item`,
    /// `topic`): refuses private-address hubs with a warning, or registers a
    /// per-subscription secret and sends a `POST` subscription request.
    pub(crate) async fn on_hub_discovered(
        &mut self,
        run: &CrawlRun,
        http: Option<Arc<HttpTier>>,
        work_item: &str,
        topic: &str,
        hub: Url,
    ) {
        let Some(public_url) = self.public_url.as_deref() else {
            return;
        };
        if is_private_hub_url(&hub) {
            let _ = run
                .warnings
                .warn_once_deferred(RunWarning {
                    code: WEBSUB_PRIVATE_HUB.to_owned(),
                    message: format!(
                        "Refused WebSub hub `{hub}` for `{topic}` because it points at a private address."
                    ),
                    sessions: Vec::new(),
                    folder: None,
                })
                .await;
            return;
        }
        if self.subscriptions.contains_key(topic) {
            return;
        }
        let secret = generate_secret();
        let (guard, _verified_rx) =
            self.registry
                .register(topic.to_owned(), secret.clone(), self.events_tx.clone());
        let callback_url = format!("{public_url}{WEBSUB_PATH}/{}", guard.id());
        let form = encode_subscribe_form(&callback_url, topic, &secret, DEFAULT_LEASE_SECONDS);
        self.subscriptions.insert(
            topic.to_owned(),
            ActiveSubscription {
                work_item: work_item.to_owned(),
                hub: hub.clone(),
                _guard: guard,
                callback_url,
                secret,
                verified: false,
                lease_ms: DEFAULT_LEASE_SECONDS * 1_000,
                lease_expires_at_ms: None,
                renewal_in_flight: false,
            },
        );
        spawn_subscribe(run, http, hub, form);
    }

    /// Awaits the next [`WebSubEvent`] from the HTTP listener's callback
    /// registry.
    pub(crate) async fn next_event(&mut self) -> Option<WebSubEvent> {
        self.events_rx.recv().await
    }

    /// Processes one [`WebSubEvent`], returning `Some(work_item)` when a
    /// verified push should bring that source's next read forward.
    pub(crate) async fn handle_event(
        &mut self,
        run: &CrawlRun,
        event: WebSubEvent,
        now_ms: u64,
    ) -> Option<String> {
        match event {
            WebSubEvent::Verified {
                topic,
                lease_seconds,
            } => {
                if let Some(sub) = self.subscriptions.get_mut(&topic) {
                    sub.verified = true;
                    sub.renewal_in_flight = false;
                    let lease_ms = lease_seconds
                        .unwrap_or(DEFAULT_LEASE_SECONDS)
                        .saturating_mul(1_000)
                        .max(1_000);
                    sub.lease_ms = lease_ms;
                    sub.lease_expires_at_ms = Some(now_ms.saturating_add(lease_ms));
                }
                None
            }
            WebSubEvent::Push { topic } => self
                .subscriptions
                .get(&topic)
                .map(|sub| sub.work_item.clone()),
            WebSubEvent::BadSignature { topic } => {
                let _ = run
                    .warnings
                    .warn(RunWarning {
                        code: WEBSUB_BAD_SIGNATURE.to_owned(),
                        message: format!(
                            "Ignored WebSub delivery for `{topic}` with an invalid X-Hub-Signature."
                        ),
                        sessions: Vec::new(),
                        folder: None,
                    })
                    .await;
                None
            }
        }
    }

    /// Renews any verified `WebSub` subscription whose lease is nearing expiry.
    pub(crate) fn renew_expiring(
        &mut self,
        run: &CrawlRun,
        http: Option<&Arc<HttpTier>>,
        now_ms: u64,
    ) {
        let Some(http) = http else {
            return;
        };
        for (topic, sub) in &mut self.subscriptions {
            if !sub.verified || sub.renewal_in_flight {
                continue;
            }
            let Some(expires_at) = sub.lease_expires_at_ms else {
                continue;
            };
            let lead = (sub.lease_ms / 5)
                .max(MIN_RENEWAL_LEAD_MS)
                .min(sub.lease_ms / 2);
            if now_ms.saturating_add(lead) >= expires_at {
                sub.renewal_in_flight = true;
                let form = encode_subscribe_form(
                    &sub.callback_url,
                    topic,
                    &sub.secret,
                    DEFAULT_LEASE_SECONDS,
                );
                spawn_subscribe(run, Some(Arc::clone(http)), sub.hub.clone(), form);
            }
        }
    }

    /// Earliest renewal wake timestamp (in epoch ms) among verified
    /// subscriptions, so an idle crawl wakes in time to renew leases.
    #[must_use]
    pub(crate) fn next_renewal_at_ms(&self) -> Option<u64> {
        self.subscriptions
            .values()
            .filter(|sub| sub.verified && !sub.renewal_in_flight)
            .filter_map(|sub| {
                let expires_at = sub.lease_expires_at_ms?;
                let lead = (sub.lease_ms / 5)
                    .max(MIN_RENEWAL_LEAD_MS)
                    .min(sub.lease_ms / 2);
                Some(expires_at.saturating_sub(lead))
            })
            .min()
    }
}

fn spawn_subscribe(run: &CrawlRun, http: Option<Arc<HttpTier>>, hub: Url, form: Vec<u8>) {
    let Some(http) = http else {
        return;
    };
    let clock = run.identity.clock();
    let run_id = run.identity.id().clone();
    run.identity.spawn(async move {
        if let Err(error) = http.websub_subscribe(&hub, form, &clock).await {
            tracing::warn!(%run_id, %hub, "{error}");
        }
    });
}
