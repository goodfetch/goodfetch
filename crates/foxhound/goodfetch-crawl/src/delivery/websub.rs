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
    SecretString, SubscriptionGuard, WebSubEvent, WebSubEventKind, WebSubRegistry,
    encode_subscribe_form, generate_secret, is_private_hub_url,
};
use goodfetch_fetch_tier::HttpTier;
use goodfetch_frontier::Url;
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_CONTINUOUS, CRAWL_SYNDICATION_WEBSUB_MODE, CRAWL_SYNDICATION_WEBSUB_POLL_FACTOR,
    WEBSUB_DEFAULT_POLL_FACTOR, WEBSUB_LISTENER_REQUIRED, WebSubMode,
};
use goodfetch_protocol::foxhound::report::{
    WEBSUB_BAD_SIGNATURE, WEBSUB_LEASE_LAPSED, WEBSUB_LISTENER_UNAVAILABLE, WEBSUB_PRIVATE_HUB,
};
use goodfetch_protocol::http_listener::{PUBLIC_URL, WEBSUB_PATH};
use goodfetch_protocol::run::RunWarning;
use tokio::sync::mpsc;

use crate::attempt_outcome::{FeedSubscription, HubUpdate};
use crate::crawl_run::CrawlRun;

/// Default requested `WebSub` lease duration in seconds (24 hours).
const DEFAULT_LEASE_SECONDS: u64 = 86_400;

/// Minimum remaining lease time before renewing (60 seconds).
const MIN_RENEWAL_LEAD_MS: u64 = 60_000;

/// Give a hub time to verify a pending request. An explicit failure allows
/// another attempt on the next feed read.
const SUBSCRIBE_RETRY_BACKOFF_MS: u64 = 60_000;

enum Lease {
    Pending {
        retry_at_ms: u64,
    },
    Verified {
        renew_at_ms: u64,
        expires_at_ms: u64,
    },
}

impl Lease {
    fn verified(now_ms: u64, seconds: Option<u64>) -> Self {
        let duration = seconds
            .unwrap_or(DEFAULT_LEASE_SECONDS)
            .saturating_mul(1_000)
            .max(1_000);
        let lead = (duration / 5).max(MIN_RENEWAL_LEAD_MS).min(duration / 2);
        let expires_at_ms = now_ms.saturating_add(duration);
        Self::Verified {
            renew_at_ms: expires_at_ms.saturating_sub(lead),
            expires_at_ms,
        }
    }
}

struct ActiveSubscription {
    work_item: String,
    hub: Url,
    guard: SubscriptionGuard,
    callback_url: String,
    secret: SecretString,
    lease: Lease,
}

struct FailedSubscribe {
    topic: String,
    callback_id: String,
}

impl ActiveSubscription {
    fn subscribe(
        &self,
        run: &CrawlRun,
        http: &Arc<HttpTier>,
        topic: &str,
        failed: &mpsc::Sender<FailedSubscribe>,
    ) {
        let form = encode_subscribe_form(
            &self.callback_url,
            topic,
            &self.secret,
            DEFAULT_LEASE_SECONDS,
        );
        let hub = self.hub.clone();
        let http = Arc::clone(http);
        let failed = failed.clone();
        let attempt = FailedSubscribe {
            topic: topic.to_owned(),
            callback_id: self.guard.id().to_owned(),
        };
        let clock = run.identity().clock();
        let run_id = run.identity().id().clone();
        run.identity().spawn(async move {
            if let Err(error) = http.websub_subscribe(&hub, form, &clock).await {
                let hub_origin = hub.origin().ascii_serialization();
                tracing::warn!(%run_id, %hub_origin, "{error}");
                let _ = failed.try_send(attempt);
            }
        });
    }
}

fn subscription_mode(continuous: bool, resolved: &Resolved) -> WebSubMode {
    if continuous {
        WebSubMode::from_setting(resolved.get::<&str>(&CRAWL_SYNDICATION_WEBSUB_MODE))
    } else {
        WebSubMode::Off
    }
}

fn listener_url(resolved: &Resolved) -> Option<&str> {
    resolved
        .get::<Option<&str>>(&PUBLIC_URL)
        .map(|value| value.trim().trim_end_matches('/'))
        .filter(|value| !value.is_empty())
}

pub(crate) fn check_websub_listener(
    resolved: &Resolved,
) -> Result<(), goodfetch_engine::CallError> {
    if subscription_mode(resolved.get::<bool>(&CRAWL_CONTINUOUS), resolved) == WebSubMode::On
        && listener_url(resolved).is_none()
    {
        return Err(goodfetch_engine::CallError::new(
            &WEBSUB_LISTENER_REQUIRED,
            "`crawl.syndication.websub.mode: on` requires a public HTTP listener address (`http_listener.public_url`)",
            &serde_json::json!({}),
        ));
    }
    Ok(())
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
    failed_tx: mpsc::Sender<FailedSubscribe>,
    failed_rx: mpsc::Receiver<FailedSubscribe>,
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
        let mode = subscription_mode(continuous, resolved);
        if mode == WebSubMode::Off {
            return None;
        }
        let poll_factor = resolved
            .value(&CRAWL_SYNDICATION_WEBSUB_POLL_FACTOR)
            .as_u64()
            .filter(|&f| f >= 1)
            .unwrap_or(WEBSUB_DEFAULT_POLL_FACTOR);
        let public_url = listener_url(resolved).map(str::to_owned);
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

    fn current(&mut self, topic: &str, callback_id: &str) -> Option<&mut ActiveSubscription> {
        self.subscriptions
            .get_mut(topic)
            .filter(|sub| sub.guard.id() == callback_id)
    }

    fn drain_failed_subscribes(&mut self) {
        while let Ok(failed) = self.failed_rx.try_recv() {
            if let Some(sub) = self.current(&failed.topic, &failed.callback_id)
                && let Lease::Pending { retry_at_ms } = &mut sub.lease
            {
                *retry_at_ms = 0;
            }
        }
    }

    /// The listener can slow a poll only while its lease on this hub is valid.
    pub(super) fn subscription_for(&self, topic: &str, now_ms: u64) -> Option<FeedSubscription> {
        let sub = self.subscriptions.get(topic)?;
        let verified =
            matches!(sub.lease, Lease::Verified { expires_at_ms, .. } if now_ms < expires_at_ms);
        Some(FeedSubscription {
            hub: sub.hub.clone(),
            poll_factor: verified.then_some(self.poll_factor),
        })
    }

    /// Dropping the old guard retires the callback before another hub can
    /// receive a new one. Only the same subscription reuses its secret.
    pub(crate) async fn on_hub_update(
        &mut self,
        run: &CrawlRun,
        http: Option<&Arc<HttpTier>>,
        work_item: &str,
        topic: &str,
        update: HubUpdate,
        now_ms: u64,
    ) {
        self.drain_failed_subscribes();
        let HubUpdate::Announced(hub) = update else {
            self.subscriptions.remove(topic);
            return;
        };
        if self
            .subscriptions
            .get(topic)
            .is_some_and(|sub| sub.hub != hub || sub.work_item != work_item)
        {
            self.subscriptions.remove(topic);
        }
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
        let Some(http) = http else {
            return;
        };
        let sub = self
            .subscriptions
            .entry(topic.to_owned())
            .or_insert_with(|| {
                let secret = generate_secret();
                let guard = self.registry.register(
                    topic.to_owned(),
                    secret.clone(),
                    self.events_tx.clone(),
                );
                let callback_url = format!("{public_url}{WEBSUB_PATH}/{}", guard.id());
                ActiveSubscription {
                    work_item: work_item.to_owned(),
                    hub,
                    guard,
                    callback_url,
                    secret,
                    lease: Lease::Pending { retry_at_ms: 0 },
                }
            });
        if let Lease::Pending { retry_at_ms } = &mut sub.lease
            && now_ms >= *retry_at_ms
        {
            *retry_at_ms = now_ms.saturating_add(SUBSCRIBE_RETRY_BACKOFF_MS);
            sub.subscribe(run, http, topic, &self.failed_tx);
        }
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
        let WebSubEvent {
            topic,
            callback_id,
            kind,
        } = event;
        let sub = self.current(&topic, &callback_id)?;
        match kind {
            WebSubEventKind::Verified { lease_seconds } => {
                sub.lease = Lease::verified(now_ms, lease_seconds);
                None
            }
            WebSubEventKind::Push => Some(sub.work_item.clone()),
            WebSubEventKind::BadSignature => {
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

    /// An expired lease restores ordinary polling until the hub verifies again.
    pub(crate) async fn renew_expiring(
        &mut self,
        run: &CrawlRun,
        http: Option<&Arc<HttpTier>>,
        now_ms: u64,
    ) {
        self.drain_failed_subscribes();
        let mut lapsed = Vec::new();
        for (topic, sub) in &mut self.subscriptions {
            let Lease::Verified {
                renew_at_ms,
                expires_at_ms,
            } = sub.lease
            else {
                continue;
            };
            if now_ms >= expires_at_ms {
                sub.lease = Lease::Pending { retry_at_ms: 0 };
                lapsed.push(topic.clone());
            } else if let Some(http) = http
                && now_ms >= renew_at_ms
            {
                sub.lease = Lease::Verified {
                    renew_at_ms: now_ms.saturating_add(SUBSCRIBE_RETRY_BACKOFF_MS),
                    expires_at_ms,
                };
                sub.subscribe(run, http, topic, &self.failed_tx);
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
            .filter_map(|sub| match sub.lease {
                Lease::Pending { .. } => None,
                Lease::Verified {
                    renew_at_ms,
                    expires_at_ms,
                } => Some(renew_at_ms.min(expires_at_ms)),
            })
            .min()
    }
}
