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

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_engine::CONSENT_WALL_NOTIFICATION;
use goodfetch_engine::EngineContext;
use goodfetch_engine::audit::{AuditLog, Origin};
use goodfetch_engine::blocking_off::BLOCKING_OFF_LEARNED_NOTIFICATION;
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
use goodfetch_engine::response_cache::remote::{
    RemoteCacheScope, handle_remote_request, is_cache_method,
};
use goodfetch_engine::response_cache::{Bounds, DomainList, WallAllowance};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::run_trace::{RUN_TRACE_NOTIFICATION, RunTrace};
use goodfetch_engine::runs::{
    HUMAN_PAUSE_ENDED_NOTIFICATION, HUMAN_PAUSE_STARTED_NOTIFICATION, PauseHeld, Progress,
    RUN_WARNING_NOTIFICATION, ReportWarnings, RunParts,
};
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
use goodfetch_protocol::page::dialog::{
    DIALOG_ACCEPT, DIALOG_ALREADY_HANDLED, DIALOG_DISMISS, DIALOG_HANDLE, PAGE_ON_DIALOG,
};
use goodfetch_protocol::page::lend::{AttachCutReason, CDP_ENDPOINT_CLOSE, PAGE_LEND};
use goodfetch_protocol::page::recovery::{SESSION_LOGIN_HANDLE, SESSION_ON_LOGIN};
use goodfetch_protocol::page::route::{
    PAGE_ROUTE, ROUTE_ABORT, ROUTE_ALREADY_HANDLED, ROUTE_CONTINUE, ROUTE_FALLBACK, ROUTE_FULFILL,
    ROUTE_HANDLE, SESSION_ROUTE,
};
use goodfetch_protocol::page::session::{
    RUN_NEW_SESSION, SESSION_CLOSE, SESSION_NEW_PAGE, SESSION_SAVE_IDENTITY, SessionClosed,
};
use goodfetch_protocol::page::session_pages::{PAGE_CLOSE, PageClosed, SESSION_PAGES};
use goodfetch_protocol::page::{
    BROWSER_HOST_UNREACHABLE, PageAttempt, PageId, RUN_NEW_PAGE, SessionId,
};
use goodfetch_protocol::run::{
    EngineStep, HumanPause, PauseOrigin, RUN_FINISH, RUN_START, RunId, RunWarning,
};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CONSENT_DOMAINS, CapabilityUnavailableDetails, SettingsLayer,
    TIMEOUT_HUMAN_PAUSE,
};
use secrecy::ExposeSecret as _;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::page_value::PageOpening;
use crate::sync::{Mutex as StdMutex, MutexGuard};

use crate::sessions::lifecycle::SessionState;
use offline::{HostBackOutcome, HostKind, OFFLINE_PAUSE_REASON, OfflineSessionTracker};
use personal::{AcceptedPersonalHost, PersonalHostRegistry, PersonalWaiterGuard};

/// Initial and refill credit batch for the Browser host's `events.subscribe`.
const EVENT_CREDITS: u32 = 64;

/// Bounded outbound message queue depth per Browser host link (STYLE.md:101).
const OUTGOING_CAPACITY: usize = 1024;

/// Byte chunk size read from a Browser host connection.
const READ_CHUNK: usize = 8 * 1024;

/// Bounded wait for a remote Browser host to settle `$/cancel` and reply before
/// falling back to local `call_cancelled`, preventing an offline or wedged host
/// from stalling cancellation indefinitely.
const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The single-user person partition for known-certificate sync before accounts exist.
const CALLER: &str = "os_user";

type ReplySender = oneshot::Sender<Result<Received, ErrorObject>>;
type ReplyReceiver = oneshot::Receiver<Result<Received, ErrorObject>>;
type CallsMap = Arc<StdMutex<LinkCalls>>;
type ReverseCancelMap =
    Arc<StdMutex<BTreeMap<(TransportGeneration, RequestId), CancellationToken>>>;

/// Monotonic counter identifying one attached transport connection on a
/// [`BrowserHostLink`], so EOF or writer exit on an older transport never
/// detaches or clears calls belonging to a reconnected transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TransportGeneration(u64);

/// Active transport half of a [`BrowserHostLink`], replaced in place when a
/// personal Browser host reconnects after going offline.
struct ActiveTransport {
    generation: TransportGeneration,
    outgoing: mpsc::Sender<Outbound>,
    transport_shutdown: CancellationToken,
}

/// One in-flight remote JSON-RPC call tracked under [`LinkCalls`].
struct PendingCall {
    reply: ReplySender,
    /// Set by `spawn_writer` right before writing the request bytes to the
    /// transport so cancelled or dropped queued requests are skipped and
    /// never sent without a matching `$/cancel`.
    sent: bool,
    generation: TransportGeneration,
}

/// Synchronized transport and per-call maps for one [`BrowserHostLink`].
/// Never held across `.await`.
#[derive(Default)]
struct LinkCalls {
    next_generation: u64,
    transport: Option<ActiveTransport>,
    pending: BTreeMap<RequestId, PendingCall>,
    streams: BTreeMap<RequestId, (TransportGeneration, mpsc::Sender<Vec<Value>>)>,
    /// Active `page.route` / `session.route` / `page.on_dialog` / `session.on_login`
    /// calls on this link: maps `remote_call_id` -> `(generation, local_call_id, local_client)`.
    handler_calls: BTreeMap<RequestId, (TransportGeneration, RequestId, Client)>,
}

impl LinkCalls {
    fn attach_transport(
        &mut self,
        outgoing: mpsc::Sender<Outbound>,
        transport_shutdown: CancellationToken,
    ) -> (TransportGeneration, Option<ActiveTransport>) {
        self.next_generation = self.next_generation.saturating_add(1);
        let generation = TransportGeneration(self.next_generation);
        let previous = self.transport.replace(ActiveTransport {
            generation,
            outgoing,
            transport_shutdown,
        });
        if let Some(ref prev) = previous {
            self.clear_generation(prev.generation);
        }
        (generation, previous)
    }

    fn insert_call(
        &mut self,
        id: RequestId,
        generation: TransportGeneration,
        reply: ReplySender,
        handler: Option<(RequestId, Client)>,
        stream: Option<mpsc::Sender<Vec<Value>>>,
    ) {
        self.pending.insert(
            id.clone(),
            PendingCall {
                reply,
                sent: false,
                generation,
            },
        );
        if let Some((local_id, client)) = handler {
            self.handler_calls
                .insert(id.clone(), (generation, local_id, client));
        }
        if let Some(tx) = stream {
            self.streams.insert(id, (generation, tx));
        }
    }

    /// Removes `id` from `pending`, `streams`, and `handler_calls`, returning
    /// whether `spawn_writer` had already committed to writing it.
    fn remove_call(&mut self, id: &RequestId) -> bool {
        let was_sent = self.pending.remove(id).is_some_and(|entry| entry.sent);
        self.streams.remove(id);
        self.handler_calls.remove(id);
        was_sent
    }

    fn clear_generation(&mut self, generation: TransportGeneration) {
        self.pending
            .retain(|_, entry| entry.generation != generation);
        self.streams.retain(|_, (g, _)| *g != generation);
        self.handler_calls.retain(|_, (g, _, _)| *g != generation);
    }

    fn clear_unsent_for_generation(
        &mut self,
        generation: TransportGeneration,
        failed_id: Option<&RequestId>,
    ) {
        let mut removed = Vec::new();
        self.pending.retain(|id, entry| {
            let drop_entry =
                entry.generation == generation && (!entry.sent || failed_id == Some(id));
            if drop_entry {
                removed.push(id.clone());
            }
            !drop_entry
        });
        for id in &removed {
            self.streams.remove(id);
            self.handler_calls.remove(id);
        }
    }

    fn detach_generation(&mut self, generation: TransportGeneration) -> Option<ActiveTransport> {
        if self
            .transport
            .as_ref()
            .is_some_and(|t| t.generation == generation)
        {
            self.transport.take()
        } else {
            None
        }
    }

    fn has_newer_generation(&self, generation: TransportGeneration) -> bool {
        self.next_generation > generation.0
    }
}

/// One message queued synchronously in strict arrival order onto a Browser host
/// link's writer task.
enum Outbound {
    Bytes(Vec<u8>),
    Request { id: RequestId, bytes: Vec<u8> },
}

struct CancelOnDropState {
    link: Arc<BrowserHostLink>,
    id: RequestId,
    outgoing: mpsc::Sender<Outbound>,
}

/// Sends `$/cancel` (only if the writer already committed to sending the
/// request) and cleans up link maps if an enqueued remote call is dropped
/// before [`BrowserHostLink::await_call`] or
/// [`BrowserHostLink::await_streaming`] finishes settling it.
struct CancelOnDrop {
    state: Option<CancelOnDropState>,
}

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.state = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some(CancelOnDropState { link, id, outgoing }) = self.state.take() else {
            return;
        };
        // Never call `.lock()` inside `Drop` (STYLE.md:85 / ADR 0148):
        // `lock_on_drop()` avoids double-panicking when unwinding past an
        // interrupted lock.
        let was_sent = match link.calls.lock_on_drop() {
            Some(mut calls) => calls.remove_call(&id),
            None => return,
        };
        if !was_sent || link.shutdown.is_cancelled() {
            return;
        }
        let cancel_line = wire::notification_line(CANCEL, &CancelParams { id });
        match outgoing.try_send(Outbound::Bytes(cancel_line)) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(item)) => {
                if tokio::runtime::Handle::try_current().is_ok() {
                    let owner_link = Arc::clone(&link);
                    link.owner.spawn(async move {
                        let deadline = owner_link.clock.sleep(CANCEL_SETTLE_TIMEOUT);
                        tokio::pin!(deadline);
                        tokio::select! {
                            biased;
                            () = owner_link.shutdown.cancelled() => {}
                            () = &mut deadline => {}
                            _ = outgoing.send(item) => {}
                        }
                    });
                }
            }
        }
    }
}

/// Handle returned by synchronously enqueueing one outbound JSON-RPC call.
struct EnqueuedCall {
    id: RequestId,
    span: tracing::Span,
    outgoing: mpsc::Sender<Outbound>,
    reply_rx: ReplyReceiver,
    stream_rx: Option<mpsc::Receiver<Vec<Value>>>,
    cancel_on_drop: CancelOnDrop,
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
    /// Engine-unique link identifier scoping remote-to-local ID translation.
    link_id: u64,
    run_id: RunId,
    run_identity: RunIdentity,
    run_state: RunState,
    open_lends: StdMutex<BTreeMap<String, OpenRemoteLend>>,
    calls: CallsMap,
    next_id: AtomicI64,
    /// In-flight reverse handler requests (`route.handle` / `dialog.handle` / `session.login`)
    /// keyed by the Browser host's request ID so `$/cancel` forwards to the program.
    reverse_cancels: ReverseCancelMap,
    /// Weak handle to the owning routing table for translating wire errors.
    remote: std::sync::Weak<RemoteSessions>,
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
    /// Run progress handle so personal offline transitions and mirrored pauses
    /// appear on the driving engine's Run progress.
    progress: Progress,
    /// Human pauses mirrored from this Browser host, keyed by remote pause ID.
    mirrored_pauses: StdMutex<BTreeMap<u64, PauseHeld>>,
    /// Clock used to date offline Human pauses.
    clock: Clock,
    /// Lease/pause bound for waiting calls while a personal Browser host is offline.
    offline_wait_bound: Duration,
    /// Local engine-side Session ID associated with this link once opened.
    session_id: StdMutex<Option<SessionId>>,
    /// Saved identity name this link is authorized to access in the driving
    /// engine's Response cache, if any.
    allowed_saved_identity: StdMutex<Option<String>>,
    /// Known-certificates store + Audit log for syncing pins and recording
    /// first pins/changes reported back by the Browser host (ADR 0042; #754).
    known_certificates: KnownCertificates,
    audit: AuditLog,
    /// Driving Run's warnings handle for mirroring `$/run_warning`.
    warnings: ReportWarnings,
    /// Driving engine context for `$/consent_wall` and `$/cache_*` reverse RPCs.
    engine: EngineContext,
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
    /// pins, starts a remote Run with `run_settings`, seeds learned
    /// blocking-off domains, and subscribes to remote page events.
    #[expect(
        clippy::too_many_arguments,
        reason = "opening a Browser host link takes the socket, auth, Run identity/settings and engine handles"
    )]
    async fn open_hosted(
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
    async fn open_personal(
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
    fn construct(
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
            open_lends: StdMutex::new(BTreeMap::new()),
            calls: Arc::new(StdMutex::new(LinkCalls::default())),
            next_id: AtomicI64::new(1),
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
    fn attach_connection(self: &Arc<Self>, connection: Connection, remote: Arc<RemoteSessions>) {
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

    fn current_outgoing(&self) -> Option<mpsc::Sender<Outbound>> {
        self.calls
            .lock()
            .transport
            .as_ref()
            .map(|t| t.outgoing.clone())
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
        local_cdp_endpoint_id: String,
        remote_cdp_endpoint_id: String,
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
        let aid = local_cdp_endpoint_id.clone();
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
            "cdp_endpoint_id": local_cdp_endpoint_id,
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
            self.spawn_attach_lease_forwarder(res, remote_cdp_endpoint_id, stop_forwarder.clone());
        }

        self.open_lends.lock().insert(
            local_cdp_endpoint_id.clone(),
            OpenRemoteLend {
                cdp_endpoint_id: local_cdp_endpoint_id,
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
        remote_cdp_endpoint_id: String,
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

    async fn start_remote_run(self: &Arc<Self>) -> Result<(), CallError> {
        let start_params = json!({
            "run_id": self.run_id,
            "settings": self.run_settings,
        });
        self.call_raw(RUN_START.name, start_params, CancellationToken::new(), true)
            .await
            .map(drop)
    }

    /// Seeds domains already learned blocking-off by sibling Sessions of this
    /// Run onto this Browser host before any navigation runs (ADR 0047; #753).
    async fn seed_blocking_off_to_host(&self, remote: &RemoteSessions) {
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
    async fn on_transport_lost(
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
            self.apply_offline_effect(generation, effect, remote).await;
        }
    }

    async fn apply_offline_effect(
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
        self.seed_blocking_off_to_host(&remote).await;
        self.start_event_bridge(remote);
        let _ = self.tracker.on_host_back(true).await;
    }

    /// When this link is a `Personal` Browser host currently `Offline`, waits
    /// for `HostBack` bounded by `offline_wait_bound` and `context`.
    async fn wait_if_offline(&self, context: &CallContext) -> Result<(), CallError> {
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
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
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
    fn update_governor(&self, data: &Value) {
        if let Ok(info) = serde_json::from_value::<SystemInfo>(data.clone()) {
            self.host_governor.report(&info);
            self.governor_reported.store(true, Ordering::Release);
        }
    }

    /// Admits a new remote page through the Browser host's [`HostGovernor`]
    /// once it has reported its first sample, throttling under pressure rather
    /// than failing (ADR 0040; issue 754).
    async fn admit_new_page(&self, context: &CallContext) -> Result<Option<Permit>, CallError> {
        if !self.governor_reported.load(Ordering::Acquire) {
            return Ok(None);
        }
        tokio::select! {
            biased;
            () = context.cancelled() => Err(cancelled_by_client()),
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
        self: &Arc<Self>,
        method: &'static str,
        mut params: Value,
        with_trace: bool,
        handler: Option<(RequestId, Client)>,
        streaming: bool,
    ) -> Result<EnqueuedCall, CallError> {
        if let Some(negotiated) = self.negotiated.get() {
            negotiated.check_call(method, &params)?;
        }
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
        let outgoing = {
            let mut calls = self.calls.lock();
            let Some(active) = calls.transport.as_ref() else {
                return Err(unreachable_error(
                    "the Browser host connection closed before the request was sent",
                ));
            };
            let outgoing = active.outgoing.clone();
            let generation = active.generation;
            calls.insert_call(id.clone(), generation, reply_tx, handler, stream_tx);
            if outgoing
                .try_send(Outbound::Request {
                    id: id.clone(),
                    bytes,
                })
                .is_err()
            {
                calls.remove_call(&id);
                return Err(unreachable_error(
                    "the Browser host connection closed or backpressured before the request was sent",
                ));
            }
            outgoing
        };
        let cancel_on_drop = CancelOnDrop {
            state: Some(CancelOnDropState {
                link: Arc::clone(self),
                id: id.clone(),
                outgoing: outgoing.clone(),
            }),
        };
        Ok(EnqueuedCall {
            id,
            span,
            outgoing,
            reply_rx,
            stream_rx,
            cancel_on_drop,
        })
    }

    /// Sends `$/cancel` for `id` and waits for the remote Browser host's
    /// settled reply, bounded by [`CANCEL_SETTLE_TIMEOUT`] and link shutdown.
    /// Returns `None` when the request was never written, or when the link is
    /// offline/closed, shutting down, or timed out waiting for the remote reply.
    async fn settle_cancelled_call(
        &self,
        id: &RequestId,
        reply_rx: &mut ReplyReceiver,
        outgoing: &mpsc::Sender<Outbound>,
    ) -> Option<Result<Received, ErrorObject>> {
        enum PendingStatus {
            UnsentRemoved,
            Sent,
            AlreadyRemoved,
        }
        match reply_rx.try_recv() {
            Ok(reply) => return Some(reply),
            Err(oneshot::error::TryRecvError::Closed) => {
                self.calls.lock().remove_call(id);
                return None;
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
        let status = {
            let mut calls = self.calls.lock();
            match calls.pending.get(id) {
                Some(entry) if !entry.sent => {
                    calls.remove_call(id);
                    PendingStatus::UnsentRemoved
                }
                Some(_) => PendingStatus::Sent,
                None => PendingStatus::AlreadyRemoved,
            }
        };
        match status {
            PendingStatus::UnsentRemoved => return None,
            PendingStatus::AlreadyRemoved => {
                let deadline = self.clock.sleep(CANCEL_SETTLE_TIMEOUT);
                tokio::pin!(deadline);
                return tokio::select! {
                    biased;
                    reply = &mut *reply_rx => reply.ok(),
                    () = self.shutdown.cancelled() => None,
                    () = &mut deadline => None,
                };
            }
            PendingStatus::Sent => {}
        }
        let cancel_line = wire::notification_line(CANCEL, &CancelParams { id: id.clone() });
        let deadline = self.clock.sleep(CANCEL_SETTLE_TIMEOUT);
        tokio::pin!(deadline);
        let sent = tokio::select! {
            biased;
            reply = &mut *reply_rx => return reply.ok(),
            () = self.shutdown.cancelled() => false,
            () = &mut deadline => {
                tracing::warn!(
                    link_id = self.link_id,
                    "timed out queuing `$/cancel` for Browser host call"
                );
                false
            }
            res = outgoing.send(Outbound::Bytes(cancel_line)) => res.is_ok(),
        };
        if !sent {
            self.calls.lock().remove_call(id);
            return None;
        }
        let settled = tokio::select! {
            biased;
            reply = &mut *reply_rx => reply.ok(),
            () = self.shutdown.cancelled() => None,
            () = &mut deadline => {
                tracing::warn!(
                    link_id = self.link_id,
                    "timed out waiting for Browser host to settle cancelled call"
                );
                None
            }
        };
        if settled.is_none() {
            self.calls.lock().remove_call(id);
        }
        settled
    }

    /// Awaits an already-enqueued non-streaming request, forwarding `$/cancel`
    /// and awaiting the remote Browser host's settled reply on `cancel`.
    async fn await_call(
        &self,
        enqueued: EnqueuedCall,
        cancel: CancellationToken,
        with_trace: bool,
    ) -> Result<Value, CallError> {
        let EnqueuedCall {
            id,
            span,
            outgoing,
            mut reply_rx,
            mut cancel_on_drop,
            ..
        } = enqueued;
        let outcome = async {
            let reply = tokio::select! {
                biased;
                reply = &mut reply_rx => Some(reply),
                () = cancel.cancelled() => None,
            };
            match reply {
                Some(Ok(answer)) => Ok(Ok(answer)),
                Some(Err(_)) if cancel.is_cancelled() => Err(cancelled_by_client()),
                Some(Err(closed)) => Ok(Err(closed)),
                None => match self
                    .settle_cancelled_call(&id, &mut reply_rx, &outgoing)
                    .await
                {
                    Some(answer) => Ok(Ok(answer)),
                    None => Err(cancelled_by_client()),
                },
            }
        }
        .instrument(span.clone())
        .await;

        self.calls.lock().remove_call(&id);
        cancel_on_drop.disarm();
        let answer = outcome?;
        let remote = self.remote.upgrade();
        decode_reply(
            answer,
            &span,
            with_trace,
            self.link_id,
            remote.as_deref(),
            || "the Browser host closed the connection before answering",
        )
    }

    /// Detaches and closes `stream_rx` before settling `$/cancel` so >32
    /// in-flight `$/events` batches cannot block `LinkReader` ahead of the
    /// settled remote reply (ADR 0038).
    async fn cancel_streaming_call(
        &self,
        id: &RequestId,
        reply_rx: &mut ReplyReceiver,
        stream_rx: &mut mpsc::Receiver<Vec<Value>>,
        outgoing: &mpsc::Sender<Outbound>,
    ) -> StreamOutcome {
        self.calls.lock().streams.remove(id);
        stream_rx.close();
        match self.settle_cancelled_call(id, reply_rx, outgoing).await {
            Some(answer) => Ok(Ok(answer)),
            None => Err(cancelled_by_client()),
        }
    }

    /// Awaits an already-enqueued streaming call, bridging credits and
    /// `$/events` batches and settling remote `$/cancel` replies cleanly.
    async fn await_streaming(
        self: &Arc<Self>,
        enqueued: EnqueuedCall,
        context: &CallContext,
        remote: &Arc<RemoteSessions>,
    ) -> Result<Value, CallError> {
        let EnqueuedCall {
            id,
            span,
            outgoing,
            mut reply_rx,
            stream_rx,
            mut cancel_on_drop,
        } = enqueued;
        let mut stream_rx = stream_rx.expect("invariant: streaming call created stream channel");
        let stream = context.stream();
        let local_call_id = context.id();

        let (outcome, cancelled) = self
            .drive_streaming_loop(
                &id,
                &outgoing,
                &mut reply_rx,
                &mut stream_rx,
                context,
                remote,
                &local_call_id,
            )
            .instrument(span.clone())
            .await;

        self.calls.lock().remove_call(&id);
        stream_rx.close();
        cancel_on_drop.disarm();
        let answer = outcome?;
        if !cancelled || matches!(&answer, Ok(Ok(_))) {
            self.drain_buffered_stream_events(
                &mut stream_rx,
                remote,
                &local_call_id,
                stream,
                context,
                cancelled,
            )
            .await;
        }

        decode_reply(
            answer,
            &span,
            true,
            self.link_id,
            Some(remote.as_ref()),
            || "the Browser host closed the connection while streaming",
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "streams remote events, credits, and cancel settlement across the active call channels"
    )]
    async fn drive_streaming_loop(
        self: &Arc<Self>,
        id: &RequestId,
        outgoing: &mpsc::Sender<Outbound>,
        reply_rx: &mut ReplyReceiver,
        stream_rx: &mut mpsc::Receiver<Vec<Value>>,
        context: &CallContext,
        remote: &RemoteSessions,
        local_call_id: &RequestId,
    ) -> (StreamOutcome, bool) {
        let stream = context.stream();
        let mut stream_open = true;
        let mut credit_open = true;
        loop {
            let link_live = !self.shutdown.is_cancelled();
            tokio::select! {
                biased;
                reply = &mut *reply_rx => {
                    return (stream_reply_outcome(reply, context), false);
                }
                () = context.cancelled() => {
                    let outcome = self
                        .cancel_streaming_call(id, reply_rx, stream_rx, outgoing)
                        .await;
                    return (outcome, true);
                }
                batch = stream_rx.recv(), if stream_open && link_live => {
                    let Some(batch) = batch else {
                        stream_open = false;
                        continue;
                    };
                    match self
                        .forward_stream_batch_raced(batch, remote, local_call_id, stream, context)
                        .await
                    {
                        StreamStep::Continue => {}
                        StreamStep::StopStream => {
                            self.calls.lock().streams.remove(id);
                            stream_rx.close();
                            stream_open = false;
                            credit_open = false;
                        }
                        StreamStep::Cancelled => {
                            let outcome = self
                                .cancel_streaming_call(id, reply_rx, stream_rx, outgoing)
                                .await;
                            return (outcome, true);
                        }
                    }
                }
                granted = stream.spend(256), if credit_open && link_live => {
                    if granted == 0 {
                        credit_open = false;
                        continue;
                    }
                    match self
                        .send_stream_credit_raced(id, granted, reply_rx, outgoing, context)
                        .await
                    {
                        CreditStep::Sent => {}
                        CreditStep::Closed => credit_open = false,
                        CreditStep::Replied(outcome) => return (outcome, false),
                        CreditStep::Cancelled => {
                            let outcome = self
                                .cancel_streaming_call(id, reply_rx, stream_rx, outgoing)
                                .await;
                            return (outcome, true);
                        }
                    }
                }
            }
        }
    }

    async fn forward_stream_batch_raced(
        self: &Arc<Self>,
        batch: Vec<Value>,
        remote: &RemoteSessions,
        local_call_id: &RequestId,
        stream: &goodfetch_engine::CallStream,
        context: &CallContext,
    ) -> StreamStep {
        tokio::select! {
            biased;
            () = context.cancelled() => StreamStep::Cancelled,
            () = self.shutdown.cancelled() => StreamStep::StopStream,
            sent = self.forward_event_batch(batch, remote, local_call_id, stream) => {
                if sent {
                    StreamStep::Continue
                } else {
                    StreamStep::StopStream
                }
            }
        }
    }

    async fn send_stream_credit_raced(
        &self,
        id: &RequestId,
        granted: usize,
        reply_rx: &mut ReplyReceiver,
        outgoing: &mpsc::Sender<Outbound>,
        context: &CallContext,
    ) -> CreditStep {
        let count = u32::try_from(granted).unwrap_or(u32::MAX);
        let msg = wire::notification_line(
            CREDIT,
            &CreditParams {
                id: id.clone(),
                credits: count,
            },
        );
        tokio::select! {
            biased;
            reply = &mut *reply_rx => CreditStep::Replied(stream_reply_outcome(reply, context)),
            () = context.cancelled() => CreditStep::Cancelled,
            () = self.shutdown.cancelled() => CreditStep::Closed,
            res = outgoing.send(Outbound::Bytes(msg)) => {
                if res.is_ok() {
                    CreditStep::Sent
                } else {
                    CreditStep::Closed
                }
            }
        }
    }

    async fn drain_buffered_stream_events(
        self: &Arc<Self>,
        stream_rx: &mut mpsc::Receiver<Vec<Value>>,
        remote: &RemoteSessions,
        local_call_id: &RequestId,
        stream: &goodfetch_engine::CallStream,
        context: &CallContext,
        already_cancelled: bool,
    ) {
        let deadline = self.clock.sleep(CANCEL_SETTLE_TIMEOUT);
        tokio::pin!(deadline);
        while let Ok(batch) = stream_rx.try_recv() {
            let sent = tokio::select! {
                biased;
                () = self.shutdown.cancelled() => false,
                () = context.cancelled(), if !already_cancelled => false,
                () = &mut deadline => false,
                sent = self.forward_event_batch(batch, remote, local_call_id, stream) => sent,
            };
            if !sent {
                break;
            }
        }
    }

    /// Sends one JSON-RPC request to the Browser host under a `CLIENT` span
    /// (ADR 0132), injecting `params._meta` while the engine exports spans.
    pub(crate) async fn call(
        self: &Arc<Self>,
        method: &'static str,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value, CallError> {
        self.call_raw(method, params, cancel, true).await
    }

    async fn call_raw(
        self: &Arc<Self>,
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
    pub(crate) async fn finish_and_close(self: &Arc<Self>) {
        self.tracker.set_lifecycle(SessionState::Closed).await;
        self.page_permits.lock().clear();
        self.mirrored_pauses.lock().clear();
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
        for (_, cancel) in std::mem::take(&mut *self.reverse_cancels.lock()) {
            cancel.cancel();
        }
        let previous = {
            let mut calls = self.calls.lock();
            let previous = calls.transport.take();
            if let Some(ref prev) = previous {
                calls.clear_generation(prev.generation);
            }
            previous
        };
        if let Some(t) = previous {
            t.transport_shutdown.cancel();
        }
        self.owner.stop().await;
        self.mirrored_pauses.lock().clear();
    }

    /// Translates and routes over this link the pages `batch` announces, then
    /// forwards it to the program as `$/events` of `local_call_id` on `stream`.
    /// Returns `false` once the Client Connection's writer is gone.
    async fn forward_event_batch(
        self: &Arc<Self>,
        mut batch: Vec<Value>,
        remote: &RemoteSessions,
        local_call_id: &RequestId,
        stream: &goodfetch_engine::CallStream,
    ) -> bool {
        for event in &mut batch {
            if let Some(data) = event.get_mut("data") {
                remote.translate_event_data(self, data);
            }
        }
        let payload = json!({
            "id": local_call_id,
            "events": batch,
        });
        stream.notify(EVENTS, &payload).await
    }
}

type StreamOutcome =
    Result<Result<Result<Received, ErrorObject>, oneshot::error::RecvError>, CallError>;

enum StreamStep {
    Continue,
    StopStream,
    Cancelled,
}

enum CreditStep {
    Sent,
    Closed,
    Replied(StreamOutcome),
    Cancelled,
}

fn stream_reply_outcome(
    reply: Result<Result<Received, ErrorObject>, oneshot::error::RecvError>,
    context: &CallContext,
) -> StreamOutcome {
    match reply {
        Ok(answer) => Ok(Ok(answer)),
        Err(_) if context.is_cancelled() => Err(cancelled_by_client()),
        Err(closed) => Ok(Err(closed)),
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
    link_id: u64,
    remote: Option<&RemoteSessions>,
    closed_message: impl FnOnce() -> &'static str,
) -> Result<Value, CallError> {
    match answer {
        Ok(Ok(received)) => received.read::<Value>().map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        }),
        Ok(Err(mut error)) => {
            if let Some(remote) = remote {
                remote.translate_error_object(link_id, &mut error);
            }
            if with_trace {
                trace::record_failure(span, &error.data.code, error.code);
            }
            Err(CallError::from_wire(error))
        }
        Err(_) => Err(unreachable_error(closed_message())),
    }
}

/// Maximum concurrent Human pauses mirrored per Browser host link.
const MAX_MIRRORED_PAUSES_PER_LINK: usize = 64;

/// Maximum learned blocking-off domains tracked per Run across Browser hosts.
const MAX_BLOCKING_OFF_DOMAINS_PER_RUN: usize = 4096;

/// Maximum reverse ephemeral route or dialog IDs kept per Browser host link.
const MAX_REMOTE_EPHEMERAL_IDS: usize = 4096;

/// Maximum recently completed route or dialog IDs remembered for
/// `route_already_handled` / `dialog_already_handled` replies.
const MAX_HANDLED_EPHEMERAL_IDS: usize = 4096;

/// The reader of one Browser host link: what it hands each incoming
/// reply, `$/events` batch, Run trace line, mirrored warning/pause/wall,
/// learned blocking-off domain, cert pin report, cache RPC, and reverse
/// handler request to.
struct LinkReader {
    link_id: u64,
    generation: TransportGeneration,
    run_identity: RunIdentity,
    calls: CallsMap,
    reverse_cancels: ReverseCancelMap,
    outgoing: mpsc::Sender<Outbound>,
    remote: Arc<RemoteSessions>,
    link: std::sync::Weak<BrowserHostLink>,
    link_shutdown: CancellationToken,
    tasks: TaskStarter,
    run_trace: RunTrace,
    known_certificates: KnownCertificates,
    audit: AuditLog,
    warnings: ReportWarnings,
    engine: EngineContext,
    clock: Clock,
}

fn spawn_writer(
    owner: &TaskOwner,
    mut writer: goodfetch_engine::transport::ConnectionWriter,
    mut outgoing_rx: mpsc::Receiver<Outbound>,
    shutdown: CancellationToken,
    generation: TransportGeneration,
    calls: CallsMap,
) {
    owner.spawn(async move {
        let mut failed_id = None;
        loop {
            let item = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                item = outgoing_rx.recv() => match item {
                    Some(item) => item,
                    None => break,
                },
            };
            let (request_id, bytes) = match item {
                Outbound::Bytes(bytes) => (None, bytes),
                Outbound::Request { id, bytes } => {
                    let should_send = {
                        let mut guard = calls.lock();
                        if let Some(entry) = guard.pending.get_mut(&id)
                            && entry.generation == generation
                        {
                            entry.sent = true;
                            true
                        } else {
                            false
                        }
                    };
                    if !should_send {
                        continue;
                    }
                    (Some(id), bytes)
                }
            };
            if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                failed_id = request_id;
                break;
            }
        }
        // Close the receiver before cleaning unsent entries so any concurrent
        // `enqueue_call` either failed `try_send` itself or is visible here.
        drop(outgoing_rx);
        calls
            .lock()
            .clear_unsent_for_generation(generation, failed_id.as_ref());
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
                            match frame {
                                Frame::Line(bytes) => self.dispatch(bytes).await,
                                Frame::TooLarge => {
                                    tracing::warn!(
                                        link_id = self.link_id,
                                        max_bytes = MAX_MESSAGE_BYTES,
                                        "dropped oversized JSON-RPC frame from Browser host"
                                    );
                                }
                            }
                        }
                        unexpected_eof = !shutdown.is_cancelled();
                        break;
                    }
                    Ok(read) => {
                        framer.feed(&buf[..read], &mut decoded);
                        for frame in decoded.drain(..) {
                            match frame {
                                Frame::Line(bytes) => self.dispatch(bytes).await,
                                Frame::TooLarge => {
                                    tracing::warn!(
                                        link_id = self.link_id,
                                        max_bytes = MAX_MESSAGE_BYTES,
                                        "dropped oversized JSON-RPC frame from Browser host"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            let detached = {
                let mut calls = self.calls.lock();
                calls.clear_generation(self.generation);
                if unexpected_eof {
                    calls.detach_generation(self.generation)
                } else {
                    None
                }
            };
            if let Some(previous) = detached {
                previous.transport_shutdown.cancel();
            }
            {
                let mut cancels = self.reverse_cancels.lock();
                let mut to_cancel = Vec::new();
                cancels.retain(|(generation, _), token| {
                    if *generation == self.generation {
                        to_cancel.push(token.clone());
                        false
                    } else {
                        true
                    }
                });
                drop(cancels);
                for cancel in to_cancel {
                    cancel.cancel();
                }
            }
            if unexpected_eof && let Some(link) = self.link.upgrade() {
                link.on_transport_lost(self.generation, &self.remote).await;
            }
        });
    }

    async fn dispatch(&self, bytes: Vec<u8>) {
        let Ok(incoming) = decode(bytes) else {
            return;
        };
        match incoming {
            Incoming::Reply { id, answer } => {
                let tx = {
                    let mut calls = self.calls.lock();
                    if let std::collections::btree_map::Entry::Occupied(entry) =
                        calls.pending.entry(id)
                        && entry.get().generation == self.generation
                    {
                        Some(entry.remove().reply)
                    } else {
                        None
                    }
                };
                if let Some(tx) = tx {
                    let _ = tx.send(answer);
                }
            }
            Incoming::Notification(notification) => {
                self.dispatch_notification(&notification).await;
            }
            Incoming::Request { id, call } => {
                if is_cache_method(call.method()) {
                    self.dispatch_cache_request(id, &call);
                } else {
                    self.dispatch_handler_request(id, &call);
                }
            }
        }
    }

    async fn dispatch_notification(&self, notification: &goodfetch_engine::framing::Call) {
        let method = notification.method();
        if method == EVENTS
            && let Some(raw) = notification.params()
        {
            self.handle_events_notification(raw).await;
        } else if method == CANCEL
            && let Some(raw) = notification.params()
            && let Ok(CancelParams { id }) = serde_json::from_str::<CancelParams>(raw)
        {
            if let Some(token) = self.reverse_cancels.lock().remove(&(self.generation, id)) {
                token.cancel();
            }
        } else if method == RUN_TRACE_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(file) = entry.get("file").and_then(Value::as_str)
            && let Some(line) = entry.get("line").and_then(Value::as_str)
        {
            let translated = self.remote.translate_trace_line(self.link_id, line);
            let _ = self
                .run_trace
                .append_mirrored(file, translated.into_bytes())
                .await;
        } else if method == RUN_WARNING_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(warning_val) = entry.get("warning")
            && let Ok(mut warning) = serde_json::from_value::<RunWarning>(warning_val.clone())
        {
            let once = entry.get("once").and_then(Value::as_bool).unwrap_or(false);
            self.remote
                .translate_run_warning(self.link_id, &mut warning);
            if once {
                let _ = self.warnings.warn_once(warning).await;
            } else {
                let _ = self.warnings.warn(warning).await;
            }
        } else if method == HUMAN_PAUSE_STARTED_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
        {
            self.handle_mirrored_pause_started(&entry);
        } else if method == HUMAN_PAUSE_ENDED_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(pause_id) = entry.get("pause_id").and_then(Value::as_u64)
        {
            if let Some(link) = self.link.upgrade() {
                link.mirrored_pauses.lock().remove(&pause_id);
            }
        } else if method == CONSENT_WALL_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(domain) = entry.get("domain").and_then(Value::as_str)
        {
            let _ = self
                .engine
                .run_index()
                .record_consent_wall(&self.run_identity, domain.to_owned())
                .await;
        } else if method == BLOCKING_OFF_LEARNED_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(domain) = entry.get("domain").and_then(Value::as_str)
        {
            self.remote.record_blocking_off_learned(
                self.run_identity.id(),
                domain,
                self.link_id,
                &self.tasks,
            );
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
        {
            self.handle_attach_cut_notification(raw).await;
        }
    }

    async fn handle_events_notification(&self, raw: &str) {
        if let Ok(batch) = serde_json::from_str::<Value>(raw)
            && let Some(id_val) = batch.get("id")
            && let Ok(id) = serde_json::from_value::<RequestId>(id_val.clone())
            && let Some(events) = batch.get("events").and_then(Value::as_array)
        {
            let sender = self
                .calls
                .lock()
                .streams
                .get(&id)
                .filter(|(generation, _)| *generation == self.generation)
                .map(|(_, tx)| tx.clone());
            if let Some(sender) = sender {
                let _ = sender.send(events.clone()).await;
            }
        }
    }

    async fn handle_attach_cut_notification(&self, raw: &str) {
        if let Ok(mut notice) = serde_json::from_str::<AttachCutNotice>(raw)
            && let Some(link) = self.link.upgrade()
        {
            notice.cdp_endpoint_id = self
                .remote
                .translate_remote_lend(self.link_id, &notice.cdp_endpoint_id);
            link.handle_attach_cut(notice).await;
        }
    }

    fn handle_mirrored_pause_started(&self, entry: &Value) {
        let Some(pause_id) = entry.get("pause_id").and_then(Value::as_u64) else {
            return;
        };
        let Some(pause_val) = entry.get("pause") else {
            return;
        };
        let Ok(mut pause) = serde_json::from_value::<HumanPause>(pause_val.clone()) else {
            return;
        };
        self.remote.translate_human_pause(self.link_id, &mut pause);
        if let Some(link) = self.link.upgrade()
            && !link.shutdown.is_cancelled()
        {
            let mut pauses = link.mirrored_pauses.lock();
            if !link.shutdown.is_cancelled()
                && (pauses.contains_key(&pause_id) || pauses.len() < MAX_MIRRORED_PAUSES_PER_LINK)
            {
                let held = link.progress.pause(pause);
                pauses.insert(pause_id, held);
            }
        }
    }

    fn dispatch_cache_request(&self, id: RequestId, call: &goodfetch_engine::framing::Call) {
        let method = call.method().to_owned();
        let params: Value = call
            .params()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_else(|| json!({}));
        let engine = self.engine.clone();
        let remote = Arc::clone(&self.remote);
        let link_id = self.link_id;
        let reply_outgoing = self.outgoing.clone();
        let (own_session, allowed_saved_identity) = match self.link.upgrade() {
            Some(link) => (
                link.session_id.lock().clone(),
                link.allowed_saved_identity.lock().clone(),
            ),
            None => (None, None),
        };
        let resolved = self.run_identity.settings().map(RunSettings::resolved);
        let scope = RemoteCacheScope {
            run_id: self.run_identity.id().clone(),
            person: CALLER.to_owned(),
            bounds: resolved.map(Bounds::of).unwrap_or_default(),
            allowance: resolved.map(WallAllowance::of).unwrap_or_default(),
            consent: resolved
                .map(|r| DomainList::of(r.value(&CONSENT_DOMAINS)))
                .unwrap_or_default(),
            allowed_saved_identity,
        };
        self.tasks.spawn(async move {
            let reply =
                handle_remote_request(engine.response_cache(), &scope, &method, params, |sid| {
                    remote.translate_session_for_cache(link_id, own_session.as_ref(), sid)
                })
                .await;
            let response_line = match reply {
                Some(value) => wire::success_line(&id, &value).ok(),
                None => Some(wire::line(&ErrorResponse {
                    jsonrpc: Version,
                    id: Some(id),
                    error: ErrorObject {
                        code: ProtocolFailure::InternalError.code(),
                        message: format!("Browser host cache request `{method}` failed"),
                        data: goodfetch_protocol::jsonrpc::ErrorData {
                            code: ProtocolFailure::InternalError.name().to_owned(),
                            retryable: false,
                            details: Map::new(),
                        },
                    },
                })),
            };
            if let Some(bytes) = response_line {
                let _ = reply_outgoing.send(Outbound::Bytes(bytes)).await;
            }
        });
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

    fn dispatch_handler_request(&self, id: RequestId, call: &goodfetch_engine::framing::Call) {
        let Some(handler_req) = handler_request_for_method(call.method()) else {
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
        let Some((local_call_id, client)) = self
            .calls
            .lock()
            .handler_calls
            .get(&remote_call_id)
            .filter(|(generation, _, _)| *generation == self.generation)
            .map(|(_, local_id, client)| (local_id.clone(), client.clone()))
        else {
            return;
        };
        if let Some(link) = self.link.upgrade() {
            self.remote.translate_handler_params(&link, &mut params);
        }
        if let Value::Object(obj) = &mut params {
            obj.insert(
                "id".to_owned(),
                serde_json::to_value(&local_call_id).expect("invariant: RequestId encodes as JSON"),
            );
        }
        let generation = self.generation;
        let cancel = CancellationToken::new();
        self.reverse_cancels
            .lock()
            .insert((generation, id.clone()), cancel.clone());
        let reverse_cancels = Arc::clone(&self.reverse_cancels);
        let reply_outgoing = self.outgoing.clone();
        let link_shutdown = self.link_shutdown.clone();
        self.tasks.spawn(async move {
            let response_line = tokio::select! {
                biased;
                () = link_shutdown.cancelled() => None,
                send_res = client.send::<Value>(handler_req, &params) => match send_res {
                    Ok(mut sent) => {
                        let answer = tokio::select! {
                            biased;
                            () = link_shutdown.cancelled() => {
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(50),
                                    sent.cancel(),
                                )
                                .await;
                                None
                            }
                            answer = sent.answer() => Some(answer),
                            () = cancel.cancelled() => {
                                tokio::select! {
                                    biased;
                                    () = link_shutdown.cancelled() => {
                                        let _ = tokio::time::timeout(
                                            Duration::from_millis(50),
                                            sent.cancel(),
                                        )
                                        .await;
                                        None
                                    }
                                    () = sent.cancel() => {
                                        tokio::select! {
                                            biased;
                                            () = link_shutdown.cancelled() => None,
                                            answer = sent.answer() => Some(answer),
                                        }
                                    }
                                }
                            }
                        };
                        answer.and_then(|a| encode_handler_reply(&id, a))
                    }
                    Err(_) => None,
                },
            };
            reverse_cancels.lock().remove(&(generation, id));
            if let Some(bytes) = response_line {
                let _ = reply_outgoing.send(Outbound::Bytes(bytes)).await;
            }
        });
    }
}

fn handler_request_for_method(
    method: &str,
) -> Option<&'static goodfetch_protocol::catalog::HandlerRequest> {
    if method == ROUTE_HANDLE.name {
        Some(&ROUTE_HANDLE)
    } else if method == DIALOG_HANDLE.name {
        Some(&DIALOG_HANDLE)
    } else if method == SESSION_LOGIN_HANDLE.name {
        Some(&SESSION_LOGIN_HANDLE)
    } else {
        None
    }
}

fn encode_handler_reply(
    id: &RequestId,
    answer: Result<Value, goodfetch_engine::client::ClientRequestError>,
) -> Option<Vec<u8>> {
    match answer {
        Ok(result) => wire::success_line(id, &result).ok(),
        Err(goodfetch_engine::client::ClientRequestError::Failed {
            code,
            retryable,
            message,
            details,
        }) => Some(wire::line(&ErrorResponse {
            jsonrpc: Version,
            id: Some(id.clone()),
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
            id: Some(id.clone()),
            error: ErrorObject {
                code: ProtocolFailure::InternalError.code(),
                message: "the program connection ended before answering the handler".to_owned(),
                data: goodfetch_protocol::jsonrpc::ErrorData {
                    code: ProtocolFailure::InternalError.name().to_owned(),
                    retryable: false,
                    details: Map::new(),
                },
            },
        })),
    }
}

/// Lookup returning the active crawl handler's [`LeaseCheck`] for `(run, session, opening)`.
pub(crate) type HandlerLeaseLookup =
    Arc<dyn Fn(&RunId, &SessionId, PageOpening<'_>) -> Option<Arc<dyn LeaseCheck>> + Send + Sync>;

/// Routing table of Sessions currently driven through Browser hosts on this
/// engine.
pub(crate) struct RemoteSessions {
    state: StdMutex<RemoteState>,
    personal: Arc<PersonalHostRegistry>,
    lease_lookup: HandlerLeaseLookup,
}

/// State of a Run's default Session (`run.new_page`) on a Browser host.
enum DefaultSession {
    Open(Arc<BrowserHostLink>),
    Closed(SessionId),
}

#[derive(Default)]
struct RemoteState {
    /// Default Session per Run (for `run.new_page`).
    default_sessions: BTreeMap<RunId, DefaultSession>,
    /// All open remote links per Run, so Run teardown closes every link.
    run_links: BTreeMap<RunId, Vec<Arc<BrowserHostLink>>>,
    /// Per-Run monotonic position for engine-side `SessionId` (`{run_id}.session-{n}`).
    next_session_position: BTreeMap<RunId, u32>,
    /// Monotonic engine-side counters for links and remote handles.
    next_link_id: u64,
    next_page_id: u64,
    next_route_id: u64,
    next_dialog_id: u64,
    next_cdp_session_id: u64,
    next_lend_id: u64,
    /// Open local Session ID -> `(link, remote Session ID)`.
    sessions: BTreeMap<SessionId, (Arc<BrowserHostLink>, SessionId)>,
    /// Closed local Session ID -> owning `RunId` (pruned when that Run closes).
    closed_sessions: BTreeMap<SessionId, RunId>,
    /// Open local Page ID -> `(link, remote Page ID)`.
    pages: BTreeMap<PageId, (Arc<BrowserHostLink>, PageId)>,
    /// Closed local Page ID -> owning `RunId` (pruned when that Run closes),
    /// so repeated `page.close` is idempotent while later calls raise `closed`.
    closed_pages: BTreeMap<PageId, RunId>,
    /// Active local Route ID -> `(link, remote Route ID)`.
    routes: BTreeMap<String, (Arc<BrowserHostLink>, String)>,
    /// Recently completed local Route IDs (bounded FIFO) so repeated answers
    /// return `route_already_handled` even after `routes` is pruned.
    handled_routes: BTreeSet<String>,
    handled_routes_order: VecDeque<String>,
    /// Active local Dialog ID -> `(link, remote Dialog ID)`.
    dialogs: BTreeMap<String, (Arc<BrowserHostLink>, String)>,
    /// Recently completed local Dialog IDs (bounded FIFO) so repeated answers
    /// return `dialog_already_handled` even after `dialogs` is pruned.
    handled_dialogs: BTreeSet<String>,
    handled_dialogs_order: VecDeque<String>,
    /// Active local CDP Session ID -> `(link, remote CDP Session ID)`.
    cdp_sessions: BTreeMap<String, (Arc<BrowserHostLink>, String)>,
    /// Active local Lent endpoint ID -> `(link, remote Lent endpoint ID)`.
    lends: BTreeMap<String, (Arc<BrowserHostLink>, String)>,
    /// Reverse maps `(link_id, remote_id) -> local_id` kept until Run close so
    /// late events, errors, trace lines, warnings, pauses, and cache forgets
    /// translate consistently even after page or Session close.
    remote_sessions: BTreeMap<(u64, String), SessionId>,
    remote_pages: BTreeMap<(u64, String), PageId>,
    remote_routes: BTreeMap<(u64, String), String>,
    remote_dialogs: BTreeMap<(u64, String), String>,
    remote_cdp_sessions: BTreeMap<(u64, String), String>,
    remote_lends: BTreeMap<(u64, String), String>,
    /// Learned blocking-off domains per Run synced across sibling Browser hosts.
    blocking_off_domains: BTreeMap<RunId, BTreeSet<String>>,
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
    fn bind_lease_if_handler_page(
        &self,
        link: &BrowserHostLink,
        page_id: &PageId,
        opening: PageOpening<'_>,
    ) {
        let session_id = link
            .session_id
            .lock()
            .clone()
            .unwrap_or_else(|| SessionId(String::new()));
        if let Some(lease) = (self.lease_lookup)(&link.run_id, &session_id, opening) {
            self.bind_page_lease(page_id.clone(), lease);
        }
    }

    fn translate_remote_lend(&self, link_id: u64, remote_eid: &str) -> String {
        self.lock_state()
            .remote_lends
            .get(&(link_id, remote_eid.to_owned()))
            .cloned()
            .unwrap_or_else(|| remote_eid.to_owned())
    }

    fn drop_page_leases_for_link(&self, link: &Arc<BrowserHostLink>) {
        let mut state = self.lock_state();
        let doomed: Vec<PageId> = state
            .pages
            .iter()
            .filter(|(_, (l, _))| Arc::ptr_eq(l, link))
            .map(|(pid, _)| pid.clone())
            .collect();
        for pid in doomed {
            state.page_leases.remove(&pid);
        }
    }

    fn alloc_link_id(&self) -> u64 {
        let mut state = self.lock_state();
        state.next_link_id = state.next_link_id.saturating_add(1);
        state.next_link_id
    }

    fn drop_lends_for_link(&self, link: &Arc<BrowserHostLink>) {
        self.lock_state()
            .lends
            .retain(|_, (l, _)| !Arc::ptr_eq(l, link));
    }

    /// Domains already learned blocking-off for `run_id` by sibling Browser hosts.
    fn blocking_off_domains(&self, run_id: &RunId) -> Vec<String> {
        self.lock_state()
            .blocking_off_domains
            .get(run_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Records a learned blocking-off domain from `source_link_id` and
    /// broadcasts it to all sibling links of `run_id` asynchronously so the
    /// caller's `LinkReader` never blocks on sibling backpressure.
    fn record_blocking_off_learned(
        &self,
        run_id: &RunId,
        domain: &str,
        source_link_id: u64,
        tasks: &TaskStarter,
    ) {
        let targets = {
            let mut state = self.lock_state();
            let set = state
                .blocking_off_domains
                .entry(run_id.clone())
                .or_default();
            if set.len() >= MAX_BLOCKING_OFF_DOMAINS_PER_RUN || !set.insert(domain.to_owned()) {
                return;
            }
            state
                .run_links
                .get(run_id)
                .map(|links| {
                    links
                        .iter()
                        .filter(|l| l.link_id != source_link_id)
                        .filter_map(|l| l.current_outgoing())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        if targets.is_empty() {
            return;
        }
        let payload = json!({
            "run_id": run_id.as_str(),
            "domains": [domain],
        });
        let bytes = wire::notification_line(BLOCKING_OFF_LEARNED_NOTIFICATION, &payload);
        tasks.spawn(async move {
            for outgoing in targets {
                let _ = outgoing.send(Outbound::Bytes(bytes.clone())).await;
            }
        });
    }

    /// Marks `pid` closed after a remote `page.close` event arrives (including
    /// after `page.close { run_before_unload: true }` completes).
    fn mark_page_closed(&self, pid: &PageId, run_id: &RunId) {
        let mut state = self.lock_state();
        state.page_leases.remove(pid);
        if state.pages.remove(pid).is_some() {
            state.closed_pages.insert(pid.clone(), run_id.clone());
        }
    }

    /// Translates remote IDs in an incoming event's `data`, interning any newly
    /// announced `page_id` or `session_id` (popups, `session.page`) and
    /// propagating any work-item lease to announced/popup pages before the
    /// event is published.
    fn translate_event_data(&self, link: &Arc<BrowserHostLink>, data: &mut Value) {
        {
            let mut state = self.lock_state();
            state.translate_event_object(link, data);
        }
        let opener_lease = if let Some(page_id) = data.get("page_id").and_then(Value::as_str) {
            let pid = PageId(page_id.to_owned());
            let existing = self.lock_state().page_leases.get(&pid).cloned();
            if existing.is_none() {
                self.bind_lease_if_handler_page(link, &pid, PageOpening::Program);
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
            if let Some(lease) = opener_lease {
                self.bind_page_lease(popup_pid, lease);
            } else {
                self.bind_lease_if_handler_page(link, &popup_pid, PageOpening::Program);
            }
        }
    }

    /// Translates remote IDs in an incoming reverse handler request
    /// (`route.handle`, `dialog.handle`, `session.login`), interning new
    /// `route_id` / `dialog_id` / `page_id` / `session_id` values.
    fn translate_handler_params(&self, link: &Arc<BrowserHostLink>, params: &mut Value) {
        let Some(obj) = params.as_object_mut() else {
            return;
        };
        let mut state = self.lock_state();
        if let Some(remote_rid) = obj
            .get("route_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let local = state.intern_route(link, &remote_rid);
            obj.insert("route_id".to_owned(), Value::String(local));
        }
        if let Some(remote_did) = obj
            .get("dialog_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let local = state.intern_dialog(link, &remote_did);
            obj.insert("dialog_id".to_owned(), Value::String(local));
        }
        if let Some(remote_pid) = obj
            .get("page_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let local = state.intern_page(link, &remote_pid);
            obj.insert("page_id".to_owned(), Value::String(local.0));
        }
        if let Some(remote_sid) = obj
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let (local, _) = state.intern_session(link, &remote_sid);
            obj.insert("session_id".to_owned(), Value::String(local.0));
        }
    }

    /// Translates known remote IDs inside one mirrored `$/run_trace` JSON line.
    fn translate_trace_line(&self, link_id: u64, line: &str) -> String {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let Ok(mut value) = serde_json::from_str::<Value>(trimmed) else {
            return line.to_owned();
        };
        let Some(obj) = value.as_object_mut() else {
            return line.to_owned();
        };
        let changed = {
            let state = self.lock_state();
            state.translate_known_object_ids(link_id, obj, true)
        };
        if !changed {
            return line.to_owned();
        }
        match serde_json::to_string(&value) {
            Ok(mut out) => {
                if line.ends_with('\n') {
                    out.push('\n');
                }
                out
            }
            Err(_) => line.to_owned(),
        }
    }

    /// Translates remote Session/Page IDs in a mirrored [`RunWarning`].
    fn translate_run_warning(&self, link_id: u64, warning: &mut RunWarning) {
        let state = self.lock_state();
        for sid in &mut warning.sessions {
            if let Some(local) = state.remote_sessions.get(&(link_id, sid.clone())) {
                sid.clone_from(&local.0);
            }
        }
        state.replace_known_ids_in_text(link_id, &mut warning.message);
    }

    /// Translates remote Session/Page IDs in a mirrored [`HumanPause`].
    fn translate_human_pause(&self, link_id: u64, pause: &mut HumanPause) {
        let state = self.lock_state();
        if !pause.session.is_empty()
            && let Some(local) = state.remote_sessions.get(&(link_id, pause.session.clone()))
        {
            pause.session.clone_from(&local.0);
        }
        if !pause.page.is_empty()
            && let Some(local) = state.remote_pages.get(&(link_id, pause.page.clone()))
        {
            pause.page.clone_from(&local.0);
        }
    }

    /// Translates remote IDs in a Browser host JSON-RPC [`ErrorObject`].
    fn translate_error_object(&self, link_id: u64, error: &mut ErrorObject) {
        let state = self.lock_state();
        state.translate_known_object_ids(link_id, &mut error.data.details, false);
        state.replace_known_ids_in_text(link_id, &mut error.message);
    }

    /// Translates a Session ID carried on a reverse `$/cache_*` request into
    /// the driving engine's local `SessionId`, accepting only a Session owned by
    /// `link_id` (either its remote ID in `remote_sessions` or its own local
    /// `SessionId` when `$/cache_revalidate` round-trips a `Stale` entry).
    fn translate_session_for_cache(
        &self,
        link_id: u64,
        own_session: Option<&SessionId>,
        session_id: &str,
    ) -> Option<SessionId> {
        let state = self.lock_state();
        if let Some(local) = state.remote_sessions.get(&(link_id, session_id.to_owned())) {
            return Some(local.clone());
        }
        if let Some(own) = own_session
            && own.0 == session_id
        {
            return Some(own.clone());
        }
        None
    }

    /// The link of `run_id`'s default Session, which its `run.new_page`
    /// calls go over: connected to `config`'s Browser host on first call, or
    /// `closed` once closed.
    async fn default_link(
        self: &Arc<Self>,
        run_id: &RunId,
        run: &RunParts,
        config: &BrowserHostSetting,
        context: &CallContext,
    ) -> Result<Arc<BrowserHostLink>, CallError> {
        match self.lock_state().default_sessions.get(run_id) {
            Some(DefaultSession::Open(link)) => return Ok(Arc::clone(link)),
            Some(DefaultSession::Closed(sid)) => {
                return Err(default_session_closed_error(run_id, sid));
            }
            None => {}
        }
        let link = self.connect_for_run(run, config, context).await?;
        let duplicate = {
            let mut state = self.lock_state();
            match state.default_sessions.get(run_id) {
                Some(DefaultSession::Open(existing)) => Some(Ok(Arc::clone(existing))),
                Some(DefaultSession::Closed(sid)) => {
                    Some(Err(default_session_closed_error(run_id, sid)))
                }
                None => {
                    state
                        .default_sessions
                        .insert(run_id.clone(), DefaultSession::Open(Arc::clone(&link)));
                    None
                }
            }
        };
        if let Some(outcome) = duplicate {
            {
                let mut state = self.lock_state();
                if let Some(links) = state.run_links.get_mut(run_id) {
                    links.retain(|l| !Arc::ptr_eq(l, &link));
                }
            }
            link.finish_and_close().await;
            return outcome;
        }
        Ok(link)
    }

    /// Interns and translates the Session and/or Page IDs returned by
    /// `run.new_session` or `run.new_page`, returning the newly minted
    /// Session position (if a new Session was opened) and local `PageId`.
    async fn register_and_translate_opened(
        &self,
        result: &mut Value,
        link: &Arc<BrowserHostLink>,
        opening: PageOpening<'_>,
    ) -> (Option<u32>, Option<PageId>) {
        if !self
            .lock_state()
            .next_session_position
            .contains_key(&link.run_id)
        {
            let max_pos = link
                .run_state
                .read(crate::sessions::max_session_position)
                .await
                .unwrap_or(0);
            self.lock_state()
                .next_session_position
                .entry(link.run_id.clone())
                .or_insert(max_pos);
        }
        let (new_position, local_page) = {
            let mut state = self.lock_state();
            let mut new_position = None;
            let mut local_page = None;
            if let Some(obj) = result.as_object_mut() {
                if let Some(remote_sid) = obj
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let (local_sid, minted_pos) = state.intern_session(link, &remote_sid);
                    obj.insert("session_id".to_owned(), Value::String(local_sid.0));
                    new_position = minted_pos;
                }
                if let Some(remote_pid) = obj
                    .get("page_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let local_pid = state.intern_page(link, &remote_pid);
                    obj.insert("page_id".to_owned(), Value::String(local_pid.0.clone()));
                    local_page = Some(local_pid);
                }
            }
            (new_position, local_page)
        };
        if let Some(ref page_id) = local_page {
            self.bind_lease_if_handler_page(link, page_id, opening);
        }
        link.tracker.set_lifecycle(SessionState::Open).await;
        (new_position, local_page)
    }

    /// The `RunId` that owns a remote `page_id`, if any (for `RunOfCall`).
    pub(crate) fn page_run(&self, page_id: &PageId) -> Option<RunId> {
        self.lock_state()
            .pages
            .get(page_id)
            .map(|(link, _)| link.run_id.clone())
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
            let mut parsed: Value = serde_json::from_str(params.json()).ok()?;
            let key = RouteKey::extract(&parsed)?;
            if !state.matches(&key) {
                return None;
            }
            if let Some(reply) = state.closed_or_handled_reply(operation, &key, context) {
                return Some(reply);
            }
            let link = state.lookup(&key)?;
            let run_before_unload = parsed
                .get("run_before_unload")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let page_attempt: Option<PageAttempt> = if operation.name == SESSION_NEW_PAGE.name {
                parsed
                    .get("attempt")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            } else {
                None
            };
            if operation.name == SESSION_SAVE_IDENTITY.name
                && let Some(name) = parsed.get("name").and_then(Value::as_str)
            {
                *link.allowed_saved_identity.lock() = Some(name.to_owned());
            }
            state.translate_outbound(link.link_id, &mut parsed);
            drop(state);

            let is_streaming = operation.kind == OperationKind::Event;
            let handler = if operation.name == PAGE_ROUTE.name
                || operation.name == SESSION_ROUTE.name
                || operation.name == PAGE_ON_DIALOG.name
                || operation.name == SESSION_ON_LOGIN.name
            {
                Some((context.id(), context.client().clone()))
            } else {
                None
            };

            if operation.cancellable && context.is_cancelled() {
                return Some(Box::pin(async { Err(cancelled_by_client()) }));
            }

            let needs_deferred_enqueue = operation.name == SESSION_NEW_PAGE.name
                || operation.name == PAGE_LEND.name
                || (link.tracker.kind() == HostKind::Personal && link.current_outgoing().is_none());

            if needs_deferred_enqueue {
                let remote = Arc::clone(&remote);
                let context = context.clone();
                return Some(Box::pin(remote.deferred_forward(
                    operation,
                    key,
                    link,
                    parsed,
                    handler,
                    is_streaming,
                    run_before_unload,
                    page_attempt,
                    context,
                )));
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
                        run_before_unload,
                        None,
                        page_attempt,
                        None,
                        None,
                        context,
                    )
                    .await
            }))
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards a deferred Browser host call after offline wait, page permit, and attach lease reservation"
    )]
    async fn deferred_forward(
        self: Arc<Self>,
        operation: &'static Operation,
        key: RouteKey,
        link: Arc<BrowserHostLink>,
        parsed: Value,
        handler: Option<(RequestId, Client)>,
        is_streaming: bool,
        run_before_unload: bool,
        page_attempt: Option<PageAttempt>,
        context: CallContext,
    ) -> Result<Answered, CallError> {
        link.wait_if_offline(&context).await?;
        let permit = if operation.name == SESSION_NEW_PAGE.name {
            link.admit_new_page(&context).await?
        } else {
            None
        };
        if operation.cancellable && context.is_cancelled() {
            return Err(cancelled_by_client());
        }
        let (lent_page_id, reservation) = if operation.name == PAGE_LEND.name
            && let RouteKey::Page(ref pid) = key
        {
            let res = self.reserve_remote_lend(&link, pid).await?;
            (Some(pid.0.clone()), res)
        } else {
            (None, None)
        };
        if operation.cancellable && context.is_cancelled() {
            return Err(cancelled_by_client());
        }
        let enqueued = link.enqueue_call(operation.name, parsed, true, handler, is_streaming)?;
        self.finish_forwarded(
            operation,
            key,
            link,
            enqueued,
            is_streaming,
            run_before_unload,
            permit,
            page_attempt,
            lent_page_id,
            reservation,
            context,
        )
        .await
    }

    async fn reserve_remote_lend(
        &self,
        link: &BrowserHostLink,
        pid: &PageId,
    ) -> Result<Option<AttachReservation>, CallError> {
        let (lease, remote_pid) = {
            let state = self.lock_state();
            let Some(lease) = state.page_leases.get(pid).cloned() else {
                return Ok(None);
            };
            let remote_pid = state
                .pages
                .get(pid)
                .map_or_else(|| pid.0.clone(), |(_, r)| r.0.clone());
            (lease, remote_pid)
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
                page_id: remote_pid,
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
        let engine = context.engine().clone();
        let link_id = self.alloc_link_id();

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
                    link_id,
                    connection,
                    token,
                    context.identity().product_version.clone(),
                    run,
                    remote_settings,
                    context.events().clone(),
                    engine,
                    Arc::clone(self),
                )
                .await?
            }
            BrowserHostMode::Personal => {
                self.accept_personal_for_run(
                    link_id,
                    socket_addr,
                    token,
                    run,
                    remote_settings,
                    engine,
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
        link_id: u64,
        socket_addr: std::net::SocketAddr,
        token: String,
        run: &RunParts,
        remote_settings: Map<String, Value>,
        engine: EngineContext,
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
            () = context.cancelled() => {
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
            link_id,
            first,
            rx,
            waiter_guard,
            run,
            remote_settings,
            context.events().clone(),
            engine,
            Arc::clone(self),
        )
        .await
    }

    async fn close_run(&self, run_id: &RunId) {
        let (links, link_ids) = {
            let mut state = self.lock_state();
            state.default_sessions.remove(run_id);
            state.next_session_position.remove(run_id);
            state.blocking_off_domains.remove(run_id);
            let links = state.run_links.remove(run_id).unwrap_or_default();
            let link_ids: BTreeSet<u64> = links.iter().map(|l| l.link_id).collect();
            let state = &mut *state;
            state.sessions.retain(|_, (l, _)| &l.run_id != run_id);
            state.closed_sessions.retain(|_, owner| owner != run_id);
            state.pages.retain(|_, (l, _)| &l.run_id != run_id);
            state
                .page_leases
                .retain(|pid, _| state.pages.contains_key(pid));
            state.closed_pages.retain(|_, owner| owner != run_id);
            state.routes.retain(|_, (l, _)| &l.run_id != run_id);
            state.dialogs.retain(|_, (l, _)| &l.run_id != run_id);
            state.cdp_sessions.retain(|_, (l, _)| &l.run_id != run_id);
            state.lends.retain(|_, (l, _)| &l.run_id != run_id);
            (links, link_ids)
        };
        for link in links {
            link.finish_and_close().await;
        }
        if !link_ids.is_empty() {
            self.lock_state().prune_remote_maps(&link_ids);
        }
    }

    fn record_forwarded_result(
        &self,
        operation: &'static Operation,
        key: &RouteKey,
        link: &Arc<BrowserHostLink>,
        run_before_unload: bool,
        page_permit: Option<Permit>,
        result: &mut Value,
    ) -> (Option<PageId>, Option<(String, String)>) {
        let mut newly_opened_page = None;
        let mut lent_ids = None;
        let mut state = self.lock_state();
        if operation.name == SESSION_NEW_PAGE.name {
            if let Some(obj) = result.as_object_mut() {
                if let Some(remote_pid) = obj
                    .get("page_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let local_pid = state.intern_page(link, &remote_pid);
                    obj.insert("page_id".to_owned(), Value::String(local_pid.0.clone()));
                    link.store_page_permit(local_pid.clone(), page_permit);
                    newly_opened_page = Some(local_pid);
                }
                if let Some(remote_sid) = obj
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let (local_sid, _) = state.intern_session(link, &remote_sid);
                    obj.insert("session_id".to_owned(), Value::String(local_sid.0));
                }
            }
        } else if operation.name == SESSION_PAGES.name {
            if let Some(pages) = result.get_mut("pages").and_then(Value::as_array_mut) {
                for page in pages {
                    if let Some(remote_pid) = page.as_str().map(str::to_owned) {
                        let local_pid = state.intern_page(link, &remote_pid);
                        *page = Value::String(local_pid.0);
                    } else if let Some(obj) = page.as_object_mut()
                        && let Some(remote_pid) = obj
                            .get("page_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    {
                        let local_pid = state.intern_page(link, &remote_pid);
                        obj.insert("page_id".to_owned(), Value::String(local_pid.0));
                    }
                }
            }
        } else if operation.name == PAGE_CLOSE.name
            && let RouteKey::Page(pid) = key
        {
            if !run_before_unload {
                link.release_page_permit(pid);
                state.pages.remove(pid);
                state.page_leases.remove(pid);
                state.closed_pages.insert(pid.clone(), link.run_id.clone());
            }
        } else if (operation.name == ROUTE_CONTINUE.name
            || operation.name == ROUTE_FALLBACK.name
            || operation.name == ROUTE_FULFILL.name
            || operation.name == ROUTE_ABORT.name)
            && let RouteKey::Route(rid) = key
        {
            state.routes.remove(rid);
            state.record_handled_route(rid.clone());
        } else if (operation.name == DIALOG_ACCEPT.name || operation.name == DIALOG_DISMISS.name)
            && let RouteKey::Dialog(did) = key
        {
            state.dialogs.remove(did);
            state.record_handled_dialog(did.clone());
        } else if operation.name == CDP_ENDPOINT_CLOSE.name
            && let RouteKey::Lend(eid) = key
        {
            state.lends.remove(eid);
        } else if operation.name == CDP_SESSION_CLOSE.name
            && let RouteKey::CdpSession(cid) = key
        {
            state.cdp_sessions.remove(cid);
        } else if operation.name == PAGE_NEW_CDP_SESSION.name {
            if let Some(obj) = result.as_object_mut()
                && let Some(remote_cid) = obj
                    .get("cdp_session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            {
                let local_cid = state.intern_cdp_session(link, &remote_cid);
                obj.insert("cdp_session_id".to_owned(), Value::String(local_cid));
            }
        } else if operation.name == PAGE_LEND.name {
            lent_ids = intern_lent_result(&mut state, link, result);
        } else if let Some(obj) = result.as_object_mut() {
            state.translate_known_object_ids(link.link_id, obj, false);
        }
        (newly_opened_page, lent_ids)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "completes a forwarded Browser host call with its routing key, permit, attach reservation, and response context"
    )]
    async fn finish_forwarded(
        self: Arc<Self>,
        operation: &'static Operation,
        key: RouteKey,
        link: Arc<BrowserHostLink>,
        enqueued: EnqueuedCall,
        is_streaming: bool,
        run_before_unload: bool,
        page_permit: Option<Permit>,
        page_attempt: Option<PageAttempt>,
        lent_page_id: Option<String>,
        attach_reservation: Option<AttachReservation>,
        context: CallContext,
    ) -> Result<Answered, CallError> {
        let mut result = if is_streaming {
            link.await_streaming(enqueued, &context, &self).await?
        } else {
            link.await_call(enqueued, context.child_cancellation(), true)
                .await?
        };

        let (newly_opened_page, lent_ids) = self.record_forwarded_result(
            operation,
            &key,
            &link,
            run_before_unload,
            page_permit,
            &mut result,
        );
        if let Some(page_id) = newly_opened_page {
            self.bind_lease_if_handler_page(
                &link,
                &page_id,
                PageOpening::from_attempt(page_attempt.as_ref()),
            );
        }

        if operation.name == PAGE_LEND.name {
            link.tracker.set_lifecycle(SessionState::Lent).await;
            if let Some((local_eid, remote_eid)) = lent_ids {
                let pid = lent_page_id.unwrap_or_default();
                link.register_remote_lend(local_eid, remote_eid, pid, attach_reservation)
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
                let state = &mut *state;
                state.sessions.remove(sid);
                state
                    .closed_sessions
                    .insert(sid.clone(), link.run_id.clone());
                if let Some(links) = state.run_links.get_mut(&link.run_id) {
                    links.retain(|l| !Arc::ptr_eq(l, &link));
                }
                state.pages.retain(|pid, (l, _)| {
                    if Arc::ptr_eq(l, &link) {
                        state.closed_pages.insert(pid.clone(), link.run_id.clone());
                        false
                    } else {
                        true
                    }
                });
                state
                    .page_leases
                    .retain(|pid, _| state.pages.contains_key(pid));
                state.routes.retain(|_, (l, _)| !Arc::ptr_eq(l, &link));
                state.dialogs.retain(|_, (l, _)| !Arc::ptr_eq(l, &link));
                state
                    .cdp_sessions
                    .retain(|_, (l, _)| !Arc::ptr_eq(l, &link));
                state.lends.retain(|_, (l, _)| !Arc::ptr_eq(l, &link));
                if let Some(DefaultSession::Open(default_link)) =
                    state.default_sessions.get(&link.run_id)
                    && Arc::ptr_eq(default_link, &link)
                {
                    state
                        .default_sessions
                        .insert(link.run_id.clone(), DefaultSession::Closed(sid.clone()));
                }
            }
            if let Some(position) = session_position(sid) {
                let _ = link
                    .run_state
                    .write(move |connection| {
                        crate::sessions::mark_session_closed(connection, position)
                    })
                    .await;
            }
            link.finish_and_close().await;
            self.lock_state()
                .prune_remote_maps(&BTreeSet::from([link.link_id]));
        }

        Answered::encode(&context, &result)
    }
}

fn intern_lent_result(
    state: &mut RemoteState,
    link: &Arc<BrowserHostLink>,
    result: &mut Value,
) -> Option<(String, String)> {
    let obj = result.as_object_mut()?;
    for field in ["cdp_endpoint_id", "endpoint_id"] {
        if let Some(remote_eid) = obj.get(field).and_then(Value::as_str).map(str::to_owned) {
            let local_eid = state.intern_lend(link, &remote_eid);
            obj.insert(field.to_owned(), Value::String(local_eid.clone()));
            return Some((local_eid, remote_eid));
        }
    }
    None
}

fn default_session_closed_error(run_id: &RunId, sid: &SessionId) -> CallError {
    CallError::new(
        &CLOSED,
        format!(
            "the default Session of the Run `{run_id}` is closed: open a Session of its own with `run.new_session`"
        ),
        &json!({ "session_id": sid.0 }),
    )
}

fn session_position(session: &SessionId) -> Option<u32> {
    let (_, pos) = session.0.rsplit_once(".session-")?;
    if pos.is_empty() || !pos.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    pos.parse().ok()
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
        if let Some(eid) = params
            .get("cdp_endpoint_id")
            .or_else(|| params.get("endpoint_id"))
            .and_then(Value::as_str)
        {
            return Some(Self::Lend(eid.to_owned()));
        }
        None
    }
}

type GuardFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Answered, CallError>> + Send>>;

impl RemoteState {
    fn is_empty(&self) -> bool {
        self.sessions.is_empty()
            && self.closed_sessions.is_empty()
            && self.pages.is_empty()
            && self.closed_pages.is_empty()
            && self.routes.is_empty()
            && self.handled_routes.is_empty()
            && self.dialogs.is_empty()
            && self.handled_dialogs.is_empty()
            && self.cdp_sessions.is_empty()
            && self.lends.is_empty()
    }

    fn matches(&self, key: &RouteKey) -> bool {
        match key {
            RouteKey::Session(sid) => {
                self.sessions.contains_key(sid) || self.closed_sessions.contains_key(sid)
            }
            RouteKey::Page(pid) => {
                self.pages.contains_key(pid) || self.closed_pages.contains_key(pid)
            }
            RouteKey::Route(rid) => {
                self.routes.contains_key(rid) || self.handled_routes.contains(rid)
            }
            RouteKey::Dialog(did) => {
                self.dialogs.contains_key(did) || self.handled_dialogs.contains(did)
            }
            RouteKey::CdpSession(cid) => self.cdp_sessions.contains_key(cid),
            RouteKey::Lend(eid) => self.lends.contains_key(eid),
        }
    }

    fn prune_remote_maps(&mut self, link_ids: &BTreeSet<u64>) {
        self.remote_sessions
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_pages
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_routes
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_dialogs
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_cdp_sessions
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_lends
            .retain(|(lid, _), _| !link_ids.contains(lid));
    }

    fn record_handled_route(&mut self, rid: String) {
        if self.handled_routes.insert(rid.clone()) {
            self.handled_routes_order.push_back(rid);
            while self.handled_routes_order.len() > MAX_HANDLED_EPHEMERAL_IDS {
                if let Some(oldest) = self.handled_routes_order.pop_front() {
                    self.handled_routes.remove(&oldest);
                }
            }
        }
    }

    fn record_handled_dialog(&mut self, did: String) {
        if self.handled_dialogs.insert(did.clone()) {
            self.handled_dialogs_order.push_back(did);
            while self.handled_dialogs_order.len() > MAX_HANDLED_EPHEMERAL_IDS {
                if let Some(oldest) = self.handled_dialogs_order.pop_front() {
                    self.handled_dialogs.remove(&oldest);
                }
            }
        }
    }

    fn cap_remote_ephemeral(map: &mut BTreeMap<(u64, String), String>, link_id: u64) {
        let count = map
            .range((link_id, String::new())..)
            .take_while(|((lid, _), _)| *lid == link_id)
            .count();
        if count >= MAX_REMOTE_EPHEMERAL_IDS
            && let Some(oldest_key) = map
                .range((link_id, String::new())..)
                .take_while(|((lid, _), _)| *lid == link_id)
                .map(|(k, _)| k.clone())
                .next()
        {
            map.remove(&oldest_key);
        }
    }

    fn closed_or_handled_reply(
        &self,
        operation: &'static Operation,
        key: &RouteKey,
        context: &CallContext,
    ) -> Option<GuardFuture> {
        match key {
            RouteKey::Session(sid) if self.closed_sessions.contains_key(sid) => {
                let sid = sid.clone();
                let context = context.clone();
                Some(Box::pin(async move {
                    if operation.name == SESSION_CLOSE.name {
                        return Answered::encode(&context, &SessionClosed {});
                    }
                    Err(CallError::new(
                        &CLOSED,
                        format!("Session `{}` is closed.", sid.0),
                        &json!({ "session_id": sid.0 }),
                    ))
                }))
            }
            RouteKey::Page(pid) if self.closed_pages.contains_key(pid) => {
                let pid = pid.clone();
                let context = context.clone();
                Some(Box::pin(async move {
                    if operation.name == PAGE_CLOSE.name {
                        return Answered::encode(&context, &PageClosed {});
                    }
                    Err(CallError::new(
                        &CLOSED,
                        format!("Page `{}` is closed.", pid.0),
                        &json!({ "page_id": pid.0 }),
                    ))
                }))
            }
            RouteKey::Route(rid) if self.handled_routes.contains(rid) => {
                let rid = rid.clone();
                Some(Box::pin(async move {
                    Err(CallError::new(
                        &ROUTE_ALREADY_HANDLED,
                        format!("the route's request `{rid}` was already handled"),
                        &json!({ "route_id": rid }),
                    ))
                }))
            }
            RouteKey::Dialog(did) if self.handled_dialogs.contains(did) => {
                let did = did.clone();
                Some(Box::pin(async move {
                    Err(CallError::new(
                        &DIALOG_ALREADY_HANDLED,
                        format!("the dialog `{did}` was already handled"),
                        &json!({ "dialog_id": did }),
                    ))
                }))
            }
            _ => None,
        }
    }

    fn lookup(&self, key: &RouteKey) -> Option<Arc<BrowserHostLink>> {
        match key {
            RouteKey::Session(sid) => self.sessions.get(sid).map(|(l, _)| Arc::clone(l)),
            RouteKey::Page(pid) => self.pages.get(pid).map(|(l, _)| Arc::clone(l)),
            RouteKey::Route(rid) => self.routes.get(rid).map(|(l, _)| Arc::clone(l)),
            RouteKey::Dialog(did) => self.dialogs.get(did).map(|(l, _)| Arc::clone(l)),
            RouteKey::CdpSession(cid) => self.cdp_sessions.get(cid).map(|(l, _)| Arc::clone(l)),
            RouteKey::Lend(eid) => self.lends.get(eid).map(|(l, _)| Arc::clone(l)),
        }
    }

    fn intern_session(
        &mut self,
        link: &Arc<BrowserHostLink>,
        remote_sid: &str,
    ) -> (SessionId, Option<u32>) {
        let key = (link.link_id, remote_sid.to_owned());
        if let Some(local) = self.remote_sessions.get(&key) {
            return (local.clone(), None);
        }
        let pos = self
            .next_session_position
            .entry(link.run_id.clone())
            .or_insert(0);
        *pos = pos.saturating_add(1);
        let position = *pos;
        let local = SessionId(format!("{}.session-{position}", link.run_id));
        self.remote_sessions.insert(key, local.clone());
        self.sessions.insert(
            local.clone(),
            (Arc::clone(link), SessionId(remote_sid.to_owned())),
        );
        *link.session_id.lock() = Some(local.clone());
        (local, Some(position))
    }

    fn alloc_page_id(&mut self) -> PageId {
        self.next_page_id = self.next_page_id.saturating_add(1);
        PageId(format!("bh-page-{}", self.next_page_id))
    }

    fn alloc_route_id(&mut self) -> String {
        self.next_route_id = self.next_route_id.saturating_add(1);
        format!("bh-route-{}", self.next_route_id)
    }

    fn alloc_dialog_id(&mut self) -> String {
        self.next_dialog_id = self.next_dialog_id.saturating_add(1);
        format!("bh-dialog-{}", self.next_dialog_id)
    }

    fn alloc_cdp_session_id(&mut self) -> String {
        self.next_cdp_session_id = self.next_cdp_session_id.saturating_add(1);
        format!("bh-cdp-session-{}", self.next_cdp_session_id)
    }

    fn alloc_lend_id(&mut self) -> String {
        self.next_lend_id = self.next_lend_id.saturating_add(1);
        format!("bh-cdp-endpoint-{}", self.next_lend_id)
    }

    fn intern_page(&mut self, link: &Arc<BrowserHostLink>, remote_pid: &str) -> PageId {
        let key = (link.link_id, remote_pid.to_owned());
        if let Some(local) = self.remote_pages.get(&key) {
            return local.clone();
        }
        let local = self.alloc_page_id();
        self.remote_pages.insert(key, local.clone());
        self.pages.insert(
            local.clone(),
            (Arc::clone(link), PageId(remote_pid.to_owned())),
        );
        local
    }

    fn intern_route(&mut self, link: &Arc<BrowserHostLink>, remote_rid: &str) -> String {
        let key = (link.link_id, remote_rid.to_owned());
        if let Some(local) = self.remote_routes.get(&key) {
            return local.clone();
        }
        Self::cap_remote_ephemeral(&mut self.remote_routes, link.link_id);
        let local = self.alloc_route_id();
        self.remote_routes.insert(key, local.clone());
        self.routes
            .insert(local.clone(), (Arc::clone(link), remote_rid.to_owned()));
        local
    }

    fn intern_dialog(&mut self, link: &Arc<BrowserHostLink>, remote_did: &str) -> String {
        let key = (link.link_id, remote_did.to_owned());
        if let Some(local) = self.remote_dialogs.get(&key) {
            return local.clone();
        }
        Self::cap_remote_ephemeral(&mut self.remote_dialogs, link.link_id);
        let local = self.alloc_dialog_id();
        self.remote_dialogs.insert(key, local.clone());
        self.dialogs
            .insert(local.clone(), (Arc::clone(link), remote_did.to_owned()));
        local
    }

    fn intern_cdp_session(&mut self, link: &Arc<BrowserHostLink>, remote_cid: &str) -> String {
        let key = (link.link_id, remote_cid.to_owned());
        if let Some(local) = self.remote_cdp_sessions.get(&key) {
            return local.clone();
        }
        let local = self.alloc_cdp_session_id();
        self.remote_cdp_sessions.insert(key, local.clone());
        self.cdp_sessions
            .insert(local.clone(), (Arc::clone(link), remote_cid.to_owned()));
        local
    }

    fn intern_lend(&mut self, link: &Arc<BrowserHostLink>, remote_eid: &str) -> String {
        let key = (link.link_id, remote_eid.to_owned());
        if let Some(local) = self.remote_lends.get(&key) {
            return local.clone();
        }
        let local = self.alloc_lend_id();
        self.remote_lends.insert(key, local.clone());
        self.lends
            .insert(local.clone(), (Arc::clone(link), remote_eid.to_owned()));
        local
    }

    fn translate_outbound_field(
        obj: &mut Map<String, Value>,
        key: &str,
        link_id: u64,
        lookup: impl FnOnce(&str) -> Option<(u64, String)>,
    ) {
        if let Some(local) = obj.get(key).and_then(Value::as_str)
            && let Some((entry_link_id, remote)) = lookup(local)
            && entry_link_id == link_id
        {
            obj.insert(key.to_owned(), Value::String(remote));
        }
    }

    /// Translates local engine-side IDs in outbound operation `params` to the
    /// target Browser host's remote IDs, translating only IDs owned by `link_id`.
    fn translate_outbound(&self, link_id: u64, params: &mut Value) {
        let Some(obj) = params.as_object_mut() else {
            return;
        };
        Self::translate_outbound_field(obj, "session_id", link_id, |sid| {
            self.sessions
                .get(&SessionId(sid.to_owned()))
                .map(|(l, r)| (l.link_id, r.0.clone()))
        });
        Self::translate_outbound_field(obj, "page_id", link_id, |pid| {
            self.pages
                .get(&PageId(pid.to_owned()))
                .map(|(l, r)| (l.link_id, r.0.clone()))
        });
        if let Some(locator) = obj.get_mut("locator").and_then(Value::as_object_mut) {
            Self::translate_outbound_field(locator, "page_id", link_id, |pid| {
                self.pages
                    .get(&PageId(pid.to_owned()))
                    .map(|(l, r)| (l.link_id, r.0.clone()))
            });
        }
        Self::translate_outbound_field(obj, "route_id", link_id, |rid| {
            self.routes.get(rid).map(|(l, r)| (l.link_id, r.clone()))
        });
        Self::translate_outbound_field(obj, "dialog_id", link_id, |did| {
            self.dialogs.get(did).map(|(l, r)| (l.link_id, r.clone()))
        });
        Self::translate_outbound_field(obj, "cdp_session_id", link_id, |cid| {
            self.cdp_sessions
                .get(cid)
                .map(|(l, r)| (l.link_id, r.clone()))
        });
        Self::translate_outbound_field(obj, "cdp_endpoint_id", link_id, |eid| {
            self.lends.get(eid).map(|(l, r)| (l.link_id, r.clone()))
        });
        Self::translate_outbound_field(obj, "endpoint_id", link_id, |eid| {
            self.lends.get(eid).map(|(l, r)| (l.link_id, r.clone()))
        });
    }

    /// Translates and interns page/session IDs inside an event payload.
    fn translate_event_object(&mut self, link: &Arc<BrowserHostLink>, data: &mut Value) {
        let Some(obj) = data.as_object_mut() else {
            return;
        };
        if let Some(remote_pid) = obj
            .get("page_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let local = self.intern_page(link, &remote_pid);
            obj.insert("page_id".to_owned(), Value::String(local.0));
        }
        if let Some(remote_sid) = obj
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let (local, _) = self.intern_session(link, &remote_sid);
            obj.insert("session_id".to_owned(), Value::String(local.0));
        }
        if let Some(popup) = obj.get_mut("popup") {
            self.translate_event_object(link, popup);
        }
        self.translate_known_object_ids(link.link_id, obj, false);
    }

    /// Translates already-known remote IDs in a JSON object without minting new
    /// handles; when `include_short_keys` is true, also translates `"session"`
    /// and `"page"` (used by `$/run_trace` Provenance entries).
    fn translate_known_object_ids(
        &self,
        link_id: u64,
        obj: &mut Map<String, Value>,
        include_short_keys: bool,
    ) -> bool {
        let mut changed = false;
        let session_keys: &[&str] = if include_short_keys {
            &["session_id", "session"]
        } else {
            &["session_id"]
        };
        for key in session_keys {
            if let Some(remote) = obj.get(*key).and_then(Value::as_str)
                && let Some(local) = self.remote_sessions.get(&(link_id, remote.to_owned()))
                && local.0 != remote
            {
                obj.insert((*key).to_owned(), Value::String(local.0.clone()));
                changed = true;
            }
        }
        let page_keys: &[&str] = if include_short_keys {
            &["page_id", "page"]
        } else {
            &["page_id"]
        };
        for key in page_keys {
            if let Some(remote) = obj.get(*key).and_then(Value::as_str)
                && let Some(local) = self.remote_pages.get(&(link_id, remote.to_owned()))
                && local.0 != remote
            {
                obj.insert((*key).to_owned(), Value::String(local.0.clone()));
                changed = true;
            }
        }
        if let Some(remote) = obj.get("route_id").and_then(Value::as_str)
            && let Some(local) = self.remote_routes.get(&(link_id, remote.to_owned()))
            && local != remote
        {
            obj.insert("route_id".to_owned(), Value::String(local.clone()));
            changed = true;
        }
        if let Some(remote) = obj.get("dialog_id").and_then(Value::as_str)
            && let Some(local) = self.remote_dialogs.get(&(link_id, remote.to_owned()))
            && local != remote
        {
            obj.insert("dialog_id".to_owned(), Value::String(local.clone()));
            changed = true;
        }
        if let Some(remote) = obj.get("cdp_session_id").and_then(Value::as_str)
            && let Some(local) = self.remote_cdp_sessions.get(&(link_id, remote.to_owned()))
            && local != remote
        {
            obj.insert("cdp_session_id".to_owned(), Value::String(local.clone()));
            changed = true;
        }
        for key in ["cdp_endpoint_id", "endpoint_id"] {
            if let Some(remote) = obj.get(key).and_then(Value::as_str)
                && let Some(local) = self.remote_lends.get(&(link_id, remote.to_owned()))
                && local != remote
            {
                obj.insert(key.to_owned(), Value::String(local.clone()));
                changed = true;
            }
        }
        changed
    }

    fn collect_link_id_replacements(&self, link_id: u64) -> BTreeMap<&str, &str> {
        let start = (link_id, String::new());
        let mut replacements: BTreeMap<&str, &str> = BTreeMap::new();
        for ((_, remote), local) in self
            .remote_sessions
            .range(start.clone()..)
            .take_while(|((lid, _), _)| *lid == link_id)
        {
            if !remote.is_empty() && remote != &local.0 {
                replacements.insert(remote.as_str(), local.0.as_str());
            }
        }
        for ((_, remote), local) in self
            .remote_pages
            .range(start.clone()..)
            .take_while(|((lid, _), _)| *lid == link_id)
        {
            if !remote.is_empty() && remote != &local.0 {
                replacements.insert(remote.as_str(), local.0.as_str());
            }
        }
        for map in [
            &self.remote_routes,
            &self.remote_dialogs,
            &self.remote_cdp_sessions,
            &self.remote_lends,
        ] {
            for ((_, remote), local) in map
                .range(start.clone()..)
                .take_while(|((lid, _), _)| *lid == link_id)
            {
                if !remote.is_empty() && remote != local {
                    replacements.insert(remote.as_str(), local.as_str());
                }
            }
        }
        replacements
    }

    fn replace_known_ids_in_text(&self, link_id: u64, text: &mut String) {
        let replacements = self.collect_link_id_replacements(link_id);
        if replacements.is_empty() {
            return;
        }
        let is_id_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        let mut changed = false;
        while i < bytes.len() {
            if !is_id_byte(bytes[i]) {
                let start_non = i;
                while i < bytes.len() && !is_id_byte(bytes[i]) {
                    i += 1;
                }
                out.push_str(&text[start_non..i]);
                continue;
            }
            let mut j = i;
            while j < bytes.len() && is_id_byte(bytes[j]) {
                j += 1;
            }
            let mut j2 = j;
            if j2 < bytes.len() && bytes[j2] == b'.' {
                while j2 < bytes.len() && (is_id_byte(bytes[j2]) || bytes[j2] == b'.') {
                    j2 += 1;
                }
                while j2 > j && bytes[j2 - 1] == b'.' {
                    j2 -= 1;
                }
            }
            if j2 > j
                && let Some(local) = replacements.get(&text[i..j2])
            {
                out.push_str(local);
                changed = true;
                i = j2;
            } else if let Some(local) = replacements.get(&text[i..j]) {
                out.push_str(local);
                changed = true;
                i = j;
            } else {
                out.push_str(&text[i..j]);
                i = j;
            }
        }
        if changed {
            *text = out;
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

fn cancelled_by_client() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        "The call was cancelled by its Client.",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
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

    link.wait_if_offline(context).await?;
    let permit = if operation.name == RUN_NEW_PAGE.name {
        link.admit_new_page(context).await?
    } else {
        None
    };

    let params_value = serde_json::to_value(params)
        .map_err(|error| CallError::protocol(ProtocolFailure::InternalError, error.to_string()))?;
    let page_attempt: Option<PageAttempt> = params_value
        .get("attempt")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    if let Some(saved_identity) = params_value.get("saved_identity").and_then(Value::as_str) {
        *link.allowed_saved_identity.lock() = Some(saved_identity.to_owned());
    }
    let mut result = match link
        .call(operation.name, params_value, context.child_cancellation())
        .await
    {
        Ok(result) => result,
        Err(error) => {
            if operation.name == RUN_NEW_SESSION.name {
                {
                    let mut state = remote.lock_state();
                    if let Some(links) = state.run_links.get_mut(&run_id) {
                        links.retain(|l| !Arc::ptr_eq(l, &link));
                    }
                }
                link.finish_and_close().await;
            }
            return Err(error);
        }
    };
    let (new_position, local_page) = remote
        .register_and_translate_opened(
            &mut result,
            &link,
            PageOpening::from_attempt(page_attempt.as_ref()),
        )
        .await;
    if let Some(local_pid) = local_page {
        link.store_page_permit(local_pid, permit);
    }
    if let Some(position) = new_position {
        let is_default = operation.name == RUN_NEW_PAGE.name;
        let _ = run
            .state
            .write(move |connection| {
                crate::sessions::insert_remote_session(connection, position, is_default)
            })
            .await;
    }
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::runs::{EndedBy, Ending, Start, Started};
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::Network;
    use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Handler, Identity};
    use goodfetch_protocol::catalog::{Operation, Product};
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::governor::{
        AllowanceSource, Concurrency, CpuReading, GovernorLevel, KindConcurrency, MemoryReading,
        PressureSource, SystemInfo,
    };
    use goodfetch_protocol::run::{RunKind, Tags};
    use goodfetch_test_support::TestEnv;
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    /// Runs `body` inside an in-process Engine call with a live Run and `CallContext`.
    fn run_with_context<F, Fut>(body: F)
    where
        F: FnOnce(RunParts, CallContext) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        run_with_cancellable_context(false, |run, context, _cancel, _resume_reads| {
            body(run, context)
        });
    }

    async fn drive_unit_test_client(
        dialer: transport::InMemoryDialer,
        op_name: &'static str,
        streaming: bool,
        trigger_cancel: Arc<tokio::sync::Notify>,
        resume_reads: Arc<tokio::sync::Notify>,
    ) {
        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = BufReader::new(reader).lines();
        let send = async |writer: &mut transport::ConnectionWriter, msg: Value| {
            let mut bytes = serde_json::to_vec(&msg).unwrap();
            bytes.push(b'\n');
            writer.write_all(&bytes).await.unwrap();
            writer.flush().await.unwrap();
        };
        send(
            &mut writer,
            json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "hello",
                "params": {
                    "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION.to_string(),
                    "surface": "rust",
                    "needs": "collie",
                    "product_version": "1.4.0",
                }
            }),
        )
        .await;
        let _ = lines.next_line().await.unwrap().unwrap();
        send(
            &mut writer,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": op_name,
                "params": {}
            }),
        )
        .await;
        let reply = if streaming {
            trigger_cancel.notified().await;
            send(
                &mut writer,
                json!({
                    "jsonrpc": "2.0",
                    "method": CANCEL,
                    "params": { "id": 1 }
                }),
            )
            .await;
            resume_reads.notified().await;
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["id"] == json!(1) {
                    break msg;
                }
            }
        } else {
            let mut cancel_sent = false;
            loop {
                let next_line = tokio::select! {
                    biased;
                    () = trigger_cancel.notified(), if !cancel_sent => {
                        cancel_sent = true;
                        send(
                            &mut writer,
                            json!({
                                "jsonrpc": "2.0",
                                "method": CANCEL,
                                "params": { "id": 1 }
                            }),
                        )
                        .await;
                        continue;
                    }
                    line = lines.next_line() => line.unwrap().unwrap(),
                };
                let msg: Value = serde_json::from_str(&next_line).unwrap();
                if msg.get("method").is_none() && msg["id"] == json!(1) {
                    break msg;
                }
                if msg["method"] == json!(ROUTE_HANDLE.name)
                    && msg["params"]["auto_reply"] == json!(true)
                {
                    send(
                        &mut writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": {}
                        }),
                    )
                    .await;
                }
            }
        };
        assert_eq!(reply["error"], Value::Null, "test op failed: {reply}");
        writer.shutdown().await.unwrap();
    }

    async fn start_unit_test_run(context: &CallContext) -> Result<RunParts, CallError> {
        let run_id = RunId::parse("bh-unit-run").expect("invariant: run id");
        let started = context
            .runs()
            .start(Start {
                run_id: Some(run_id),
                tags: Tags::default(),
                kind: RunKind::Collie,
                needs: Product::Collie,
                inputs: BTreeMap::new(),
                ended_by: EndedBy::Driver,
                initialize: None,
                policy_version: None,
                weakened: Vec::new(),
                binding: None,
                clean_up_digest: None,
                checkpoint_interval: None,
                timeout: None,
                settings: None,
                detached: false,
            })
            .await
            .map_err(goodfetch_engine::run::start_error)?;
        let Started::New(run) = started else {
            panic!("expected new run");
        };
        Ok(run)
    }

    /// Runs `body` inside a cancellable, settling-guard in-process Engine call
    /// so unit tests can trigger `$/cancel` on `context` (and optionally stall
    /// the Client reader until `resume_reads` fires) under `CancelMode::Settle`.
    #[expect(
        clippy::disallowed_methods,
        reason = "unit tests run on the paused test Clock and seeded Entropy (ADR 0059)"
    )]
    fn run_with_cancellable_context<F, Fut>(streaming: bool, body: F)
    where
        F: FnOnce(RunParts, CallContext, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        const TEST_OP: Operation = Operation {
            name: "test.browser_host_unit",
            description: "In-process unit test operation for BrowserHostLink internals.",
            cancellable: true,
            ..RUN_START
        };
        const TEST_STREAM_OP: Operation = Operation {
            name: "test.browser_host_stream_unit",
            description: "In-process streaming unit test operation for BrowserHostLink internals.",
            kind: OperationKind::Event,
            cancellable: true,
            ..RUN_START
        };
        let op = if streaming { &TEST_STREAM_OP } else { &TEST_OP };
        let env = TestEnv::new();
        let trigger_cancel = Arc::new(tokio::sync::Notify::new());
        let resume_reads = Arc::new(tokio::sync::Notify::new());
        let body = Arc::new(StdMutex::new(Some(body)));
        let cancel_for_guard = Arc::clone(&trigger_cancel);
        let resume_for_guard = Arc::clone(&resume_reads);
        let guard: Guard = Arc::new(move |operation, _params, _read, context| {
            if operation.name != op.name {
                return None;
            }
            let body = Arc::clone(&body);
            let cancel = Arc::clone(&cancel_for_guard);
            let resume = Arc::clone(&resume_for_guard);
            let context = context.clone();
            Some(Box::pin(async move {
                let run = start_unit_test_run(&context).await?;
                let run_end = run.end.clone();
                let f = body
                    .lock()
                    .take()
                    .expect("invariant: unit test body runs once");
                f(run, context.clone(), cancel, resume).await;
                run_end.end(Ending::Finished(Vec::new())).await;
                Answered::encode(&context, &json!({}))
            }))
        });
        let handler = if streaming {
            Handler::new(op, |_params: Value, _context: CallContext| async {
                Ok(json!({}))
            })
            .streaming()
        } else {
            Handler::new(op, |_params: Value, _context: CallContext| async {
                Ok(json!({}))
            })
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(
                goodfetch_engine::Contribution::new("test")
                    .with_handler(handler)
                    .guarded_settling_cancellation(&guard),
            );
        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("1.4.0").expect("invariant: version"),
            channel: Channel::CratesIo,
        };
        let engine = Engine::new(identity, &composition)
            .expect("invariant: composition")
            .with_metrics(Metrics::none());

        goodfetch_test_support::runtime().block_on(async {
            let deps = Dependencies {
                environment: BTreeMap::new(),
                keychain: goodfetch_engine::secrets::Keychain::absent(),
                home: Home::new(env.home().to_owned()),
                clock: Clock::paused(env.start_time()),
                entropy: Entropy::seeded(env.seed()),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
            };
            let (network, dialer) = transport::in_memory();
            let (served, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                drive_unit_test_client(dialer, op.name, streaming, trigger_cancel, resume_reads)
            );
            served.unwrap();
        });
    }

    fn test_link(
        kind: HostKind,
        run: &RunParts,
        context: &CallContext,
    ) -> (Arc<RemoteSessions>, Arc<BrowserHostLink>) {
        let remote = Arc::new(RemoteSessions::new(Arc::new(|_, _, _| None)));
        let link = BrowserHostLink::construct(
            1,
            kind,
            run,
            Map::new(),
            context.events().clone(),
            context.engine().clone(),
            Arc::downgrade(&remote),
            None,
        );
        (remote, link)
    }

    fn test_link_with_channel(
        run: &RunParts,
        context: &CallContext,
        capacity: usize,
    ) -> (
        Arc<RemoteSessions>,
        Arc<BrowserHostLink>,
        mpsc::Sender<Outbound>,
        mpsc::Receiver<Outbound>,
    ) {
        let (remote, link) = test_link(HostKind::Hosted, run, context);
        let (outgoing, outgoing_rx) = mpsc::channel::<Outbound>(capacity);
        let _ = link
            .calls
            .lock()
            .attach_transport(outgoing.clone(), link.shutdown.child_token());
        (remote, link, outgoing, outgoing_rx)
    }

    async fn test_link_with_in_memory_peer(
        kind: HostKind,
        run: &RunParts,
        context: &CallContext,
    ) -> (Arc<RemoteSessions>, Arc<BrowserHostLink>, Connection) {
        let (remote, link) = test_link(kind, run, context);
        let (peer_conn, link_conn) = in_memory_pair().await;
        link.attach_connection(link_conn, Arc::clone(&remote));
        (remote, link, peer_conn)
    }

    #[test]
    fn settle_cancelled_call_returns_none_when_reply_tx_dropped_while_transport_present() {
        run_with_context(|run, context| async move {
            let (_remote, link, outgoing, _outgoing_rx) = test_link_with_channel(&run, &context, 4);
            let (reply_tx, mut reply_rx) = oneshot::channel();
            drop(reply_tx);

            let settled = link
                .settle_cancelled_call(&RequestId::Number(99), &mut reply_rx, &outgoing)
                .await;
            assert!(
                settled.is_none(),
                "dropped reply_tx while transport is still Some must return None without panicking"
            );
            link.shutdown().await;
        });
    }

    #[test]
    fn cancel_on_drop_does_not_abort_when_unwinding_past_interrupted_lock() {
        run_with_context(|run, context| async move {
            let (_remote, link, _outgoing, _outgoing_rx) =
                test_link_with_channel(&run, &context, 4);
            let enqueued = link
                .enqueue_call("page.add_init_script", json!({}), false, None, false)
                .expect("enqueue_call");

            let poison_link = Arc::clone(&link);
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _enqueued = enqueued;
                let _guard = poison_link.calls.lock();
                panic!("simulated panic while holding link calls lock");
            }));
            assert!(
                caught.is_err(),
                "unwind past interrupted lock must return Err without double-panicking"
            );
        });
    }

    async fn in_memory_pair() -> (Connection, Connection) {
        let (net, dialer) = transport::in_memory();
        let (mut listener, _) = Network::InMemory(net)
            .listen_at("127.0.0.1:0".parse().expect("invariant: loopback addr"))
            .await
            .expect("invariant: in-memory listener");
        let (peer_conn, link_conn) = tokio::join!(dialer.connect(), listener.accept());
        (
            peer_conn.expect("invariant: peer conn"),
            link_conn.expect("invariant: link conn"),
        )
    }

    #[test]
    fn dropped_queued_request_is_never_written_and_leaks_zero_entries() {
        run_with_context(|run, context| async move {
            let (_remote, link, peer_conn) =
                test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
            let (mut peer_reader, _peer_writer) = peer_conn.split();

            let enqueued = link
                .enqueue_call(
                    "page.route",
                    json!({}),
                    false,
                    Some((RequestId::Number(7), context.client().clone())),
                    true,
                )
                .expect("enqueue_call");
            drop(enqueued);

            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            {
                let calls = link.calls.lock();
                assert!(
                    calls.pending.is_empty(),
                    "dropped queued call must not leak pending entry"
                );
                assert!(
                    calls.streams.is_empty(),
                    "dropped queued call must not leak streams entry"
                );
                assert!(
                    calls.handler_calls.is_empty(),
                    "dropped queued call must not leak handler_calls entry"
                );
            }

            link.shutdown().await;
            let mut written = Vec::new();
            peer_reader
                .read_to_end(&mut written)
                .await
                .expect("read peer");
            assert!(
                written.is_empty(),
                "dropped queued request must never be written to wire, got: {}",
                String::from_utf8_lossy(&written)
            );
        });
    }

    #[test]
    fn cancelled_queued_request_settles_immediately_without_writing() {
        run_with_context(|run, context| async move {
            let (_remote, link, peer_conn) =
                test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
            let (mut peer_reader, _peer_writer) = peer_conn.split();

            let enqueued = link
                .enqueue_call(
                    "page.add_init_script",
                    json!({}),
                    false,
                    Some((RequestId::Number(8), context.client().clone())),
                    false,
                )
                .expect("enqueue_call");
            let cancel = CancellationToken::new();
            cancel.cancel();

            let started = link.clock.now();
            let err = link
                .await_call(enqueued, cancel, false)
                .await
                .expect_err("cancelled queued call must return call_cancelled");
            assert_eq!(err.code(), CALL_CANCELLED.name);
            assert_eq!(
                link.clock.now().duration_since(started),
                Duration::ZERO,
                "unsent cancelled call must settle immediately without waiting CANCEL_SETTLE_TIMEOUT"
            );

            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            {
                let calls = link.calls.lock();
                assert!(calls.pending.is_empty());
                assert!(calls.handler_calls.is_empty());
            }

            link.shutdown().await;
            let mut written = Vec::new();
            peer_reader
                .read_to_end(&mut written)
                .await
                .expect("read peer");
            assert!(
                written.is_empty(),
                "cancelled unsent request must never be written to wire, got: {}",
                String::from_utf8_lossy(&written)
            );
        });
    }

    #[test]
    fn dropped_already_sent_request_sends_cancel_and_cleans_all_maps() {
        run_with_context(|run, context| async move {
            let (_remote, link, peer_conn) =
                test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
            let (peer_reader, _peer_writer) = peer_conn.split();
            let mut peer_lines = BufReader::new(peer_reader).lines();

            let enqueued = link
                .enqueue_call(
                    "page.route",
                    json!({}),
                    false,
                    Some((RequestId::Number(9), context.client().clone())),
                    true,
                )
                .expect("enqueue_call");
            let req_id = enqueued.id.clone();

            // Wait until `spawn_writer` writes the request onto the wire.
            let first_line = peer_lines
                .next_line()
                .await
                .expect("read request")
                .expect("request line");
            let req_msg: Value = serde_json::from_str(&first_line).expect("json");
            assert_eq!(req_msg["method"], json!("page.route"));

            drop(enqueued);

            let cancel_line = peer_lines
                .next_line()
                .await
                .expect("read cancel")
                .expect("cancel line");
            let cancel_msg: Value = serde_json::from_str(&cancel_line).expect("json");
            assert_eq!(cancel_msg["method"], json!(CANCEL));
            assert_eq!(cancel_msg["params"]["id"], json!(req_id));

            {
                let calls = link.calls.lock();
                assert!(calls.pending.is_empty());
                assert!(calls.streams.is_empty());
                assert!(calls.handler_calls.is_empty());
            }
            link.shutdown().await;
        });
    }

    #[test]
    fn old_transport_eof_does_not_clear_reconnected_generation_calls() {
        run_with_context(|run, context| async move {
            let (remote, link, peer1) =
                test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
            let mut enqueued1 = link
                .enqueue_call("page.add_init_script", json!({}), false, None, false)
                .expect("enqueue on gen 1");

            // Reconnect before gen 1 reader exits.
            let (peer2, link2) = in_memory_pair().await;
            let (peer2_reader, _peer2_writer) = peer2.split();
            let mut peer2_lines = BufReader::new(peer2_reader).lines();
            link.attach_connection(link2, Arc::clone(&remote));
            drop(peer1);

            let mut enqueued2 = link
                .enqueue_call("page.reload", json!({}), false, None, false)
                .expect("enqueue on gen 2");
            let id2 = enqueued2.id.clone();

            let frame2 = peer2_lines
                .next_line()
                .await
                .expect("read gen 2 request")
                .expect("gen 2 request line");
            let msg2: Value = serde_json::from_str(&frame2).expect("json");
            assert_eq!(msg2["method"], json!("page.reload"));

            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            // Gen 1's call was closed, while gen 2's call and transport remain intact.
            assert!(matches!(
                enqueued1.reply_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
            {
                let calls = link.calls.lock();
                assert!(calls.transport.is_some());
                assert!(calls.pending.contains_key(&id2));
            }
            enqueued2.cancel_on_drop.disarm();
            drop(enqueued1);
            link.shutdown().await;
        });
    }

    fn test_link_reader(
        link: &Arc<BrowserHostLink>,
        remote: &Arc<RemoteSessions>,
        generation: TransportGeneration,
        outgoing: mpsc::Sender<Outbound>,
    ) -> LinkReader {
        LinkReader {
            link_id: link.link_id,
            generation,
            run_identity: link.run_identity.clone(),
            calls: Arc::clone(&link.calls),
            reverse_cancels: Arc::clone(&link.reverse_cancels),
            outgoing,
            remote: Arc::clone(remote),
            link: Arc::downgrade(link),
            link_shutdown: link.shutdown.clone(),
            tasks: link.owner.clone(),
            run_trace: link.run_trace.clone(),
            known_certificates: link.known_certificates.clone(),
            audit: link.audit.clone(),
            warnings: link.warnings.clone(),
            engine: link.engine.clone(),
            clock: link.clock,
        }
    }

    fn route_handle_frame(req_id: i64, remote_call_id: i64, auto_reply: bool) -> Vec<u8> {
        wire::request_line(
            &RequestId::Number(req_id),
            ROUTE_HANDLE.name,
            &json!({ "id": remote_call_id, "auto_reply": auto_reply }),
        )
        .expect("encode route.handle")
    }

    fn register_two_generation_handler_calls(
        link: &BrowserHostLink,
        context: &CallContext,
    ) -> (TransportGeneration, TransportGeneration) {
        let gen1 = TransportGeneration(1);
        let gen2 = TransportGeneration(2);
        let mut calls = link.calls.lock();
        calls.handler_calls.insert(
            RequestId::Number(101),
            (gen1, RequestId::Number(101), context.client().clone()),
        );
        calls.handler_calls.insert(
            RequestId::Number(102),
            (gen2, RequestId::Number(102), context.client().clone()),
        );
        (gen1, gen2)
    }

    #[test]
    fn reverse_cancels_isolate_colliding_request_ids_across_generations() {
        run_with_context(|run, context| async move {
            let (remote, link) = test_link(HostKind::Personal, &run, &context);
            let (gen1, gen2) = register_two_generation_handler_calls(&link, &context);
            let (out1, mut out1_rx) = mpsc::channel::<Outbound>(16);
            let (out2, _out2_rx) = mpsc::channel::<Outbound>(16);
            let reader1 = test_link_reader(&link, &remote, gen1, out1);
            let reader2 = test_link_reader(&link, &remote, gen2, out2);

            // 1) Colliding RequestId::Number(1) across gen 1 and gen 2 must not overwrite.
            reader1.dispatch(route_handle_frame(1, 101, false)).await;
            reader2.dispatch(route_handle_frame(1, 102, false)).await;
            let (token1, token2) = {
                let cancels = link.reverse_cancels.lock();
                let t1 = cancels
                    .get(&(gen1, RequestId::Number(1)))
                    .cloned()
                    .expect("gen-1 entry must survive gen-2 insert of same id");
                let t2 = cancels
                    .get(&(gen2, RequestId::Number(1)))
                    .cloned()
                    .expect("gen-2 entry must be present");
                (t1, t2)
            };
            assert!(!token1.is_cancelled());
            assert!(!token2.is_cancelled());

            // 2) Stale gen-1 $/cancel { id: 1 } must cancel/remove only gen 1, leaving gen 2 live.
            let cancel_frame = wire::notification_line(
                CANCEL,
                &CancelParams {
                    id: RequestId::Number(1),
                },
            );
            reader1.dispatch(cancel_frame).await;
            assert!(token1.is_cancelled(), "gen-1 token must be cancelled");
            assert!(
                !token2.is_cancelled(),
                "gen-2 token must not be cancelled by gen-1 $/cancel"
            );
            {
                let cancels = link.reverse_cancels.lock();
                assert!(!cancels.contains_key(&(gen1, RequestId::Number(1))));
                assert!(cancels.contains_key(&(gen2, RequestId::Number(1))));
            }

            // 3) Gen-1 task-exit cleanup after gen-2 inserts id=2 must not remove gen 2's entry.
            reader1.dispatch(route_handle_frame(2, 101, true)).await;
            reader2.dispatch(route_handle_frame(2, 102, false)).await;
            let token2_b = link
                .reverse_cancels
                .lock()
                .get(&(gen2, RequestId::Number(2)))
                .cloned()
                .expect("gen-2 id=2 entry must be present");
            let _gen1_reply = tokio::time::timeout(Duration::from_secs(2), out1_rx.recv())
                .await
                .expect("gen-1 handler task should finish and reply")
                .expect("gen-1 reply frame");
            assert!(
                !token2_b.is_cancelled(),
                "gen-2 id=2 token must stay live after gen-1 task exits"
            );
            {
                let cancels = link.reverse_cancels.lock();
                assert!(!cancels.contains_key(&(gen1, RequestId::Number(2))));
                assert!(cancels.contains_key(&(gen2, RequestId::Number(2))));
            }

            link.shutdown().await;
        });
    }

    #[test]
    fn reverse_cancels_teardown_retain_keeps_newer_generation_colliding_id() {
        run_with_context(|run, context| async move {
            let (remote, link, peer1) =
                test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
            let (peer1_reader, mut peer1_writer) = peer1.split();
            let (gen1, gen2) = register_two_generation_handler_calls(&link, &context);
            let (out2, _out2_rx) = mpsc::channel::<Outbound>(16);
            let reader2 = test_link_reader(&link, &remote, gen2, out2);

            let frame1 = route_handle_frame(1, 101, false);
            peer1_writer
                .write_all(&frame1)
                .await
                .expect("write gen-1 route.handle");
            peer1_writer.flush().await.expect("flush gen-1");
            let token1 = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(tok) = link
                        .reverse_cancels
                        .lock()
                        .get(&(gen1, RequestId::Number(1)))
                        .cloned()
                    {
                        return tok;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("gen-1 LinkReader should register (gen 1, id=1)");
            reader2.dispatch(route_handle_frame(1, 102, false)).await;
            let token2 = link
                .reverse_cancels
                .lock()
                .get(&(gen2, RequestId::Number(1)))
                .cloned()
                .expect("gen-2 id=1 entry must be present");

            drop(peer1_writer);
            drop(peer1_reader);
            tokio::time::timeout(Duration::from_secs(2), token1.cancelled())
                .await
                .expect("gen-1 teardown must cancel gen-1 reverse handler token");
            assert!(
                !token2.is_cancelled(),
                "gen-1 teardown must not cancel colliding gen-2 token"
            );
            {
                let cancels = link.reverse_cancels.lock();
                assert!(!cancels.contains_key(&(gen1, RequestId::Number(1))));
                assert!(cancels.contains_key(&(gen2, RequestId::Number(1))));
            }

            link.shutdown().await;
        });
    }

    #[test]
    fn on_transport_lost_recovers_tracker_when_superseded_during_await() {
        run_with_context(|run, context| async move {
            let (remote, link, _peer1) =
                test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
            let gen1 = TransportGeneration(1);
            link.tracker.set_lifecycle(SessionState::Open).await;

            // Simulate gen-2 reconnecting and running `on_host_back(true)` (a
            // late no-op while tracker is still `Open`) before gen-1's
            // `on_transport_lost` acquires the tracker lock and transitions it
            // to `Offline`.
            let (_peer2, link2) = in_memory_pair().await;
            link.attach_connection(link2, Arc::clone(&remote));
            let _ = link.tracker.on_host_back(true).await;
            assert_eq!(
                link.tracker.state().await,
                SessionState::Open,
                "on_host_back while Open leaves tracker Open before on_link_lost runs"
            );

            let effect = link
                .tracker
                .on_link_lost()
                .await
                .expect("personal Open transitions to Offline");
            assert!(matches!(
                link.tracker.state().await,
                SessionState::Offline(_)
            ));

            link.apply_offline_effect(gen1, effect, &remote).await;
            assert_eq!(
                link.tracker.state().await,
                SessionState::Open,
                "superseded on_transport_lost must restore tracker to Open"
            );
            assert_eq!(
                link.tracker.pause_reason().await,
                None,
                "superseded on_transport_lost must not leave an offline Human pause"
            );

            // A non-superseded transport loss on gen 2 still suspends normally.
            let gen2 = TransportGeneration(2);
            link.on_transport_lost(gen2, &remote).await;
            assert!(matches!(
                link.tracker.state().await,
                SessionState::Offline(_)
            ));
            assert_eq!(
                link.tracker.pause_reason().await,
                Some(OFFLINE_PAUSE_REASON)
            );

            link.shutdown().await;
        });
    }

    #[test]
    fn stale_generation_reader_frames_are_ignored_against_newer_generation_calls() {
        run_with_context(|run, context| async move {
            let (remote, link) = test_link(HostKind::Personal, &run, &context);
            let gen1 = TransportGeneration(1);
            let gen2 = TransportGeneration(2);
            let (out1, _out1_rx) = mpsc::channel::<Outbound>(16);
            let (out2, _out2_rx) = mpsc::channel::<Outbound>(16);
            let reader1 = test_link_reader(&link, &remote, gen1, out1);
            let reader2 = test_link_reader(&link, &remote, gen2, out2);

            let shared_id = RequestId::Number(1);
            let (reply_tx, mut reply_rx) = oneshot::channel();
            let (stream_tx, mut stream_rx) = mpsc::channel(8);
            link.calls.lock().insert_call(
                shared_id.clone(),
                gen2,
                reply_tx,
                Some((RequestId::Number(77), context.client().clone())),
                Some(stream_tx),
            );

            // Stale gen-1 reply, $/events, and reverse handler frames must be ignored.
            let reply_frame =
                wire::success_line(&shared_id, &json!({ "stale": true })).expect("reply frame");
            let events_frame = wire::notification_line(
                EVENTS,
                &json!({
                    "id": shared_id,
                    "events": [{ "event": "page.console", "data": { "text": "stale" } }]
                }),
            );
            let handler_frame = wire::request_line(
                &RequestId::Number(5),
                ROUTE_HANDLE.name,
                &json!({ "id": shared_id }),
            )
            .expect("handler frame");

            reader1.dispatch(reply_frame.clone()).await;
            reader1.dispatch(events_frame.clone()).await;
            reader1.dispatch(handler_frame.clone()).await;

            assert!(
                link.calls.lock().pending.contains_key(&shared_id),
                "stale gen-1 reply must not remove gen-2 pending call"
            );
            assert!(
                matches!(
                    reply_rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ),
                "stale gen-1 reply must not resolve gen-2 reply channel"
            );
            assert!(
                matches!(stream_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
                "stale gen-1 $/events must not deliver to gen-2 stream"
            );
            assert!(
                link.reverse_cancels.lock().is_empty(),
                "stale gen-1 handler request must not dispatch against gen-2 handler_calls"
            );

            // Matching gen-2 frames must succeed on all three paths.
            reader2.dispatch(events_frame).await;
            let delivered = stream_rx
                .try_recv()
                .expect("gen-2 $/events must reach gen-2 stream");
            assert_eq!(delivered.len(), 1);

            reader2.dispatch(handler_frame).await;
            assert_eq!(
                link.reverse_cancels.lock().len(),
                1,
                "gen-2 handler request must register in reverse_cancels"
            );

            reader2.dispatch(reply_frame).await;
            assert!(
                reply_rx.try_recv().is_ok(),
                "gen-2 reply must resolve gen-2 pending call"
            );
            assert!(!link.calls.lock().pending.contains_key(&shared_id));

            link.shutdown().await;
        });
    }

    fn pressure_system_info(browser_page_target: u32) -> SystemInfo {
        let kind = |target| KindConcurrency {
            floor: 1,
            ceiling: 8,
            target,
            in_use: 0,
        };
        SystemInfo {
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
                browser_page: kind(browser_page_target),
                model_call: kind(4),
            },
        }
    }

    #[test]
    fn admit_new_page_cancel_reports_cancelled_by_client() {
        run_with_cancellable_context(false, |run, context, trigger_cancel, _resume| async move {
            let (_remote, link) = test_link(HostKind::Hosted, &run, &context);
            link.update_governor(
                &serde_json::to_value(pressure_system_info(1)).expect("system info json"),
            );
            let _held = link
                .run_share
                .try_admit(WorkKind::BrowserPage)
                .expect("take sole page permit");

            let (result, ()) = tokio::join!(link.admit_new_page(&context), async {
                tokio::task::yield_now().await;
                trigger_cancel.notify_one();
            });
            let err = result.expect_err("cancelled admit_new_page must error");
            assert_eq!(err.code(), CALL_CANCELLED.name);
            assert_eq!(
                err.details().and_then(|d| d.get("by")),
                Some(&json!("client")),
                "expected CancelledBy::Client, got details: {:?}",
                err.details()
            );
            link.shutdown().await;
        });
    }

    #[test]
    fn await_streaming_cancel_unblocks_full_credit_send() {
        run_with_cancellable_context(
            true,
            |run, context, trigger_cancel, resume_reads| async move {
                let (remote, link, outgoing, _outgoing_rx) =
                    test_link_with_channel(&run, &context, 2);
                let enqueued = link
                    .enqueue_call("page.on", json!({}), false, None, true)
                    .expect("enqueue_call");
                // Simulate `spawn_writer` having already sent the request and
                // then becoming wedged with a full `outgoing` queue.
                link.calls
                    .lock()
                    .pending
                    .get_mut(&enqueued.id)
                    .expect("pending entry")
                    .sent = true;
                outgoing
                    .try_send(Outbound::Bytes(b"wedge\n".to_vec()))
                    .expect("fill outgoing channel");
                // Grant 1 credit so `await_streaming` suspends in `outgoing.send`
                // forwarding `$/credit`.
                context.stream().refund(1);

                let outcome = tokio::time::timeout(Duration::from_secs(10), async {
                    let (res, ()) =
                        tokio::join!(link.await_streaming(enqueued, &context, &remote), async {
                            for _ in 0..8 {
                                tokio::task::yield_now().await;
                            }
                            trigger_cancel.notify_one();
                        });
                    res
                })
                .await
                .expect("await_streaming must not hang when outgoing is full on cancel");

                let err = outcome.expect_err("wedged streaming cancel must return call_cancelled");
                assert_eq!(err.code(), CALL_CANCELLED.name);
                assert_eq!(
                    err.details().and_then(|d| d.get("by")),
                    Some(&json!("client"))
                );
                resume_reads.notify_one();
                link.shutdown().await;
            },
        );
    }

    #[test]
    fn await_streaming_cancel_unblocks_stalled_client_forward() {
        run_with_cancellable_context(
            true,
            |run, context, trigger_cancel, resume_reads| async move {
                let (remote, link, _outgoing, _outgoing_rx) =
                    test_link_with_channel(&run, &context, 16);
                let enqueued = link
                    .enqueue_call("page.on", json!({}), false, None, true)
                    .expect("enqueue_call");
                let stream_tx = link
                    .calls
                    .lock()
                    .streams
                    .get(&enqueued.id)
                    .map(|(_, tx)| tx.clone())
                    .expect("stream sender");

                // Feed enough large batches while the Client isn't reading so
                // `forward_event_batch` -> `stream.notify` fills the Client's
                // duplex buffer + 64-line outgoing channel and blocks.
                let payload = "x".repeat(4096);
                let feeder = async move {
                    for i in 0..96_u64 {
                        let batch = vec![json!({
                            "event": "page.console",
                            "data": { "text": payload, "seq": i }
                        })];
                        if stream_tx.send(batch).await.is_err() {
                            break;
                        }
                    }
                };

                let outcome = tokio::time::timeout(Duration::from_secs(10), async {
                    let (res, (), ()) = tokio::join!(
                        link.await_streaming(enqueued, &context, &remote),
                        feeder,
                        async {
                            for _ in 0..32 {
                                tokio::task::yield_now().await;
                            }
                            trigger_cancel.notify_one();
                        }
                    );
                    res
                })
                .await
                .expect("await_streaming must not hang in forward_event_batch on cancel");

                let err = outcome
                    .expect_err("stalled-client streaming cancel must return call_cancelled");
                assert_eq!(err.code(), CALL_CANCELLED.name);
                assert_eq!(
                    err.details().and_then(|d| d.get("by")),
                    Some(&json!("client"))
                );
                resume_reads.notify_one();
                link.shutdown().await;
            },
        );
    }

    /// Covers: story:5-109
    #[test]
    fn host_governor_throttles_new_page_until_open_page_permit_releases() {
        goodfetch_test_support::runtime().block_on(async {
            let host_governor = HostGovernor::new();
            let run_share = host_governor.join(100);
            host_governor.report(&pressure_system_info(1));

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

    #[test]
    fn replace_known_ids_in_text_is_single_pass_and_handles_dotted_ids() {
        let mut state = RemoteState::default();
        // Equal-length chain that would cascade under sequential replace.
        state
            .remote_pages
            .insert((1, "page-1".to_owned()), PageId("page-2".to_owned()));
        state
            .remote_pages
            .insert((1, "page-2".to_owned()), PageId("page-3".to_owned()));
        state.remote_sessions.insert(
            (1, "run1.session-1".to_owned()),
            SessionId("run1.session-2".to_owned()),
        );
        // Different link must not leak into link 1's scan.
        state
            .remote_pages
            .insert((2, "page-10".to_owned()), PageId("bh-page-99".to_owned()));

        let mut text =
            "Page `page-1` and page-2. Session run1.session-1 kept page-10 intact.".to_owned();
        state.replace_known_ids_in_text(1, &mut text);
        assert_eq!(
            text,
            "Page `page-2` and page-3. Session run1.session-2 kept page-10 intact."
        );
    }

    #[test]
    fn remote_allocators_use_disjoint_bh_prefixes() {
        let mut state = RemoteState::default();
        assert_eq!(state.alloc_page_id().0, "bh-page-1");
        assert_eq!(state.alloc_route_id(), "bh-route-1");
        assert_eq!(state.alloc_dialog_id(), "bh-dialog-1");
        assert_eq!(state.alloc_cdp_session_id(), "bh-cdp-session-1");
        assert_eq!(state.alloc_lend_id(), "bh-cdp-endpoint-1");
    }

    #[test]
    fn translate_outbound_is_scoped_to_link_id() {
        let mut obj = Map::new();
        obj.insert("page_id".to_owned(), Value::String("bh-page-2".to_owned()));
        // Owned by link 2 -> must NOT be translated when sending on link 1.
        RemoteState::translate_outbound_field(&mut obj, "page_id", 1, |pid| {
            (pid == "bh-page-2").then(|| (2, "page-1".to_owned()))
        });
        assert_eq!(
            obj.get("page_id").and_then(Value::as_str),
            Some("bh-page-2")
        );
        // Owned by link 2 -> translated when sending on link 2.
        RemoteState::translate_outbound_field(&mut obj, "page_id", 2, |pid| {
            (pid == "bh-page-2").then(|| (2, "page-1".to_owned()))
        });
        assert_eq!(obj.get("page_id").and_then(Value::as_str), Some("page-1"));
    }
}
