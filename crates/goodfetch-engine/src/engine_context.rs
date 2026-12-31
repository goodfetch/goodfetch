//! What one engine's Runs and handlers are given, built once at its start
//! (ADR 0059): the Goodfetch home, the clock, the engine's settings, the
//! user's Audit log, known-certificates store, Usage ledger, Run index and
//! Response cache, where their blocking work runs, the engine's "Needs
//! you", its sandbox probe and the person a single-user install acts for. The engine builds it beside its
//! Run registry and hands it down: to the registry, to each Connection's
//! calls and to its listeners, so no module reaches these values through the
//! Runs.
//!
//! Size: one concern, the engine's shared per-instance handles held behind
//! `Arc<Held>` so every handler, listener and Run shares one context without
//! cyclic ownership; host environment parsing lives in `host_env` and Daemon
//! group/peering interfaces live in `group`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use goodfetch_confinement::deny_list::Places;
use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::catalog::{Operation, Product};
use goodfetch_protocol::connection::{Form, ProductVersion, Surface};
use goodfetch_protocol::group::ErasureTarget;
use goodfetch_protocol::needs_you::{NeedsYouList, NeedsYouListParams};
use goodfetch_protocol::notifications::NotificationEvent;
use goodfetch_protocol::response_cache::{CACHE_MODE, CacheMode};
use goodfetch_protocol::response_limits::NETWORK_MAX_DECOMPRESSION_RATIO;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::schedule::ScheduleId;
use jiff::Timestamp;
use serde_json::Value;

use crate::audit::AuditLog;
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::control_state::ControlStateRegistry;
use crate::endpoint::Refusals;
use crate::entropy::Entropy;
use crate::events::Events;
use crate::governor::Governor;
use crate::home::Home;
use crate::known_certificates::KnownCertificates;
use crate::lease::AttachLeaseHost;
use crate::ledger::Ledger;
use crate::mask::Masks;
use crate::metrics::Metrics;
use crate::needs_you::{NeedsYou, NeedsYouError};
use crate::plugin_provenance::AttestationTrustRoot;
use crate::plugin_shim::PluginShim;
use crate::response_cache::{Bounds, ResponseCache, ResponseSource};
use crate::response_recording::{Recordings, Replayed};
use crate::run_index::RunIndex;
use crate::sandbox_probe::SandboxProbe;
use crate::saved_identities::SavedIdentityStore;
use crate::secrets::DriverSlot;
use crate::settings::{Resolved, Settings};
use crate::signed_set::TrustRoot;
use crate::sync::{AtomicBool, AtomicU64, Mutex};
use crate::tasks::TaskOwner;
use crate::user_store::{UserStore, UserStoreKind};
use crate::websub::WebSubRegistry;

mod group;
mod host_env;
mod notification_rate_limit;

pub use group::{
    AdoptHookOutcome, AdoptPeerClient, GroupHostHandles, GroupMembershipContext,
    GroupMembershipHook, GroupPeer, LocalRunCoordinator, PeerExtensionAnswer, PeerExtensionContext,
    PeerExtensionHandler, ResumePurpose, RunAdoptHook,
};
pub(crate) use group::{
    ErasureBroadcaster, EventsRoute, ForwardedCall, ForwardedEvent, ForwardedEventsFuture,
    GroupRemovalSummary, GroupRouter, LiveViewRelay, LiveViewRoute, LocalDispatcher,
    PeerLinkControl, RoutedCall,
};
pub use host_env::BrowserRoots;
pub(crate) use host_env::{HostZone, has_display, host_lang, os_user, places};
pub use notification_rate_limit::NotificationTurns;

/// Who a Connection acts for: the OS user on a single-user install (ADR
/// 0102), and the partition of the user's stores it reads and writes.
pub const CALLER: &str = "os_user";

/// A Notification emitted by the engine for delivery through configured
/// `notifications.channels` (ADRs 0027, 0041 and 0087).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineNotification {
    /// Deterministic, Standard Webhooks-safe event ID.
    pub event_id: String,
    /// The Notification event name (such as `limit_threshold`).
    pub event: NotificationEvent,
    /// The Run it concerns, if any.
    pub run_id: Option<RunId>,
    /// The Schedule it concerns, if any.
    pub schedule_id: Option<ScheduleId>,
    /// The Product whose engine raised it.
    pub product: Product,
    /// One-line English title.
    pub title: String,
    /// English message body.
    pub text: String,
    /// Optional follow-up URL.
    pub link: Option<String>,
    /// When the event occurred.
    pub occurred_at: SystemTime,
}

/// Visual frame and DOM snapshot captured on the CDP side for a Run's active
/// page when an Effect opens or closes (ADR 0031, ADR 0145).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapturedTracePage {
    /// Active page ID that was captured, if any.
    pub page_id: Option<String>,
    /// Active page URL at capture time, if any.
    pub url: Option<String>,
    /// Base64-encoded JPEG frame bytes, if captured.
    pub frame_jpeg_base64: Option<String>,
    /// UTF-8 JSON bytes of `DOMSnapshot.captureSnapshot`, if captured.
    pub dom_snapshot_json: Option<Vec<u8>>,
}

/// Contribution-registered hook capturing a Run's active browser page frame
/// and `DOMSnapshot.captureSnapshot` on the CDP side for declared Effects
/// without `goodfetch-engine` naming `goodfetch-page` or CDP types (ADRs 0031,
/// 0087 and 0145).
pub trait TracePageCapturer: Send + Sync {
    /// Captures the frame and DOM snapshot of an active page belonging to
    /// `run_id`, returning `None` when `run_id` has no open browser page.
    fn capture_for_run(
        &self,
        run_id: RunId,
    ) -> Pin<Box<dyn Future<Output = Option<CapturedTracePage>> + Send>>;
}

/// Delivers engine-emitted Notifications through configured
/// `notifications.channels` (ADRs 0027, 0087 and 0129): implemented by
/// `goodfetch-notification` and passed into the composition root.
pub trait NotificationDispatcher: Send + Sync {
    /// Dispatches `notification` through matching configured channels. Returns
    /// `true` when every matching configured channel delivered (or when no
    /// channel is configured for the event), and `false` when a matching
    /// channel failed delivery so the caller leaves it unsent.
    fn dispatch(
        &self,
        context: EngineContext,
        notification: EngineNotification,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>>;
}

/// What sends the calls its major's Daemon keeps, such as `schedule.*`
/// (spec 589), from an Attached engine to that Daemon, starting it when
/// none runs: the forward module's, which this module cannot name.
pub(crate) trait ToTheDaemon: Send + Sync {
    /// Sends `operation` with `params` to the Daemon as a Client of the
    /// `client`'s surface and form would, running the Daemon's start on
    /// `owner`'s blocking threads, and answers the Daemon's result or
    /// failure.
    fn forward(
        &self,
        owner: Arc<TaskOwner>,
        operation: &'static Operation,
        params: Value,
        client: (Surface, Form),
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>>;
}

/// What the engine knows of its host beside its stores: the person it
/// acts for, its time zone, the stream its handlers draw from and the
/// person's folders a Plugin's confinement denies.
pub(crate) struct Host {
    /// The Product whose engine runs.
    pub(crate) product: Product,
    /// The OS user's name ([`os_user`]).
    pub(crate) person: String,
    /// The host's time zone ([`HostZone`]).
    pub(crate) zone: HostZone,
    /// The host's `LANG` environment variable ([`host_lang`]).
    pub(crate) lang: Option<String>,
    /// Browser data and installation roots from the engine's environment.
    pub(crate) browser_roots: BrowserRoots,
    /// Whether the host names a display server ([`has_display`]).
    pub(crate) display: bool,
    /// The handlers' own stream of the engine's entropy.
    pub(crate) entropy: Entropy,
    /// The person's folders ([`places`]).
    pub(crate) places: Option<Places>,
    /// What forwards the calls the major's Daemon keeps to it: an
    /// Attached engine's that can start its Daemon; none on a Daemon.
    pub(crate) daemon: Option<Arc<dyn ToTheDaemon>>,
    /// The Daemon group control-state store registry (ADR 0055).
    pub(crate) control_stores: Arc<ControlStateRegistry>,
    /// The engine's event stream (ADR 0024).
    pub(crate) events: Events,
    /// The engine's metrics instruments (ADR 0050).
    pub(crate) metrics: Metrics,
    /// The engine's Resource governor (ADR 0040).
    pub(crate) governor: Governor,
    /// Whether a `SIGTERM` drain on this engine classifies as a Kubernetes
    /// `StatefulSet` scale-down removal rather than a restart (ADR 0055).
    pub(crate) sigterm_is_removal: bool,
    /// Snapshot of the engine's injected environment map (ADR 0059).
    pub(crate) environment: BTreeMap<OsString, OsString>,
    /// Contribution-registered peer-link extension handlers (ADR 0087).
    pub(crate) peer_extensions: Arc<BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>>,
    /// Contribution-registered Daemon group membership hooks (ADR 0087).
    pub(crate) group_membership_hooks: Arc<[Arc<dyn GroupMembershipHook>]>,
    /// Contribution-registered local-coordinator Run-ID predicates (ADRs 0054,
    /// 0055 and 0087).
    pub(crate) local_run_coordinators: Arc<[LocalRunCoordinator]>,
    /// Contribution-registered Notification dispatcher (ADRs 0027 and 0087).
    pub(crate) notifier: Option<Arc<dyn NotificationDispatcher>>,
    /// Contribution-registered CDP trace page capturer for declared Effects
    /// (ADRs 0031, 0087 and 0145).
    pub(crate) trace_page_capturer: Option<Arc<dyn TracePageCapturer>>,
    /// The engine's Secret-provider driver slot, filled once `Secrets` is built.
    pub(crate) secrets: DriverSlot,
    /// The engine's `WebSub` callback registry shared with the HTTP listener.
    pub(crate) websub: Arc<WebSubRegistry>,
    /// The trust root verifying signed Plugin index updates and offline
    /// imports (bundled in production, injected as a value in tests, ADR 0059).
    pub(crate) plugin_index_trust_root: TrustRoot,
    /// The trust root verifying Plugin artifact provenance attestations
    /// (bundled in production, injected as a value in tests, ADR 0059).
    pub(crate) plugin_attestation_trust_root: AttestationTrustRoot,
    /// Optional isolated installation target for `plugin.setup` (production
    /// uses `SetupTarget::system_for`, tests inject temporary paths, ADR 0059).
    pub(crate) plugin_setup_target: Option<crate::plugin_setup::SetupTarget>,
    /// How this engine locates its `plugin-shim` launcher (current executable
    /// for Attached/Daemon engines; env var or pinned download for linked
    /// Rust engines, ADR 0051, issue 1077).
    pub(crate) plugin_shim: PluginShim,
    /// The engine's Secret masks, shared across its Runs and log writers.
    pub(crate) masks: Masks,
}

/// The user's known-certificates store, Usage ledger, Run index, Response
/// cache, live Response recordings and the contributions' own stores as one
/// engine opens them, and the owner of their blocking work: built once,
/// before the engine's "Needs you", which reads them too.
pub(crate) struct Stores {
    owner: Arc<TaskOwner>,
    known_certificates: KnownCertificates,
    attach_leases: AttachLeaseHost,
    ledger: Ledger,
    run_index: RunIndex,
    saved_identities: SavedIdentityStore,
    response_cache: ResponseCache,
    recordings: Recordings,
    blocking_off: crate::blocking_off::BlockingOffSync,
    /// The contributions' own stores.
    contributed: Vec<UserStore>,
}

impl Stores {
    /// `home`'s stores, as the engine of Product version `version` opens
    /// them through the SQLite VFS named `vfs` (none in production, ADR
    /// 0060), their blocking work under `owner` and the actors that keep
    /// their connections under `connections`, which the engine stops once
    /// its Runs and Connections have, the Response cache's work counted on
    /// `work` and its filesystem sampled by `governor`; with the
    /// contributions' `user_stores` in the major's folder.
    pub(crate) fn of(
        home: &Home,
        version: &ProductVersion,
        vfs: Option<String>,
        (owner, connections): (Arc<TaskOwner>, Arc<TaskOwner>),
        (work, governor, settings): (CountedWork, &Governor, &Settings),
        user_stores: &[&'static UserStoreKind],
    ) -> Self {
        let contributed = user_stores
            .iter()
            .map(|kind| {
                UserStore::open(
                    home.per_major(version).join(kind.file()),
                    kind,
                    vfs.clone(),
                    Arc::clone(&connections),
                )
                .with_settings(settings.clone())
            })
            .collect();
        let cache_folder = home.response_cache(version);
        let response_cache = ResponseCache::of(
            cache_folder.clone(),
            vfs.clone(),
            Arc::clone(&connections),
            work,
        )
        .with_settings(settings.clone())
        .watching(governor.sample(cache_folder), governor.storage());
        Self {
            known_certificates: KnownCertificates::of(home, vfs.clone(), Arc::clone(&connections))
                .with_settings(settings.clone()),
            attach_leases: AttachLeaseHost::owned(owner.state_owner()),
            saved_identities: SavedIdentityStore::of(
                home.saved_identities(version),
                home.saved_identities_lock(version),
                version,
                vfs.clone(),
                Arc::clone(&connections),
            )
            .with_settings(settings.clone())
            .with_response_cache(response_cache.clone(), CALLER),
            response_cache,
            recordings: Recordings::owned(owner.state_owner()),
            blocking_off: crate::blocking_off::BlockingOffSync::default(),
            run_index: RunIndex::of(home.run_index(version), version, vfs.clone(), connections)
                .with_settings(settings.clone()),
            ledger: Ledger::owned(home.usage_ledger(), vfs, owner.state_owner())
                .with_settings(settings.clone()),
            owner,
            contributed,
        }
    }

    /// The known-certificates store.
    pub(crate) fn known_certificates(&self) -> &KnownCertificates {
        &self.known_certificates
    }

    /// The Usage ledger.
    pub(crate) fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// The Run index of the engine's major.
    pub(crate) fn run_index(&self) -> &RunIndex {
        &self.run_index
    }
}

/// What every Run and call of one engine is given beside its own inputs.
/// Clones share its stores, held behind one pointer: each Run holds a copy,
/// and every future holding a Run carries its size.
#[derive(Clone)]
pub struct EngineContext {
    clock: Clock,
    stores: Arc<Stores>,
    sandbox_probe: SandboxProbe,
    refusals: Refusals,
    held: Arc<Held>,
}

/// Callback registered by `goodfetch-page` to receive inbound `POST`s on
/// `code_sources.<name>` webhook paths mounted on the Daemon's HTTP listener
/// when `webhook.listen` is omitted (ADR 0092). Returns `true` when `path`
/// matched a registered webhook path and the payload was accepted.
pub type CodeSourceWebhookHandler =
    Arc<dyn Fn(&str, Option<String>, Option<String>, &[u8]) -> bool + Send + Sync>;

struct HeldPeerLink {
    owner: TaskOwner,
    control: Arc<dyn PeerLinkControl>,
}

/// What an engine's contexts share behind one pointer, which keeps every
/// future that holds a context small (clippy's `large_futures`): its host,
/// and the owner of its Daemon group's peer link while it is in a group.
struct Held {
    home: Home,
    settings: Settings,
    audit: Arc<AuditLog>,
    needs_you: NeedsYou,
    product: Product,
    person: String,
    zone: HostZone,
    lang: Option<String>,
    browser_roots: Arc<BrowserRoots>,
    display: bool,
    entropy: Mutex<Entropy>,
    places: Option<Arc<Places>>,
    daemon: Option<Arc<dyn ToTheDaemon>>,
    peer_link: Mutex<Option<HeldPeerLink>>,
    control_stores: Arc<ControlStateRegistry>,
    events: Events,
    metrics: Metrics,
    governor: Governor,
    sigterm_is_removal: bool,
    environment: BTreeMap<OsString, OsString>,
    erasure: Mutex<Option<Arc<dyn ErasureBroadcaster>>>,
    has_group_router: AtomicBool,
    in_group: Arc<AtomicBool>,
    group_router: Mutex<Option<Arc<dyn GroupRouter>>>,
    group_peer: Mutex<Option<Arc<dyn GroupPeer>>>,
    peer_extensions: Arc<BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>>,
    group_membership_hooks: Arc<[Arc<dyn GroupMembershipHook>]>,
    local_run_coordinators: Arc<[LocalRunCoordinator]>,
    notifier: Option<Arc<dyn NotificationDispatcher>>,
    trace_page_capturer: Option<Arc<dyn TracePageCapturer>>,
    notification_turns: OnceLock<Arc<NotificationTurns>>,
    secrets: DriverSlot,
    local_dispatcher: Mutex<Option<Arc<dyn LocalDispatcher>>>,
    daemon_serves_accounts: AtomicBool,
    daemon_exposed: AtomicBool,
    has_live_view: AtomicBool,
    websub: Arc<WebSubRegistry>,
    plugin_index_trust_root: TrustRoot,
    plugin_attestation_trust_root: AttestationTrustRoot,
    plugin_setup_target: Option<crate::plugin_setup::SetupTarget>,
    plugin_shim: PluginShim,
    masks: Masks,
    http_listener_active: AtomicBool,
    code_source_webhook: Mutex<Option<CodeSourceWebhookHandler>>,
    http_listener_origin: OnceLock<String>,
    run_state_writability_epoch: AtomicU64,
}

impl std::fmt::Debug for EngineContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EngineContext")
            .field("home", &self.held.home)
            .finish_non_exhaustive()
    }
}

impl EngineContext {
    /// The engine at `home` on `clock` under `settings`, recording in
    /// `audit` and its listeners' refusals in `refusals`, with `stores`, its
    /// blocking work under their owner, with `needs_you` and
    /// `sandbox_probe`, acting for `host`'s person, whose folders are its
    /// places.
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one of the engine's own values, built once at its start and held together here"
    )]
    pub(crate) fn new(
        home: Home,
        clock: Clock,
        settings: Settings,
        (audit, refusals): (Arc<AuditLog>, Refusals),
        stores: Stores,
        needs_you: NeedsYou,
        sandbox_probe: SandboxProbe,
        host: Host,
    ) -> Self {
        let Host {
            product,
            person,
            zone,
            lang,
            browser_roots,
            display,
            entropy,
            places,
            daemon,
            control_stores,
            events,
            metrics,
            governor,
            sigterm_is_removal,
            environment,
            peer_extensions,
            group_membership_hooks,
            local_run_coordinators,
            notifier,
            trace_page_capturer,
            secrets,
            websub,
            plugin_index_trust_root,
            plugin_attestation_trust_root,
            plugin_setup_target,
            plugin_shim,
            masks,
        } = host;
        let engine_owner = stores.owner.state_owner();
        Self {
            stores: Arc::new(stores),
            clock,
            sandbox_probe,
            refusals,
            held: Arc::new(Held {
                home,
                settings,
                audit,
                needs_you,
                product,
                person,
                zone,
                lang,
                browser_roots: Arc::new(browser_roots),
                display,
                entropy: Mutex::owned(entropy, engine_owner.clone()),
                places: places.map(Arc::new),
                daemon,
                peer_link: Mutex::owned(None, engine_owner.clone()),
                control_stores,
                events,
                metrics,
                governor,
                sigterm_is_removal,
                environment,
                erasure: Mutex::owned(None, engine_owner.clone()),
                has_group_router: AtomicBool::new(false),
                in_group: Arc::new(AtomicBool::new(false)),
                group_router: Mutex::owned(None, engine_owner.clone()),
                group_peer: Mutex::owned(None, engine_owner.clone()),
                peer_extensions,
                group_membership_hooks,
                local_run_coordinators,
                notifier,
                trace_page_capturer,
                notification_turns: OnceLock::new(),
                secrets,
                local_dispatcher: Mutex::owned(None, engine_owner.clone()),
                daemon_serves_accounts: AtomicBool::new(false),
                daemon_exposed: AtomicBool::new(false),
                has_live_view: AtomicBool::new(false),
                websub,
                plugin_index_trust_root,
                plugin_attestation_trust_root,
                plugin_setup_target,
                plugin_shim,
                masks,
                http_listener_active: AtomicBool::new(false),
                code_source_webhook: Mutex::owned(None, engine_owner),
                http_listener_origin: OnceLock::new(),
                run_state_writability_epoch: AtomicU64::new(0),
            }),
        }
    }

    /// The host's `LANG` environment variable as captured at engine start
    /// (ADR 0059), when set.
    #[must_use]
    pub fn host_lang(&self) -> Option<&str> {
        self.held.lang.as_deref()
    }

    /// The browser roots shared by this engine's blocking browser lookups.
    pub fn browser_roots(&self) -> Arc<BrowserRoots> {
        Arc::clone(&self.held.browser_roots)
    }

    /// The engine's `WebSub` callback registry shared with the HTTP listener
    /// (`/v1/websub/<id>`, ADR 0139, issue 1880).
    pub fn websub(&self) -> &Arc<WebSubRegistry> {
        &self.held.websub
    }

    /// How this engine locates its `plugin-shim` launcher executable (ADR
    /// 0051, issue 1077).
    #[must_use]
    pub(crate) fn plugin_shim(&self) -> &PluginShim {
        &self.held.plugin_shim
    }

    /// The trust root used to verify signed Plugin indexes (bundled with the
    /// release or injected in tests, ADR 0059).
    #[must_use]
    pub fn plugin_index_trust_root(&self) -> &TrustRoot {
        &self.held.plugin_index_trust_root
    }

    /// The trust root used to verify Plugin artifact provenance attestations
    /// (bundled with the release or injected in tests, ADR 0059).
    #[must_use]
    pub fn plugin_attestation_trust_root(&self) -> &AttestationTrustRoot {
        &self.held.plugin_attestation_trust_root
    }

    /// The isolated installation target for `plugin.setup`, when injected by a
    /// test instead of using production system paths (ADR 0059).
    #[must_use]
    pub(crate) fn plugin_setup_target(&self) -> Option<&crate::plugin_setup::SetupTarget> {
        self.held.plugin_setup_target.as_ref()
    }

    /// The Goodfetch home the engine runs in.
    pub fn home(&self) -> &Home {
        &self.held.home
    }

    /// The engine's clock, which a call's wait reads.
    pub fn clock(&self) -> Clock {
        self.clock
    }

    /// Monotonic invalidation epoch for the cached run-state directory
    /// writability probe (`/readyz` and `daemon.health`).
    pub(crate) fn run_state_writability_epoch(&self) -> u64 {
        self.held
            .run_state_writability_epoch
            .load(Ordering::Acquire)
    }

    /// Invalidates the cached run-state directory writability probe so the next
    /// readiness check re-probes the directory immediately after a write or I/O
    /// error without waiting for the cache TTL.
    pub(crate) fn invalidate_run_state_writability(&self) {
        self.held
            .run_state_writability_epoch
            .fetch_add(1, Ordering::Release);
    }

    /// The wall time now, as the Audit log and the Usage ledger record it.
    pub(crate) fn now(&self) -> Timestamp {
        self.clock.timestamp()
    }

    /// The engine's settings, which each Run resolves its own under.
    pub fn settings(&self) -> &Settings {
        &self.held.settings
    }

    /// Derived wait durations from the engine's settings snapshot, loading the
    /// snapshot on first call (ADR 0059, ADR 0140).
    ///
    /// # Cancel safety
    ///
    /// As [`Settings::snapshot`].
    pub async fn waits(&self) -> crate::waits::Waits {
        self.held.settings.waits().await
    }

    /// Derived wait durations from the currently kept settings snapshot without
    /// reading any file (ADR 0059, ADR 0140).
    #[must_use]
    pub fn waits_now(&self) -> crate::waits::Waits {
        self.held.settings.waits_now()
    }

    /// The engine's Secret-provider driver slot, for resolving machine-level
    /// Secret references such as Notification channel URLs and signing keys.
    pub fn secret_driver(&self) -> &DriverSlot {
        &self.held.secrets
    }

    /// The engine's blocking thread pool, for endpoints built from machine
    /// settings such as Notification channels.
    pub fn blocking_threads(&self) -> crate::tasks::BlockingThreads {
        self.stores.owner.blocking_threads()
    }

    /// The turns for each Notification destination, shared by this engine's
    /// dispatcher, Run-end observers and Sink alerts. Record delivery has its
    /// own limits.
    #[must_use]
    pub fn notification_turns(&self) -> Arc<NotificationTurns> {
        Arc::clone(self.held.notification_turns.get_or_init(|| {
            Arc::new(NotificationTurns::owned(
                self.clock(),
                self.owner().state_owner(),
                self.governor(),
            ))
        }))
    }

    /// The Product whose engine runs.
    pub fn product(&self) -> Product {
        self.held.product
    }

    /// Dispatches `notification` through the composition's
    /// [`NotificationDispatcher`], if one is registered. Returns `true` when
    /// delivered (or when no dispatcher is registered).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight delivery attempt to matching
    /// configured channels; channels that already received the request may
    /// still have delivered it, while remaining channels are left unsent.
    pub async fn dispatch_notification(&self, notification: EngineNotification) -> bool {
        let Some(notifier) = self.held.notifier.as_ref().map(Arc::clone) else {
            return true;
        };
        notifier.dispatch(self.clone(), notification).await
    }

    /// Captures the active browser page's visual frame and DOM snapshot for a
    /// declared Effect on `run_id` through the contribution-registered
    /// [`TracePageCapturer`], if any (ADRs 0031, 0087 and 0145).
    pub(crate) async fn capture_trace_page(&self, run_id: RunId) -> Option<CapturedTracePage> {
        let capturer = self.held.trace_page_capturer.as_ref().map(Arc::clone)?;
        capturer.capture_for_run(run_id).await
    }

    /// The user's Audit log, to which the engine records its security
    /// events.
    pub fn audit(&self) -> &AuditLog {
        &self.held.audit
    }

    /// The user's known-certificates store (ADR 0042).
    pub fn known_certificates(&self) -> &KnownCertificates {
        &self.stores.known_certificates
    }

    /// Browser-host-side bridge for lease-bound raw CDP attaches (ADR 0003).
    pub fn attach_leases(&self) -> &AttachLeaseHost {
        &self.stores.attach_leases
    }

    /// The user's Usage ledger (ADR 0041).
    pub(crate) fn ledger(&self) -> &Ledger {
        &self.stores.ledger
    }

    /// The Run index of the engine's major (ADRs 0031 and 0098), where a
    /// Run's consent walls and refetch stops are recorded for "Needs you".
    pub fn run_index(&self) -> &RunIndex {
        &self.stores.run_index
    }

    /// The encrypted per-major Saved identity store shared by both Products
    /// (ADRs 0035 and 0098).
    pub fn saved_identities(&self) -> &SavedIdentityStore {
        &self.stores.saved_identities
    }

    /// The user's Response cache of the engine's major (ADR 0046), under
    /// the catalog's bounds: what the `cache.*` operations, a Run's
    /// discard and `run.erase` count, clear, purge and verify.
    pub fn response_cache(&self) -> &ResponseCache {
        &self.stores.response_cache
    }

    /// Cross-host learned blocking-off domain synchronization handle (ADR 0047).
    pub fn blocking_off(&self) -> &crate::blocking_off::BlockingOffSync {
        &self.stores.blocking_off
    }

    /// Where the responses of a Run whose settings are `settings` come
    /// from (ADR 0046): the one value the fetch transports and the
    /// interception consult, which reads and fills the user's Response
    /// cache of the engine's major unless the Run's `cache.mode` is `off`.
    pub fn response_source(&self, settings: &Resolved) -> ResponseSource {
        let mode = CacheMode::parse(settings.get(&CACHE_MODE)).unwrap_or(CacheMode::Off);
        ResponseSource::of(
            &self.stores.response_cache.bounded(Bounds::of(settings)),
            mode,
        )
        .wall_allowance(crate::response_cache::WallAllowance::of(settings))
    }

    /// As [`EngineContext::response_source`], with `run_id`'s Response
    /// recording attached when the Run replays or records one (ADR 0105).
    pub fn response_source_for(&self, run_id: &RunId, settings: &Resolved) -> ResponseSource {
        let source = self.response_source(settings);
        if let Some(recording) = self.stores.recordings.get(run_id) {
            let strict = self.stores.recordings.is_strict_replaying(run_id);
            let resolve = if strict {
                Arc::new(crate::dns::HostMapping::default())
            } else {
                Arc::new(crate::dns::HostMapping::of(settings))
            };
            source
                .recording(recording)
                .strict_replay(strict)
                .resolve(resolve)
        } else if let Some(recorder) = self.stores.recordings.recorder(run_id) {
            source.capturing(recorder)
        } else {
            source
        }
    }

    /// Creates a [`Recorder`] (`mode: "record"`) for `run_id` using the
    /// engine's masks, clock and entropy (ADR 0105).
    pub fn new_recorder(
        &self,
        path: String,
        run_id: RunId,
        software: String,
        stage_for_attempt: bool,
        write_on_end: bool,
    ) -> Arc<crate::response_recording::Recorder> {
        crate::response_recording::Recorder::new(
            path,
            run_id,
            software,
            self.held.masks.clone(),
            self.clock,
            self.draw_u64(),
            crate::response_recording::RecorderPolicy {
                stage_for_attempt,
                write_on_end,
            },
        )
    }

    /// The live Runs' Response recordings (ADR 0105).
    pub fn recordings(&self) -> &Recordings {
        &self.stores.recordings
    }

    /// Opens and indexes the WARC recording at `path` for replay under
    /// `settings`'s `network.max_decompression_ratio`, using the engine's
    /// Secret masks and blocking threads (ADR 0105).
    ///
    /// # Errors
    ///
    /// `recording_invalid` when the file cannot be read or is not a WARC
    /// recording the engine replays.
    ///
    /// # Cancel safety
    ///
    /// As [`Recordings::open_replay`]'s.
    pub async fn open_replay(
        &self,
        path: &str,
        settings: &Resolved,
    ) -> Result<Replayed, CallError> {
        let ratio = settings.get::<u64>(&NETWORK_MAX_DECOMPRESSION_RATIO);
        self.stores
            .recordings
            .open_replay(path, self.held.masks.clone(), ratio, &self.stores.owner)
            .await
    }

    /// Parses and indexes the WARC bytes `bytes` for replay under `settings`'s
    /// `network.max_decompression_ratio` (ADR 0105).
    ///
    /// # Errors
    ///
    /// `recording_invalid` when `bytes` is not a WARC recording the engine replays.
    ///
    /// # Cancel safety
    ///
    /// As [`Recordings::open_replay_bytes`]'s.
    pub async fn open_replay_bytes(
        &self,
        display: &str,
        bytes: bytes::Bytes,
        settings: &Resolved,
    ) -> Result<Replayed, CallError> {
        let ratio = settings.get::<u64>(&NETWORK_MAX_DECOMPRESSION_RATIO);
        self.stores
            .recordings
            .open_replay_bytes(
                display,
                bytes,
                self.held.masks.clone(),
                ratio,
                &self.stores.owner,
            )
            .await
    }

    /// An empty replay recording bound to the engine's secret masks that
    /// refuses every request with `response_not_recorded` (ADR 0105).
    #[must_use]
    pub fn empty_replay(&self) -> Replayed {
        Replayed::empty(self.held.masks.clone())
    }

    /// Where reads and writes of these stores block, which the Run registry
    /// waits for before it stops; a call outside any Run that blocks, such
    /// as `sink.probe` opening a Sink's destination, blocks there too.
    pub fn owner(&self) -> &Arc<TaskOwner> {
        &self.stores.owner
    }

    /// The starting side of the engine's task owner, for contributions that
    /// start background tasks or tracked blocking reads without stopping the
    /// engine (ADR 0038 and ADR 0145).
    pub fn task_starter(&self) -> &crate::tasks::TaskStarter {
        &self.stores.owner
    }

    /// Reads a page of "Needs you" items (spec #592).
    pub(crate) async fn list_needs_you(
        &self,
        params: NeedsYouListParams,
    ) -> Result<NeedsYouList, NeedsYouError> {
        self.held.needs_you.list(params).await
    }

    /// Dismisses a "Needs you" item when its source allows it (spec #592).
    pub(crate) async fn dismiss_needs_you(&self, item: String) -> Result<bool, NeedsYouError> {
        self.held.needs_you.dismiss(item).await
    }

    /// The engine's sandbox probe, whose answer each browser launch reads.
    pub fn sandbox_probe(&self) -> &SandboxProbe {
        &self.sandbox_probe
    }

    /// The OS user's name, from the engine's environment map: the person
    /// of a single-user install.
    pub fn person(&self) -> &str {
        &self.held.person
    }

    /// The host's time zone, an IANA name resolved lazily on first read from
    /// the engine's environment map ([`HostZone`]).
    pub fn host_zone(&self) -> &str {
        self.held.zone.get()
    }

    /// Whether the engine's environment map names a display server
    /// ([`has_display`]), on which a headful browser shows its window.
    pub fn host_has_display(&self) -> bool {
        self.held.display
    }

    /// What forwards the calls the major's Daemon keeps to it; `None` on
    /// a Daemon and on an engine that cannot start one.
    pub(crate) fn daemon(&self) -> Option<&Arc<dyn ToTheDaemon>> {
        self.held.daemon.as_ref()
    }

    /// Holds `link`, the owner of the tasks of the Daemon group's peer
    /// link, and its typed `control` handle, in place of the one held before,
    /// which it cancels.
    pub(crate) fn hold_peer_link(&self, link: TaskOwner, control: Arc<dyn PeerLinkControl>) {
        let before = self.held.peer_link.lock().replace(HeldPeerLink {
            owner: link,
            control,
        });
        if let Some(before) = before {
            before.owner.cancel();
        }
    }

    /// The typed control handle of the running Daemon group's peer link.
    pub(crate) fn peer_link_control(&self) -> Option<Arc<dyn PeerLinkControl>> {
        self.held
            .peer_link
            .lock()
            .as_ref()
            .map(|held| Arc::clone(&held.control))
    }

    /// Stops the tasks of the Daemon group's peer link, if an owner of them
    /// is held: once this answers, they have ended.
    pub(crate) async fn stop_peer_link(&self) {
        let held = self.held.peer_link.lock().take();
        if let Some(link) = held {
            link.owner.stop().await;
        }
    }

    /// A draw of 64 random bits from the handlers' own stream of the
    /// engine's entropy (ADR 0059), such as the random part of a ULID.
    pub fn draw_u64(&self) -> u64 {
        self.held.entropy.lock().next_u64()
    }

    /// The user's store `kind`, which a contribution declared with
    /// [`Contribution::with_user_store`]; none when no contribution of
    /// this engine did.
    ///
    /// [`Contribution::with_user_store`]: crate::composition::Contribution::with_user_store
    pub fn user_store(&self, kind: &UserStoreKind) -> Option<&UserStore> {
        self.stores
            .contributed
            .iter()
            .find(|store| store.kind().file() == kind.file())
    }

    /// The person's folders a Plugin's confinement denies, none when the
    /// engine's environment names no home folder.
    pub(crate) fn places(&self) -> Option<&Arc<Places>> {
        self.held.places.as_ref()
    }

    /// Where the engine's listeners record their refusals: the user's
    /// Audit log, each listener's at most `audit.refusals_per_minute` in a
    /// minute (`endpoint`).
    pub fn refusals(&self) -> Refusals {
        self.refusals.clone()
    }

    /// Marks whether the Daemon's HTTP listener is currently serving requests.
    pub(crate) fn set_http_listener_active(&self, active: bool) {
        self.held
            .http_listener_active
            .store(active, Ordering::Release);
    }

    /// Whether this engine has a live Daemon HTTP listener accepting requests
    /// (used by `code_sources` webhooks when `listen` is omitted).
    pub fn http_listener_active(&self) -> bool {
        self.held.http_listener_active.load(Ordering::Acquire)
    }

    /// Installs the `code_sources` webhook handler for paths mounted on the
    /// Daemon's HTTP listener.
    pub fn set_code_source_webhook(&self, handler: CodeSourceWebhookHandler) {
        *self.held.code_source_webhook.lock() = Some(handler);
    }

    /// Delivers an inbound HTTP `POST` from the Daemon's HTTP listener to the
    /// registered `code_sources` webhook handler, returning `true` when `path`
    /// matched a registered webhook path.
    pub(crate) fn deliver_code_source_webhook(
        &self,
        path: &str,
        header_from: Option<String>,
        header_id: Option<String>,
        body: &[u8],
    ) -> bool {
        let handler = self.held.code_source_webhook.lock().clone();
        handler.is_some_and(|deliver| deliver(path, header_from, header_id, body))
    }

    /// The Daemon group control-state store registry declaring each area's
    /// store as single-writer at the Lead Daemon or read-mostly and cached
    /// (ADR 0055).
    pub fn control_stores(&self) -> &Arc<ControlStateRegistry> {
        &self.held.control_stores
    }

    /// The engine's event stream (ADR 0024).
    pub(crate) fn events(&self) -> &Events {
        &self.held.events
    }

    /// The engine's metrics instruments (ADR 0050).
    pub(crate) fn metrics(&self) -> &Metrics {
        &self.held.metrics
    }

    /// The engine's Counted work accumulator (ADR 0140).
    #[must_use]
    pub fn counted_work(&self) -> &goodfetch_counted_work::CountedWork {
        self.held.metrics.counted_work()
    }

    /// The engine's Resource governor (ADR 0040).
    pub(crate) fn governor(&self) -> &Governor {
        &self.held.governor
    }

    /// Whether a `SIGTERM` drain on this engine classifies as a Kubernetes
    /// `StatefulSet` scale-down removal rather than a restart (ADR 0055).
    pub(crate) fn sigterm_is_removal(&self) -> bool {
        self.held.sigterm_is_removal
    }

    /// The engine's injected environment map (ADR 0059).
    pub(crate) fn environment(&self) -> &BTreeMap<OsString, OsString> {
        &self.held.environment
    }

    /// Fast lock-free check for whether this engine is currently routing calls
    /// as part of a Daemon group (ADR 0140's E1: zero cost for local calls
    /// outside a group).
    pub(crate) fn has_group_router(&self) -> bool {
        self.held.has_group_router.load(Ordering::Relaxed)
    }

    /// Registers or clears the Daemon group Client router (ADR 0055).
    pub(crate) fn set_group_router(&self, router: Option<Arc<dyn GroupRouter>>) {
        let present = router.is_some();
        *self.held.group_router.lock() = router;
        self.held.has_group_router.store(present, Ordering::Release);
    }

    /// The running Daemon group router, if this engine is in a Daemon group.
    pub(crate) fn group_router(&self) -> Option<Arc<dyn GroupRouter>> {
        if !self.has_group_router() {
            return None;
        }
        self.held.group_router.lock().clone()
    }

    /// Records an initial pre-wired group peer during engine construction
    /// before [`Self::bind_group_hosts`] delivers the complete host bundle.
    pub(crate) fn set_initial_group_peer(&self, peer: Arc<dyn GroupPeer>) {
        *self.held.group_peer.lock() = Some(peer);
        self.held.in_group.store(true, Ordering::Release);
    }

    /// Registers or clears the public Daemon group peer handle (ADR 0054/0087)
    /// and refreshes all [`GroupMembershipHook`] bindings atomically.
    pub(crate) async fn set_group_peer(&self, peer: Option<Arc<dyn GroupPeer>>) {
        let has_peer = peer.is_some();
        *self.held.group_peer.lock() = peer;
        self.held.in_group.store(
            has_peer || self.held.settings.group_member().is_some(),
            Ordering::Release,
        );
        self.bind_group_hosts().await;
    }

    /// Sets or clears this engine's Group member name in settings and updates
    /// whether this engine belongs to a Daemon group (ADR 0055).
    pub(crate) fn set_group_member(&self, member: Option<String>) {
        let has_member = member.is_some();
        self.held.settings.set_group_member(member.clone());
        self.held.audit.set_group_member(member);
        self.held.in_group.store(
            has_member || self.held.group_peer.lock().is_some(),
            Ordering::Release,
        );
    }

    /// Shared atomic flag indicating whether this engine belongs to a Daemon
    /// group, passed to [`crate::secrets::Secrets`] (ADR 0055).
    pub(crate) fn in_group_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.held.in_group)
    }

    /// Whether this engine currently belongs to a Daemon group (ADR 0055).
    #[must_use]
    pub fn in_group(&self) -> bool {
        self.held.in_group.load(Ordering::Acquire)
    }

    /// The running Daemon group peer handle, if this engine belongs to a Daemon
    /// group.
    #[must_use]
    pub fn group_peer(&self) -> Option<Arc<dyn GroupPeer>> {
        self.held.group_peer.lock().clone()
    }

    /// The contribution-registered peer-link extension handlers.
    pub(crate) fn peer_extensions(
        &self,
    ) -> &Arc<BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>> {
        &self.held.peer_extensions
    }

    /// The contribution-registered Daemon group membership hooks.
    pub(crate) fn group_membership_hooks(&self) -> &Arc<[Arc<dyn GroupMembershipHook>]> {
        &self.held.group_membership_hooks
    }

    /// Whether any contribution coordinates `run_id` locally on this Group
    /// member (e.g. a Partitioned crawl ID held in `CrawlRegistry` rather than
    /// `run_index`), so Daemon group single-Run placement and route caching
    /// must not forward it (ADRs 0054, 0055 and 0087).
    #[must_use]
    pub fn is_coordinated_locally(&self, run_id: &RunId) -> bool {
        self.held
            .local_run_coordinators
            .iter()
            .any(|predicate| predicate(run_id))
    }

    /// Registers the local RPC dispatcher used to execute forwarded unary peer
    /// calls on the owning Group member (ADR 0055).
    pub(crate) fn set_local_dispatcher(&self, dispatcher: Option<Arc<dyn LocalDispatcher>>) {
        *self.held.local_dispatcher.lock() = dispatcher;
    }

    /// The local RPC dispatcher, if wired.
    pub(crate) fn local_dispatcher(&self) -> Option<Arc<dyn LocalDispatcher>> {
        self.held.local_dispatcher.lock().clone()
    }

    /// Records the Daemon's `accounts` and `exposed` flags before group
    /// peering resumes so forwarded calls see them even before `daemon::serve`
    /// installs its [`DaemonSide`] handle (ADRs 0055, 0089 and 0149).
    pub(crate) fn set_daemon_flags(&self, serves_accounts: bool, exposed: bool) {
        self.held
            .daemon_serves_accounts
            .store(serves_accounts, Ordering::Release);
        self.held.daemon_exposed.store(exposed, Ordering::Release);
    }

    /// Whether this engine is a Daemon started with `accounts.enabled` on.
    pub(crate) fn daemon_serves_accounts(&self) -> bool {
        self.held.daemon_serves_accounts.load(Ordering::Acquire)
    }

    /// Whether this engine is an Exposed Daemon (`daemon run`).
    pub(crate) fn daemon_exposed(&self) -> bool {
        self.held.daemon_exposed.load(Ordering::Acquire)
    }

    /// Marks whether this engine has a running Daemon Live view driver.
    pub(crate) fn set_has_live_view(&self, active: bool) {
        self.held.has_live_view.store(active, Ordering::Release);
    }

    /// Whether this engine has a running Live view driver (true on a Daemon,
    /// false on an Attached engine).
    pub fn has_live_view(&self) -> bool {
        self.held.has_live_view.load(Ordering::Acquire)
    }

    /// Assembles the complete typed host bundle delivered to registered
    /// [`GroupMembershipHook`] implementations.
    pub(crate) fn group_host_handles(&self) -> GroupHostHandles {
        let peer = self.held.group_peer.lock().as_ref().map(Arc::downgrade);
        GroupHostHandles::new(
            self.run_index().clone(),
            self.clock(),
            self.task_starter().clone(),
            peer,
            self.stores.contributed.clone(),
        )
    }

    /// Atomically binds the complete typed host bundle onto every registered
    /// [`GroupMembershipHook`] once startup wiring finishes or when the Daemon
    /// group peer changes (ADRs 0054, 0055 and 0087).
    pub(crate) async fn bind_group_hosts(&self) {
        if self.held.group_membership_hooks.is_empty() {
            return;
        }
        let handles = self.group_host_handles();
        for hook in self.held.group_membership_hooks.iter() {
            hook.bind_host(handles.clone()).await;
        }
    }

    /// Clears the runtime handles (`group_router`, `group_peer`,
    /// `local_dispatcher`, `has_live_view`, `erasure`, `peer_link`, and ledger
    /// group authority) when an engine shuts down so no `Arc` cycle keeps
    /// `Runs`, `Events`, `Peering`, or `EngineContext` alive past shutdown.
    pub(crate) fn clear_runtime_handles(&self) {
        self.held.has_group_router.store(false, Ordering::Release);
        self.held.has_live_view.store(false, Ordering::Release);
        *self.held.group_router.lock() = None;
        *self.held.group_peer.lock() = None;
        *self.held.local_dispatcher.lock() = None;
        *self.held.erasure.lock() = None;
        *self.held.code_source_webhook.lock() = None;
        if let Some(held) = self.held.peer_link.lock().take() {
            held.owner.cancel();
        }
        self.ledger().set_authority(None);
        for hook in self.held.group_membership_hooks.iter() {
            hook.unbind_host();
        }
    }

    /// Registers or clears the Daemon group erasure broadcaster (ADR 0055).
    pub(crate) fn set_erasure_broadcaster(&self, broadcaster: Option<Arc<dyn ErasureBroadcaster>>) {
        *self.held.erasure.lock() = broadcaster;
    }

    /// Broadcasts `target` to every Group member if this engine belongs to a
    /// Daemon group; a no-op outside a group.
    pub(crate) async fn broadcast_erasure(&self, target: ErasureTarget) -> Result<(), CallError> {
        let broadcaster = self.held.erasure.lock().clone();
        if let Some(broadcaster) = broadcaster {
            broadcaster.broadcast(target).await?;
        }
        Ok(())
    }

    /// Checks a named token's lowercase hex SHA-256 digest across the Daemon
    /// group when this engine is a Group member, respecting the 10-minute
    /// cached-token cap when the Lead Daemon is unreachable (ADR 0055).
    ///
    /// # Errors
    ///
    /// Returns `lead_unreachable` when the Lead Daemon cannot be reached and
    /// no fresh cached verification exists, or a store failure.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future cancels the lookup with no local state
    /// mutation beyond any already-cached verification result.
    pub async fn check_group_named_token(
        &self,
        token_sha256: &str,
    ) -> Result<Option<String>, CallError> {
        let broadcaster = self.held.erasure.lock().clone();
        match broadcaster {
            Some(broadcaster) => broadcaster.check_named_token(token_sha256.to_owned()).await,
            None => Ok(None),
        }
    }

    /// The engine's shared [`Masks`], which redacts secrets in every kept
    /// output and report (ADR 0014).
    pub(crate) fn masks(&self) -> &Masks {
        &self.held.masks
    }

    /// Records the Daemon's bound HTTP listener origin (such as
    /// `http://127.0.0.1:7801`, never carrying any credential) once started.
    pub(crate) fn set_http_listener_origin(&self, origin: String) {
        let _ = self.held.http_listener_origin.set(origin);
    }

    /// The Daemon's bound HTTP listener origin, when `http_listener.enabled`
    /// is on (ADR 0027); used by thin webhook Sinks to build `fetch_url`.
    pub fn http_listener_origin(&self) -> Option<&str> {
        self.held.http_listener_origin.get().map(String::as_str)
    }
}

#[cfg(test)]
mod tests;
