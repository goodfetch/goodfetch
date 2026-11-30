//! Driving a Session through a Browser host beside its browser (ADRs 0022,
//! 0040, 0042, 0056, 0095, 0096, 0129 and 0132; issues 753, 754, 755 and 756).
//!
//! When `browser.host` is configured on a Run (in user configuration, project
//! configuration, Operator policy, connection settings or Run settings), the
//! engine routes each Session's operations over one JSON-RPC link per Session
//! to that Browser host using `goodfetch-engine`'s `framing` and `wire`
//! layers, carrying the engine's `CLIENT` span Trace context in `params._meta`
//! while OTLP export is on. The Browser host runs `goodfetch-page`'s driver,
//! guard and interception and `goodfetch-cdp`'s connection unchanged beside
//! its browser, so each action crosses the link in one network round trip.
//!
//! Under `mode = "hosted"` (default), the engine dials the Browser host's
//! `--listen` address. Under `mode = "personal"`, the engine accepts outbound
//! `browser-host --connect` connections via [`personal::PersonalHostRegistry`],
//! tracks offline/reconnect transitions via [`offline::OfflineSessionTracker`],
//! and holds a `"your browser is offline"` Human pause while the person's
//! machine sleeps.
//!
//! Size: one concern, the engine's Browser host transport link, remote Session
//! routing table and single-Session listener guard, kept together so framing,
//! arrival-ordered enqueue, event bridging, governor admission, cert pin sync,
//! reverse handler dispatch, offline pause/reconnect and teardown share one
//! link type.

#![expect(
    clippy::disallowed_types,
    reason = "AtomicI64/AtomicBool/AtomicUsize generate IDs and track single-session/governor state (ADR 0060)"
)]

mod negotiation;
mod offline;
mod personal;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_engine::audit::{AuditLog, Origin};
use goodfetch_engine::client::Client;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::events::Events;
use goodfetch_engine::framing::{Frame, Framer, Incoming, MAX_MESSAGE_BYTES, Received, decode};
use goodfetch_engine::governor::{HostGovernor, Permit, RunShare};
use goodfetch_engine::known_certificates::{
    CERT_CHANGED_NOTIFICATION, CERT_PINNED_NOTIFICATION, CERT_PINS_NOTIFICATION, KeyHash,
    KnownCertificates, Pinned,
};
use goodfetch_engine::lease::{
    ATTACH_CUT_NOTIFICATION, ATTACH_LEASE_NOTIFICATION, AttachCutNotice, AttachLeaseNotice,
    AttachLeaseSignal, AttachReservation, LeaseCheck,
};
use goodfetch_engine::local_addresses::Unavailable;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::run_trace::{RUN_TRACE_NOTIFICATION, RunTrace};
use goodfetch_engine::runs::{Progress, RunParts};
use goodfetch_engine::secrets::Purpose;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_engine::transport::{self, Connection};
use goodfetch_engine::{Answered, CallContext, CallError, Guard, trace, wire};
use goodfetch_protocol::audit::{Actor, CERTIFICATE_PINNED, LENT_PAGE_ATTACHED, LENT_PAGE_ENDED};
use goodfetch_protocol::catalog::{Operation, OperationKind, Product, SettingScope};
use goodfetch_protocol::connection::{
    CALL_CANCELLED, CANCEL, CLOSED, CallCancelledDetails, CancelParams, CancelledBy, HELLO,
    HelloParams, HelloResult, ProductVersion, Surface,
};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::egress::{EGRESS_LOCAL_ADDRESSES, LocalAddressFailure};
use goodfetch_protocol::events::{
    CREDIT, CreditParams, EVENTS, EVENTS_SUBSCRIBE, EventsSubscribeParams,
};
use goodfetch_protocol::governor::{RUN_SHARE, SystemInfo, WorkKind};
use goodfetch_protocol::jsonrpc::{
    ErrorObject, ErrorResponse, META, ProtocolFailure, RequestId, RequestMeta, TraceContext,
    Version,
};
use goodfetch_protocol::page::browser_host::{
    BROWSER_HOST, BrowserHostAddress, BrowserHostMode, BrowserHostSetting,
};
use goodfetch_protocol::page::cdp_session::{CDP_SESSION_CLOSE, PAGE_NEW_CDP_SESSION};
use goodfetch_protocol::page::dialog::{DIALOG_HANDLE, PAGE_ON_DIALOG};
use goodfetch_protocol::page::lend::{AttachCutReason, CDP_ENDPOINT_CLOSE, PAGE_LEND};
use goodfetch_protocol::page::route::{PAGE_ROUTE, ROUTE_HANDLE, SESSION_ROUTE};
use goodfetch_protocol::page::session::{
    RUN_NEW_SESSION, SESSION_CLOSE, SESSION_NEW_PAGE, SessionClosed,
};
use goodfetch_protocol::page::session_pages::{PAGE_CLOSE, SESSION_PAGES};
use goodfetch_protocol::page::{BROWSER_HOST_UNREACHABLE, PageId, RUN_NEW_PAGE, SessionId};
use goodfetch_protocol::run::{EngineStep, HumanPause, PauseOrigin, RUN_FINISH, RUN_START, RunId};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SettingsLayer, TIMEOUT_HUMAN_PAUSE,
};
use secrecy::ExposeSecret as _;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::sync::{AsyncMutex, Mutex as StdMutex, MutexGuard};

use crate::sessions::lifecycle::SessionState;
use offline::{HostBackOutcome, HostKind, OFFLINE_PAUSE_REASON, OfflineSessionTracker};
use personal::{AcceptedPersonalHost, PersonalHostRegistry, PersonalWaiterGuard};

/// Initial and refill credit batch for the Browser host's `events.subscribe`.
const EVENT_CREDITS: u32 = 64;

/// Bounded outbound message queue depth per Browser host link (STYLE.md:101).
const OUTGOING_CAPACITY: usize = 1024;

/// Byte chunk size read from a Browser host connection.
const READ_CHUNK: usize = 8 * 1024;

/// The single-user person partition for known-certificate sync before accounts exist.
const CALLER: &str = "os_user";

type ReplySender = oneshot::Sender<Result<Received, ErrorObject>>;
type ReplyReceiver = oneshot::Receiver<Result<Received, ErrorObject>>;
type PendingMap = Arc<AsyncMutex<BTreeMap<RequestId, ReplySender>>>;
type StreamMap = Arc<AsyncMutex<BTreeMap<RequestId, mpsc::Sender<Vec<Value>>>>>;
type HandlerMap = Arc<AsyncMutex<BTreeMap<RequestId, (RequestId, Client)>>>;

/// One message queued synchronously in strict arrival order onto a Browser host
/// link's writer task.
enum Outbound {
    Bytes(Vec<u8>),
    Request {
        id: RequestId,
        bytes: Vec<u8>,
        reply: ReplySender,
        handler: Option<(RequestId, Client)>,
        stream: Option<mpsc::Sender<Vec<Value>>>,
    },
}

/// Handle returned by synchronously enqueueing one outbound JSON-RPC call.
struct EnqueuedCall {
    id: RequestId,
    span: tracing::Span,
    reply_rx: ReplyReceiver,
    has_handler: bool,
    stream_rx: Option<mpsc::Receiver<Vec<Value>>>,
}

/// Active transport half of a [`BrowserHostLink`], replaced in place when a
/// personal Browser host reconnects after going offline.
struct ActiveTransport {
    outgoing: mpsc::Sender<Outbound>,
    transport_shutdown: CancellationToken,
}

/// One active raw CDP lending endpoint opened on a remote Browser host (ADR 0003).
struct OpenRemoteLend {
    cdp_endpoint_id: String,
    page_id: String,
    session_id: String,
    work_item_id: Option<String>,
    stop_forwarder: CancellationToken,
    _reservation: Option<AttachReservation>,
}

/// One active JSON-RPC link from the engine to a Browser host process.
pub(crate) struct BrowserHostLink {
    run_id: RunId,
    run_state: RunState,
    open_lends: StdMutex<BTreeMap<String, OpenRemoteLend>>,
    transport: StdMutex<Option<ActiveTransport>>,
    next_id: AtomicI64,
    pending: PendingMap,
    streams: StreamMap,
    /// Active `page.route` / `session.route` / `page.on_dialog` calls on this
    /// link: maps `remote_call_id` -> `(local_call_id, local_client)`.
    handler_calls: HandlerMap,
    /// Cancelled only when `shutdown()` tears down the link (after `run.finish`
    /// has been sent), independent of the parent Run's cancellation token.
    shutdown: CancellationToken,
    /// Browser host governor and this Run's share for page admission (ADR 0040;
    /// issue 754).
    host_governor: HostGovernor,
    run_share: RunShare,
    /// Set once the Browser host has emitted its first `engine.system_info`
    /// sample so `HostGovernor` admits pages using its reported targets.
    governor_reported: AtomicBool,
    /// Live `BrowserPage` permits held per open remote page; dropped on
    /// `page.close`, `page.close` event, `session.close`, or Run close.
    page_permits: StdMutex<BTreeMap<PageId, Permit>>,
    /// Settled protocol minor and pre-built per-field minor table (ADR 0096;
    /// ticket #755), initialized once after `hello`.
    negotiated: OnceLock<negotiation::NegotiatedProtocol>,
    /// Offline/reconnect lifecycle tracker (ADR 0056; issue 756).
    tracker: Arc<OfflineSessionTracker>,
    /// Run progress handle so personal offline transitions raise and clear the
    /// `"your browser is offline"` Human pause.
    progress: Progress,
    /// Clock used to date offline Human pauses.
    clock: Clock,
    /// Lease/pause bound for waiting calls while a personal Browser host is offline.
    offline_wait_bound: Duration,
    /// Session ID associated with this link once opened (for pause reporting).
    session_id: StdMutex<Option<SessionId>>,
    /// Known-certificates store + Audit log for syncing pins and recording
    /// first pins/changes reported back by the Browser host (ADR 0042; #754).
    known_certificates: KnownCertificates,
    audit: AuditLog,
    /// Forwarded Run settings cached for re-initializing a reconnecting
    /// personal Browser host.
    run_settings: Map<String, Value>,
    /// Events bus for re-subscribing after personal Browser host reconnect.
    events: Events,
    /// Run trace for mirroring trace lines after reconnect.
    run_trace: RunTrace,
    /// Keeps a personal host waiter registered on [`PersonalHostRegistry`]
    /// until this link shuts down.
    _personal_guard: Option<PersonalWaiterGuard>,
    /// Owner of this link's reader/writer/event/reconnect tasks.
    owner: TaskOwner,
}

impl BrowserHostLink {
    /// Connects to `connection` (`mode = "hosted"`), exchanges `hello`
    /// announcing `Product::Collie` (ADR 0095) with `token`, syncs certificate
    /// pins, starts a remote Run with `run_settings`, and subscribes to remote
    /// page events.
    #[expect(
        clippy::too_many_arguments,
        reason = "opening a Browser host link takes the socket, auth, Run identity/settings and engine handles"
    )]
    async fn open_hosted(
        connection: Connection,
        token: String,
        product_version: ProductVersion,
        run: &RunParts,
        run_settings: Map<String, Value>,
        events: Events,
        known_certificates: KnownCertificates,
        audit: AuditLog,
        remote: Arc<RemoteSessions>,
    ) -> Result<Arc<Self>, CallError> {
        let link = Self::construct(
            HostKind::Hosted,
            run,
            run_settings,
            events,
            known_certificates,
            audit,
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
    async fn open_personal(
        first: AcceptedPersonalHost,
        mut reconnect_rx: mpsc::Receiver<AcceptedPersonalHost>,
        waiter_guard: PersonalWaiterGuard,
        run: &RunParts,
        run_settings: Map<String, Value>,
        events: Events,
        known_certificates: KnownCertificates,
        audit: AuditLog,
        remote: Arc<RemoteSessions>,
    ) -> Result<Arc<Self>, CallError> {
        let link = Self::construct(
            HostKind::Personal,
            run,
            run_settings,
            events,
            known_certificates,
            audit,
            Some(waiter_guard),
        );
        let _ = link.negotiated.set(first.negotiated);
        link.attach_connection(first.connection, Arc::clone(&remote));

        let setup: Result<(), CallError> = async {
            link.sync_cert_pins_to_host().await;
            link.start_remote_run().await?;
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

    fn construct(
        kind: HostKind,
        run: &RunParts,
        run_settings: Map<String, Value>,
        events: Events,
        known_certificates: KnownCertificates,
        audit: AuditLog,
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
        Arc::new(Self {
            run_id: run.identity.id().clone(),
            run_state: run.state.clone(),
            open_lends: StdMutex::new(BTreeMap::new()),
            transport: StdMutex::new(None),
            next_id: AtomicI64::new(1),
            pending: Arc::new(AsyncMutex::new(BTreeMap::new())),
            streams: Arc::new(AsyncMutex::new(BTreeMap::new())),
            handler_calls: Arc::new(AsyncMutex::new(BTreeMap::new())),
            shutdown,
            host_governor,
            run_share,
            governor_reported: AtomicBool::new(false),
            page_permits: StdMutex::new(BTreeMap::new()),
            negotiated: OnceLock::new(),
            tracker: Arc::new(OfflineSessionTracker::new(kind, SessionState::Opening)),
            progress: run.progress.clone(),
            clock: run.identity.clock(),
            offline_wait_bound,
            session_id: StdMutex::new(None),
            known_certificates,
            audit,
            run_settings,
            events,
            run_trace: run.trace.clone(),
            _personal_guard: personal_guard,
            owner,
        })
    }

    /// Attaches `connection`'s reader and writer tasks to this link, replacing
    /// any previous transport.
    fn attach_connection(self: &Arc<Self>, connection: Connection, remote: Arc<RemoteSessions>) {
        let transport_shutdown = self.shutdown.child_token();
        let (reader, writer) = connection.split();
        let (outgoing, outgoing_rx) = mpsc::channel::<Outbound>(OUTGOING_CAPACITY);

        if let Some(previous) = self.transport.lock().replace(ActiveTransport {
            outgoing: outgoing.clone(),
            transport_shutdown: transport_shutdown.clone(),
        }) {
            previous.transport_shutdown.cancel();
        }

        spawn_writer(
            &self.owner,
            writer,
            outgoing_rx,
            transport_shutdown.clone(),
            Arc::clone(&self.pending),
            Arc::clone(&self.streams),
            Arc::clone(&self.handler_calls),
        );

        LinkReader {
            pending: Arc::clone(&self.pending),
            streams: Arc::clone(&self.streams),
            handlers: Arc::clone(&self.handler_calls),
            outgoing,
            remote,
            link: Arc::downgrade(self),
            tasks: self.owner.clone(),
            run_trace: self.run_trace.clone(),
            known_certificates: self.known_certificates.clone(),
            audit: self.audit.clone(),
            clock: self.clock,
        }
        .spawn(reader, transport_shutdown);
    }

    fn current_outgoing(&self) -> Option<mpsc::Sender<Outbound>> {
        self.transport.lock().as_ref().map(|t| t.outgoing.clone())
    }

    /// Sends one `$/attach_lease` notification over this Browser host link
    /// (grant, renewal, or lease termination, ADR 0003).
    async fn send_attach_lease(&self, notice: &AttachLeaseNotice) {
        if let Some(outgoing) = self.current_outgoing() {
            let bytes = wire::notification_line(ATTACH_LEASE_NOTIFICATION, notice);
            let _ = outgoing.send(Outbound::Bytes(bytes)).await;
        }
    }

    /// Records a remote raw CDP attach cut in Run state and the Audit log (ADR 0003).
    async fn record_remote_attach_cut(
        &self,
        cdp_endpoint_id: &str,
        page_id: &str,
        session_id: &str,
        work_item_id: Option<&str>,
        reason: AttachCutReason,
    ) {
        let attach_id = cdp_endpoint_id.to_owned();
        let cut_at = self.clock.wall();
        let _ = self
            .run_state
            .write(move |conn| {
                goodfetch_engine::run_state::raw_cdp_attaches::record_cut(
                    conn, &attach_id, reason, cut_at,
                )
            })
            .await;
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
    /// the Audit log once.
    async fn handle_attach_cut(&self, notice: AttachCutNotice) {
        let removed = self.open_lends.lock().remove(&notice.cdp_endpoint_id);
        let Some(open) = removed else {
            return;
        };
        open.stop_forwarder.cancel();
        let work_item_id = open
            .work_item_id
            .as_deref()
            .or(notice.work_item_id.as_deref());
        self.record_remote_attach_cut(
            &notice.cdp_endpoint_id,
            &open.page_id,
            &open.session_id,
            work_item_id,
            notice.reason,
        )
        .await;
    }

    /// Registers a newly opened remote raw CDP attach, records it in Run state
    /// and the Audit log, and spawns a renewal/cut forwarder when lease-bound.
    async fn register_remote_lend(
        self: &Arc<Self>,
        cdp_endpoint_id: String,
        page_id: String,
        reservation: Option<AttachReservation>,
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
        let opened_at = self.clock.wall();
        let aid = cdp_endpoint_id.clone();
        let pid = page_id.clone();
        let sid = session_id.clone();
        let wid = work_item_id.clone();
        let _ = self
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
            .await;

        let mut details = json!({
            "cdp_endpoint_id": cdp_endpoint_id,
            "page_id": page_id,
            "session_id": session_id,
        });
        if let Some(ref wid) = work_item_id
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

        let stop_forwarder = self.shutdown.child_token();
        if let Some(ref res) = reservation {
            self.spawn_attach_lease_forwarder(res, cdp_endpoint_id.clone(), stop_forwarder.clone());
        }

        self.open_lends.lock().insert(
            cdp_endpoint_id.clone(),
            OpenRemoteLend {
                cdp_endpoint_id,
                page_id,
                session_id,
                work_item_id,
                stop_forwarder,
                _reservation: reservation,
            },
        );
    }

    /// Forwards lease renewals and termination from `reservation` over this
    /// Browser host link via `$/attach_lease` until `stop` cancels or the lease ends.
    fn spawn_attach_lease_forwarder(
        self: &Arc<Self>,
        reservation: &AttachReservation,
        cdp_endpoint_id: String,
        stop: CancellationToken,
    ) {
        let mut rx = reservation.signal.clone();
        let link = Arc::clone(self);
        self.owner.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    changed = rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let signal = *rx.borrow_and_update();
                        match signal {
                            AttachLeaseSignal::Active { remaining } => {
                                let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
                                link.send_attach_lease(&AttachLeaseNotice::Renew {
                                    cdp_endpoint_id: cdp_endpoint_id.clone(),
                                    remaining_ms,
                                })
                                .await;
                            }
                            AttachLeaseSignal::Ended(end_reason) => {
                                link.send_attach_lease(&AttachLeaseNotice::Cut {
                                    cdp_endpoint_id: cdp_endpoint_id.clone(),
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
    async fn sync_cert_pins_to_host(&self) {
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

    async fn start_remote_run(&self) -> Result<(), CallError> {
        let start_params = json!({
            "run_id": self.run_id,
            "settings": self.run_settings,
        });
        self.call_raw(RUN_START.name, start_params, CancellationToken::new(), true)
            .await
            .map(drop)
    }

    /// Handles an unexpected transport drop on this link (`LinkReader` EOF
    /// while `!self.shutdown.is_cancelled()`).
    async fn on_transport_lost(self: &Arc<Self>, remote: &RemoteSessions) {
        if self.shutdown.is_cancelled() {
            return;
        }
        // Detach the dead outgoing channel so subsequent calls observe offline.
        if let Some(previous) = self.transport.lock().take() {
            previous.transport_shutdown.cancel();
        }
        // Record every open remote raw CDP attach on this link as `unconfirmed`
        // in the Audit log and Run state (ADR 0003).
        let dropped: Vec<OpenRemoteLend> = {
            let mut lends = self.open_lends.lock();
            std::mem::take(&mut *lends).into_values().collect()
        };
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
    }

    /// Attaches a reconnected personal Browser host transport and transitions
    /// the tracker back to `Open` (clearing `"your browser is offline"`).
    async fn handle_personal_reconnect(
        self: &Arc<Self>,
        accepted: AcceptedPersonalHost,
        remote: Arc<RemoteSessions>,
    ) {
        self.attach_connection(accepted.connection, Arc::clone(&remote));
        self.sync_cert_pins_to_host().await;
        if self.start_remote_run().await.is_err() {
            return;
        }
        self.start_event_bridge(remote);
        let _ = self.tracker.on_host_back(true).await;
    }

    /// When this link is a `Personal` Browser host currently `Offline`, waits
    /// for `HostBack` bounded by `offline_wait_bound` and `cancel`.
    async fn wait_if_offline(&self, cancel: &CancellationToken) -> Result<(), CallError> {
        if self.tracker.kind() != HostKind::Personal {
            return Ok(());
        }
        if !matches!(self.tracker.state().await, SessionState::Offline(_)) {
            return Ok(());
        }
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(CallError::new(
                    &CALL_CANCELLED,
                    "call cancelled while waiting for personal Browser host to reconnect",
                    &CallCancelledDetails {
                        by: CancelledBy::Program,
                        closed: None,
                        person: None,
                    },
                ));
            }
            res = self.tracker.wait_for_return(self.offline_wait_bound) => res?,
        };
        match outcome {
            HostBackOutcome::Resumed | HostBackOutcome::Reopen => Ok(()),
            HostBackOutcome::BrowserQuit => Err(CallError::new(
                &CLOSED,
                "the browser on the person's Browser host quit while it was offline",
                &json!({ "by": "browser", "closed": "browser" }),
            )),
        }
    }

    /// Subscribes to `events.subscribe` on the Browser host and re-publishes
    /// every page/Session event (`page.download`, `page.popup`, `session.page`,
    /// `page.close`, `page.request`, `page.response`, etc.) onto the engine's
    /// `Events`, registering any newly announced `page_id` first and updating
    /// [`HostGovernor`] on `engine.system_info`.
    fn start_event_bridge(self: &Arc<Self>, remote: Arc<RemoteSessions>) {
        let Some(outgoing) = self.current_outgoing() else {
            return;
        };
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, mut rx) = mpsc::channel::<Vec<Value>>(64);
        let (reply_tx, _reply_rx) = oneshot::channel();
        let subscribe_params = EventsSubscribeParams::default();
        if let Ok(line) = wire::request_line(&id, EVENTS_SUBSCRIBE.name, &subscribe_params) {
            let _ = outgoing.try_send(Outbound::Request {
                id: id.clone(),
                bytes: line,
                reply: reply_tx,
                handler: None,
                stream: Some(tx),
            });
            let credit = wire::notification_line(
                CREDIT,
                &CreditParams {
                    id: id.clone(),
                    credits: EVENT_CREDITS,
                },
            );
            let _ = outgoing.try_send(Outbound::Bytes(credit));
        }
        let shutdown = self
            .transport
            .lock()
            .as_ref()
            .map_or_else(|| self.shutdown.clone(), |t| t.transport_shutdown.clone());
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
                for envelope in batch {
                    let Some(name) = envelope.get("event").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(data) = envelope.get("data") else {
                        continue;
                    };
                    // Feed Browser host governor reports into HostGovernor (ADR 0040; issue 754).
                    if name == "engine.system_info" {
                        link.update_governor(data);
                    }
                    // Release governor permit when a remote page closes.
                    if name == "page.close"
                        && let Some(pid) = data.get("page_id").and_then(Value::as_str)
                    {
                        link.release_page_permit(&PageId(pid.to_owned()));
                    }
                    // Register any newly announced page_id (popups, session pages)
                    // BEFORE publishing the event to subscribers.
                    remote.register_announced_pages(data, &link);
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
                if count > 0 {
                    let refill = wire::notification_line(
                        CREDIT,
                        &CreditParams {
                            id: id.clone(),
                            credits: count,
                        },
                    );
                    if outgoing.send(Outbound::Bytes(refill)).await.is_err() {
                        break;
                    }
                }
            }
        });
    }

    /// Feeds one `engine.system_info` report from the Browser host into
    /// [`HostGovernor`] (ADR 0040; issue 754).
    fn update_governor(&self, data: &Value) {
        if let Ok(info) = serde_json::from_value::<SystemInfo>(data.clone()) {
            self.host_governor.report(&info);
            self.governor_reported.store(true, Ordering::Release);
        }
    }

    /// Admits a new remote page through the Browser host's [`HostGovernor`]
    /// once it has reported its first sample, throttling under pressure rather
    /// than failing (ADR 0040; issue 754).
    async fn admit_new_page(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<Permit>, CallError> {
        if !self.governor_reported.load(Ordering::Acquire) {
            return Ok(None);
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(CallError::new(
                &CALL_CANCELLED,
                "cancelled while waiting for Browser host governor page admission",
                &CallCancelledDetails {
                    by: CancelledBy::Program,
                    closed: None,
                    person: None,
                },
            )),
            permit = self.run_share.admit(WorkKind::BrowserPage) => Ok(Some(permit)),
        }
    }

    fn store_page_permit(&self, page_id: PageId, permit: Option<Permit>) {
        if let Some(permit) = permit {
            self.page_permits.lock().insert(page_id, permit);
        }
    }

    fn release_page_permit(&self, page_id: &PageId) {
        self.page_permits.lock().remove(page_id);
    }

    /// Synchronously assigns an ID, attaches `_meta` Trace context, and queues
    /// one outbound JSON-RPC call in strict arrival order before returning.
    fn enqueue_call(
        &self,
        method: &'static str,
        mut params: Value,
        with_trace: bool,
        handler: Option<(RequestId, Client)>,
        streaming: bool,
    ) -> Result<EnqueuedCall, CallError> {
        if let Some(negotiated) = self.negotiated.get() {
            negotiated.check_call(method, &params)?;
        }
        let outgoing = self.current_outgoing().ok_or_else(|| {
            unreachable_error("the Browser host connection closed before the request was sent")
        })?;
        let span = if with_trace {
            trace::client_span(method)
        } else {
            tracing::Span::none()
        };
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        if with_trace {
            trace::record_id(&span, &id);
            inject_meta(&span, &mut params);
        }
        let bytes = wire::request_line(&id, method, &params).map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        })?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let (stream_tx, stream_rx) = if streaming {
            let (tx, rx) = mpsc::channel(32);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let has_handler = handler.is_some();
        outgoing
            .try_send(Outbound::Request {
                id: id.clone(),
                bytes,
                reply: reply_tx,
                handler,
                stream: stream_tx,
            })
            .map_err(|_| {
                unreachable_error("the Browser host connection closed or backpressured before the request was sent")
            })?;
        Ok(EnqueuedCall {
            id,
            span,
            reply_rx,
            has_handler,
            stream_rx,
        })
    }

    /// Awaits an already-enqueued non-streaming request, cancelling remotely on
    /// `cancel`.
    async fn await_call(
        &self,
        enqueued: EnqueuedCall,
        cancel: CancellationToken,
        with_trace: bool,
    ) -> Result<Value, CallError> {
        let EnqueuedCall {
            id,
            span,
            mut reply_rx,
            has_handler,
            ..
        } = enqueued;
        let answer = async {
            tokio::select! {
                biased;
                reply = &mut reply_rx => reply,
                () = cancel.cancelled() => {
                    if let Some(outgoing) = self.current_outgoing() {
                        let cancel_line = wire::notification_line(CANCEL, &CancelParams { id: id.clone() });
                        let _ = outgoing.send(Outbound::Bytes(cancel_line)).await;
                    }
                    reply_rx.await
                }
            }
        }
        .instrument(span.clone())
        .await;

        if has_handler {
            self.handler_calls.lock().await.remove(&id);
        }
        decode_reply(
            answer,
            &span,
            with_trace,
            || "the Browser host closed the connection before answering",
        )
    }

    /// Awaits an already-enqueued streaming call, bridging credits and
    /// `$/events` batches.
    async fn await_streaming(
        self: &Arc<Self>,
        enqueued: EnqueuedCall,
        context: &CallContext,
        remote: &Arc<RemoteSessions>,
    ) -> Result<Value, CallError> {
        let EnqueuedCall {
            id,
            span,
            mut reply_rx,
            stream_rx,
            ..
        } = enqueued;
        let mut stream_rx = stream_rx.expect("invariant: streaming call created stream channel");
        let stream = context.stream();
        let local_call_id = context.id();
        let cancel = context.cancellation();
        let mut cancel_sent = false;

        let answer = async {
            loop {
                tokio::select! {
                    biased;
                    reply = &mut reply_rx => break reply,
                    () = cancel.cancelled(), if !cancel_sent => {
                        cancel_sent = true;
                        if let Some(outgoing) = self.current_outgoing() {
                            let cancel_line = wire::notification_line(CANCEL, &CancelParams { id: id.clone() });
                            let _ = outgoing.send(Outbound::Bytes(cancel_line)).await;
                        }
                    }
                    Some(batch) = stream_rx.recv() => {
                        self.forward_event_batch(batch, remote, local_call_id, stream).await;
                    }
                    granted = stream.spend(256) => {
                        let count = u32::try_from(granted).unwrap_or(u32::MAX);
                        let msg = wire::notification_line(
                            CREDIT,
                            &CreditParams {
                                id: id.clone(),
                                credits: count,
                            },
                        );
                        if let Some(outgoing) = self.current_outgoing() {
                            let _ = outgoing.send(Outbound::Bytes(msg)).await;
                        }
                    }
                }
            }
        }
        .instrument(span.clone())
        .await;

        self.streams.lock().await.remove(&id);
        while let Ok(batch) = stream_rx.try_recv() {
            self.forward_event_batch(batch, remote, local_call_id, stream)
                .await;
        }

        decode_reply(
            answer,
            &span,
            true,
            || "the Browser host closed the connection while streaming",
        )
    }

    /// Sends one JSON-RPC request to the Browser host under a `CLIENT` span
    /// (ADR 0132), injecting `params._meta` while the engine exports spans.
    pub(crate) async fn call(
        &self,
        method: &'static str,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value, CallError> {
        self.call_raw(method, params, cancel, true).await
    }

    async fn call_raw(
        &self,
        method: &'static str,
        params: Value,
        cancel: CancellationToken,
        with_trace: bool,
    ) -> Result<Value, CallError> {
        let enqueued = self.enqueue_call(method, params, with_trace, None, false)?;
        self.await_call(enqueued, cancel, with_trace).await
    }

    /// Finishes the remote Run and closes the connection so a listening
    /// Browser host wipes its profile and exits.
    pub(crate) async fn finish_and_close(&self) {
        self.tracker.set_lifecycle(SessionState::Closed).await;
        self.page_permits.lock().clear();
        let _ = self
            .call_raw(
                RUN_FINISH.name,
                json!({ "run_id": self.run_id }),
                CancellationToken::new(),
                false,
            )
            .await;
        self.shutdown().await;
    }

    async fn shutdown(&self) {
        self.shutdown.cancel();
        if let Some(t) = self.transport.lock().take() {
            t.transport_shutdown.cancel();
        }
        self.owner.stop().await;
    }

    /// Routes over this link the pages `batch` announces, then forwards it
    /// to the program as `$/events` of `local_call_id` on `stream`.
    async fn forward_event_batch(
        self: &Arc<Self>,
        batch: Vec<Value>,
        remote: &RemoteSessions,
        local_call_id: &RequestId,
        stream: &goodfetch_engine::CallStream,
    ) {
        for event in &batch {
            if let Some(data) = event.get("data") {
                remote.register_announced_pages(data, self);
            }
        }
        let payload = json!({
            "id": local_call_id,
            "events": batch,
        });
        let _ = stream.notify(EVENTS, &payload).await;
    }
}

fn inject_meta(span: &tracing::Span, params: &mut Value) {
    let sent = trace::sent(span);
    let raw = trace::in_raw_call();
    if (raw || sent.is_some())
        && let Value::Object(members) = params
    {
        let TraceContext {
            traceparent,
            tracestate,
        } = sent.unwrap_or_default();
        let meta = RequestMeta {
            traceparent,
            tracestate,
            raw,
            form: None,
        };
        members.insert(
            META.to_owned(),
            serde_json::to_value(meta).expect("invariant: RequestMeta encodes as JSON"),
        );
    }
}

fn decode_reply(
    answer: Result<Result<Received, ErrorObject>, oneshot::error::RecvError>,
    span: &tracing::Span,
    with_trace: bool,
    closed_message: impl FnOnce() -> &'static str,
) -> Result<Value, CallError> {
    match answer {
        Ok(Ok(received)) => received.read::<Value>().map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        }),
        Ok(Err(error)) => {
            if with_trace {
                trace::record_failure(span, &error.data.code, error.code);
            }
            Err(CallError::from_wire(error))
        }
        Err(_) => Err(unreachable_error(closed_message())),
    }
}

/// The reader of one Browser host link: what it hands each incoming
/// reply, `$/events` batch, Run trace line, cert pin report and reverse
/// handler request to.
struct LinkReader {
    pending: PendingMap,
    streams: StreamMap,
    handlers: HandlerMap,
    outgoing: mpsc::Sender<Outbound>,
    remote: Arc<RemoteSessions>,
    link: std::sync::Weak<BrowserHostLink>,
    tasks: TaskStarter,
    run_trace: RunTrace,
    known_certificates: KnownCertificates,
    audit: AuditLog,
    clock: Clock,
}

fn spawn_writer(
    owner: &TaskOwner,
    mut writer: goodfetch_engine::transport::ConnectionWriter,
    mut outgoing_rx: mpsc::Receiver<Outbound>,
    shutdown: CancellationToken,
    pending: PendingMap,
    streams: StreamMap,
    handlers: HandlerMap,
) {
    owner.spawn(async move {
        loop {
            let item = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                item = outgoing_rx.recv() => match item {
                    Some(item) => item,
                    None => break,
                },
            };
            let bytes = match item {
                Outbound::Bytes(bytes) => bytes,
                Outbound::Request {
                    id,
                    bytes,
                    reply,
                    handler,
                    stream,
                } => {
                    pending.lock().await.insert(id.clone(), reply);
                    if let Some(entry) = handler {
                        handlers.lock().await.insert(id.clone(), entry);
                    }
                    if let Some(tx) = stream {
                        streams.lock().await.insert(id, tx);
                    }
                    bytes
                }
            };
            if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });
}

impl LinkReader {
    /// Reads `reader` on the link's tasks until `shutdown` or the end of
    /// the connection, dispatching each line it frames.
    fn spawn(
        self,
        mut reader: goodfetch_engine::transport::ConnectionReader,
        shutdown: CancellationToken,
    ) {
        let tasks = self.tasks.clone();
        tasks.spawn(async move {
            let mut framer = Framer::new(MAX_MESSAGE_BYTES);
            let mut buf = vec![0_u8; READ_CHUNK];
            let mut decoded = Vec::new();
            let mut unexpected_eof = false;
            loop {
                let outcome = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    read = reader.read(&mut buf) => read,
                };
                match outcome {
                    Ok(0) | Err(_) => {
                        decoded.extend(framer.finish());
                        for frame in decoded.drain(..) {
                            if let Frame::Line(bytes) = frame {
                                self.dispatch(bytes).await;
                            }
                        }
                        unexpected_eof = !shutdown.is_cancelled();
                        break;
                    }
                    Ok(read) => {
                        framer.feed(&buf[..read], &mut decoded);
                        for frame in decoded.drain(..) {
                            if let Frame::Line(bytes) = frame {
                                self.dispatch(bytes).await;
                            }
                        }
                    }
                }
            }
            self.pending.lock().await.clear();
            self.streams.lock().await.clear();
            if unexpected_eof && let Some(link) = self.link.upgrade() {
                link.on_transport_lost(&self.remote).await;
            }
        });
    }

    async fn dispatch(&self, bytes: Vec<u8>) {
        let Ok(incoming) = decode(bytes) else {
            return;
        };
        match incoming {
            Incoming::Reply { id, answer } => {
                if let Some(tx) = self.pending.lock().await.remove(&id) {
                    let _ = tx.send(answer);
                }
            }
            Incoming::Notification(notification) => {
                let method = notification.method();
                if method == EVENTS
                    && let Some(raw) = notification.params()
                    && let Ok(batch) = serde_json::from_str::<Value>(raw)
                    && let Some(id_val) = batch.get("id")
                    && let Ok(id) = serde_json::from_value::<RequestId>(id_val.clone())
                    && let Some(events) = batch.get("events").and_then(Value::as_array)
                {
                    let sender = self.streams.lock().await.get(&id).cloned();
                    if let Some(sender) = sender {
                        let _ = sender.send(events.clone()).await;
                    }
                } else if method == RUN_TRACE_NOTIFICATION
                    && let Some(raw) = notification.params()
                    && let Ok(entry) = serde_json::from_str::<Value>(raw)
                    && let Some(file) = entry.get("file").and_then(Value::as_str)
                    && let Some(line) = entry.get("line").and_then(Value::as_str)
                {
                    let _ = self
                        .run_trace
                        .append_mirrored(file, line.as_bytes().to_vec())
                        .await;
                } else if method == CERT_PINNED_NOTIFICATION
                    && let Some(raw) = notification.params()
                    && let Ok(entry) = serde_json::from_str::<Value>(raw)
                {
                    self.record_mirrored_pin(&entry).await;
                } else if method == CERT_CHANGED_NOTIFICATION
                    && let Some(raw) = notification.params()
                    && let Ok(entry) = serde_json::from_str::<Value>(raw)
                {
                    self.record_mirrored_change(&entry).await;
                } else if method == ATTACH_CUT_NOTIFICATION
                    && let Some(raw) = notification.params()
                    && let Ok(notice) = serde_json::from_str::<AttachCutNotice>(raw)
                    && let Some(link) = self.link.upgrade()
                {
                    link.handle_attach_cut(notice).await;
                }
            }
            Incoming::Request { id, call } => {
                self.dispatch_handler_request(id, call).await;
            }
        }
    }

    fn parse_mirrored_cert<'a>(
        &self,
        entry: &'a Value,
        time_field: &str,
    ) -> Option<(&'a str, &'a str, KeyHash, Option<RunId>, jiff::Timestamp)> {
        let person = entry
            .get("person")
            .and_then(Value::as_str)
            .unwrap_or(CALLER);
        let host = entry.get("host").and_then(Value::as_str)?;
        let spki = entry.get("spki_sha256").and_then(Value::as_str)?;
        let key = KeyHash::from_text(spki)?;
        let run_id = entry
            .get("run_id")
            .and_then(Value::as_str)
            .and_then(|raw| RunId::parse(raw).ok());
        let at = entry
            .get(time_field)
            .and_then(Value::as_str)
            .and_then(|raw| raw.parse::<jiff::Timestamp>().ok())
            .unwrap_or_else(|| self.clock.timestamp());
        Some((person, host, key, run_id, at))
    }

    async fn record_mirrored_pin(&self, entry: &Value) {
        let Some((person, host, key, run_id, pinned_at)) =
            self.parse_mirrored_cert(entry, "pinned_at")
        else {
            return;
        };
        if let Ok(Pinned::First) = self
            .known_certificates
            .pin(person, host, &key, run_id.as_ref(), pinned_at)
            .await
        {
            let origin = Origin {
                actor: Actor::Engine,
                surface: None,
                run_id,
                layer: None,
            };
            let _ = self
                .audit
                .record(
                    &origin,
                    &CERTIFICATE_PINNED,
                    json!({
                        "host": host,
                        "spki_sha256": key.to_string(),
                        "via": "browser_host",
                    }),
                    pinned_at,
                )
                .await;
        }
    }

    async fn record_mirrored_change(&self, entry: &Value) {
        let Some((person, host, key, run_id, seen_at)) = self.parse_mirrored_cert(entry, "seen_at")
        else {
            return;
        };
        let _ = self
            .known_certificates
            .record_change(person, host, &key, run_id.as_ref(), seen_at)
            .await;
    }

    async fn dispatch_handler_request(&self, id: RequestId, call: goodfetch_engine::framing::Call) {
        let method = call.method().to_owned();
        let handler_req = if method == ROUTE_HANDLE.name {
            Some(&ROUTE_HANDLE)
        } else if method == DIALOG_HANDLE.name {
            Some(&DIALOG_HANDLE)
        } else {
            None
        };
        let Some(handler_req) = handler_req else {
            return;
        };
        let mut params: Value = call
            .params()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_else(|| json!({}));
        if let Value::Object(obj) = &mut params {
            obj.remove(META);
        }
        let Some(remote_call_id) = params
            .get("id")
            .cloned()
            .and_then(|v| serde_json::from_value::<RequestId>(v).ok())
        else {
            return;
        };
        let Some((local_call_id, client)) =
            self.handlers.lock().await.get(&remote_call_id).cloned()
        else {
            return;
        };
        if let Some(link) = self.link.upgrade() {
            if let Some(route_id) = params.get("route_id").and_then(Value::as_str) {
                self.remote
                    .register_route(route_id.to_owned(), Arc::clone(&link));
            }
            if let Some(dialog_id) = params.get("dialog_id").and_then(Value::as_str) {
                self.remote.register_dialog(dialog_id.to_owned(), link);
            }
        }
        if let Value::Object(obj) = &mut params {
            obj.insert(
                "id".to_owned(),
                serde_json::to_value(&local_call_id).expect("invariant: RequestId encodes as JSON"),
            );
        }
        let reply_outgoing = self.outgoing.clone();
        self.tasks.spawn(async move {
            let response_line = match client.send::<Value>(handler_req, &params).await {
                Ok(mut sent) => match sent.answer().await {
                    Ok(result) => wire::success_line(&id, &result).ok(),
                    Err(goodfetch_engine::client::ClientRequestError::Failed {
                        code,
                        retryable,
                        message,
                        details,
                    }) => Some(wire::line(&ErrorResponse {
                        jsonrpc: Version,
                        id: Some(id),
                        error: ErrorObject {
                            code: goodfetch_protocol::catalog::ErrorGroup::Program.json_rpc_class(),
                            message,
                            data: goodfetch_protocol::jsonrpc::ErrorData {
                                code,
                                retryable,
                                details,
                            },
                        },
                    })),
                    Err(_) => Some(wire::line(&ErrorResponse {
                        jsonrpc: Version,
                        id: Some(id),
                        error: ErrorObject {
                            code: ProtocolFailure::InternalError.code(),
                            message: "the program connection ended before answering the handler"
                                .to_owned(),
                            data: goodfetch_protocol::jsonrpc::ErrorData {
                                code: ProtocolFailure::InternalError.name().to_owned(),
                                retryable: false,
                                details: Map::new(),
                            },
                        },
                    })),
                },
                Err(_) => None,
            };
            if let Some(bytes) = response_line {
                let _ = reply_outgoing.send(Outbound::Bytes(bytes)).await;
            }
        });
    }
}

/// Lookup returning the active crawl handler's [`LeaseCheck`] for `(run, session)`.
pub(crate) type HandlerLeaseLookup =
    Arc<dyn Fn(&RunId, &SessionId) -> Option<Arc<dyn LeaseCheck>> + Send + Sync>;

/// Routing table of Sessions currently driven through Browser hosts on this
/// engine.
pub(crate) struct RemoteSessions {
    state: StdMutex<RemoteState>,
    personal: Arc<PersonalHostRegistry>,
    lease_lookup: HandlerLeaseLookup,
}

#[derive(Default)]
struct RemoteState {
    /// Default Session link per Run (for `run.new_page`).
    default_sessions: BTreeMap<RunId, Arc<BrowserHostLink>>,
    /// All open remote links per Run, so Run teardown closes every link.
    run_links: BTreeMap<RunId, Vec<Arc<BrowserHostLink>>>,
    /// Open remote Session ID -> link.
    sessions: BTreeMap<SessionId, Arc<BrowserHostLink>>,
    /// Closed remote Session ID -> owning `RunId` (pruned when that Run closes).
    closed_sessions: BTreeMap<SessionId, RunId>,
    /// Open remote Page ID -> link.
    pages: BTreeMap<PageId, Arc<BrowserHostLink>>,
    /// Active route ID -> link.
    routes: BTreeMap<String, Arc<BrowserHostLink>>,
    /// Active dialog ID -> link.
    dialogs: BTreeMap<String, Arc<BrowserHostLink>>,
    /// Active CDP session ID -> link.
    cdp_sessions: BTreeMap<String, Arc<BrowserHostLink>>,
    /// Active Lent endpoint ID -> link.
    lends: BTreeMap<String, Arc<BrowserHostLink>>,
    /// Work-item lease checks bound to remote handler pages (ADR 0003).
    page_leases: BTreeMap<PageId, Arc<dyn LeaseCheck>>,
}

impl RemoteSessions {
    pub(crate) fn new(lease_lookup: HandlerLeaseLookup) -> Self {
        Self {
            state: StdMutex::default(),
            personal: Arc::default(),
            lease_lookup,
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, RemoteState> {
        self.state.lock()
    }

    /// Binds a crawl work item's [`LeaseCheck`] to a remote Browser host page
    /// so `page.lend()` reserves its Session and forwards lease time and cuts
    /// over the Browser host link (ADR 0003).
    pub(crate) fn bind_page_lease(&self, page_id: PageId, lease: Arc<dyn LeaseCheck>) {
        self.lock_state().page_leases.insert(page_id, lease);
    }

    /// Resolves any active crawl handler's [`LeaseCheck`] via `lease_lookup`
    /// and binds it to `page_id` on `link` (ADR 0003).
    fn bind_lease_if_handler_page(&self, link: &BrowserHostLink, page_id: &PageId) {
        let session_id = link
            .session_id
            .lock()
            .clone()
            .unwrap_or_else(|| SessionId(String::new()));
        if let Some(lease) = (self.lease_lookup)(&link.run_id, &session_id) {
            self.bind_page_lease(page_id.clone(), lease);
        }
    }

    pub(crate) fn register_page(&self, page_id: PageId, link: Arc<BrowserHostLink>) {
        self.lock_state().pages.insert(page_id, link);
    }

    pub(crate) fn register_route(&self, route_id: String, link: Arc<BrowserHostLink>) {
        self.lock_state().routes.insert(route_id, link);
    }

    pub(crate) fn register_dialog(&self, dialog_id: String, link: Arc<BrowserHostLink>) {
        self.lock_state().dialogs.insert(dialog_id, link);
    }

    fn drop_lends_for_link(&self, link: &Arc<BrowserHostLink>) {
        self.lock_state().lends.retain(|_, l| !Arc::ptr_eq(l, link));
    }

    fn drop_page_leases_for_link(&self, link: &Arc<BrowserHostLink>) {
        let mut state = self.lock_state();
        let doomed: Vec<PageId> = state
            .pages
            .iter()
            .filter(|(_, l)| Arc::ptr_eq(l, link))
            .map(|(pid, _)| pid.clone())
            .collect();
        for pid in doomed {
            state.page_leases.remove(&pid);
        }
    }

    /// Routes over `link` the page, and the popup's page, an event's `data`
    /// announces, propagating any work-item lease to popups (ADR 0003).
    fn register_announced_pages(&self, data: &Value, link: &Arc<BrowserHostLink>) {
        let opener_lease = if let Some(page_id) = data.get("page_id").and_then(Value::as_str) {
            let pid = PageId(page_id.to_owned());
            self.register_page(pid.clone(), Arc::clone(link));
            let existing = self.lock_state().page_leases.get(&pid).cloned();
            if existing.is_none() {
                self.bind_lease_if_handler_page(link, &pid);
                self.lock_state().page_leases.get(&pid).cloned()
            } else {
                existing
            }
        } else {
            None
        };
        if let Some(popup_id) = data
            .get("popup")
            .and_then(|popup| popup.get("page_id"))
            .and_then(Value::as_str)
        {
            let popup_pid = PageId(popup_id.to_owned());
            self.register_page(popup_pid.clone(), Arc::clone(link));
            if let Some(lease) = opener_lease {
                self.bind_page_lease(popup_pid, lease);
            } else {
                self.bind_lease_if_handler_page(link, &popup_pid);
            }
        }
    }

    /// The link of `run_id`'s default Session, which its `run.new_page`
    /// calls go over: connected to `config`'s Browser host on first call.
    async fn default_link(
        self: &Arc<Self>,
        run_id: &RunId,
        run: &RunParts,
        config: &BrowserHostSetting,
        context: &CallContext,
    ) -> Result<Arc<BrowserHostLink>, CallError> {
        let existing = self.lock_state().default_sessions.get(run_id).cloned();
        if let Some(link) = existing {
            return Ok(link);
        }
        let link = self.connect_for_run(run, config, context).await?;
        self.lock_state()
            .default_sessions
            .insert(run_id.clone(), Arc::clone(&link));
        Ok(link)
    }

    /// Routes over `link` the Session and the page a `run.new_session` or
    /// `run.new_page` `result` names, binding any crawl work-item lease on the
    /// opened page (ADR 0003).
    async fn register_opened(&self, result: &Value, link: &Arc<BrowserHostLink>) {
        let mut opened_page = None;
        {
            let mut state = self.lock_state();
            if let Some(sid) = result.get("session_id").and_then(Value::as_str) {
                let session_id = SessionId(sid.to_owned());
                *link.session_id.lock() = Some(session_id.clone());
                state.sessions.insert(session_id, Arc::clone(link));
            }
            if let Some(pid) = result.get("page_id").and_then(Value::as_str) {
                let page_id = PageId(pid.to_owned());
                state.pages.insert(page_id.clone(), Arc::clone(link));
                opened_page = Some(page_id);
            }
        }
        if let Some(page_id) = opened_page {
            self.bind_lease_if_handler_page(link, &page_id);
        }
        link.tracker.set_lifecycle(SessionState::Open).await;
    }

    /// The `RunId` that owns a remote `page_id`, if any (for `RunOfCall`).
    pub(crate) fn page_run(&self, page_id: &PageId) -> Option<RunId> {
        self.lock_state()
            .pages
            .get(page_id)
            .map(|link| link.run_id.clone())
    }

    /// Returns a `Guard` that routes any page/Session operation targeting a
    /// Browser host Session over its `BrowserHostLink` as one JSON-RPC message.
    ///
    /// Outbound calls are enqueued synchronously in strict JSON-RPC arrival
    /// order before returning the future so concurrent calls (`page.route`
    /// followed by `page.goto`, or repeated `route.*` answers) reach the
    /// Browser host in the exact order the program sent them.
    pub(crate) fn guard(self: &Arc<Self>) -> Guard {
        let remote = Arc::clone(self);
        Arc::new(move |operation, params, _read, context| {
            let state = remote.lock_state();
            if state.is_empty() {
                return None;
            }
            let parsed: Value = serde_json::from_str(params.json()).ok()?;
            let key = RouteKey::extract(&parsed)?;
            if !state.matches(&key) {
                return None;
            }
            if let RouteKey::Session(ref sid) = key
                && state.closed_sessions.contains_key(sid)
            {
                let sid = sid.clone();
                let context = context.clone();
                return Some(Box::pin(async move {
                    if operation.name == SESSION_CLOSE.name {
                        return Answered::encode(&context, &SessionClosed {});
                    }
                    Err(CallError::new(
                        &CLOSED,
                        format!("Session `{}` is closed.", sid.0),
                        &json!({ "session_id": sid.0 }),
                    ))
                }));
            }
            let link = state.lookup(&key)?;
            drop(state);

            let is_streaming = operation.kind == OperationKind::Event;
            let handler = if operation.name == PAGE_ROUTE.name
                || operation.name == SESSION_ROUTE.name
                || operation.name == PAGE_ON_DIALOG.name
            {
                Some((context.id().clone(), context.client().clone()))
            } else {
                None
            };

            let needs_deferred_enqueue = operation.name == SESSION_NEW_PAGE.name
                || operation.name == PAGE_LEND.name
                || (link.tracker.kind() == HostKind::Personal && link.current_outgoing().is_none());

            if needs_deferred_enqueue {
                let remote = Arc::clone(&remote);
                let context = context.clone();
                return Some(Box::pin(async move {
                    link.wait_if_offline(context.cancellation()).await?;
                    let permit = if operation.name == SESSION_NEW_PAGE.name {
                        link.admit_new_page(context.cancellation()).await?
                    } else {
                        None
                    };
                    let (lent_page_id, reservation) = if operation.name == PAGE_LEND.name
                        && let RouteKey::Page(ref pid) = key
                    {
                        let res = remote.reserve_remote_lend(&link, pid).await?;
                        (Some(pid.0.clone()), res)
                    } else {
                        (None, None)
                    };
                    let enqueued =
                        link.enqueue_call(operation.name, parsed, true, handler, is_streaming)?;
                    remote
                        .finish_forwarded(
                            operation,
                            key,
                            link,
                            enqueued,
                            is_streaming,
                            permit,
                            lent_page_id,
                            reservation,
                            context,
                        )
                        .await
                }));
            }

            let enqueued = link.enqueue_call(operation.name, parsed, true, handler, is_streaming);
            let remote = Arc::clone(&remote);
            let context = context.clone();
            Some(Box::pin(async move {
                let enqueued = enqueued?;
                remote
                    .finish_forwarded(
                        operation,
                        key,
                        link,
                        enqueued,
                        is_streaming,
                        None,
                        None,
                        None,
                        context,
                    )
                    .await
            }))
        })
    }

    async fn reserve_remote_lend(
        &self,
        link: &BrowserHostLink,
        pid: &PageId,
    ) -> Result<Option<AttachReservation>, CallError> {
        let Some(lease) = self.lock_state().page_leases.get(pid).cloned() else {
            return Ok(None);
        };
        let sid = link
            .session_id
            .lock()
            .as_ref()
            .map_or_else(String::new, |s| s.0.clone());
        let res = lease.reserve_session_for_attach(&sid).await?;
        if let Some(ref res) = res {
            let remaining_ms = match *res.signal.borrow() {
                AttachLeaseSignal::Active { remaining } => {
                    u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX)
                }
                AttachLeaseSignal::Ended(_) => 0,
            };
            link.send_attach_lease(&AttachLeaseNotice::Grant {
                page_id: pid.0.clone(),
                work_item_id: res.work_item_id.clone(),
                remaining_ms,
            })
            .await;
        }
        Ok(res)
    }

    async fn connect_for_run(
        self: &Arc<Self>,
        run: &RunParts,
        config: &BrowserHostSetting,
        context: &CallContext,
    ) -> Result<Arc<BrowserHostLink>, CallError> {
        let parsed_addr = BrowserHostAddress::parse(&config.address).map_err(unreachable_error)?;
        if parsed_addr.tls {
            return Err(CallError::new(
                &CAPABILITY_UNAVAILABLE,
                "TLS client connections to a remote Browser host (`wss://`) are not built yet; use loopback until area 4 brings TLS",
                &CapabilityUnavailableDetails {
                    key: BROWSER_HOST.name.to_owned(),
                    layer: SettingsLayer::Run,
                    kind: "tls".to_owned(),
                    fix: "Run the Browser host on loopback (e.g. `127.0.0.1:0`) or tunnel over loopback.".to_owned(),
                },
            ));
        }
        let socket_addr = parsed_addr
            .loopback_socket_addr()
            .ok_or_else(|| unreachable_error("Browser host address must resolve to loopback"))?;
        let token = resolve_token(run, config).await?;
        let remote_settings = forwardable_settings(run.identity.settings());
        let run_id = run.identity.id().clone();
        let known_certificates = context.engine().known_certificates().clone();
        let audit = context.engine().audit().clone();

        let link = match config.effective_mode() {
            BrowserHostMode::Hosted => {
                let connection = transport::connect_daemon(&DaemonEndpoint::Tcp(socket_addr))
                    .await
                    .map_err(|error| {
                        unreachable_error(format!(
                            "could not connect to Browser host at `{}`: {error}",
                            config.address
                        ))
                    })?;
                BrowserHostLink::open_hosted(
                    connection,
                    token,
                    context.identity().product_version.clone(),
                    run,
                    remote_settings,
                    context.events().clone(),
                    known_certificates,
                    audit,
                    Arc::clone(self),
                )
                .await?
            }
            BrowserHostMode::Personal => {
                self.accept_personal_for_run(
                    socket_addr,
                    token,
                    run,
                    remote_settings,
                    known_certificates,
                    audit,
                    context,
                )
                .await?
            }
        };

        let first_for_run = {
            let mut state = self.lock_state();
            let entry = state.run_links.entry(run_id.clone()).or_default();
            let first = entry.is_empty();
            entry.push(Arc::clone(&link));
            first
        };
        if first_for_run {
            let remote = Arc::clone(self);
            let run_owner = run.identity.owner().clone();
            let cleanup_run_id = run_id;
            run.identity.owner().spawn(async move {
                run_owner.cancelled().await;
                remote.close_run(&cleanup_run_id).await;
            });
        }
        Ok(link)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "binds personal Browser host listener and initializes link from Run/engine handles"
    )]
    async fn accept_personal_for_run(
        self: &Arc<Self>,
        socket_addr: std::net::SocketAddr,
        token: String,
        run: &RunParts,
        remote_settings: Map<String, Value>,
        known_certificates: KnownCertificates,
        audit: AuditLog,
        context: &CallContext,
    ) -> Result<Arc<BrowserHostLink>, CallError> {
        let (mut rx, waiter_guard) = self
            .personal
            .register(
                socket_addr,
                token,
                context.identity().clone(),
                run.identity.owner(),
            )
            .await?;
        let wait_bound = Deadline::of_resolved(
            run.identity.settings().map(RunSettings::resolved),
            &TIMEOUT_HUMAN_PAUSE,
        )
        .duration();
        let first = tokio::select! {
            biased;
            () = context.cancellation().cancelled() => {
                return Err(unreachable_error(
                    "cancelled while waiting for personal Browser host (`browser-host --connect`) to connect",
                ));
            }
            accepted = tokio::time::timeout(wait_bound, rx.recv()) => match accepted {
                Ok(Some(host)) => host,
                Ok(None) => return Err(unreachable_error("personal Browser host listener stopped")),
                Err(_) => return Err(unreachable_error(
                    "timed out waiting for personal Browser host (`browser-host --connect`) to connect",
                )),
            }
        };
        BrowserHostLink::open_personal(
            first,
            rx,
            waiter_guard,
            run,
            remote_settings,
            context.events().clone(),
            known_certificates,
            audit,
            Arc::clone(self),
        )
        .await
    }

    async fn close_run(&self, run_id: &RunId) {
        let links = {
            let mut state = self.lock_state();
            state.default_sessions.remove(run_id);
            let links = state.run_links.remove(run_id).unwrap_or_default();
            state.sessions.retain(|_, l| &l.run_id != run_id);
            state.closed_sessions.retain(|_, owner| owner != run_id);
            let state = &mut *state;
            state.pages.retain(|_, l| &l.run_id != run_id);
            state
                .page_leases
                .retain(|pid, _| state.pages.contains_key(pid));
            state.routes.retain(|_, l| &l.run_id != run_id);
            state.dialogs.retain(|_, l| &l.run_id != run_id);
            state.cdp_sessions.retain(|_, l| &l.run_id != run_id);
            state.lends.retain(|_, l| &l.run_id != run_id);
            links
        };
        for link in links {
            link.finish_and_close().await;
        }
    }

    fn record_forwarded_routes(
        &self,
        operation: &'static Operation,
        key: &RouteKey,
        link: &Arc<BrowserHostLink>,
        result: &Value,
        page_permit: Option<Permit>,
    ) -> Option<PageId> {
        let mut newly_opened_page = None;
        let mut state = self.lock_state();
        if operation.name == SESSION_NEW_PAGE.name
            && let Some(pid) = result.get("page_id").and_then(Value::as_str)
        {
            let page_id = PageId(pid.to_owned());
            link.store_page_permit(page_id.clone(), page_permit);
            state.pages.insert(page_id.clone(), Arc::clone(link));
            newly_opened_page = Some(page_id);
        } else if operation.name == SESSION_PAGES.name
            && let Some(pages) = result.get("pages").and_then(Value::as_array)
        {
            for page in pages {
                if let Some(pid) = page.get("page_id").and_then(Value::as_str) {
                    state.pages.insert(PageId(pid.to_owned()), Arc::clone(link));
                }
            }
        } else if operation.name == PAGE_CLOSE.name
            && let RouteKey::Page(pid) = key
        {
            link.release_page_permit(pid);
            state.pages.remove(pid);
            state.page_leases.remove(pid);
        } else if operation.name == CDP_ENDPOINT_CLOSE.name
            && let RouteKey::Lend(eid) = key
        {
            state.lends.remove(eid);
        } else if operation.name == CDP_SESSION_CLOSE.name
            && let RouteKey::CdpSession(cid) = key
        {
            state.cdp_sessions.remove(cid);
        } else if let Some(cid) = result.get("cdp_session_id").and_then(Value::as_str) {
            state.cdp_sessions.insert(cid.to_owned(), Arc::clone(link));
        } else if let Some(eid) = result.get("cdp_endpoint_id").and_then(Value::as_str) {
            state.lends.insert(eid.to_owned(), Arc::clone(link));
        }
        newly_opened_page
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "completes a forwarded Browser host call with its routing key, permit, and response context"
    )]
    async fn finish_forwarded(
        self: Arc<Self>,
        operation: &'static Operation,
        key: RouteKey,
        link: Arc<BrowserHostLink>,
        enqueued: EnqueuedCall,
        is_streaming: bool,
        page_permit: Option<Permit>,
        lent_page_id: Option<String>,
        attach_reservation: Option<AttachReservation>,
        context: CallContext,
    ) -> Result<Answered, CallError> {
        let result = if is_streaming {
            link.await_streaming(enqueued, &context, &self).await?
        } else {
            link.await_call(enqueued, context.cancellation().clone(), true)
                .await?
        };

        if let Some(page_id) =
            self.record_forwarded_routes(operation, &key, &link, &result, page_permit)
        {
            self.bind_lease_if_handler_page(&link, &page_id);
        }

        if operation.name == PAGE_LEND.name {
            link.tracker.set_lifecycle(SessionState::Lent).await;
            if let Some(eid) = result.get("cdp_endpoint_id").and_then(Value::as_str) {
                let pid = lent_page_id.unwrap_or_default();
                link.register_remote_lend(eid.to_owned(), pid, attach_reservation)
                    .await;
            }
        } else if operation.name == CDP_ENDPOINT_CLOSE.name {
            link.tracker.set_lifecycle(SessionState::Open).await;
            if let RouteKey::Lend(ref eid) = key {
                let removed = link.open_lends.lock().remove(eid);
                if let Some(open) = removed {
                    open.stop_forwarder.cancel();
                    link.record_remote_attach_cut(
                        &open.cdp_endpoint_id,
                        &open.page_id,
                        &open.session_id,
                        open.work_item_id.as_deref(),
                        AttachCutReason::Closed,
                    )
                    .await;
                }
            }
        }

        if operation.name == SESSION_CLOSE.name
            && let RouteKey::Session(ref sid) = key
        {
            {
                let mut state = self.lock_state();
                state.sessions.remove(sid);
                state
                    .closed_sessions
                    .insert(sid.clone(), link.run_id.clone());
                let state = &mut *state;
                state.pages.retain(|_, l| !Arc::ptr_eq(l, &link));
                state
                    .page_leases
                    .retain(|pid, _| state.pages.contains_key(pid));
                state.routes.retain(|_, l| !Arc::ptr_eq(l, &link));
                state.dialogs.retain(|_, l| !Arc::ptr_eq(l, &link));
                state.cdp_sessions.retain(|_, l| !Arc::ptr_eq(l, &link));
                state.lends.retain(|_, l| !Arc::ptr_eq(l, &link));
                if let Some(default_link) = state.default_sessions.get(&link.run_id)
                    && Arc::ptr_eq(default_link, &link)
                {
                    state.default_sessions.remove(&link.run_id);
                }
            }
            link.finish_and_close().await;
        }

        Answered::encode(&context, &result)
    }
}

/// How an incoming page operation identifies its target Session/link.
enum RouteKey {
    Session(SessionId),
    Page(PageId),
    Route(String),
    Dialog(String),
    CdpSession(String),
    Lend(String),
}

impl RouteKey {
    fn extract(params: &Value) -> Option<Self> {
        if let Some(sid) = params.get("session_id").and_then(Value::as_str) {
            return Some(Self::Session(SessionId(sid.to_owned())));
        }
        if let Some(pid) = params.get("page_id").and_then(Value::as_str).or_else(|| {
            params
                .get("locator")
                .and_then(|l| l.get("page_id"))
                .and_then(Value::as_str)
        }) {
            return Some(Self::Page(PageId(pid.to_owned())));
        }
        if let Some(rid) = params.get("route_id").and_then(Value::as_str) {
            return Some(Self::Route(rid.to_owned()));
        }
        if let Some(did) = params.get("dialog_id").and_then(Value::as_str) {
            return Some(Self::Dialog(did.to_owned()));
        }
        if let Some(cid) = params.get("cdp_session_id").and_then(Value::as_str) {
            return Some(Self::CdpSession(cid.to_owned()));
        }
        if let Some(eid) = params.get("cdp_endpoint_id").and_then(Value::as_str) {
            return Some(Self::Lend(eid.to_owned()));
        }
        None
    }
}

impl RemoteState {
    fn is_empty(&self) -> bool {
        self.sessions.is_empty()
            && self.closed_sessions.is_empty()
            && self.pages.is_empty()
            && self.routes.is_empty()
            && self.dialogs.is_empty()
            && self.cdp_sessions.is_empty()
            && self.lends.is_empty()
    }

    fn matches(&self, key: &RouteKey) -> bool {
        match key {
            RouteKey::Session(sid) => {
                self.sessions.contains_key(sid) || self.closed_sessions.contains_key(sid)
            }
            RouteKey::Page(pid) => self.pages.contains_key(pid),
            RouteKey::Route(rid) => self.routes.contains_key(rid),
            RouteKey::Dialog(did) => self.dialogs.contains_key(did),
            RouteKey::CdpSession(cid) => self.cdp_sessions.contains_key(cid),
            RouteKey::Lend(eid) => self.lends.contains_key(eid),
        }
    }

    fn lookup(&self, key: &RouteKey) -> Option<Arc<BrowserHostLink>> {
        match key {
            RouteKey::Session(sid) => self.sessions.get(sid).cloned(),
            RouteKey::Page(pid) => self.pages.get(pid).cloned(),
            RouteKey::Route(rid) => self.routes.get(rid).cloned(),
            RouteKey::Dialog(did) => self.dialogs.get(did).cloned(),
            RouteKey::CdpSession(cid) => self.cdp_sessions.get(cid).cloned(),
            RouteKey::Lend(eid) => self.lends.get(eid).cloned(),
        }
    }
}

/// Reads `browser.host` from `run`'s resolved settings, if configured.
pub(crate) fn browser_host_of(run: &RunParts) -> Result<Option<BrowserHostSetting>, CallError> {
    let Some(settings) = run.identity.settings() else {
        return Ok(None);
    };
    let value = settings.resolved().value(&BROWSER_HOST);
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|error| unreachable_error(format!("invalid `browser.host` setting: {error}")))
}

/// Refuses `egress.local_addresses` on a Browser host Session (ADR 0044; issue 638).
fn refuse_local_addresses(run: &RunParts) -> Result<(), CallError> {
    let Some(settings) = run.identity.settings() else {
        return Ok(());
    };
    let value = settings.resolved().value(&EGRESS_LOCAL_ADDRESSES);
    if value.is_null() {
        return Ok(());
    }
    let entry = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    Err(Unavailable {
        entry,
        failure: LocalAddressFailure::NotLaunchedHere,
    }
    .into())
}

/// Resolves the authentication token for `config` from `token_file` or a
/// `SecretReference` (`token`).
async fn resolve_token(run: &RunParts, config: &BrowserHostSetting) -> Result<String, CallError> {
    if let Some(path) = &config.token_file {
        let path_buf = std::path::PathBuf::from(path);
        let text = run
            .identity
            .owner()
            .blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "reading the Browser host token file once per Session on the blocking policy (ADR 0059)"
                )]
                std::fs::read_to_string(&path_buf)
            })
            .await
            .map_err(|error| {
                unreachable_error(format!(
                    "could not read Browser host token file `{path}`: {error}"
                ))
            })?;
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return Err(unreachable_error(format!(
                "Browser host token file `{path}` is empty"
            )));
        }
        return Ok(trimmed);
    }
    if let Some(reference) = &config.token {
        let parsed = SecretReference::parse(reference)
            .map_err(|error| unreachable_error(format!("invalid token reference: {error}")))?;
        let resolved = run
            .keys
            .secrets()
            .resolve(
                &parsed,
                &Purpose {
                    placeholder: BROWSER_HOST.name,
                    domain: None,
                    domains: &[],
                    layer: Some(SettingsLayer::Run),
                    run_id: Some(run.identity.id()),
                },
            )
            .await
            .map_err(|error| goodfetch_engine::secrets::secret_error(&error))?;
        return Ok(resolved.expose_secret().to_owned());
    }
    Err(unreachable_error(
        "`browser.host` has neither `token_file` nor `token`",
    ))
}

/// Collects every non-default Run-scoped setting from `settings` except
/// `browser.host` itself (so the Browser host runs the browser locally instead
/// of recursing).
fn forwardable_settings(settings: Option<&RunSettings>) -> Map<String, Value> {
    let Some(settings) = settings else {
        return Map::new();
    };
    let resolved = settings.resolved();
    let mut nested = Map::new();
    for module in goodfetch_protocol::entries::MODULES {
        if Product::of_module(module.defined_in) != Product::Collie {
            continue;
        }
        for setting in module.settings {
            if setting.name == BROWSER_HOST.name {
                continue;
            }
            if !goodfetch_protocol::setting_scopes::of(setting).contains(&SettingScope::Run) {
                continue;
            }
            let Some(effective) = resolved.effective(setting) else {
                continue;
            };
            if effective.layer == SettingsLayer::Default {
                continue;
            }
            insert_nested(&mut nested, setting.name, effective.value.clone());
        }
    }
    nested
}

fn insert_nested(root: &mut Map<String, Value>, key: &str, value: Value) {
    let mut parts = key.split('.').peekable();
    let mut current = root;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            current.insert(part.to_owned(), value);
            return;
        }
        let next = current
            .entry(part.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !next.is_object() {
            *next = Value::Object(Map::new());
        }
        current = next
            .as_object_mut()
            .expect("invariant: ensured object above");
    }
}

pub(super) fn unreachable_error(message: impl Into<String>) -> CallError {
    CallError::new(
        &BROWSER_HOST_UNREACHABLE,
        message,
        &json!({
            "fix": "Ensure the Browser host is running and reachable at `browser.host.address` with the matching token.",
        }),
    )
}

/// Guard for a Browser host when `--allow-raw-cdp` is not set: refuses
/// `page.lend` and `page.new_cdp_session` with `capability_unavailable`
/// (ADRs 0022, 0085 and 0089; issue 754).
pub(crate) fn raw_cdp_disabled_guard() -> Guard {
    Arc::new(move |operation, _params, _read, _context| {
        let name = operation.name;
        if name != PAGE_LEND.name && name != PAGE_NEW_CDP_SESSION.name {
            return None;
        }
        Some(Box::pin(async move {
            Err(CallError::new(
                &CAPABILITY_UNAVAILABLE,
                format!(
                    "raw CDP access (`{name}`) on a hosted page requires starting `browser-host` with `--allow-raw-cdp` (ADRs 0022, 0085 and 0089)"
                ),
                &CapabilityUnavailableDetails {
                    key: name.to_owned(),
                    layer: SettingsLayer::Run,
                    kind: "raw_cdp_disabled".to_owned(),
                    fix: "start `browser-host` with `--allow-raw-cdp` to enable raw CDP access"
                        .to_owned(),
                },
            ))
        }))
    })
}

/// Guard for a listening Browser host (`browser-host --listen`) enforcing that
/// it serves at most one Session (ADR 0022; issue 753).
pub(crate) fn single_session_guard() -> Guard {
    let opened = Arc::new(AtomicUsize::new(0));
    let default_run: Arc<StdMutex<Option<RunId>>> = Arc::new(StdMutex::new(None));
    Arc::new(move |operation, params, _read, _context| {
        if operation.name != RUN_NEW_SESSION.name && operation.name != RUN_NEW_PAGE.name {
            return None;
        }
        let raw = params.json().to_owned();
        let opened = Arc::clone(&opened);
        let default_run = Arc::clone(&default_run);
        if operation.name == RUN_NEW_SESSION.name {
            if opened.fetch_add(1, Ordering::SeqCst) >= 1 {
                return Some(Box::pin(async {
                    Err(CallError::new(
                        &CLOSED,
                        "This Browser host serves one Session and has already served it.",
                        &json!({}),
                    ))
                }));
            }
            return None;
        }
        let run_id = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("run_id").and_then(Value::as_str).map(str::to_owned))
            .and_then(|s| RunId::parse(&s).ok())?;
        let mut guard = default_run.lock();
        match &*guard {
            Some(existing) if existing == &run_id => None,
            Some(_) => Some(Box::pin(async {
                Err(CallError::new(
                    &CLOSED,
                    "This Browser host serves one Session and has already served it.",
                    &json!({}),
                ))
            })),
            None => {
                if opened.fetch_add(1, Ordering::SeqCst) >= 1 {
                    return Some(Box::pin(async {
                        Err(CallError::new(
                            &CLOSED,
                            "This Browser host serves one Session and has already served it.",
                            &json!({}),
                        ))
                    }));
                }
                *guard = Some(run_id);
                None
            }
        }
    })
}

/// Routes `run.new_page` or `run.new_session` to a Browser host whenever the
/// Run configures `browser.host`; returns `Ok(None)` when local.
pub(crate) async fn maybe_open_remote(
    remote: &Arc<RemoteSessions>,
    operation: &'static Operation,
    params: &impl Serialize,
    run_id: RunId,
    context: &CallContext,
) -> Result<Option<Value>, CallError> {
    let Ok(run) = context.runs().live(run_id.clone()).await else {
        return Ok(None);
    };
    let Some(config) = browser_host_of(&run)? else {
        return Ok(None);
    };
    refuse_local_addresses(&run)?;

    let link = if operation.name == RUN_NEW_PAGE.name {
        remote.default_link(&run_id, &run, &config, context).await?
    } else {
        remote.connect_for_run(&run, &config, context).await?
    };

    link.wait_if_offline(context.cancellation()).await?;
    let permit = if operation.name == RUN_NEW_PAGE.name {
        link.admit_new_page(context.cancellation()).await?
    } else {
        None
    };

    let params_value = serde_json::to_value(params)
        .map_err(|error| CallError::protocol(ProtocolFailure::InternalError, error.to_string()))?;
    let result = link
        .call(operation.name, params_value, context.cancellation().clone())
        .await?;
    if let Some(pid) = result.get("page_id").and_then(Value::as_str) {
        link.store_page_permit(PageId(pid.to_owned()), permit);
    }
    remote.register_opened(&result, &link).await;
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use goodfetch_protocol::governor::{
        AllowanceSource, Concurrency, CpuReading, GovernorLevel, KindConcurrency, MemoryReading,
        PressureSource, SystemInfo,
    };

    /// Covers: story:5-109
    #[test]
    fn host_governor_throttles_new_page_until_open_page_permit_releases() {
        goodfetch_test_support::runtime().block_on(async {
            let host_governor = HostGovernor::new();
            let run_share = host_governor.join(100);
            let kind = |target| KindConcurrency {
                floor: 1,
                ceiling: 8,
                target,
                in_use: 0,
            };
            let info = SystemInfo {
                level: GovernorLevel::Pressure,
                pressure_source: Some(PressureSource::Memory),
                last_resort: false,
                memory: MemoryReading {
                    allowance: 4_294_967_296,
                    allowance_source: AllowanceSource::Physical,
                    used: 3_800_000_000,
                    browsers: 2_000_000_000,
                    host: GovernorLevel::Pressure,
                },
                cpu: CpuReading {
                    parallelism: 4,
                    busy: 20,
                    tokio_busy: 15,
                },
                concurrency: Concurrency {
                    http: kind(4),
                    browser_page: kind(1),
                    model_call: kind(4),
                },
            };
            host_governor.report(&info);

            let first = run_share
                .try_admit(WorkKind::BrowserPage)
                .expect("first page admitted at target=1");
            assert!(
                run_share.try_admit(WorkKind::BrowserPage).is_none(),
                "second page must wait while target=1 permit is held"
            );

            let mut waiting = std::pin::pin!(run_share.admit(WorkKind::BrowserPage));
            let immediate = tokio::select! {
                biased;
                _ = &mut waiting => true,
                () = tokio::task::yield_now() => false,
            };
            assert!(!immediate, "second page must stay queued until first drops");

            drop(first);
            let _second = tokio::time::timeout(Duration::from_secs(2), waiting)
                .await
                .expect("second page admitted once first permit released");
        });
    }
}
