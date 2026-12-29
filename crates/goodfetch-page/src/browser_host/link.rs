//! Active Browser host JSON-RPC link: connection setup, reconnect handling,
//! startup sync, event bridge, host-governor admission, and remote attach-lease
//! forwarding.

mod lends;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_engine::EngineContext;
use goodfetch_engine::audit::AuditLog;
use goodfetch_engine::blocking_off::BLOCKING_OFF_LEARNED_NOTIFICATION;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::events::Events;
use goodfetch_engine::governor::{HostGovernor, Permit, RunShare};
use goodfetch_engine::known_certificates::{CERT_PINS_NOTIFICATION, KnownCertificates};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::{PauseHeld, Progress, ReportWarnings, RunParts};
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_engine::transport::Connection;
use goodfetch_engine::{CallContext, CallError, wire};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, HelloParams, HelloResult, ProductVersion, Surface};
use goodfetch_protocol::events::{CREDIT, CreditParams, EVENTS_SUBSCRIBE, EventsSubscribeParams};
use goodfetch_protocol::governor::{RUN_SHARE, SystemInfo, WorkKind};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::lend::AttachCutReason;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::{EngineStep, HumanPause, PauseOrigin, RUN_START, RunId};
use goodfetch_protocol::settings::TIMEOUT_HUMAN_PAUSE;
use goodfetch_sync::AtomicBool;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::sessions::lifecycle::SessionState;
use crate::sync::{AtomicU64, Mutex as StdMutex, Ordering};

use super::calls::{CallsMap, LinkCalls, Outbound, ReverseCancelMap, TransportGeneration};
use super::negotiation;
use super::offline::{
    HostBackOutcome, HostKind, OFFLINE_PAUSE_REASON, OfflineSessionTracker, browser_quit,
};
use super::personal::{AcceptedPersonalHost, PersonalWaiterGuard};
use super::reader::{LinkReader, spawn_writer};
use super::{
    CALLER, EVENT_CREDITS, OUTGOING_CAPACITY, RemoteSessions, cancelled_by_client,
    unreachable_error,
};

pub(super) use lends::RemoteLendsState;

/// One active JSON-RPC link from the engine to a Browser host process.
pub(crate) struct BrowserHostLink {
    /// Engine-unique link identifier scoping remote-to-local ID translation.
    pub(super) link_id: u64,
    pub(super) run_id: RunId,
    pub(super) run_identity: RunIdentity,
    pub(super) run_state: RunState,
    pub(super) lends: StdMutex<RemoteLendsState>,
    pub(super) next_attach_grant_id: AtomicU64,
    pub(super) calls: CallsMap,
    pub(super) next_id: AtomicU64,
    /// In-flight reverse handler requests (`route.handle` / `dialog.handle` / `session.login`)
    /// keyed by the Browser host's request ID so `$/cancel` forwards to the program.
    pub(super) reverse_cancels: ReverseCancelMap,
    /// Weak handle to the owning routing table for translating wire errors.
    pub(super) remote: std::sync::Weak<RemoteSessions>,
    /// Cancelled only when `shutdown()` tears down the link (after `run.finish`
    /// has been sent), independent of the parent Run's cancellation token.
    pub(super) shutdown: CancellationToken,
    /// Browser host governor and this Run's share for page admission (ADR 0040;
    /// issue 754).
    pub(super) host_governor: HostGovernor,
    pub(super) run_share: RunShare,
    /// Set once the Browser host has emitted its first `engine.system_info`
    /// sample so `HostGovernor` admits pages using its reported targets.
    pub(super) governor_reported: AtomicBool,
    /// Live `BrowserPage` permits held per open remote page; dropped on
    /// `page.close`, `page.close` event, `session.close`, or Run close.
    pub(super) page_permits: StdMutex<BTreeMap<PageId, Permit>>,
    /// Settled protocol minor and pre-built per-field minor table (ADR 0096;
    /// ticket #755), initialized once after `hello`.
    pub(super) negotiated: OnceLock<negotiation::NegotiatedProtocol>,
    /// Offline/reconnect lifecycle tracker (ADR 0056; issue 756).
    pub(super) tracker: Arc<OfflineSessionTracker>,
    /// Run progress handle so personal offline transitions and mirrored pauses
    /// appear on the driving engine's Run progress.
    pub(super) progress: Progress,
    /// Human pauses mirrored from this Browser host, keyed by remote pause ID.
    pub(super) mirrored_pauses: StdMutex<BTreeMap<u64, PauseHeld>>,
    /// Clock used to date offline Human pauses.
    pub(super) clock: Clock,
    /// Lease/pause bound for waiting calls while a personal Browser host is offline.
    pub(super) offline_wait_bound: Duration,
    /// Local engine-side Session ID associated with this link once opened.
    pub(super) session_id: StdMutex<Option<SessionId>>,
    /// Saved identity name this link is authorized to access in the driving
    /// engine's Response cache, if any.
    pub(super) allowed_saved_identity: StdMutex<Option<String>>,
    /// Known-certificates store + Audit log for syncing pins and recording
    /// first pins/changes reported back by the Browser host (ADR 0042; #754).
    pub(super) known_certificates: KnownCertificates,
    pub(super) audit: AuditLog,
    /// Driving Run's warnings handle for mirroring `$/run_warning`.
    pub(super) warnings: ReportWarnings,
    /// Driving engine context for `$/consent_wall` and `$/cache_*` reverse RPCs.
    pub(super) engine: EngineContext,
    /// Forwarded Run settings cached for re-initializing a reconnecting
    /// personal Browser host.
    pub(super) run_settings: Map<String, Value>,
    /// Events bus for re-subscribing after personal Browser host reconnect.
    pub(super) events: Events,
    /// Run trace for mirroring trace lines after reconnect.
    pub(super) run_trace: RunTrace,
    /// Keeps a personal host waiter registered on [`PersonalHostRegistry`]
    /// until this link shuts down.
    pub(super) _personal_guard: Option<PersonalWaiterGuard>,
    /// Owner of this link's reader/writer/event/reconnect tasks.
    pub(super) owner: TaskOwner,
}

impl BrowserHostLink {
    /// Connects to `connection` (`mode = "hosted"`), exchanges `hello`
    /// announcing `Product::Collie` (ADR 0095) with `token`, syncs certificate
    /// pins, starts a remote Run with `run_settings`, seeds learned
    /// blocking-off domains, and subscribes to remote page events.
    #[expect(
        clippy::too_many_arguments,
        reason = "opening a Browser host link takes the socket, auth, Run identity/settings and engine handles"
    )]
    pub(super) async fn open_hosted(
        link_id: u64,
        connection: Connection,
        token: String,
        product_version: ProductVersion,
        run: &RunParts,
        run_settings: Map<String, Value>,
        events: Events,
        engine: EngineContext,
        remote: Arc<RemoteSessions>,
    ) -> Result<Arc<Self>, CallError> {
        let link = Self::construct(
            link_id,
            HostKind::Hosted,
            run,
            run_settings,
            events,
            engine,
            Arc::downgrade(&remote),
            None,
        );
        let (Some(generation), _) = link.attach_connection(connection, Arc::clone(&remote)) else {
            link.shutdown().await;
            return Err(unreachable_error("Browser host link closed during open"));
        };

        let setup: Result<(), CallError> = async {
            let hello_params = HelloParams {
                token: Some(token),
                needs: Some(Product::Collie),
                ..HelloParams::new(Surface::Rust, product_version)
            };
            let hello_value =
                serde_json::to_value(hello_params).expect("invariant: HelloParams encodes as JSON");
            let hello_reply = link
                .call_raw(HELLO, hello_value, CancellationToken::new(), false)
                .await?;
            let hello_result: HelloResult =
                serde_json::from_value(hello_reply).map_err(|error| {
                    unreachable_error(format!("unreadable Browser host `hello` reply: {error}"))
                })?;
            if let Some((message, _)) =
                goodfetch_engine::rpc::version_refusal(hello_result.protocol_version, true)
            {
                return Err(unreachable_error(message));
            }
            let settled = negotiation::NegotiatedProtocol::settle(
                goodfetch_protocol::catalog::PROTOCOL_VERSION,
                hello_result.protocol_version,
            )
            .map_err(unreachable_error)?;
            let _ = link.negotiated.set(settled);

            link.sync_cert_pins_to_host(generation).await;
            link.start_remote_run(generation).await?;
            link.seed_blocking_off_to_host(generation, &remote).await;
            if !link.start_event_bridge(generation, Arc::clone(&remote)) {
                return Err(unreachable_error(
                    "the Browser host connection closed before subscribing to events",
                ));
            }
            Ok(())
        }
        .await;

        if let Err(error) = setup {
            link.shutdown().await;
            return Err(error);
        }
        Ok(link)
    }

    /// Initializes a link from an already-authenticated outbound
    /// `browser-host --connect` connection (`mode = "personal"`), and starts
    /// its reconnect supervisor so subsequent connects resume `Offline`
    /// Sessions automatically (ADR 0056; issue 756).
    #[expect(
        clippy::too_many_arguments,
        reason = "initializing a personal Browser host link takes the accepted host, reconnect channel, Run handles and stores"
    )]
    pub(super) async fn open_personal(
        link_id: u64,
        first: AcceptedPersonalHost,
        mut reconnect_rx: mpsc::Receiver<AcceptedPersonalHost>,
        waiter_guard: PersonalWaiterGuard,
        run: &RunParts,
        run_settings: Map<String, Value>,
        events: Events,
        engine: EngineContext,
        remote: Arc<RemoteSessions>,
    ) -> Result<Arc<Self>, CallError> {
        let link = Self::construct(
            link_id,
            HostKind::Personal,
            run,
            run_settings,
            events,
            engine,
            Arc::downgrade(&remote),
            Some(waiter_guard),
        );
        let _ = link.negotiated.set(first.negotiated);
        let (Some(generation), _) = link.attach_connection(first.connection, Arc::clone(&remote))
        else {
            link.shutdown().await;
            return Err(unreachable_error("Browser host link closed during open"));
        };

        let setup: Result<(), CallError> = async {
            link.sync_cert_pins_to_host(generation).await;
            link.start_remote_run(generation).await?;
            link.seed_blocking_off_to_host(generation, &remote).await;
            if !link.start_event_bridge(generation, Arc::clone(&remote)) {
                return Err(unreachable_error(
                    "the Browser host connection closed before subscribing to events",
                ));
            }
            Ok(())
        }
        .await;

        if let Err(error) = setup {
            link.shutdown().await;
            return Err(error);
        }

        // Supervise subsequent inbound reconnects for this Session-scoped token.
        let sup_link = Arc::clone(&link);
        let sup_remote = Arc::clone(&remote);
        let sup_shutdown = link.shutdown.clone();
        link.owner.spawn(async move {
            loop {
                let accepted = tokio::select! {
                    biased;
                    () = sup_shutdown.cancelled() => break,
                    next = reconnect_rx.recv() => match next {
                        Some(accepted) => accepted,
                        None => break,
                    },
                };
                sup_link
                    .handle_personal_reconnect(accepted, Arc::clone(&sup_remote))
                    .await;
            }
        });

        Ok(link)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "constructs BrowserHostLink from its link ID, host kind, Run handles, engine context and optional personal guard"
    )]
    pub(super) fn construct(
        link_id: u64,
        kind: HostKind,
        run: &RunParts,
        run_settings: Map<String, Value>,
        events: Events,
        engine: EngineContext,
        remote: std::sync::Weak<RemoteSessions>,
        personal_guard: Option<PersonalWaiterGuard>,
    ) -> Arc<Self> {
        let owner = run.identity.owner().child();
        let shutdown = CancellationToken::new();
        let host_governor = HostGovernor::new();
        let share = run
            .identity
            .settings()
            .map_or(100, |s| s.resolved().get::<u64>(&RUN_SHARE));
        let run_share = host_governor.join(share);
        let offline_wait_bound = Deadline::of_resolved(
            run.identity.settings().map(RunSettings::resolved),
            &TIMEOUT_HUMAN_PAUSE,
        )
        .duration();
        let known_certificates = engine.known_certificates().clone();
        let audit = engine.audit().clone();
        Arc::new(Self {
            link_id,
            run_id: run.identity.id().clone(),
            run_identity: run.identity.clone(),
            run_state: run.state.clone(),
            lends: StdMutex::new(RemoteLendsState::default()),
            next_attach_grant_id: AtomicU64::new(1),
            calls: Arc::new(StdMutex::new(LinkCalls::default())),
            next_id: AtomicU64::new(1),
            reverse_cancels: Arc::new(StdMutex::new(BTreeMap::new())),
            remote,
            shutdown,
            host_governor,
            run_share,
            governor_reported: AtomicBool::new(false),
            page_permits: StdMutex::new(BTreeMap::new()),
            negotiated: OnceLock::new(),
            tracker: Arc::new(OfflineSessionTracker::new(kind, SessionState::Opening)),
            progress: run.progress.clone(),
            mirrored_pauses: StdMutex::new(BTreeMap::new()),
            clock: run.identity.clock(),
            offline_wait_bound,
            session_id: StdMutex::new(None),
            allowed_saved_identity: StdMutex::new(None),
            known_certificates,
            audit,
            warnings: run.warnings.clone(),
            engine,
            run_settings,
            events,
            run_trace: run.trace.clone(),
            _personal_guard: personal_guard,
            owner,
        })
    }

    /// Attaches `connection`'s reader and writer tasks to this link, replacing
    /// any previous transport and atomically retiring open lends and mirrored
    /// pauses from any superseded transport generation under strict
    /// `calls -> {lends, mirrored_pauses}` lock order (ADR 0003).
    pub(super) fn attach_connection(
        self: &Arc<Self>,
        connection: Connection,
        remote: Arc<RemoteSessions>,
    ) -> (Option<TransportGeneration>, Vec<lends::OpenRemoteLend>) {
        let transport_shutdown = self.shutdown.child_token();
        let (reader, writer) = connection.split();
        let (outgoing, outgoing_rx) = mpsc::channel::<Outbound>(OUTGOING_CAPACITY);

        let (generation, previous, retired, dropped_lends, cleared_pauses) = {
            let mut calls = self.calls.lock();
            if self.shutdown.is_cancelled() {
                let dropped_lends = self
                    .lends
                    .lock()
                    .clear_all_for_lost_generation(TransportGeneration(calls.next_generation));
                let cleared_pauses = std::mem::take(&mut *self.mirrored_pauses.lock());
                drop(calls);
                drop(cleared_pauses);
                for open in &dropped_lends {
                    open.stop_forwarder.cancel();
                }
                remote.drop_lends_for_link_through(self, TransportGeneration(u64::MAX));
                return (None, dropped_lends);
            }
            let (generation, previous) =
                calls.attach_transport(outgoing.clone(), transport_shutdown.clone());
            let (retired, dropped_lends, cleared_pauses) = if generation.0 > 1 {
                let retired = previous
                    .as_ref()
                    .map_or(TransportGeneration(generation.0 - 1), |prev| {
                        prev.generation
                    });
                let dropped_lends = self.lends.lock().clear_all_for_lost_generation(retired);
                let cleared_pauses = std::mem::take(&mut *self.mirrored_pauses.lock());
                (Some(retired), dropped_lends, cleared_pauses)
            } else {
                (None, Vec::new(), BTreeMap::new())
            };
            (generation, previous, retired, dropped_lends, cleared_pauses)
        };
        drop(cleared_pauses);
        if let Some(previous) = previous {
            previous.transport_shutdown.cancel();
        }
        for open in &dropped_lends {
            open.stop_forwarder.cancel();
        }
        if let Some(retired) = retired {
            remote.drop_lends_for_link_through(self, retired);
        }
        if self.shutdown.is_cancelled() {
            let _ = self.calls.lock().detach_generation(generation);
            transport_shutdown.cancel();
            return (None, dropped_lends);
        }

        spawn_writer(
            &self.owner,
            writer,
            outgoing_rx,
            transport_shutdown.clone(),
            generation,
            Arc::clone(&self.calls),
        );

        LinkReader {
            link_id: self.link_id,
            generation,
            run_identity: self.run_identity.clone(),
            calls: Arc::clone(&self.calls),
            reverse_cancels: Arc::clone(&self.reverse_cancels),
            outgoing,
            remote,
            link: Arc::downgrade(self),
            link_shutdown: self.shutdown.clone(),
            tasks: self.owner.clone(),
            run_trace: self.run_trace.clone(),
            known_certificates: self.known_certificates.clone(),
            audit: self.audit.clone(),
            warnings: self.warnings.clone(),
            engine: self.engine.clone(),
            clock: self.clock,
        }
        .spawn(reader, transport_shutdown);

        (Some(generation), dropped_lends)
    }

    pub(super) fn active_generation(&self) -> Option<TransportGeneration> {
        let calls = self.calls.lock();
        if self.shutdown.is_cancelled() {
            return None;
        }
        calls.transport.as_ref().map(|t| t.generation)
    }

    pub(super) fn current_outgoing(&self) -> Option<mpsc::Sender<Outbound>> {
        let calls = self.calls.lock();
        if self.shutdown.is_cancelled() {
            return None;
        }
        calls.transport.as_ref().map(|t| t.outgoing.clone())
    }

    pub(super) fn outgoing_for_generation(
        &self,
        generation: TransportGeneration,
    ) -> Option<mpsc::Sender<Outbound>> {
        let calls = self.calls.lock();
        if self.shutdown.is_cancelled() {
            return None;
        }
        calls
            .transport
            .as_ref()
            .filter(|t| t.generation == generation)
            .map(|t| t.outgoing.clone())
    }

    /// Sends the caller's existing `known_certificates` pins to the Browser
    /// host before `run.start` so the host's egress relay enforces prior pins
    /// (ADR 0042; ticket #754).
    pub(super) async fn sync_cert_pins_to_host(&self, generation: TransportGeneration) {
        let Ok(pins) = self.known_certificates.list(CALLER).await else {
            return;
        };
        if pins.is_empty() {
            return;
        }
        let payload = json!({
            "person": CALLER,
            "pins": pins.iter().map(|pin| {
                let pinned_at = pin
                    .pinned_at
                    .and_then(|t| jiff::Timestamp::try_from(t).ok())
                    .unwrap_or_else(|| self.clock.timestamp());
                json!({
                    "host": pin.host,
                    "spki_sha256": pin.spki_sha256,
                    "pinned_at": pinned_at.to_string(),
                    "run_id": pin.run_id,
                })
            }).collect::<Vec<_>>(),
        });
        let bytes = wire::notification_line(CERT_PINS_NOTIFICATION, &payload);
        if let Some(outgoing) = self.outgoing_for_generation(generation) {
            let _ = outgoing.send(Outbound::Bytes(bytes)).await;
        }
    }

    pub(super) async fn start_remote_run(
        self: &Arc<Self>,
        generation: TransportGeneration,
    ) -> Result<(), CallError> {
        let mut start_params = json!({
            "run_id": self.run_id,
            "settings": self.run_settings,
        });
        if self.run_identity.is_recipe_run()
            && let Some(obj) = start_params.as_object_mut()
        {
            obj.insert("tags".to_owned(), json!(["goodfetch.recipe:browser-host"]));
        }
        self.call_for_generation(
            generation,
            RUN_START.name,
            start_params,
            CancellationToken::new(),
        )
        .await
        .map(drop)
    }

    /// Seeds domains already learned blocking-off by sibling Sessions of this
    /// Run onto this Browser host before any navigation runs (ADR 0047; #753).
    pub(super) async fn seed_blocking_off_to_host(
        &self,
        generation: TransportGeneration,
        remote: &RemoteSessions,
    ) {
        let domains = remote.blocking_off_domains(&self.run_id);
        if domains.is_empty() {
            return;
        }
        let payload = json!({
            "run_id": self.run_id.as_str(),
            "domains": domains,
        });
        let bytes = wire::notification_line(BLOCKING_OFF_LEARNED_NOTIFICATION, &payload);
        if let Some(outgoing) = self.outgoing_for_generation(generation) {
            let _ = outgoing.send(Outbound::Bytes(bytes)).await;
        }
    }

    /// Returns `true` while `generation` is still the active attached
    /// transport generation and the link is not shutting down.
    pub(super) fn is_generation_active(&self, generation: TransportGeneration) -> bool {
        !self.shutdown.is_cancelled() && self.calls.lock().is_generation_active(generation)
    }

    /// Stops lease forwarders, drops Session reservations, and records
    /// `AttachCutReason::Unconfirmed` in Run state and the Audit log for
    /// remote lends retired by transport loss or reconnect (ADR 0003).
    pub(super) async fn retire_dropped_lends(&self, dropped: Vec<lends::OpenRemoteLend>) {
        for open in dropped {
            open.stop_forwarder.cancel();
            let lends::OpenRemoteLend {
                cdp_endpoint_id,
                page_id,
                session_id,
                work_item_id,
                _reservation: reservation,
                ..
            } = open;
            drop(reservation);
            self.record_remote_attach_cut(
                &cdp_endpoint_id,
                &page_id,
                &session_id,
                work_item_id.as_deref(),
                AttachCutReason::Unconfirmed,
            )
            .await;
        }
    }

    fn raise_offline_pause(&self, session: String) -> PauseHeld {
        self.progress.pause(HumanPause {
            session,
            page: String::new(),
            reason: Some(OFFLINE_PAUSE_REASON.to_owned()),
            until: Some("browser_host_reconnect".to_owned()),
            raised_by: PauseOrigin::Engine {
                step: EngineStep::BrowserOffline,
            },
            since: std::time::SystemTime::from(self.clock.timestamp()),
            deadline: None,
        })
    }

    /// Handles an unexpected transport drop on this link (`LinkReader` EOF
    /// while `!self.shutdown.is_cancelled()`).
    pub(super) async fn on_transport_lost(
        self: &Arc<Self>,
        generation: TransportGeneration,
        remote: &RemoteSessions,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        // Ignore late EOF notifications from a superseded transport generation,
        // and atomically clear open lends and mirrored pauses under strict lock
        // order `calls -> {lends, mirrored_pauses}` so a racing
        // `register_remote_lend` or stale `LinkReader` sees the lost generation.
        let (detached, dropped, cleared_pauses) = {
            let mut calls = self.calls.lock();
            if calls.has_newer_generation(generation) {
                return;
            }
            let detached = calls.detach_generation(generation);
            let dropped = self.lends.lock().clear_all_for_lost_generation(generation);
            let cleared_pauses = std::mem::take(&mut *self.mirrored_pauses.lock());
            (detached, dropped, cleared_pauses)
        };
        drop(cleared_pauses);
        if let Some(previous) = detached {
            previous.transport_shutdown.cancel();
        }
        remote.drop_lends_for_link_through(self, generation);
        // Record every open remote raw CDP attach on this link as `unconfirmed`
        // in the Audit log and Run state (ADR 0003).
        self.retire_dropped_lends(dropped).await;
        if self.tracker.kind() != HostKind::Personal {
            remote.drop_page_leases_for_link(self);
        }
        let session = self
            .session_id
            .lock()
            .as_ref()
            .map_or_else(|| self.run_id.as_str().to_owned(), |s| s.0.clone());
        if let Ok(Some(effect)) = self
            .tracker
            .on_link_lost_with_pause_if(
                || {
                    !self.shutdown.is_cancelled()
                        && !self.calls.lock().has_newer_generation(generation)
                },
                || Some(self.raise_offline_pause(session)),
            )
            .await
            && matches!(
                effect,
                crate::sessions::lifecycle::SessionEffect::Suspend
                    | crate::sessions::lifecycle::SessionEffect::EndAttachAndSuspend
            )
        {
            self.apply_offline_effect(generation).await;
        }
    }

    pub(super) async fn apply_offline_effect(self: &Arc<Self>, _generation: TransportGeneration) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let session = self
            .session_id
            .lock()
            .as_ref()
            .map_or_else(|| self.run_id.as_str().to_owned(), |s| s.0.clone());
        self.tracker
            .hold_pause_if(
                || !self.shutdown.is_cancelled(),
                || self.raise_offline_pause(session),
            )
            .await;
    }

    /// Attaches a reconnected personal Browser host transport, retires any
    /// stale lends from the replaced generation, and transitions the tracker
    /// back to `Open` (clearing `"your browser is offline"`) only if every
    /// setup step completes while the attached generation remains active.
    pub(super) async fn handle_personal_reconnect(
        self: &Arc<Self>,
        accepted: AcceptedPersonalHost,
        remote: Arc<RemoteSessions>,
    ) {
        let (generation, dropped) =
            self.attach_connection(accepted.connection, Arc::clone(&remote));
        if !dropped.is_empty() {
            self.retire_dropped_lends(dropped).await;
        }
        let Some(generation) = generation else {
            return;
        };
        if !self.is_generation_active(generation) {
            return;
        }
        self.tracker
            .end_lent_if(|| {
                let calls = self.calls.lock();
                let lends = self.lends.lock();
                !self.shutdown.is_cancelled()
                    && calls.is_generation_active(generation)
                    && !lends.is_generation_lost(generation)
                    && lends.open.is_empty()
            })
            .await;
        self.sync_cert_pins_to_host(generation).await;
        if self.start_remote_run(generation).await.is_err() {
            return;
        }
        self.seed_blocking_off_to_host(generation, &remote).await;
        if !self.start_event_bridge(generation, remote) {
            return;
        }
        let _ = self
            .tracker
            .on_host_back_if(true, || {
                !self.shutdown.is_cancelled() && self.calls.lock().is_generation_active(generation)
            })
            .await;
    }

    /// When this link is a `Personal` Browser host currently `Offline`, waits
    /// for `HostBack` bounded by `offline_wait_bound` and `context`.
    pub(super) async fn wait_if_offline(&self, context: &CallContext) -> Result<(), CallError> {
        if self.tracker.kind() != HostKind::Personal {
            return Ok(());
        }
        if !matches!(self.tracker.state().await, SessionState::Offline(_)) {
            return Ok(());
        }
        let outcome = tokio::select! {
            biased;
            () = context.cancelled() => return Err(cancelled_by_client()),
            res = self.tracker.wait_for_return(self.offline_wait_bound) => res?,
        };
        match outcome {
            HostBackOutcome::Resumed | HostBackOutcome::Reopen => Ok(()),
            HostBackOutcome::BrowserQuit => Err(browser_quit()),
        }
    }

    /// Subscribes to `events.subscribe` on the Browser host and re-publishes
    /// every page/Session event (`page.download`, `page.popup`, `session.page`,
    /// `page.close`, `page.request`, `page.response`, etc.) onto the engine's
    /// `Events`, registering any newly announced `page_id` first and updating
    /// [`HostGovernor`] on `engine.system_info`.
    pub(super) fn start_event_bridge(
        self: &Arc<Self>,
        generation: TransportGeneration,
        remote: Arc<RemoteSessions>,
    ) -> bool {
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed).cast_signed());
        let Ok(subscribe_bytes) = wire::request_line(
            &id,
            EVENTS_SUBSCRIBE.name,
            &EventsSubscribeParams::default(),
        ) else {
            return false;
        };
        let (tx, mut rx) = mpsc::channel::<Vec<Value>>(64);
        let (reply_tx, _reply_rx) = oneshot::channel();
        let (outgoing, shutdown) = {
            let mut calls = self.calls.lock();
            if self.shutdown.is_cancelled() {
                return false;
            }
            let Some(active) = calls
                .transport
                .as_ref()
                .filter(|active| active.generation == generation)
            else {
                return false;
            };
            let outgoing = active.outgoing.clone();
            let shutdown = active.transport_shutdown.clone();
            calls.insert_call(id.clone(), generation, reply_tx, None, Some(tx));
            if outgoing
                .try_send(Outbound::Request {
                    id: id.clone(),
                    bytes: subscribe_bytes,
                })
                .is_err()
            {
                calls.remove_call(&id);
                return false;
            }
            let credit = wire::notification_line(
                CREDIT,
                &CreditParams {
                    id: id.clone(),
                    credits: EVENT_CREDITS,
                },
            );
            if outgoing.try_send(Outbound::Bytes(credit)).is_err() {
                calls.remove_call(&id);
                return false;
            }
            (outgoing, shutdown)
        };
        let link = Arc::clone(self);
        let events = self.events.clone();
        let run_id = self.run_id.clone();
        self.owner.spawn(async move {
            loop {
                let batch = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    item = rx.recv() => match item {
                        Some(batch) => batch,
                        None => break,
                    },
                };
                let count = u32::try_from(batch.len()).unwrap_or(u32::MAX);
                link.publish_event_bridge_batch(batch, &remote, &events, &run_id)
                    .await;
                if count > 0 {
                    let refill = wire::notification_line(
                        CREDIT,
                        &CreditParams {
                            id: id.clone(),
                            credits: count,
                        },
                    );
                    let send_ok = tokio::select! {
                        biased;
                        () = shutdown.cancelled() => false,
                        res = outgoing.send(Outbound::Bytes(refill)) => res.is_ok(),
                    };
                    if !send_ok {
                        break;
                    }
                }
            }
        });
        true
    }

    async fn publish_event_bridge_batch(
        self: &Arc<Self>,
        batch: Vec<Value>,
        remote: &RemoteSessions,
        events: &Events,
        run_id: &RunId,
    ) {
        for mut envelope in batch {
            let Some(name) = envelope
                .get("event")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            let Some(data) = envelope.get_mut("data") else {
                continue;
            };
            if name == "engine.system_info" {
                self.update_governor(data);
            }
            remote.translate_event_data(self, data);
            if name == "page.close"
                && let Some(pid) = data.get("page_id").and_then(Value::as_str)
            {
                let local_pid = PageId(pid.to_owned());
                self.release_page_permit(&local_pid);
                remote.mark_page_closed(&local_pid, &self.run_id);
            }
            if let Some(event) = goodfetch_protocol::page::ENTRIES
                .events
                .iter()
                .find(|event| event.name == name)
            {
                let scope = data
                    .get("run_id")
                    .and_then(Value::as_str)
                    .or(Some(run_id.as_str()));
                events.publish(event, scope, data).await;
            }
        }
    }

    /// Feeds one `engine.system_info` report from the Browser host into
    /// [`HostGovernor`] (ADR 0040; issue 754).
    pub(super) fn update_governor(&self, data: &Value) {
        if let Ok(info) = serde_json::from_value::<SystemInfo>(data.clone()) {
            self.host_governor.report(&info);
            self.governor_reported.store(true, Ordering::Release);
        }
    }

    /// Admits a new remote page through the Browser host's [`HostGovernor`]
    /// once it has reported its first sample, throttling under pressure rather
    /// than failing (ADR 0040; issue 754).
    pub(super) async fn admit_new_page(
        &self,
        context: &CallContext,
    ) -> Result<Option<Permit>, CallError> {
        if !self.governor_reported.load(Ordering::Acquire) {
            return Ok(None);
        }
        tokio::select! {
            biased;
            () = context.cancelled() => Err(cancelled_by_client()),
            permit = self.run_share.admit(WorkKind::BrowserPage) => Ok(Some(permit)),
        }
    }

    pub(super) fn store_page_permit(&self, page_id: PageId, permit: Option<Permit>) {
        if let Some(permit) = permit {
            self.page_permits.lock().insert(page_id, permit);
        }
    }

    pub(super) fn release_page_permit(&self, page_id: &PageId) {
        self.page_permits.lock().remove(page_id);
    }
}
