//! Active Browser host JSON-RPC link: connection setup, reconnect handling,
//! startup sync, event bridge, host-governor admission, and remote attach-lease
//! forwarding.
//!
//! Size: one concern, the lifecycle of a single `BrowserHostLink` connection
//! (open, reconnect, event bridge, transport loss, and synchronized remote
//! attach-lease state) kept together so link shutdown and transport drop
//! coordinate atomically.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_engine::EngineContext;
use goodfetch_engine::audit::{AuditLog, Origin};
use goodfetch_engine::blocking_off::BLOCKING_OFF_LEARNED_NOTIFICATION;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::events::Events;
use goodfetch_engine::governor::{HostGovernor, Permit, RunShare};
use goodfetch_engine::known_certificates::{CERT_PINS_NOTIFICATION, KnownCertificates};
use goodfetch_engine::lease::{
    ATTACH_LEASE_NOTIFICATION, AttachCutNotice, AttachLeaseNotice, AttachLeaseSignal,
    AttachReservation,
};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::{PauseHeld, Progress, ReportWarnings, RunParts};
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_engine::transport::Connection;
use goodfetch_engine::{CallContext, CallError, wire};
use goodfetch_protocol::audit::{Actor, LENT_PAGE_ATTACHED, LENT_PAGE_ENDED};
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
use tokio::sync::{mpsc, oneshot, watch};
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

/// Maximum buffered early `$/attach_cut` notices and recently closed remote
/// endpoint IDs retained per Browser host link.
const MAX_TRACKED_REMOTE_LEND_CUTS: usize = 256;

/// One active raw CDP lending endpoint opened on a remote Browser host (ADR 0003).
pub(super) struct OpenRemoteLend {
    pub(super) cdp_endpoint_id: String,
    pub(super) remote_cdp_endpoint_id: String,
    pub(super) page_id: String,
    pub(super) session_id: String,
    pub(super) work_item_id: Option<String>,
    pub(super) stop_forwarder: CancellationToken,
    pub(super) _reservation: Option<AttachReservation>,
}

/// Active remote raw CDP attaches and early `$/attach_cut` notices synchronized
/// under one mutex so cuts arriving between `page.lend`'s wire reply and
/// `register_remote_lend`'s insert are never dropped (ADR 0003).
#[derive(Default)]
pub(super) struct RemoteLendsState {
    /// Active remote lends keyed by engine-local `cdp_endpoint_id`.
    pub(super) open: BTreeMap<String, OpenRemoteLend>,
    /// `$/attach_cut` notices received before `register_remote_lend` finished
    /// recording the open lend, keyed by Browser-host `remote_cdp_endpoint_id`.
    pub(super) early_cuts: BTreeMap<String, AttachCutNotice>,
    early_cuts_order: VecDeque<String>,
    /// Remote endpoint IDs already closed or cut on this link, preventing
    /// duplicate late `$/attach_cut` notices from being buffered.
    recently_closed: BTreeSet<String>,
    recently_closed_order: VecDeque<String>,
}

impl RemoteLendsState {
    pub(super) fn mark_closed(&mut self, remote_eid: String) {
        self.early_cuts.remove(&remote_eid);
        if self.recently_closed.insert(remote_eid.clone()) {
            self.recently_closed_order.push_back(remote_eid);
            while self.recently_closed_order.len() > MAX_TRACKED_REMOTE_LEND_CUTS {
                if let Some(oldest) = self.recently_closed_order.pop_front() {
                    self.recently_closed.remove(&oldest);
                }
            }
        }
    }

    pub(super) fn is_recently_closed(&self, remote_eid: &str) -> bool {
        self.recently_closed.contains(remote_eid)
    }

    pub(super) fn buffer_early_cut(&mut self, remote_eid: String, notice: AttachCutNotice) {
        if self.early_cuts.insert(remote_eid.clone(), notice).is_none() {
            self.early_cuts_order.push_back(remote_eid);
            while self.early_cuts_order.len() > MAX_TRACKED_REMOTE_LEND_CUTS {
                if let Some(oldest) = self.early_cuts_order.pop_front() {
                    self.early_cuts.remove(&oldest);
                }
            }
        }
    }

    pub(super) fn clear_all(&mut self) -> Vec<OpenRemoteLend> {
        self.early_cuts.clear();
        self.early_cuts_order.clear();
        self.recently_closed.clear();
        self.recently_closed_order.clear();
        std::mem::take(&mut self.open).into_values().collect()
    }
}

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
        link.attach_connection(connection, Arc::clone(&remote));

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

            link.sync_cert_pins_to_host().await;
            link.start_remote_run().await?;
            link.seed_blocking_off_to_host(&remote).await;
            link.start_event_bridge(Arc::clone(&remote));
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
        link.attach_connection(first.connection, Arc::clone(&remote));

        let setup: Result<(), CallError> = async {
            link.sync_cert_pins_to_host().await;
            link.start_remote_run().await?;
            link.seed_blocking_off_to_host(&remote).await;
            link.start_event_bridge(Arc::clone(&remote));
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
    /// any previous transport.
    pub(super) fn attach_connection(
        self: &Arc<Self>,
        connection: Connection,
        remote: Arc<RemoteSessions>,
    ) {
        let transport_shutdown = self.shutdown.child_token();
        let (reader, writer) = connection.split();
        let (outgoing, outgoing_rx) = mpsc::channel::<Outbound>(OUTGOING_CAPACITY);

        let (generation, previous) = self
            .calls
            .lock()
            .attach_transport(outgoing.clone(), transport_shutdown.clone());
        if let Some(previous) = previous {
            previous.transport_shutdown.cancel();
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
    }

    pub(super) fn current_outgoing(&self) -> Option<mpsc::Sender<Outbound>> {
        self.calls
            .lock()
            .transport
            .as_ref()
            .map(|t| t.outgoing.clone())
    }

    /// Allocates a unique identifier for a `$/attach_lease` `Grant` notice on
    /// this Browser host link so a matching `RevokeGrant` never clears a newer grant.
    pub(super) fn next_attach_grant_id(&self) -> u64 {
        self.next_attach_grant_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Sends one `$/attach_lease` notification over this Browser host link
    /// (grant, revoke, renewal, or lease termination, ADR 0003).
    pub(super) async fn send_attach_lease(&self, notice: &AttachLeaseNotice) {
        if let Some(outgoing) = self.current_outgoing() {
            let bytes = wire::notification_line(ATTACH_LEASE_NOTIFICATION, notice);
            let _ = outgoing.send(Outbound::Bytes(bytes)).await;
        }
    }

    /// Best-effort non-blocking send of a `$/attach_lease` notification from a
    /// synchronous `Drop` cleanup path.
    pub(super) fn try_send_attach_lease(&self, notice: &AttachLeaseNotice) {
        if let Some(outgoing) = self.current_outgoing() {
            let bytes = wire::notification_line(ATTACH_LEASE_NOTIFICATION, notice);
            let _ = outgoing.try_send(Outbound::Bytes(bytes));
        }
    }

    /// Records a remote raw CDP attach cut in Run state and the Audit log (ADR 0003).
    pub(super) async fn record_remote_attach_cut(
        &self,
        cdp_endpoint_id: &str,
        page_id: &str,
        session_id: &str,
        work_item_id: Option<&str>,
        reason: AttachCutReason,
    ) {
        let attach_id = cdp_endpoint_id.to_owned();
        let cut_at = self.clock.wall();
        if let Err(error) = self
            .run_state
            .write(move |conn| {
                goodfetch_engine::run_state::raw_cdp_attaches::record_cut(
                    conn, &attach_id, reason, cut_at,
                )
            })
            .await
        {
            tracing::warn!(
                %error,
                cdp_endpoint_id,
                page_id,
                reason = reason.as_str(),
                "failed to record remote raw CDP attach cut in Run state"
            );
        }
        let mut details = json!({
            "cdp_endpoint_id": cdp_endpoint_id,
            "page_id": page_id,
            "session_id": session_id,
            "reason": reason.as_str(),
        });
        if let Some(wid) = work_item_id
            && let Some(obj) = details.as_object_mut()
        {
            obj.insert("work_item_id".to_owned(), json!(wid));
        }
        let origin = Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: Some(self.run_id.clone()),
        };
        let _ = self
            .audit
            .record(&origin, &LENT_PAGE_ENDED, details, self.clock.timestamp())
            .await;
    }

    /// Handles a Browser host's `$/attach_cut` report: stops forwarding renewals,
    /// releases the Session reservation, and records the cut in Run state and
    /// the Audit log once. If the notification arrives before
    /// [`Self::register_remote_lend`] finishes recording the open attach, buffers
    /// it keyed by `remote_cdp_endpoint_id` so `register_remote_lend` reconciles
    /// it right after recording the open row.
    pub(super) async fn handle_attach_cut(
        &self,
        remote_cdp_endpoint_id: String,
        local_cdp_endpoint_id: Option<String>,
        notice: AttachCutNotice,
    ) {
        let removed = {
            let mut lends = self.lends.lock();
            let open = local_cdp_endpoint_id
                .as_deref()
                .and_then(|local| lends.open.remove(local));
            if let Some(open) = open {
                lends.mark_closed(open.remote_cdp_endpoint_id.clone());
                Some(open)
            } else {
                if !lends.is_recently_closed(&remote_cdp_endpoint_id) {
                    lends.buffer_early_cut(remote_cdp_endpoint_id, notice.clone());
                }
                None
            }
        };
        let Some(open) = removed else {
            return;
        };
        open.stop_forwarder.cancel();
        let work_item_id = open
            .work_item_id
            .as_deref()
            .or(notice.work_item_id.as_deref());
        self.record_remote_attach_cut(
            &open.cdp_endpoint_id,
            &open.page_id,
            &open.session_id,
            work_item_id,
            notice.reason,
        )
        .await;
    }

    /// Registers a newly opened remote raw CDP attach, records it in Run state
    /// and the Audit log, reconciles any early `$/attach_cut` that arrived while
    /// open registration was in flight, and spawns a renewal/cut forwarder when
    /// lease-bound.
    pub(super) async fn register_remote_lend(
        self: &Arc<Self>,
        local_cdp_endpoint_id: String,
        remote_cdp_endpoint_id: String,
        page_id: String,
        reservation: Option<AttachReservation>,
        signal_rx: Option<watch::Receiver<AttachLeaseSignal>>,
    ) {
        let session_id = self
            .session_id
            .lock()
            .as_ref()
            .map_or_else(String::new, |s| s.0.clone());
        let work_item_id = reservation
            .as_ref()
            .map(|r| r.work_item_id.clone())
            .filter(|id| !id.is_empty());
        self.record_remote_lend_open(
            &local_cdp_endpoint_id,
            &page_id,
            &session_id,
            work_item_id.as_deref(),
        )
        .await;

        let early_cut = {
            let mut lends = self.lends.lock();
            if let Some(cut) = lends.early_cuts.remove(&remote_cdp_endpoint_id) {
                lends.mark_closed(remote_cdp_endpoint_id);
                Some((cut.reason, cut.work_item_id))
            } else if self.shutdown.is_cancelled() {
                lends.mark_closed(remote_cdp_endpoint_id);
                Some((AttachCutReason::Unconfirmed, None))
            } else {
                let stop_forwarder = self.shutdown.child_token();
                if let Some(rx) =
                    signal_rx.or_else(|| reservation.as_ref().map(|r| r.signal.clone()))
                {
                    self.spawn_attach_lease_forwarder(
                        rx,
                        remote_cdp_endpoint_id.clone(),
                        stop_forwarder.clone(),
                    );
                }
                lends.open.insert(
                    local_cdp_endpoint_id.clone(),
                    OpenRemoteLend {
                        cdp_endpoint_id: local_cdp_endpoint_id.clone(),
                        remote_cdp_endpoint_id,
                        page_id: page_id.clone(),
                        session_id: session_id.clone(),
                        work_item_id: work_item_id.clone(),
                        stop_forwarder,
                        _reservation: reservation,
                    },
                );
                None
            }
        };

        if let Some((reason, cut_work_item_id)) = early_cut {
            // Reservation was already dropped above, releasing the Session lock.
            let wid = work_item_id.as_deref().or(cut_work_item_id.as_deref());
            self.record_remote_attach_cut(
                &local_cdp_endpoint_id,
                &page_id,
                &session_id,
                wid,
                reason,
            )
            .await;
        }
    }

    async fn record_remote_lend_open(
        &self,
        local_cdp_endpoint_id: &str,
        page_id: &str,
        session_id: &str,
        work_item_id: Option<&str>,
    ) {
        let opened_at = self.clock.wall();
        let aid = local_cdp_endpoint_id.to_owned();
        let pid = page_id.to_owned();
        let sid = session_id.to_owned();
        let wid = work_item_id.map(str::to_owned);
        if let Err(error) = self
            .run_state
            .write(move |conn| {
                goodfetch_engine::run_state::raw_cdp_attaches::record_open(
                    conn,
                    &aid,
                    &pid,
                    &sid,
                    wid.as_deref(),
                    opened_at,
                )
            })
            .await
        {
            tracing::warn!(
                %error,
                cdp_endpoint_id = %local_cdp_endpoint_id,
                page_id = %page_id,
                "failed to record remote raw CDP attach open in Run state"
            );
        }

        let mut details = json!({
            "cdp_endpoint_id": local_cdp_endpoint_id,
            "page_id": page_id,
            "session_id": session_id,
        });
        if let Some(wid) = work_item_id
            && let Some(obj) = details.as_object_mut()
        {
            obj.insert("work_item_id".to_owned(), json!(wid));
        }
        let origin = Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: Some(self.run_id.clone()),
        };
        let _ = self
            .audit
            .record(
                &origin,
                &LENT_PAGE_ATTACHED,
                details,
                self.clock.timestamp(),
            )
            .await;
    }

    /// Forwards lease renewals and termination from `rx` (pinned to the signal
    /// version sent in `Grant`) over this Browser host link via `$/attach_lease`
    /// until `stop` cancels or the lease ends.
    fn spawn_attach_lease_forwarder(
        self: &Arc<Self>,
        mut rx: watch::Receiver<AttachLeaseSignal>,
        remote_cdp_endpoint_id: String,
        stop: CancellationToken,
    ) {
        let link = Arc::clone(self);
        self.owner.spawn(async move {
            // Inspect any renewal or terminal end that arrived between `Grant`
            // and `register_remote_lend`, including when the sender already
            // dropped after sending `Ended`.
            let current = *rx.borrow();
            if let AttachLeaseSignal::Ended(end_reason) = current {
                let _ = *rx.borrow_and_update();
                link.send_attach_lease(&AttachLeaseNotice::Cut {
                    cdp_endpoint_id: remote_cdp_endpoint_id,
                    end_reason,
                })
                .await;
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    changed = rx.changed() => {
                        let signal = *rx.borrow_and_update();
                        match signal {
                            AttachLeaseSignal::Active { remaining } => {
                                if changed.is_err() {
                                    break;
                                }
                                let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
                                link.send_attach_lease(&AttachLeaseNotice::Renew {
                                    cdp_endpoint_id: remote_cdp_endpoint_id.clone(),
                                    remaining_ms,
                                })
                                .await;
                            }
                            AttachLeaseSignal::Ended(end_reason) => {
                                link.send_attach_lease(&AttachLeaseNotice::Cut {
                                    cdp_endpoint_id: remote_cdp_endpoint_id.clone(),
                                    end_reason,
                                })
                                .await;
                                break;
                            }
                        }
                    }
                }
            }
        });
    }

    /// Sends the caller's existing `known_certificates` pins to the Browser
    /// host before `run.start` so the host's egress relay enforces prior pins
    /// (ADR 0042; ticket #754).
    pub(super) async fn sync_cert_pins_to_host(&self) {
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
        if let Some(outgoing) = self.current_outgoing() {
            let _ = outgoing.send(Outbound::Bytes(bytes)).await;
        }
    }

    pub(super) async fn start_remote_run(self: &Arc<Self>) -> Result<(), CallError> {
        let mut start_params = json!({
            "run_id": self.run_id,
            "settings": self.run_settings,
        });
        if self.run_identity.is_recipe_run()
            && let Some(obj) = start_params.as_object_mut()
        {
            obj.insert("tags".to_owned(), json!(["goodfetch.recipe:browser-host"]));
        }
        self.call_raw(RUN_START.name, start_params, CancellationToken::new(), true)
            .await
            .map(drop)
    }

    /// Seeds domains already learned blocking-off by sibling Sessions of this
    /// Run onto this Browser host before any navigation runs (ADR 0047; #753).
    pub(super) async fn seed_blocking_off_to_host(&self, remote: &RemoteSessions) {
        let domains = remote.blocking_off_domains(&self.run_id);
        if domains.is_empty() {
            return;
        }
        let payload = json!({
            "run_id": self.run_id.as_str(),
            "domains": domains,
        });
        let bytes = wire::notification_line(BLOCKING_OFF_LEARNED_NOTIFICATION, &payload);
        if let Some(outgoing) = self.current_outgoing() {
            let _ = outgoing.send(Outbound::Bytes(bytes)).await;
        }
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
        // Ignore late EOF notifications from a superseded transport generation.
        let detached = {
            let mut calls = self.calls.lock();
            if calls.has_newer_generation(generation) {
                return;
            }
            calls.detach_generation(generation)
        };
        if let Some(previous) = detached {
            previous.transport_shutdown.cancel();
        }
        self.mirrored_pauses.lock().clear();
        // Record every open remote raw CDP attach on this link as `unconfirmed`
        // in the Audit log and Run state (ADR 0003).
        let dropped: Vec<OpenRemoteLend> = self.lends.lock().clear_all();
        for open in dropped {
            open.stop_forwarder.cancel();
            self.record_remote_attach_cut(
                &open.cdp_endpoint_id,
                &open.page_id,
                &open.session_id,
                open.work_item_id.as_deref(),
                AttachCutReason::Unconfirmed,
            )
            .await;
        }
        remote.drop_lends_for_link(self);
        if self.tracker.kind() != HostKind::Personal {
            remote.drop_page_leases_for_link(self);
        }
        if let Ok(effect) = self.tracker.on_link_lost().await {
            self.apply_offline_effect(generation, effect, remote).await;
        }
    }

    pub(super) async fn apply_offline_effect(
        self: &Arc<Self>,
        generation: TransportGeneration,
        effect: crate::sessions::lifecycle::SessionEffect,
        remote: &RemoteSessions,
    ) {
        // Re-check after awaiting `tracker.on_link_lost()`: if a newer
        // generation attached (and possibly ran `on_host_back(true)` before
        // `on_link_lost()` acquired the tracker lock), restore the tracker
        // and skip raising a stuck `"your browser is offline"` Human pause.
        let (superseded, has_active_transport) = {
            let calls = self.calls.lock();
            (
                calls.has_newer_generation(generation),
                calls.transport.is_some(),
            )
        };
        if superseded {
            if has_active_transport {
                let _ = self.tracker.on_host_back(true).await;
            }
            return;
        }
        if self.shutdown.is_cancelled() {
            return;
        }
        // Personal Browser host went Offline: cut any active Lent
        // attaches and put the Run in a "your browser is offline"
        // Human pause until the host reconnects.
        if matches!(
            effect,
            crate::sessions::lifecycle::SessionEffect::EndAttachAndSuspend
        ) {
            remote.drop_lends_for_link(self);
        }
        let session = self
            .session_id
            .lock()
            .as_ref()
            .map_or_else(|| self.run_id.as_str().to_owned(), |s| s.0.clone());
        let held = self.progress.pause(HumanPause {
            session,
            page: String::new(),
            reason: Some(OFFLINE_PAUSE_REASON.to_owned()),
            until: Some("browser_host_reconnect".to_owned()),
            raised_by: PauseOrigin::Engine {
                step: EngineStep::BrowserOffline,
            },
            since: std::time::SystemTime::from(self.clock.timestamp()),
            deadline: None,
        });
        self.tracker.hold_pause(held).await;
    }

    /// Attaches a reconnected personal Browser host transport and transitions
    /// the tracker back to `Open` (clearing `"your browser is offline"`).
    pub(super) async fn handle_personal_reconnect(
        self: &Arc<Self>,
        accepted: AcceptedPersonalHost,
        remote: Arc<RemoteSessions>,
    ) {
        self.attach_connection(accepted.connection, Arc::clone(&remote));
        self.sync_cert_pins_to_host().await;
        if self.start_remote_run().await.is_err() {
            return;
        }
        self.seed_blocking_off_to_host(&remote).await;
        self.start_event_bridge(remote);
        let _ = self.tracker.on_host_back(true).await;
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
    pub(super) fn start_event_bridge(self: &Arc<Self>, remote: Arc<RemoteSessions>) {
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed).cast_signed());
        let Ok(subscribe_bytes) = wire::request_line(
            &id,
            EVENTS_SUBSCRIBE.name,
            &EventsSubscribeParams::default(),
        ) else {
            return;
        };
        let (tx, mut rx) = mpsc::channel::<Vec<Value>>(64);
        let (reply_tx, _reply_rx) = oneshot::channel();
        let (outgoing, shutdown) = {
            let mut calls = self.calls.lock();
            let Some(active) = calls.transport.as_ref() else {
                return;
            };
            let outgoing = active.outgoing.clone();
            let generation = active.generation;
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
                return;
            }
            let credit = wire::notification_line(
                CREDIT,
                &CreditParams {
                    id: id.clone(),
                    credits: EVENT_CREDITS,
                },
            );
            let _ = outgoing.try_send(Outbound::Bytes(credit));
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
