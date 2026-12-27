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
use goodfetch_protocol::foxhound::report::{
    WEBSUB_BAD_SIGNATURE, WEBSUB_LEASE_LAPSED, WEBSUB_LISTENER_UNAVAILABLE, WEBSUB_PRIVATE_HUB,
};
use goodfetch_protocol::http_listener::{PUBLIC_URL, WEBSUB_PATH};
use goodfetch_protocol::run::RunWarning;
use tokio::sync::mpsc;

use crate::crawl_run::CrawlRun;

/// Default requested `WebSub` lease duration in seconds (24 hours).
const DEFAULT_LEASE_SECONDS: u64 = 86_400;

/// Minimum remaining lease time before renewing (60 seconds).
const MIN_RENEWAL_LEAD_MS: u64 = 60_000;

/// Minimum wait before retrying a failed or unverified `WebSub` subscribe or
/// lease-renewal `POST` (60 seconds).
const SUBSCRIBE_RETRY_BACKOFF_MS: u64 = 60_000;

struct ActiveSubscription {
    work_item: String,
    hub: Url,
    _guard: SubscriptionGuard,
    callback_url: String,
    secret: SecretString,
    verified: bool,
    initial_failed: bool,
    subscribe_attempted_at_ms: u64,
    lease_ms: u64,
    lease_expires_at_ms: Option<u64>,
    renewal_in_flight: bool,
    renewal_attempted_at_ms: Option<u64>,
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
    failed_tx: mpsc::Sender<String>,
    failed_rx: mpsc::Receiver<String>,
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
            .get::<Option<&str>>(&PUBLIC_URL)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.trim_end_matches('/').to_owned());
        let (events_tx, events_rx) = mpsc::channel(256);
        let (failed_tx, failed_rx) = mpsc::channel(256);
        Some(Box::new(Self {
            mode,
            poll_factor,
            public_url,
            registry,
            subscriptions: BTreeMap::new(),
            events_tx,
            events_rx,
            failed_tx,
            failed_rx,
        }))
    }

    /// Emits `websub_listener_unavailable` when started in `auto` mode without
    /// a public listener address (issue 1880).
    pub(crate) async fn warn_if_auto_without_listener(&self, run: &CrawlRun) {
        if self.mode != WebSubMode::Auto || self.public_url.is_some() {
            return;
        }
        let _ = run
            .warnings()
            .warn_once_deferred(RunWarning {
                code: WEBSUB_LISTENER_UNAVAILABLE.to_owned(),
                message: "`crawl.syndication.websub.mode: auto` started without `http_listener.public_url`; syndication sources will poll until a public HTTP listener address is configured.".to_owned(),
                sessions: Vec::new(),
                folder: None,
                path: None,
                details: None,
            })
            .await;
    }

    /// Drains any failed outbound subscribe/renewal notifications so retries
    /// are unblocked without waiting indefinitely on `renewal_in_flight`.
    fn drain_failed_subscribes(&mut self) {
        while let Ok(topic) = self.failed_rx.try_recv() {
            if let Some(sub) = self.subscriptions.get_mut(&topic) {
                if sub.verified {
                    sub.renewal_in_flight = false;
                } else {
                    sub.initial_failed = true;
                }
            }
        }
    }

    /// Keep a hub available for retries until the subscription is verified.
    /// Only a live lease slows the next scheduled poll (ADR 0139).
    pub(super) fn subscription_for(
        &self,
        topic: &str,
        now_ms: u64,
    ) -> Option<crate::attempt_outcome::FeedSubscription> {
        use crate::attempt_outcome::FeedSubscription;
        let sub = self.subscriptions.get(topic)?;
        Some(
            if sub.verified
                && sub
                    .lease_expires_at_ms
                    .is_some_and(|expiry| now_ms < expiry)
            {
                FeedSubscription::Verified {
                    poll_factor: self.poll_factor,
                }
            } else {
                FeedSubscription::Pending {
                    hub: sub.hub.clone(),
                }
            },
        )
    }

    /// Handles a discovered `WebSub` `hub` for a syndication source (`work_item`,
    /// `topic`): refuses private-address hubs with a warning, or registers a
    /// per-subscription secret and sends a `POST` subscription request (retrying
    /// if a prior unverified subscribe failed or timed out).
    pub(crate) async fn on_hub_discovered(
        &mut self,
        run: &CrawlRun,
        http: Option<Arc<HttpTier>>,
        work_item: &str,
        topic: &str,
        hub: Url,
        now_ms: u64,
    ) {
        self.drain_failed_subscribes();
        let Some(public_url) = self.public_url.as_deref() else {
            return;
        };
        if is_private_hub_url(&hub) {
            let _ = run
                .warnings()
                .warn_once_deferred(RunWarning {
                    code: WEBSUB_PRIVATE_HUB.to_owned(),
                    message: format!(
                        "Refused WebSub hub `{}` for `{topic}` because it points at a private address.",
                        hub.origin().ascii_serialization()
                    ),
                    sessions: Vec::new(),
                    folder: None,
                    path: None,
                    details: None,
                })
                .await;
            return;
        }
        if let Some(existing) = self.subscriptions.get_mut(topic) {
            if existing.verified {
                return;
            }
            let backoff_elapsed = now_ms.saturating_sub(existing.subscribe_attempted_at_ms)
                >= SUBSCRIBE_RETRY_BACKOFF_MS;
            if !existing.initial_failed && !backoff_elapsed {
                return;
            }
            existing.hub = hub.clone();
            existing.initial_failed = false;
            existing.subscribe_attempted_at_ms = now_ms;
            let form = encode_subscribe_form(
                &existing.callback_url,
                topic,
                &existing.secret,
                DEFAULT_LEASE_SECONDS,
            );
            spawn_subscribe(
                run,
                http,
                hub,
                form,
                topic.to_owned(),
                self.failed_tx.clone(),
            );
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
                initial_failed: false,
                subscribe_attempted_at_ms: now_ms,
                lease_ms: DEFAULT_LEASE_SECONDS * 1_000,
                lease_expires_at_ms: None,
                renewal_in_flight: false,
                renewal_attempted_at_ms: None,
            },
        );
        spawn_subscribe(
            run,
            http,
            hub,
            form,
            topic.to_owned(),
            self.failed_tx.clone(),
        );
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
                    sub.initial_failed = false;
                    sub.renewal_in_flight = false;
                    sub.renewal_attempted_at_ms = None;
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
                    .warnings()
                    .warn_once_deferred(RunWarning {
                        code: WEBSUB_BAD_SIGNATURE.to_owned(),
                        message: format!(
                            "Ignored WebSub delivery for `{topic}` with an invalid X-Hub-Signature."
                        ),
                        sessions: Vec::new(),
                        folder: None,
                        path: None,
                        details: None,
                    })
                    .await;
                None
            }
        }
    }

    /// Checks for lapsed `WebSub` leases (clearing `verified`, restoring normal
    /// polling, and recording `websub_lease_lapsed`) and renews any verified
    /// subscription whose lease is nearing expiry.
    pub(crate) async fn renew_expiring(
        &mut self,
        run: &CrawlRun,
        http: Option<&Arc<HttpTier>>,
        now_ms: u64,
    ) {
        self.drain_failed_subscribes();
        let mut lapsed = Vec::new();
        for (topic, sub) in &mut self.subscriptions {
            if !sub.verified {
                continue;
            }
            let Some(expires_at) = sub.lease_expires_at_ms else {
                continue;
            };
            if now_ms >= expires_at {
                sub.verified = false;
                sub.initial_failed = true;
                sub.renewal_in_flight = false;
                sub.renewal_attempted_at_ms = None;
                sub.lease_expires_at_ms = None;
                lapsed.push(topic.clone());
                continue;
            }
            let Some(http) = http else {
                continue;
            };
            let lead = (sub.lease_ms / 5)
                .max(MIN_RENEWAL_LEAD_MS)
                .min(sub.lease_ms / 2);
            if now_ms.saturating_add(lead) < expires_at {
                continue;
            }
            let ready_to_attempt = match (sub.renewal_in_flight, sub.renewal_attempted_at_ms) {
                (false, None) => true,
                (_, Some(attempted)) => {
                    now_ms.saturating_sub(attempted) >= SUBSCRIBE_RETRY_BACKOFF_MS
                }
                (true, None) => false,
            };
            if ready_to_attempt {
                sub.renewal_in_flight = true;
                sub.renewal_attempted_at_ms = Some(now_ms);
                let form = encode_subscribe_form(
                    &sub.callback_url,
                    topic,
                    &sub.secret,
                    DEFAULT_LEASE_SECONDS,
                );
                spawn_subscribe(
                    run,
                    Some(Arc::clone(http)),
                    sub.hub.clone(),
                    form,
                    topic.clone(),
                    self.failed_tx.clone(),
                );
            }
        }
        for topic in lapsed {
            let _ = run
                .warnings()
                .warn_once_deferred(RunWarning {
                    code: WEBSUB_LEASE_LAPSED.to_owned(),
                    message: format!(
                        "WebSub lease for `{topic}` expired before renewal was verified; restored normal syndication polling."
                    ),
                    sessions: Vec::new(),
                    folder: None,
                    path: None,
                    details: None,
                })
                .await;
        }
    }

    /// Earliest renewal or expiry wake timestamp (in epoch ms) among verified
    /// subscriptions, so an idle crawl wakes in time to renew leases or detect
    /// a lapsed lease.
    #[must_use]
    pub(crate) fn next_renewal_at_ms(&self) -> Option<u64> {
        self.subscriptions
            .values()
            .filter(|sub| sub.verified)
            .filter_map(|sub| {
                let expires_at = sub.lease_expires_at_ms?;
                if sub.renewal_in_flight {
                    return Some(sub.renewal_attempted_at_ms.map_or(expires_at, |attempted| {
                        expires_at.min(attempted.saturating_add(SUBSCRIBE_RETRY_BACKOFF_MS))
                    }));
                }
                let lead = (sub.lease_ms / 5)
                    .max(MIN_RENEWAL_LEAD_MS)
                    .min(sub.lease_ms / 2);
                let renew_at = expires_at.saturating_sub(lead);
                let wake_at = match sub.renewal_attempted_at_ms {
                    Some(attempted) => renew_at
                        .max(attempted.saturating_add(SUBSCRIBE_RETRY_BACKOFF_MS))
                        .min(expires_at),
                    None => renew_at,
                };
                Some(wake_at)
            })
            .min()
    }
}

fn spawn_subscribe(
    run: &CrawlRun,
    http: Option<Arc<HttpTier>>,
    hub: Url,
    form: Vec<u8>,
    topic: String,
    failed_tx: mpsc::Sender<String>,
) {
    let Some(http) = http else {
        let _ = failed_tx.try_send(topic);
        return;
    };
    let clock = run.identity().clock();
    let run_id = run.identity().id().clone();
    run.identity().spawn(async move {
        if let Err(error) = http.websub_subscribe(&hub, form, &clock).await {
            let hub_origin = hub.origin().ascii_serialization();
            tracing::warn!(%run_id, %hub_origin, "{error}");
            let _ = failed_tx.try_send(topic);
        }
    });
}
