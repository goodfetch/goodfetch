//! One Connection's life, whose states change only as the engine's
//! transition table says (ADR 0128): it opens with `hello`, then each request goes to
//! its handler as a task of the Connection's owner, each call under its own
//! cancellation token that `$/cancel` trips, while one writer task sends
//! every line whole. A refused `hello` is answered before any other message
//! and the Connection then closes (ADR 0066). At the end of input, calls in
//! flight are cancelled at their next cancellation point, answered, and the
//! Connection closes once they all are. A call whose handler panics is
//! answered `engine_panicked` and gives its place in flight back, as any
//! call that ended (ADR 0148). A Connection whose own task panicked ends
//! as when its Client goes away, and the panic counts as one that ended a
//! Connection: its writer's and its log forwarder's, tasks of its owner,
//! are told to the task that serves it, whose own panic is caught where it
//! runs, so none reaches the engine. A Connection reads its Client
//! whatever the number of calls in flight: at its cap only a new call is
//! refused, with `too_many_calls`, so the `$/cancel`, the `$/credit` or the
//! reply that frees a call is always read. A Connection the engine closes
//! while its Client still sends, such as a refused one, ends its sending
//! side first and drops what still comes until the Client closes too, for a
//! short while at most, so a Client that wrote behind its `hello` reads the
//! refusal and the end rather than a failed write or a reset.
//!
//! The engine also sends the Client handler requests, such as a crawl's
//! `crawl_request.handle`, each under an id of its own, and routes each
//! reply back to its sender; a sender's cancel of one still unanswered
//! goes to the Client as `$/cancel`, and the reply that still comes is
//! routed the same way. The Connection's end fails those still waiting. A `$/credit` adds credits to the streaming call it names, and a notification a call takes as its input goes to that call.
//!
//! A Connection to a Daemon or to an Attached engine's private endpoint
//! must open with a `hello` carrying that listener's token: anything else
//! is closed without an answer, so a stranger learns nothing (ADRs 0024 and
//! 0031). Each refusal is logged under [`REFUSAL_TARGET`], with its
//! listener and its reason, and recorded in the Audit log (`endpoint`). On
//! such a listener a Connection must also open within `timeout.hello`, its
//! WebSocket handshake included, and its first message must fit in
//! `network.max_hello_size`: one that does not is closed as soon as it
//! passes either bound, unanswered and logged the same way, so a Client
//! that never proves itself cannot hold a Connection or its buffer (#2324).
//! An Exposed Daemon's address carries its Connections as lines or over
//! WebSocket (ADR 0049), whose refused handshakes are logged the same way;
//! with its certificate files, each over TLS, and a Connection that opens
//! with no TLS handshake is closed unanswered and logged as `tls_required`;
//! behind TLS terminated upstream, in plain, a handshake's `X-Forwarded-*`
//! read only from a trusted proxy's peer address.
//! A WebSocket at the Live view's path is a Live view channel instead,
//! served by the Daemon's [`LiveView`](crate::live_view::LiveView) under
//! the same bounds, its refusals logged under its own listener; a machine's
//! Daemon's `daemon.address` carries nothing else.
//! Only the Client of an Attached engine's stdio is told its private
//! endpoint, in the reply to its `hello`.
//!
//! Size: one Connection's life, the transition table's states and every
//! carriage that reaches them, kept whole so each message passes one loop.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::FutureExt as _;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::audit::{Listener, RefusalReason};
use goodfetch_protocol::catalog::{GroupRouting, Product, Reach, SettingScope};
use goodfetch_protocol::connection::{
    CANCEL, CancelParams, Form, HELLO, HelloParams, NETWORK_MAX_HELLO_SIZE, NOT_IN_PRODUCT,
    PanicEnded, PrivateEndpoint, Surface, TIMEOUT_HELLO, TOO_MANY_CALLS, TooManyCallsDetails,
};
use goodfetch_protocol::daemon::{SETUP, SETUP_REQUIRED, SetupRefusal, SetupRequiredDetails};
use goodfetch_protocol::events::{CREDIT, CreditParams, EVENTS_SUBSCRIBE};
use goodfetch_protocol::foxhound_names;
use goodfetch_protocol::jsonrpc::{ErrorObject, ProtocolFailure, RequestId, TraceContext};
use goodfetch_protocol::live_view::ENABLED as LIVE_VIEW_ENABLED;
use goodfetch_protocol::settings::SettingLimit;
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use super::raw_call::{Named, RawCall};
use super::websocket::{
    self, Forwarded, LiveViewSocket, MessageReader, MessageWriter, NotOpened, Opened, Path,
    Prefixed, Rejoined,
};
use super::{
    Line, cancelled_by_client, failure_line, handshake, not_in_product, notification_line, record,
    record_cancel, resolve_settled_cancel, success_line,
};
use crate::accounts::{Carriage, NamedTokenGrant, Principal};
use crate::call_error::CallError;
use crate::client::{Client, Outgoing};
use crate::clock::Clock;
use crate::composition::params::{Arrived, Preamble};
use crate::composition::{
    Answered, CallChannels, CallContext, CallInput, CallNotifier, CallStream, Closing,
    ConnectionContext, DaemonDispatchSlot, DaemonSide, Driver, GuardAnswer, Handler, Handlers,
    InputSender, RunOfCall, TokenAcceptance, person_required,
};
use crate::crash_report;
use crate::endpoint::{Authorities, Exposure, Termination, same_token};
use crate::engine_context::{EngineContext, ForwardedCall, LocalDispatcher, RoutedCall};
use crate::events::{Credits, Events};
use crate::framing::{
    Call, DecodeError, Frame, Framer, Incoming, MAX_MESSAGE_BYTES, Received, decode,
};
use crate::live_view::{self, WatchedSessions};
use crate::log::{ConnectionLog, LogEvents};
use crate::mask::{Masks, Scope};
use crate::metrics::Metrics;
use crate::plugin_kinds::SdkHandlers;
use crate::plugin_store::PluginStore;
use crate::product::{Identity, Requested};
use crate::runs::Runs;
use crate::sdk_handlers;
use crate::settings::{
    MachineSettings, Opening as SettingsOpening, Resolved, SettingsError, check_client_bounds,
    check_scope, get_or_default,
};
use crate::settings_error::{run_origin, translated};
use crate::staging::AttemptStaging;
use crate::tasks::{OwnerKind, TaskOwner};
use crate::tls::ServingCertificate;
use crate::trace;
use crate::transition::engine::{
    ConnectionEffect, ConnectionEvent, ConnectionState, InvalidConnectionTransition,
};
use crate::transition::{self, Refusal};
use crate::transport::{Connection, ConnectionReader, ConnectionWriter};
use goodfetch_protocol::group::PlacementRequest;
use goodfetch_protocol::run::{RunId, RunKind};
use goodfetch_protocol::settings::session_source::SessionSource;

/// The parts of an accepted `hello` committed onto the Connection.
struct AcceptedOpen {
    accepted: handshake::Accepted,
    surface: Surface,
    form: Form,
    settings: Map<String, Value>,
    registered: Map<String, Value>,
    handlers: BTreeMap<String, BTreeSet<String>>,
}

/// How many bytes one read takes from the Connection.
const READ_CHUNK: usize = 8 * 1024;

/// How many calls one Connection keeps in flight: one more is refused with
/// `too_many_calls`, and every other message is still read (issue 2312).
/// `hello`'s result advertises it, so a Client queues the rest under it
/// (issue 2529).
pub(super) const MAX_IN_FLIGHT: usize = 256;

/// How many lines wait for the writer before their senders wait.
pub(super) const OUTGOING_LINES: usize = 64;

/// What a dispatch record names a method no catalog holds.
const UNKNOWN_METHOD: &str = "(unknown)";

/// What every Connection of an engine dispatches to.
#[derive(Clone)]
pub(crate) struct Dispatch {
    pub(crate) identity: Arc<Identity>,
    pub(crate) handlers: Handlers,
    /// The driver of each kind of Run that has one, which a resume starts
    /// again.
    pub(crate) drivers: Arc<BTreeMap<RunKind, Driver>>,
    /// The process's log events, which each Connection receives at its
    /// own level; `None` when the engine was given none, so no layer feeds
    /// them and no buffer is kept for them.
    pub(crate) log_events: Option<LogEvents>,
    /// Every live Run's resolved values, masked in every message the
    /// Connection sends (spec #564).
    pub(crate) masks: Masks,
    /// The runtime's metrics, which count a call's panic (ADR 0148), and
    /// whose Counted work the Connections' messages add to.
    pub(crate) metrics: Metrics,
    /// What finds the Run a raw call names by a page or a Session, whose
    /// trace records it (ADR 0099).
    pub(crate) runs_of_calls: Arc<[Arc<dyn RunOfCall>]>,
    /// The Sessions a Daemon's Live view watches (ADR 0031).
    pub(crate) watched_sessions: Arc<[Arc<dyn WatchedSessions>]>,
    /// Where the attempts of each contribution's live Runs stage (ADR
    /// 0145).
    pub(crate) attempt_stagings: Arc<[Arc<dyn AttemptStaging>]>,
    /// The operation name contributed by a Product to back the HTTP listener's
    /// Records route (`GET /v1/runs/<run>/datasets/<dataset>/records`), if any.
    pub(crate) http_records_operation: Option<&'static str>,
}

impl Dispatch {
    /// The engine's Counted work, what its Connections' messages add to
    /// (ADR 0140's E1).
    pub(crate) fn work(&self) -> &CountedWork {
        self.metrics.counted_work()
    }
}

/// How a Connection reached the engine, which says what its `hello` must
/// carry and what its reply tells.
pub(crate) enum Access {
    /// An Attached engine's stdio, or an in-process Connection: no token;
    /// its reply names the engine's private endpoint, when it has one.
    Attached(Option<PrivateEndpoint>),
    /// A Daemon's listener: its token, and what else the Daemon gives.
    Daemon(Arc<dyn DaemonSide>),
    /// An Exposed Daemon's address (ADR 0049): a Daemon's listener that
    /// also carries the protocol over WebSocket, its handshake held to the
    /// names the Daemon is reached at.
    Exposed(Arc<dyn DaemonSide>, Arc<Exposure>),
    /// A machine's Daemon's `daemon.address`, opened at loopback while
    /// `live_view.enabled` is on (ADR 0049's note of 2026-11-01): Live
    /// view channels only, held to the same names, opened with its token.
    LiveView(Arc<dyn DaemonSide>, Arc<Authorities>),
    /// An Attached engine's private endpoint: its token.
    PrivateEndpoint(Arc<str>),
    /// A Browser host listening for an engine (`browser-host --listen`,
    /// ADRs 0022 and 0096): requires its token, accepts engines of either
    /// Product as Collie under `LowerMinor`.
    BrowserHost(Arc<str>, crate::run_trace::TraceMirror),
    /// A Browser host that connected out to an engine (`browser-host --connect`,
    /// ADR 0056): already authenticated by its outbound `hello`, ready to serve
    /// Session operations.
    BrowserHostOutbound(crate::run_trace::TraceMirror),
}

impl Access {
    /// The Run-trace mirror for a Browser host Connection, if any.
    fn trace_mirror(&self) -> Option<crate::run_trace::TraceMirror> {
        match self {
            Self::BrowserHost(_, mirror) | Self::BrowserHostOutbound(mirror) => {
                Some(mirror.clone())
            }
            _ => None,
        }
    }

    /// The handshake role this access mode accepts.
    const fn handshake_role(&self) -> handshake::Role {
        match self {
            Self::BrowserHost(..) => handshake::Role::BrowserHost,
            _ => handshake::Role::Engine,
        }
    }

    /// The token its `hello` must carry, if any.
    fn token(&self) -> Option<&str> {
        match self {
            Self::Attached(..) | Self::BrowserHostOutbound(_) => None,
            Self::Daemon(daemon) | Self::Exposed(daemon, _) | Self::LiveView(daemon, _) => {
                Some(daemon.token())
            }
            Self::PrivateEndpoint(token) | Self::BrowserHost(token, _) => Some(token),
        }
    }

    /// Who a Connection that came this way is (ADR 0149). An Exposed
    /// Daemon's address is remote even at loopback, where a proxy carries
    /// other machines' Connections, and so is a gateway's Connection,
    /// `behind_gateway`, as it relays other machines' Clients whatever
    /// socket it reaches the engine on; every other way in is the OS
    /// user's alone.
    fn principal(&self, behind_gateway: bool) -> Principal {
        let carriage = match self {
            _ if behind_gateway => Carriage::Remote,
            Self::Exposed(..) | Self::LiveView(..) => Carriage::Remote,
            Self::Attached(..)
            | Self::Daemon(_)
            | Self::PrivateEndpoint(_)
            | Self::BrowserHost(..)
            | Self::BrowserHostOutbound(_) => Carriage::Local,
        };
        Principal::of(carriage)
    }

    /// The Daemon it reaches, if any.
    fn daemon(&self) -> Option<Arc<dyn DaemonSide>> {
        match self {
            Self::Daemon(daemon) | Self::Exposed(daemon, _) | Self::LiveView(daemon, _) => {
                Some(Arc::clone(daemon))
            }
            Self::Attached(..)
            | Self::PrivateEndpoint(_)
            | Self::BrowserHost(..)
            | Self::BrowserHostOutbound(_) => None,
        }
    }

    /// Its listener in the endpoint table (ADR 0067), for a Connection of
    /// newline-delimited JSON-RPC, or the Live view's where it carries no
    /// lines.
    fn listener(&self) -> Listener {
        match self {
            Self::Attached(..) => Listener::Stdio,
            Self::Daemon(_) => Listener::DaemonSocket,
            Self::Exposed(..) | Self::BrowserHost(..) | Self::BrowserHostOutbound(_) => {
                Listener::ExposedDaemon
            }
            Self::LiveView(..) => Listener::LiveView,
            Self::PrivateEndpoint(_) => Listener::PrivateEndpoint,
        }
    }

    /// Whether a stranger learns nothing from it: a first message that is
    /// no `hello` is closed unanswered on a listener a Client proves
    /// itself to.
    fn guarded(&self) -> bool {
        self.token().is_some()
    }
}

/// The bounds of a Connection's opening on a guarded listener: when it
/// must have said `hello`, and how long its first message may be (#2324).
#[derive(Clone, Copy)]
struct Opening {
    /// None when `timeout.hello` is too long for the clock to reach.
    deadline: Option<Instant>,
    max_size: usize,
    /// `live_view.enabled`: whether a Live view channel may open.
    live_view: bool,
}

impl Opening {
    /// The bounds of a Connection reached through `access` and starting
    /// now, as `engine`'s settings set them, with the read of them it was
    /// set from, which a Live view channel it opens is admitted under;
    /// none on a listener that takes no token, such as an Attached
    /// engine's stdio.
    async fn of(access: &Access, engine: &EngineContext) -> Option<(Self, Arc<MachineSettings>)> {
        if !access.guarded() {
            return None;
        }
        let machine = engine.settings().snapshot().await;
        let resolved = machine
            .resolved()
            .inspect_err(|error| {
                tracing::warn!(%error, "the machine's settings cannot be read, so a Connection opens under the default bounds");
            })
            .ok();
        let timeout: Duration = get_or_default(resolved, &TIMEOUT_HELLO);
        let max_size: u64 = get_or_default(resolved, &NETWORK_MAX_HELLO_SIZE);
        let opening = Self {
            deadline: engine.clock().now().checked_add(timeout),
            max_size: usize::try_from(max_size)
                .map_or(MAX_MESSAGE_BYTES, |size| size.min(MAX_MESSAGE_BYTES)),
            live_view: get_or_default(resolved, &LIVE_VIEW_ENABLED),
        };
        Some((opening, Arc::clone(&machine)))
    }
}

/// How a Connection's messages arrive: as lines or as WebSocket messages.
enum Reading {
    Lines {
        reader: Prefixed,
        framer: Framer,
        chunk: Vec<u8>,
    },
    Messages(MessageReader),
}

impl Reading {
    /// Lines from `reader`, its first no longer than `opening`'s bound.
    fn lines(reader: Prefixed, opening: Option<Opening>) -> Self {
        let framer = match opening {
            Some(opening) => Framer::opening(opening.max_size, MAX_MESSAGE_BYTES),
            None => Framer::new(MAX_MESSAGE_BYTES),
        };
        Self::Lines {
            reader,
            framer,
            chunk: vec![0; READ_CHUNK],
        }
    }

    /// Whether the line being read has passed its bound already, before
    /// its end: a WebSocket message is read whole, so never.
    fn skipping(&self) -> bool {
        match self {
            Self::Lines { framer, .. } => framer.skipping(),
            Self::Messages(_) => false,
        }
    }

    /// Reads what comes next and appends each message it ends to `frames`;
    /// `false` once the Connection has ended, after appending its last.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing the Connection sent.
    async fn read(&mut self, frames: &mut Vec<Frame>) -> bool {
        match self {
            Self::Lines {
                reader,
                framer,
                chunk,
            } => match reader.read(chunk).await {
                Ok(0) | Err(_) => {
                    frames.extend(framer.finish());
                    false
                }
                Ok(read) => {
                    framer.feed(&chunk[..read], frames);
                    true
                }
            },
            Self::Messages(messages) => messages.read(frames).await,
        }
    }
}

/// How a Connection's messages leave: as lines, as WebSocket messages, or
/// as the single JSON-RPC reply to a `POST /v1/rpc` HTTP request.
pub(super) enum Writing {
    Lines(ConnectionWriter),
    Messages(MessageWriter),
    Single(Option<oneshot::Sender<Vec<u8>>>),
}

/// What a Connection carries.
enum Way {
    /// The protocol: how its messages travel, and its listener.
    Protocol(Reading, Writing, Listener),
    /// A Live view channel (ADR 0031), boxed as [`Opened`] holds it, with its
    /// handshake `Origin` and whether it matched the Daemon's authorities.
    LiveView {
        socket: Box<LiveViewSocket>,
        origin: Option<String>,
        origin_matches_daemon: bool,
    },
}

/// What `connection`, reached through `access`, carries; `None` when an
/// Exposed Daemon refused it or its TLS or WebSocket handshake failed, or
/// lines came where only Live view channels open, which closes it.
async fn carriage(
    connection: Connection,
    access: &Access,
    engine: &EngineContext,
    opening: Option<Opening>,
) -> Option<Way> {
    let (connection, authorities, forwarded, served): (_, Cow<'_, Authorities>, _, &[Path]) =
        match access {
            Access::Exposed(_, exposure) => {
                let forwarded = if exposure
                    .termination
                    .trusts(connection.addresses().map(|addresses| addresses.peer))
                {
                    Forwarded::Read
                } else {
                    Forwarded::Ignored
                };
                let (connection, authorities) = match &exposure.termination {
                    Termination::Plain | Termination::Upstream(_) => {
                        (connection, Cow::Borrowed(&exposure.authorities))
                    }
                    Termination::Tls(certificate) => {
                        let (connection, authorities) =
                            terminated(connection, certificate, &exposure.authorities, engine)
                                .await?;
                        (connection, Cow::Owned(authorities))
                    }
                };
                (
                    connection,
                    authorities,
                    forwarded,
                    &[Path::Protocol, Path::LiveView],
                )
            }
            Access::LiveView(_, authorities) => (
                connection,
                Cow::Borrowed(&**authorities),
                Forwarded::Ignored,
                &[Path::LiveView],
            ),
            Access::Attached(..)
            | Access::Daemon(_)
            | Access::PrivateEndpoint(_)
            | Access::BrowserHost(..)
            | Access::BrowserHostOutbound(_) => {
                let (reader, writer) = connection.split();
                let reader = Prefixed::new(Vec::new(), reader);
                return Some(Way::Protocol(
                    Reading::lines(reader, opening),
                    Writing::Lines(writer),
                    access.listener(),
                ));
            }
        };
    let (reader, writer) = connection.split();
    let reader = read_ahead(reader).await;
    if !reader.opens_a_request() {
        if !served.contains(&Path::Protocol) {
            engine
                .refusals()
                .refused(access.listener(), RefusalReason::HelloNotFirst)
                .await;
            return None;
        }
        return Some(Way::Protocol(
            Reading::lines(reader, opening),
            Writing::Lines(writer),
            access.listener(),
        ));
    }
    // The Live view's path comes last: with `live_view.enabled` off, its
    // door is closed.
    let paths = if opening.is_some_and(|opening| opening.live_view) {
        served
    } else {
        served.strip_suffix(&[Path::LiveView]).unwrap_or(served)
    };
    accept_websocket(
        Rejoined::new(reader, writer),
        &authorities,
        forwarded,
        paths,
        access,
        engine,
    )
    .await
}

async fn accept_websocket(
    stream: Rejoined,
    authorities: &Authorities,
    forwarded: Forwarded,
    paths: &[Path],
    access: &Access,
    engine: &EngineContext,
) -> Option<Way> {
    let live_view = access.daemon().map(|daemon| daemon.live_view());
    match websocket::accept(
        stream,
        authorities,
        forwarded,
        paths,
        live_view.as_ref().map(live_view::LiveView::grants),
    )
    .await
    {
        Ok(Opened::Protocol(messages, sent)) => Some(Way::Protocol(
            Reading::Messages(messages),
            Writing::Messages(sent),
            Listener::DaemonWebsocket,
        )),
        Ok(Opened::LiveView {
            socket,
            origin,
            origin_matches_daemon,
        }) => Some(Way::LiveView {
            socket,
            origin,
            origin_matches_daemon,
        }),
        Err(NotOpened::Refused(refusal, path)) => {
            let listener = match path {
                Path::Protocol => Listener::DaemonWebsocket,
                Path::LiveView => Listener::LiveView,
            };
            engine.refusals().refused(listener, refusal.reason()).await;
            None
        }
        Err(NotOpened::Failed(error)) => {
            tracing::debug!(%error, "a request that is no WebSocket handshake, or for a path not served, closes");
            None
        }
    }
}

/// Serves the Live view channel `socket`, opened on `access`'s WebSocket
/// within `opening`'s bounds and admitted under the settings they were set
/// from, until it ends or its Daemon closes it; its refusal is recorded as
/// the protocol's are.
async fn watch(
    socket: LiveViewSocket,
    origin: Option<String>,
    origin_matches_daemon: bool,
    access: &Access,
    masks: Masks,
    opening: Option<(Opening, Arc<MachineSettings>)>,
    engine: &EngineContext,
) {
    // A listener that takes a token has an opening.
    let (Some(daemon), Some(token), Some((opening, machine))) =
        (access.daemon(), access.token(), opening)
    else {
        return;
    };
    if daemon.requires_setup() {
        engine
            .refusals()
            .refused(Listener::LiveView, RefusalReason::SetupRequired)
            .await;
        return;
    }
    let channel = live_view::Channel {
        live_view: daemon.live_view(),
        token: Arc::from(token),
        person: Arc::from(engine.person()),
        role: live_view::ViewerRole::Operator,
        masks,
        clock: engine.clock(),
        admission: live_view::Admission::of(machine.resolved().ok()),
        linger: machine.waits().connection_linger,
        deadline: opening.deadline,
        max_open_size: opening.max_size,
        group_router: engine.group_router(),
        origin,
        origin_matches_daemon,
    };
    let closing = daemon.closing().clone();
    let served = live_view::serve(channel, socket, async move { closing.closed().await }).await;
    if let Err(reason) = served {
        engine.refusals().refused(Listener::LiveView, reason).await;
    }
}

/// `reader` with its first bytes read ahead, which tell how its
/// Connection is carried.
async fn read_ahead(mut reader: ConnectionReader) -> Prefixed {
    let mut first = vec![0; READ_CHUNK];
    let read = reader.read(&mut first).await.unwrap_or(0);
    first.truncate(read);
    Prefixed::new(first, reader)
}

/// `connection` once the listener terminated TLS on it with `certificate`,
/// and the names of `authorities` a request or WebSocket handshake over it
/// may carry; `None` when it closed, opened with no TLS handshake, which is
/// refused as `tls_required` under `plain_listener(opens_a_request)`, or
/// its TLS handshake failed.
pub(crate) async fn terminate_tls(
    connection: Connection,
    certificate: &ServingCertificate,
    authorities: &Authorities,
    plain_listener: impl FnOnce(bool) -> Listener,
    engine: &EngineContext,
) -> Option<(Connection, Authorities)> {
    let addresses = connection.addresses();
    let (reader, writer) = connection.split();
    let reader = read_ahead(reader).await;
    if reader.is_closed() {
        return None;
    }
    if !reader.opens_a_tls_handshake() {
        engine
            .refusals()
            .refused(
                plain_listener(reader.opens_a_request()),
                RefusalReason::TlsRequired,
            )
            .await;
        return None;
    }
    let acceptor = certificate.acceptor(engine.owner()).await;
    let stream = match acceptor.accept(Rejoined::new(reader, writer)).await {
        Ok(stream) => stream,
        Err(error) => {
            tracing::debug!(%error, "a Connection whose TLS handshake failed closes");
            return None;
        }
    };
    let authorities = authorities.over_tls(
        stream.get_ref().1.server_name(),
        addresses.map(|addresses| addresses.local),
    );
    Some((Connection::over(stream, addresses), authorities))
}

async fn terminated(
    connection: Connection,
    certificate: &ServingCertificate,
    authorities: &Authorities,
    engine: &EngineContext,
) -> Option<(Connection, Authorities)> {
    terminate_tls(
        connection,
        certificate,
        authorities,
        |opens_a_request| {
            if opens_a_request {
                Listener::DaemonWebsocket
            } else {
                Listener::ExposedDaemon
            }
        },
        engine,
    )
    .await
}

/// Serves `connection` until it ends, its tasks those of `owner`, its calls
/// given `engine`, lingering on its clock after the engine closes it.
/// Returns `true` when the Connection opened via an accepted `hello` (or was
/// pre-authenticated outbound).
///
/// # Cancel safety
///
/// Dropping the future leaves the calls it started to `owner`, which stops
/// them.
pub(crate) async fn serve(
    dispatch: Arc<Dispatch>,
    connection: Connection,
    owner: &TaskOwner,
    runs: Runs,
    events: Events,
    access: Access,
    engine: EngineContext,
) -> bool {
    let metrics = dispatch.metrics.clone();
    let serving = async {
        let (opening, machine) = Opening::of(&access, &engine).await.unzip();
        let carrying = carriage(connection, &access, &engine, opening);
        let clock = engine.clock();
        let carried = match opening.and_then(|opening| opening.deadline) {
            Some(deadline) => tokio::select! {
                biased;
                carried = carrying => carried,
                () = clock.sleep_until(deadline) => {
                    engine
                        .refusals()
                        .refused(access.listener(), RefusalReason::HelloTimedOut)
                        .await;
                    None
                }
            },
            None => carrying.await,
        };
        let (reading, writing, listener) = match carried {
            Some(Way::Protocol(reading, writing, listener)) => (reading, writing, listener),
            Some(Way::LiveView {
                socket,
                origin,
                origin_matches_daemon,
            }) => {
                let opened = opening.zip(machine);
                watch(
                    *socket,
                    origin,
                    origin_matches_daemon,
                    &access,
                    dispatch.masks.clone(),
                    opened,
                    &engine,
                )
                .await;
                return false;
            }
            None => return false,
        };
        serve_carried(
            dispatch,
            Carried {
                reading,
                writing,
                listener,
                opening,
            },
            owner,
            runs,
            events,
            access,
            engine,
        )
        .await
    };
    // The serving task's watch (ADR 0148): its own panic, such as one
    // while it handles a message, ends only its Connection, which its
    // caller then stops as when its Client went away.
    if let Ok(authenticated) = AssertUnwindSafe(serving).catch_unwind().await {
        authenticated
    } else {
        metrics.panicked(PanicEnded::Connection);
        tracing::error!(
            owner = OwnerKind::Connection.as_str(),
            crash_report = crash_report::take_written().as_deref(),
            "the task that serves a Connection panicked; the Connection ends"
        );
        false
    }
}

/// How a Connection's messages travel, its listener and the bounds of
/// its opening.
struct Carried {
    reading: Reading,
    writing: Writing,
    listener: Listener,
    opening: Option<Opening>,
}

/// Serves the Connection `carried` gives until it ends, its calls given
/// `engine`, lingering on its clock after the engine closes it.
async fn serve_carried(
    dispatch: Arc<Dispatch>,
    carried: Carried,
    owner: &TaskOwner,
    runs: Runs,
    events: Events,
    access: Access,
    engine: EngineContext,
) -> bool {
    let clock = engine.clock();
    let Carried {
        mut reading,
        writing,
        listener,
        opening,
    } = carried;
    let (outgoing, lines) = mpsc::channel(OUTGOING_LINES);
    owner.spawn(write_lines(
        writing,
        lines,
        dispatch.masks.clone(),
        dispatch.work().clone(),
    ));
    let metrics = dispatch.metrics.clone();
    let (completed, completions) = mpsc::channel(MAX_IN_FLIGHT);
    // The watch of its own tasks (ADR 0148): a panic of one is told to the
    // serving loop, which ends the Connection; this ends once that loop
    // stopped listening.
    let (panicked, telling) = (owner.panicked(), completed.clone());
    owner.spawn(async move {
        tokio::select! {
            () = panicked => {
                let _ = telling.send(Told::OwnTaskPanicked).await;
            }
            () = telling.closed() => {}
        }
    });
    let (client, requests) = Client::new();
    let daemon = access.daemon();
    let closing = daemon.as_ref().map(|daemon| daemon.closing().clone());
    let log = dispatch
        .log_events
        .as_ref()
        .map_or_else(ConnectionLog::none, LogEvents::connection);
    let logging = CancellationToken::new();
    let forwarding = log.forward(outgoing.clone());
    let stop_logging = logging.clone();
    owner.spawn(async move {
        // Polled first, it sends every log event already waiting before
        // the Connection's end stops it.
        tokio::select! {
            biased;
            () = forwarding => {}
            () = stop_logging.cancelled() => {}
        }
    });
    let settings = engine.settings().clone();
    let runs = runs.for_client(client.clone());
    let (connection, state) = open_context(
        &dispatch, client, runs, events, engine, daemon, &access, log,
    );
    let trace_mirror = access.trace_mirror();
    if let Some(mirror) = &trace_mirror {
        attach_browser_host_mirrors(mirror, &connection, &outgoing, owner);
    }
    let mut session = Session {
        dispatch,
        owner,
        outgoing,
        completed,
        completions,
        own_task_panicked: false,
        in_flight: BTreeMap::new(),
        state,
        connection,
        requests,
        pending: BTreeMap::new(),
        opened_client: None,
        access,
        listener,
        opening,
        closing,
        fallback_trace: None,
        single_request: false,
        setup_only: false,
        named_token: None,
    };
    let ended = session.run(&mut reading).await;
    if let Some(mirror) = &trace_mirror {
        detach_browser_host_mirrors(mirror, &session.connection);
    }
    let authenticated = session.connection.surface.get().is_some();
    logging.cancel();
    session.cancel_in_flight();
    session.close_requests().await;
    drop(session);
    owner.wait().await;
    let panicked = owner.has_panicked();
    if panicked {
        metrics.panicked(PanicEnded::Connection);
    }
    if !ended && !panicked {
        let linger_for = settings.waits().await.connection_linger;
        linger(&mut reading, clock, linger_for).await;
    }
    authenticated
}

/// Builds the Connection's [`ConnectionContext`] and initial [`ConnectionState`],
/// pre-authenticating an outbound Browser host connection whose `hello` already
/// succeeded.
#[expect(
    clippy::too_many_arguments,
    reason = "assembles ConnectionContext's fields from serve_carried"
)]
fn open_context(
    dispatch: &Dispatch,
    client: Client,
    runs: Runs,
    events: Events,
    engine: EngineContext,
    daemon: Option<Arc<dyn DaemonSide>>,
    access: &Access,
    log: ConnectionLog,
) -> (Arc<ConnectionContext>, ConnectionState) {
    let connection = Arc::new(ConnectionContext {
        identity: Arc::clone(&dispatch.identity),
        client,
        surface: OnceLock::new(),
        principal: OnceLock::new(),
        form: OnceLock::new(),
        behind_gateway: OnceLock::new(),
        settings: OnceLock::new(),
        registered: OnceLock::new(),
        sdk_handlers: OnceLock::new(),
        drivers: Arc::clone(&dispatch.drivers),
        attempt_stagings: Arc::clone(&dispatch.attempt_stagings),
        runs_of_calls: Arc::clone(&dispatch.runs_of_calls),
        runs,
        events,
        engine,
        daemon,
        exposed: matches!(access, Access::Exposed(..)),
        browser_host: matches!(
            access,
            Access::BrowserHost(..) | Access::BrowserHostOutbound(_)
        ),
        log,
    });
    let state = if matches!(access, Access::BrowserHostOutbound(_)) {
        let _ = connection.principal.set(Principal::of(Carriage::Local));
        let _ = connection.surface.set(Surface::Rust);
        let _ = connection.form.set(Form::Catalog);
        let _ = connection.behind_gateway.set(false);
        let _ = connection.settings.set(Map::new());
        let _ = connection.registered.set(Map::new());
        let _ = connection.sdk_handlers.set(BTreeMap::new());
        ConnectionState::Open
    } else {
        ConnectionState::Opening
    };
    (connection, state)
}

/// Attaches Browser host outgoing mirrors and remote Response cache proxy to
/// the active connection.
fn attach_browser_host_mirrors(
    mirror: &crate::run_trace::TraceMirror,
    connection: &ConnectionContext,
    outgoing: &mpsc::Sender<Line>,
    owner: &crate::tasks::TaskStarter,
) {
    mirror.attach(outgoing.clone(), owner.clone());
    connection
        .engine
        .known_certificates()
        .attach_mirror(outgoing.clone());
    connection
        .engine
        .run_index()
        .attach_mirror(outgoing.clone());
    connection
        .engine
        .blocking_off()
        .attach_mirror(outgoing.clone());
    connection
        .engine
        .attach_leases()
        .attach_mirror(outgoing.clone());
    connection
        .engine
        .response_cache()
        .attach_remote(Arc::new(ClientCacheTransport(connection.client.clone())));
}

/// Detaches Browser host outgoing mirrors and remote Response cache proxy when
/// the connection ends.
fn detach_browser_host_mirrors(
    mirror: &crate::run_trace::TraceMirror,
    connection: &ConnectionContext,
) {
    mirror.detach();
    connection.engine.known_certificates().detach_mirror();
    connection.engine.run_index().detach_mirror();
    connection.engine.blocking_off().detach_mirror();
    connection.engine.attach_leases().detach_mirror();
    connection.engine.response_cache().detach_remote();
}

/// Proxies a Browser host's Response cache operations over its reverse
/// JSON-RPC [`Client`] connection back to the driving engine.
#[derive(Debug)]
struct ClientCacheTransport(Client);

impl crate::response_cache::remote::RemoteCacheTransport for ClientCacheTransport {
    fn call<'a>(
        &'a self,
        method: &'static str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + 'a>> {
        Box::pin(async move {
            let mut sent = self.0.send_raw(method, &params).await.ok()?;
            let received = sent.answer().await.ok()?;
            received.read::<Value>().ok()
        })
    }
}

/// Once the engine closed a Connection whose Client still sends, such as
/// one whose `hello` it refused, reads and drops what comes until the
/// Client closes too, for at most [`LINGER`]. A Client that wrote behind
/// its last message then reads the engine's last message and the end, and
/// never meets a Connection already gone: its write never fails, and no
/// reset of unread bytes destroys what the engine sent (ADR 0066).
///
/// # Cancel safety
///
/// Dropping the future closes the Connection at once.
async fn linger(reading: &mut Reading, clock: Clock, linger_for: Duration) {
    let drained = async {
        let mut dropped = Vec::new();
        while reading.read(&mut dropped).await {
            dropped.clear();
        }
    };
    tokio::select! {
        () = drained => {}
        () = clock.sleep(linger_for) => {}
    }
}

/// Sleeps on `clock` until `deadline`, or for ever when there is none.
///
/// # Cancel safety
///
/// Dropping the future loses nothing.
async fn sleep_until(clock: Clock, deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => clock.sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Writes each line whole, or as one WebSocket message, flushing once no
/// other line waits; shuts the Connection's sending side down, or closes
/// its WebSocket, when every sender is gone. Every line passes through
/// `masks` first, as what a call returns or an event carries: no message
/// the Connection sends holds a value a Run resolved (spec #564). Every line
/// encoded for its message counts once on `work`, as the one encode into
/// bytes it was made by, whoever made it; a `$/events` batch copies events
/// counted as they were published (ADR 0140's E1).
pub(super) async fn write_lines(
    mut writing: Writing,
    mut lines: mpsc::Receiver<Line>,
    masks: Masks,
    work: CountedWork,
) {
    while let Some(line) = lines.recv().await {
        if line.encoded() {
            work.count(Row::MessageEncodes);
        }
        let Some(line) = masks.apply_json_line_if_live(line.bytes, Scope::Returned) else {
            // Masks were interrupted by an earlier panic (ADR 0148): never
            // send an unmasked message on the wire or panic the writer task.
            return;
        };
        let sent = match &mut writing {
            Writing::Lines(writer) => writer.write_all(&line).await.is_ok(),
            Writing::Messages(messages) => messages.feed(line).await,
            Writing::Single(sender) => {
                let mut body = line;
                if body.ends_with(b"\n") {
                    body.pop();
                }
                if let Some(sender) = sender.take() {
                    let _ = sender.send(body);
                }
                return;
            }
        };
        if !sent {
            return;
        }
        if lines.is_empty() {
            let flushed = match &mut writing {
                Writing::Lines(writer) => writer.flush().await.is_ok(),
                Writing::Messages(messages) => messages.flush().await,
                Writing::Single(_) => true,
            };
            if !flushed {
                return;
            }
        }
    }
    match writing {
        Writing::Lines(mut writer) => {
            let _ = writer.shutdown().await;
        }
        Writing::Messages(messages) => messages.close().await,
        Writing::Single(_) => {}
    }
}

/// A call in flight.
struct InFlight {
    token: CancellationToken,
    cancellable: bool,
    credits: Option<Credits>,
    /// The notification it takes as its input, and where each goes.
    input: Option<(&'static str, InputSender)>,
}

/// A message read from the Connection, by the event of the engine's table
/// it is.
pub(super) enum Message {
    Hello(RequestId, Call),
    Request(RequestId, Call),
    Notification(Call),
    Reply {
        id: RequestId,
        answer: Result<Received, ErrorObject>,
    },
    Unreadable(DecodeError),
}

impl Message {
    pub(super) fn of(incoming: Result<Incoming, DecodeError>) -> Self {
        match incoming {
            Ok(Incoming::Request { id, call }) if call.method() == HELLO => Self::Hello(id, call),
            Ok(Incoming::Request { id, call }) => Self::Request(id, call),
            Ok(Incoming::Notification(notification)) => Self::Notification(notification),
            Ok(Incoming::Reply { id, answer }) => Self::Reply { id, answer },
            Err(error) => Self::Unreadable(error),
        }
    }

    pub(super) fn event(&self) -> ConnectionEvent {
        match self {
            Self::Hello(..) => ConnectionEvent::Hello,
            Self::Request(..) => ConnectionEvent::Request,
            Self::Notification(_) => ConnectionEvent::Notification,
            Self::Reply { .. } => ConnectionEvent::Reply,
            Self::Unreadable(_) => ConnectionEvent::Unreadable,
        }
    }
}

/// What ended, as the Connection's tasks tell its serving loop.
pub(super) enum Told {
    /// The call of this id, whose answer is on its way.
    CallEnded(RequestId),
    /// One of the Connection's own tasks, which panicked.
    OwnTaskPanicked,
}

/// Whether the Connection goes on after a message.
pub(super) enum Flow {
    Continue,
    Close,
}

pub(super) struct Session<'owner> {
    dispatch: Arc<Dispatch>,
    owner: &'owner TaskOwner,
    /// On a Daemon, the count of this Client, held while it is open.
    ///
    /// Drop-order invariant: declared above `outgoing` so dropping `Session`
    /// releases Daemon presence and client metrics before closing the outgoing
    /// writer channel (EOF to the peer).
    opened_client: Option<Box<dyn Send + Sync>>,
    outgoing: mpsc::Sender<Line>,
    completed: mpsc::Sender<Told>,
    completions: mpsc::Receiver<Told>,
    /// Whether one of its own tasks panicked, which ends it as when its
    /// Client goes away.
    own_task_panicked: bool,
    in_flight: BTreeMap<RequestId, InFlight>,
    /// Where it is, which only the engine's table changes (ADR 0128).
    state: ConnectionState,
    connection: Arc<ConnectionContext>,
    requests: mpsc::Receiver<Outgoing>,
    pending: BTreeMap<RequestId, Pending>,
    /// How the Connection reached the engine.
    access: Access,
    /// Its listener in the endpoint table (ADR 0067).
    listener: Listener,
    /// The bounds of its opening, on a guarded listener.
    opening: Option<Opening>,
    /// On a Daemon, how the Daemon closes it while its calls are in
    /// flight: they are cancelled with the close's error.
    closing: Option<Closing>,
    /// Trace context from an HTTP request's `traceparent`/`tracestate`
    /// headers, used when a request's `_meta` has none (ADR 0132).
    fallback_trace: Option<TraceContext>,
    /// Whether this Connection carries a single HTTP `POST /v1/rpc` request,
    /// which cannot drive streaming calls with `$/credit`.
    single_request: bool,
    /// Whether this Connection authenticated at `hello` with the one-time
    /// setup code alone (ADR 0049): only `daemon.setup` is permitted.
    setup_only: bool,
    /// Named token grant resolved once at `hello`, if this Connection
    /// authenticated with a Named token (ADR 0149).
    named_token: Option<NamedTokenGrant>,
}

/// A handler request the engine sent, waiting for its reply while its
/// sender waits for it.
struct Pending {
    method: &'static str,
    reply: oneshot::Sender<Result<Received, ErrorObject>>,
}

/// Ready once a handler request of `pending` has nobody waiting for its
/// reply any more: its call was cancelled or ended, or its sender dropped
/// it. Until then, each request whose sender stops waiting wakes the
/// Connection.
fn stopped_waiting(pending: &mut BTreeMap<RequestId, Pending>) -> impl Future<Output = ()> + '_ {
    std::future::poll_fn(move |context: &mut Context<'_>| {
        let mut stopped = false;
        for waiting in pending.values_mut() {
            stopped |= waiting.reply.poll_closed(context).is_ready();
        }
        if stopped {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
}

impl<'owner> Session<'owner> {
    /// Serves the Connection until the Client's input ended and every call
    /// was answered, until one of its own tasks panicked and its calls
    /// were cancelled, or until the engine closed it; answers whether the
    /// input ended or a task panicked.
    async fn run(&mut self, reading: &mut Reading) -> bool {
        let mut pending = Vec::new();
        let mut ended = false;
        let mut lost = false;
        let closing = self.closing.clone();
        let closed = async {
            match &closing {
                Some(closing) => closing.closed().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(closed);
        loop {
            for frame in std::mem::take(&mut pending) {
                if let Flow::Close = self.handle(frame).await {
                    return ended;
                }
            }
            ended |= self.own_task_panicked;
            if ended {
                if !lost {
                    lost = true;
                    match self.transition(ConnectionEvent::ClientLost) {
                        Ok(ConnectionEffect::CancelCalls) => self.cancel_in_flight(),
                        Ok(
                            ConnectionEffect::Handshake
                            | ConnectionEffect::Serve
                            | ConnectionEffect::Answer
                            | ConnectionEffect::Refuse
                            | ConnectionEffect::Nothing,
                        ) => {}
                        Err(refused) => {
                            let _ = refused.logged();
                            return true;
                        }
                    }
                }
                // A call's own task may be what panicked, and never
                // ends in `in_flight`: the calls' tasks are waited for as
                // the Connection's owner's, once this returns.
                if self.own_task_panicked {
                    return true;
                }
                if self.in_flight.is_empty() {
                    if let Err(refused) = self.transition(ConnectionEvent::CallsEnded) {
                        let _ = refused.logged();
                    }
                    return true;
                }
            }
            let opening = self.state == ConnectionState::Opening;
            let deadline = self
                .opening
                .and_then(|bounds| bounds.deadline)
                .filter(|_| opening);
            let clock = self.connection.engine.clock();
            tokio::select! {
                biased;
                Some(told) = self.completions.recv() => self.told(told),
                Some(request) = self.requests.recv(), if !opening => {
                    if let Flow::Close = self.send_request(request).await {
                        return ended;
                    }
                }
                // After the requests, so a `$/cancel` sent just before its
                // sender stopped waiting still goes out; before the reading,
                // so a late reply finds its request gone.
                () = stopped_waiting(&mut self.pending), if !self.pending.is_empty() => {
                    self.pending.retain(|_, waiting| !waiting.reply.is_closed());
                }
                more = reading.read(&mut pending), if !ended => {
                    ended = !more;
                    // A first line already past its bound is refused now,
                    // not once its Client ends it.
                    if opening && self.opening.is_some() && reading.skipping() {
                        pending.push(Frame::TooLarge);
                    }
                }
                () = sleep_until(clock, deadline), if deadline.is_some() => {
                    self.refused(RefusalReason::HelloTimedOut).await;
                    let _ = self.rejected();
                    return ended;
                }
                // The Daemon closed it: its calls in flight are then
                // cancelled with the close's error and answered before it
                // ends (ADR 0113).
                () = &mut closed => return ended,
            }
        }
    }

    /// Builds a single-request HTTP RPC [`Session`] (`POST /v1/rpc`).
    #[expect(
        clippy::too_many_arguments,
        reason = "moves the already-built HTTP session channels and context into Session without exposing private fields"
    )]
    pub(super) fn new_http(
        dispatch: Arc<Dispatch>,
        owner: &'owner TaskOwner,
        outgoing: mpsc::Sender<Line>,
        completed: mpsc::Sender<Told>,
        completions: mpsc::Receiver<Told>,
        connection: Arc<ConnectionContext>,
        opened_client: Box<dyn Send + Sync>,
        daemon: Arc<dyn DaemonSide>,
        fallback_trace: Option<TraceContext>,
    ) -> Self {
        let closing = Some(daemon.closing().clone());
        Self {
            dispatch,
            owner,
            outgoing,
            completed,
            completions,
            own_task_panicked: false,
            in_flight: BTreeMap::new(),
            state: ConnectionState::Open,
            connection,
            requests: mpsc::channel(1).1,
            pending: BTreeMap::new(),
            opened_client: Some(opened_client),
            access: Access::Daemon(daemon),
            listener: Listener::HttpListener,
            opening: None,
            closing,
            fallback_trace,
            single_request: true,
            setup_only: false,
            named_token: None,
        }
    }

    /// Waits until every in-flight call on this single-request session finishes
    /// or its Daemon closes.
    pub(super) async fn wait_in_flight(&mut self) {
        let closing = self.closing.clone();
        let closed = async {
            match &closing {
                Some(closing) => closing.closed().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(closed);
        while !self.in_flight.is_empty() && !self.own_task_panicked {
            tokio::select! {
                biased;
                Some(told) = self.completions.recv() => self.told(told),
                () = &mut closed => break,
            }
        }
    }

    /// Applies `event` to the Connection's state, as the engine's table
    /// says: its effect, or why it is refused.
    pub(super) fn transition(
        &mut self,
        event: ConnectionEvent,
    ) -> Result<ConnectionEffect, InvalidConnectionTransition> {
        let from = self.state;
        let (next, effect) = transition::engine::connection(from, event)?;
        tracing::debug!(
            target: "goodfetch::transition",
            machine = "connection",
            from = ?from,
            event = ?event,
            to = ?next,
            effect = ?effect,
            "connection transition"
        );
        self.state = next;
        Ok(effect)
    }

    pub(super) fn cancel_in_flight(&self) {
        for call in self.in_flight.values() {
            if call.cancellable {
                call.token.cancel();
            }
        }
    }

    /// Closes and drains `requests` so any `Client` send that already reserved
    /// a permit resolves its reply oneshot as `Gone` (issue 2594).
    async fn close_requests(&mut self) {
        self.requests.close();
        while self.requests.recv().await.is_some() {}
    }

    async fn handle(&mut self, frame: Frame) -> Flow {
        let opening_bound = self
            .opening
            .filter(|_| self.state == ConnectionState::Opening)
            .map(|bounds| bounds.max_size);
        let incoming = match frame {
            Frame::TooLarge => Err(DecodeError::too_large()),
            // A WebSocket's first message, read whole, past the opening's
            // bound.
            Frame::Line(line) if opening_bound.is_some_and(|bound| line.len() > bound) => {
                Err(DecodeError::too_large())
            }
            Frame::Line(line) => decode(line),
        };
        let message = Message::of(incoming);
        let effect = match self.transition(message.event()) {
            Ok(effect) => effect,
            Err(refused) => return self.refuse_transition(refused, message).await,
        };
        match (effect, message) {
            (ConnectionEffect::Handshake, Message::Hello(id, call)) => self.open(id, &call).await,
            (ConnectionEffect::Serve, Message::Request(id, call)) => self.request(id, &call).await,
            (ConnectionEffect::Serve, Message::Notification(notification)) => {
                if notification.method() == crate::known_certificates::CERT_PINS_NOTIFICATION
                    && self.access.trace_mirror().is_some()
                {
                    self.seed_cert_pins(&notification).await;
                } else if notification.method()
                    == crate::blocking_off::BLOCKING_OFF_LEARNED_NOTIFICATION
                    && self.access.trace_mirror().is_some()
                {
                    self.seed_blocking_off(&notification);
                } else if notification.method() == crate::lease::ATTACH_LEASE_NOTIFICATION
                    && self.access.trace_mirror().is_some()
                {
                    if let Some(params) = notification.params() {
                        self.connection
                            .engine
                            .attach_leases()
                            .receive_notice(params);
                    }
                } else {
                    self.notification(notification);
                }
                Flow::Continue
            }
            (ConnectionEffect::Serve, Message::Reply { id, answer }) => {
                self.reply(&id, answer);
                Flow::Continue
            }
            (ConnectionEffect::Answer, Message::Unreadable(error)) => {
                let failure = CallError::protocol(error.failure, error.detail);
                if self
                    .send(failure_line(error.id, &failure, self.form()))
                    .await
                {
                    Flow::Continue
                } else {
                    Flow::Close
                }
            }
            (ConnectionEffect::Refuse, message) => self.refuse(message).await,
            (ConnectionEffect::CancelCalls, _) => {
                self.cancel_in_flight();
                Flow::Continue
            }
            (ConnectionEffect::Nothing, _) => Flow::Continue,
            (
                effect @ (ConnectionEffect::Handshake
                | ConnectionEffect::Serve
                | ConnectionEffect::Answer),
                message,
            ) => {
                tracing::error!(
                    ?effect,
                    event = ?message.event(),
                    "the Connection's table gave a message an effect that is not its own; the Connection closes"
                );
                Flow::Close
            }
        }
    }

    /// Refuses a first message that is no `hello`, then closes: unanswered
    /// on a listener with a token, answered with its error otherwise.
    async fn refuse(&mut self, message: Message) -> Flow {
        if self.access.guarded() {
            let reason = match &message {
                Message::Unreadable(error) if error.failure == ProtocolFailure::MessageTooLarge => {
                    RefusalReason::HelloTooLarge
                }
                _ => RefusalReason::HelloNotFirst,
            };
            self.refused(reason).await;
            return Flow::Close;
        }
        match message {
            Message::Hello(id, call) | Message::Request(id, call) => {
                let error = CallError::protocol(
                    ProtocolFailure::InvalidRequest,
                    "a Connection opens with `hello`",
                );
                record(self.named(call.method()), Some(error.code()));
                self.send(failure_line(Some(id), &error, self.form())).await;
            }
            Message::Unreadable(error) => {
                let failure = CallError::protocol(error.failure, error.detail);
                self.send(failure_line(error.id, &failure, self.form()))
                    .await;
            }
            Message::Notification(_) => {
                tracing::debug!("a notification before `hello` closes the Connection");
            }
            Message::Reply { id, .. } => {
                tracing::debug!(?id, "a Connection that does not open with `hello` closes");
            }
        }
        Flow::Close
    }

    /// Answers a message the engine's table refuses in the Connection's
    /// state: a program's second `hello` with `invalid_request`, the
    /// Connection going on; one only a bug causes, logged, by closing.
    pub(super) async fn refuse_transition(
        &mut self,
        refused: InvalidConnectionTransition,
        message: Message,
    ) -> Flow {
        let refused = refused.logged();
        let (id, call) = match (refused.refusal, message) {
            (Refusal::Program(_), Message::Hello(id, call)) => (id, call),
            (Refusal::Program(_) | Refusal::Internal, _) => return Flow::Close,
        };
        let error = CallError::protocol(
            ProtocolFailure::InvalidRequest,
            "a Connection opens with `hello` once",
        );
        record(self.named(call.method()), Some(error.code()));
        if self.send(failure_line(Some(id), &error, self.form())).await {
            Flow::Continue
        } else {
            Flow::Close
        }
    }

    /// Sends a handler request, its line encoded under an id of the
    /// engine's own, or `$/cancel` of one still waiting for its reply.
    async fn send_request(&mut self, request: Outgoing) -> Flow {
        let line = match request {
            Outgoing::Request {
                id,
                method,
                line,
                reply,
            } => {
                self.pending.insert(id, Pending { method, reply });
                line
            }
            Outgoing::Cancel(id) => {
                if !self.pending.contains_key(&id) {
                    return Flow::Continue;
                }
                notification_line(CANCEL, &CancelParams { id })
            }
        };
        if self.send(line).await {
            Flow::Continue
        } else {
            Flow::Close
        }
    }

    /// Routes a reply to the handler request it answers; a reply to a
    /// request nobody waits for any more, which left the pending requests
    /// as its sender stopped waiting, answers no request and is dropped.
    fn reply(&mut self, id: &RequestId, answer: Result<Received, ErrorObject>) {
        let Some(pending) = self.pending.remove(id) else {
            tracing::debug!(?id, "a reply that answers no handler request is ignored");
            return;
        };
        record(
            pending.method,
            answer.as_ref().err().map(|error| error.data.code.as_str()),
        );
        let _ = pending.reply.send(answer);
    }

    /// The Connection's `hello`, which carries the token on a Daemon and
    /// on a private endpoint.
    async fn open(&mut self, id: RequestId, call: &Call) -> Flow {
        let daemon = self.connection.daemon.clone();
        // A `hello` without params is refused as one with `null`.
        let arrived = Arrived::new(Some(call.params().unwrap_or("null")), self.dispatch.work());
        // One read of the params, in whose pass their `_meta` is found; a
        // `_meta` the engine refuses comes before what else they hold.
        let hello = arrived.params().read::<HelloParams>();
        let (hello, meta) = match arrived.preamble() {
            Ok(preamble) => (hello, preamble.meta),
            Err(error) => (Err(error), None),
        };
        if !self
            .check_hello_token(hello.as_ref().ok().and_then(|hello| hello.token.as_deref()))
            .await
        {
            return self.rejected();
        }
        // Opened once the token is checked: a stranger's `hello` has no
        // span, and its Trace context is not read.
        let span = trace::server_span(HELLO, &id, &trace::Ids::default(), meta.as_ref());
        let answered = match hello {
            Ok(hello) => handshake::answer(
                &self.dispatch.identity,
                &self.connection.events,
                &hello,
                self.access.handshake_role(),
            )
            .map(|accepted| {
                let surface = accepted.surface;
                let form = hello.form.unwrap_or(surface.form());
                let own = (hello.settings, hello.handlers);
                (accepted, surface, form, hello.log_level, own)
            }),
            Err(error) => Err(handshake::Refused::Invalid(error)),
        };
        let answered = match answered {
            Ok((accepted, surface, form, log_level, (settings, handlers))) => self
                .checked_own(&settings, &handlers, surface, accepted.behind_gateway)
                .await
                .map(|(timeouts, registered)| {
                    let mut accepted = accepted;
                    accepted.result.timeouts = timeouts;
                    (
                        accepted,
                        surface,
                        form,
                        log_level,
                        (settings, registered, handlers),
                    )
                })
                // A refused setting reads in the form the `hello` declares.
                .map_err(|error| (error, form)),
            Err(refusal) => {
                let handover = match &daemon {
                    Some(daemon) if refusal.by_product_or_version() => daemon.refusing().await,
                    _ => false,
                };
                Err((refusal.into_error(handover), self.form()))
            }
        };
        match answered {
            Ok((accepted, surface, form, log_level, (settings, registered, handlers))) => {
                record(HELLO, None);
                self.connection.log.set(log_level.unwrap_or_default());
                self.accept_open(
                    id,
                    span,
                    AcceptedOpen {
                        accepted,
                        surface,
                        form,
                        settings,
                        registered,
                        handlers,
                    },
                )
                .await
            }
            Err((error, form)) => {
                record(HELLO, Some(error.code()));
                trace::record_failure(&span, error.code(), error.wire_code());
                drop(span);
                self.send(failure_line(Some(id), &error, form)).await;
                self.rejected()
            }
        }
    }

    /// Commits an accepted `hello`, installs its settings and SDK handlers on
    /// the Connection, and sends its reply.
    async fn accept_open(
        &mut self,
        id: RequestId,
        span: tracing::Span,
        open: AcceptedOpen,
    ) -> Flow {
        let AcceptedOpen {
            mut accepted,
            surface,
            form,
            settings,
            registered,
            handlers,
        } = open;
        if let Err(refused) = self.transition(ConnectionEvent::Accepted) {
            let _ = refused.logged();
            return Flow::Close;
        }
        // A Connection answers one `hello`: the first sets it.
        let principal = self.named_token.take().map_or_else(
            || self.access.principal(accepted.behind_gateway),
            Principal::named_token,
        );
        let _ = self.connection.principal.set(principal);
        let _ = self.connection.surface.set(surface);
        let _ = self.connection.form.set(form);
        let _ = self.connection.settings.set(settings);
        let _ = self.connection.registered.set(registered);
        let _ = self.connection.sdk_handlers.set(handlers.clone());
        if !handlers.is_empty() {
            self.connection
                .runs
                .set_sdk_handlers(SdkHandlers::new(self.connection.client.clone(), handlers))
                .await;
        }
        // Each CLI command is a Connection of its own, and the Runs
        // it starts on the Daemon outlive it (ADRs 0024 and 0088);
        // so do those a person starts or resumes from the Kennel
        // (ADR 0141).
        if surface.runs_outlive_connection() {
            self.connection.runs.outlive_connection().await;
        }
        let holding = accepted.holding;
        self.opened_client = self
            .connection
            .daemon
            .as_ref()
            .map(|daemon| daemon.opened(surface, holding));
        if self
            .closing
            .as_ref()
            .is_some_and(|closing| closing.error().is_some())
        {
            return Flow::Close;
        }
        let _ = self.connection.behind_gateway.set(accepted.behind_gateway);
        self.connection
            .runs
            .set_behind_gateway(accepted.behind_gateway);
        if let Access::Attached(private_endpoint) = &self.access {
            accepted
                .result
                .private_endpoint
                .clone_from(private_endpoint);
        }
        let line = success_line(&id, &accepted.result).expect("invariant: a `hello` reply encodes");
        drop(span);
        if self.send(line).await {
            Flow::Continue
        } else {
            Flow::Close
        }
    }

    /// Checks the Connection's own settings and SDK handlers as its `hello`
    /// gives them, from `surface`: answers the `timeout.*` values they
    /// resolve and the `registered` values the handlers give (ADR 0104).
    async fn checked_own(
        &self,
        settings: &Map<String, Value>,
        handlers: &BTreeMap<String, BTreeSet<String>>,
        surface: Surface,
        behind_gateway: bool,
    ) -> Result<(Vec<SettingLimit>, Map<String, Value>), CallError> {
        let carried = sdk_handlers::carried(self.dispatch.identity.product);
        let registered = sdk_handlers::registered(handlers, &carried)?;
        let store = PluginStore::new(self.connection.engine.home().plugins());
        if !handlers.is_empty() {
            let handlers_copy = handlers.clone();
            let carried_copy = carried.clone();
            let store_copy = store.clone();
            self.connection
                .engine
                .owner()
                .blocking(move || {
                    sdk_handlers::check_clashes(&handlers_copy, &carried_copy, &store_copy)
                })
                .await?;
        }
        let (timeouts, resolved) = self
            .checked_settings(
                settings,
                &registered,
                surface,
                behind_gateway,
                !handlers.is_empty(),
            )
            .await?;
        if let Some(resolved) = resolved {
            if !handlers.is_empty() {
                sdk_handlers::check_ambiguous(handlers, &carried, &resolved)?;
            }
            if !settings.is_empty() {
                let handlers_copy = handlers.clone();
                let store_copy = store;
                self.connection
                    .engine
                    .owner()
                    .blocking(move || {
                        sdk_handlers::check_extractor_known(&resolved, &handlers_copy, &store_copy)
                    })
                    .await?;
            }
        }
        Ok((timeouts, registered))
    }

    /// Checks `own`, the Connection's own settings as its `hello` gives
    /// them, from `surface`: each key at the connection scope, each of the
    /// Client's own bounds against what `surface`'s Client applies, then every
    /// layer resolved over them as beneath a Run it starts, so a locked or
    /// capped key is refused at the `hello` rather than at each start (ADR
    /// 0083). Answers the `timeout.*` values they resolve, which `hello`'s
    /// result reports (issue 3193), and the resolved settings when checked.
    /// `registered`, the values its SDK handlers give, resolves beneath `own`
    /// (ADR 0104). A `hello` with no settings of its own, none registered and
    /// no handlers reads them from the engine's snapshot of the machine's
    /// layers, so it reads no file (ADR 0140): none when those fail to
    /// resolve, which the first Run then refuses.
    async fn checked_settings(
        &self,
        own: &Map<String, Value>,
        registered: &Map<String, Value>,
        surface: Surface,
        behind_gateway: bool,
        has_handlers: bool,
    ) -> Result<(Vec<SettingLimit>, Option<Resolved>), CallError> {
        let settings = self.connection.engine.settings();
        if own.is_empty() && registered.is_empty() && !has_handlers {
            let machine = settings.snapshot().await;
            return Ok((
                machine
                    .resolved()
                    .map_or_else(|_| Vec::new(), Resolved::timeouts),
                None,
            ));
        }
        let identity = &self.dispatch.identity;
        let refused = |error: SettingsError| translated(&error, identity, behind_gateway);
        if !own.is_empty() {
            check_scope(own, SettingScope::Connection, identity.product).map_err(refused)?;
            check_client_bounds(own, surface, identity.product).map_err(refused)?;
        }
        settings
            .open(SettingsOpening {
                run: None,
                project: None,
                recipe: None,
                connection_settings: Map::new(),
                connection_acting_for_model: false,
                settings: own.clone(),
                origin: Some(run_origin(surface)),
                registered: registered.clone(),
                acting_for_model: surface.acts_for_model(),
                exposed: self.connection.exposed,
            })
            .await
            .map(|(settings, _)| {
                let resolved = settings.resolved().clone();
                (resolved.timeouts(), Some(resolved))
            })
            .map_err(refused)
    }

    /// Validates `hello`'s token against the listener's access rules.
    async fn check_hello_token(&mut self, token: Option<&str>) -> bool {
        let Some(expected) = self.access.token() else {
            return true;
        };
        let Some(token) = token else {
            self.refused(RefusalReason::TokenMissing).await;
            return false;
        };
        let acceptance = match &self.access {
            Access::Daemon(daemon) => daemon.authenticates(token, false).await,
            Access::Exposed(daemon, _) => daemon.authenticates(token, true).await,
            _ if same_token(token, expected) => return true,
            _ => TokenAcceptance::Rejected,
        };
        match acceptance {
            TokenAcceptance::Program => true,
            TokenAcceptance::NamedToken(grant) => {
                self.named_token = Some(grant);
                true
            }
            TokenAcceptance::SetupOnly => {
                self.setup_only = true;
                true
            }
            TokenAcceptance::Rejected => {
                self.refused(RefusalReason::TokenWrong).await;
                false
            }
        }
    }

    /// Refuses requests other than `daemon.setup` while an Exposed Daemon
    /// requires one-time setup or on a setup-only Connection (ADR 0049).
    async fn check_setup_gate(&self, method: &str) -> Option<CallError> {
        if method == SETUP.name {
            return None;
        }
        let pending = self
            .connection
            .daemon
            .as_ref()
            .is_some_and(|daemon| daemon.requires_setup());
        if pending {
            self.refused(RefusalReason::SetupRequired).await;
            return Some(CallError::new(
                &SETUP_REQUIRED,
                "this Exposed Daemon has not completed its one-time setup yet; submit the setup code through `daemon.setup` first",
                &SetupRequiredDetails {
                    reason: SetupRefusal::Pending,
                },
            ));
        }
        if self.setup_only {
            self.refused(RefusalReason::SetupRequired).await;
            return Some(CallError::new(
                &SETUP_REQUIRED,
                "this Connection was opened with a one-time setup code and cannot run other operations; reconnect with a program token or Daemon token",
                &SetupRequiredDetails {
                    reason: SetupRefusal::AlreadyCompleted,
                },
            ));
        }
        None
    }

    /// Its `hello` was refused: it closes.
    fn rejected(&mut self) -> Flow {
        if let Err(refused) = self.transition(ConnectionEvent::Rejected) {
            let _ = refused.logged();
        }
        Flow::Close
    }

    /// Refuses any Foxhound-only operation targeted at a live Run whose
    /// Recipe manifest names Collie (ADR 0096), on both Collie and Foxhound
    /// engines. Zero work when no Collie-named Recipe Run is live.
    async fn check_collie_recipe_operation(
        &self,
        method: &str,
        params: Option<&str>,
    ) -> Option<CallError> {
        let behind_gateway = self
            .connection
            .behind_gateway
            .get()
            .copied()
            .unwrap_or(false);
        check_collie_recipe_operation_params(
            &self.connection.runs,
            &self.dispatch.identity,
            behind_gateway,
            method,
            params,
        )
        .await
    }

    pub(super) async fn request(&mut self, mut id: RequestId, call: &Call) -> Flow {
        let method = call.method();
        let refusal = if method == CANCEL {
            Some(CallError::protocol(
                ProtocolFailure::InvalidRequest,
                "`$/cancel` is a notification",
            ))
        } else if self.still_in_flight(&id) {
            Some(CallError::protocol(
                ProtocolFailure::InvalidRequest,
                format!("a call with the id {id:?} is already in flight"),
            ))
        } else if let Some(error) = self.check_setup_gate(method).await {
            Some(error)
        } else if let Some(error) = self
            .check_collie_recipe_operation(method, call.params())
            .await
        {
            Some(error)
        } else if let Some(handler) = self.dispatch.handlers.get(method) {
            if self.single_request && handler.streams() {
                Some(CallError::protocol(
                    ProtocolFailure::InvalidRequest,
                    format!(
                        "`{method}` is a streaming operation and cannot run on `POST /v1/rpc`; use `GET /v1/events`"
                    ),
                ))
            } else if handler.operation().reach == Reach::PersonOnly
                && !self.connection.answers_as_a_person()
            {
                Some(person_required(method, self.dispatch.identity.product))
            } else if let Err(error) = self.connection.check_authority(handler.operation()) {
                Some(error)
            } else {
                let handler = handler.clone();
                if self.in_flight.len() >= MAX_IN_FLIGHT {
                    // Refused last, so a call the engine would never start
                    // keeps its own refusal at the cap.
                    let refused = Arrived::new(call.params(), self.dispatch.work())
                        .preamble()
                        .err();
                    Some(refused.unwrap_or_else(too_many_calls))
                } else {
                    let result =
                        if self.connection.engine.has_group_router() && handler.input().is_none() {
                            if handler.streams() {
                                self.call_streaming_group_guarded(id, &handler, call.params())
                                    .await
                            } else {
                                self.call_group_routed(id, &handler, call.params()).await
                            }
                        } else {
                            self.call(id, &handler, call.params()).await
                        };
                    match result {
                        Ok(()) => return Flow::Continue,
                        Err((refused, error)) => {
                            id = refused;
                            Some(error)
                        }
                    }
                }
            }
        } else if !self.dispatch.identity.product.contains(Product::Foxhound)
            && foxhound_names::OPERATIONS.contains(&method)
        {
            Some(not_in_product(
                &self.dispatch.identity,
                Requested::Name(method),
                Product::Foxhound,
                self.connection
                    .behind_gateway
                    .get()
                    .copied()
                    .unwrap_or(false),
            ))
        } else {
            Some(CallError::protocol(
                ProtocolFailure::MethodNotFound,
                format!("no Product carries the operation `{method}`"),
            ))
        };
        let Some(error) = refusal else {
            return Flow::Continue;
        };
        if let Some(params) = call.params() {
            super::raw_call::record_refused(
                method,
                params,
                error.code(),
                &self.connection,
                &self.dispatch.runs_of_calls,
            )
            .await;
        }
        record(self.named(method), Some(error.code()));
        if self.send(failure_line(Some(id), &error, self.form())).await {
            Flow::Continue
        } else {
            Flow::Close
        }
    }

    /// Raw-wire Collie refusal for Foxhound-only `partitions` on `run.start`
    /// (ADRs 0054, 0087 and 0095): `RunStartParams` carries no `partitions`
    /// field so Collie's catalog, CLI, MCP, and SDKs stay clean.
    fn refuse_foxhound_only_run_params(
        &self,
        operation_name: &str,
        params: Option<&str>,
    ) -> Option<CallError> {
        if operation_name == "run.start"
            && !self.dispatch.identity.product.contains(Product::Foxhound)
            && has_partitions_param(params)
        {
            return Some(not_in_product(
                &self.dispatch.identity,
                Requested::Name("partitions"),
                Product::Foxhound,
                self.connection
                    .behind_gateway
                    .get()
                    .copied()
                    .unwrap_or(false),
            ));
        }
        None
    }

    async fn call(
        &mut self,
        id: RequestId,
        handler: &Handler,
        params: Option<&str>,
    ) -> Result<(), (RequestId, CallError)> {
        let operation = handler.operation();
        if let Some(error) = self.refuse_foxhound_only_run_params(operation.name, params) {
            return Err((id, error));
        }
        let token = self.owner.token().child_token();
        let credits = handler.streams().then(Credits::new);
        // Only a call that streams or takes input notifies its Client: any
        // other, most calls, makes no notifier and carries no channels (E1,
        // ADR 0140).
        let (input, channels) = if credits.is_none() && handler.input().is_none() {
            (None, None)
        } else {
            let notifier = CallNotifier::new(id.clone(), self.outgoing.clone());
            let stream = credits
                .clone()
                .map(|credits| CallStream::new(notifier.clone(), credits));
            let (input, call_input) = match handler.input() {
                Some((method, room)) => {
                    let (sender, call_input) = CallInput::new(notifier, room);
                    (Some((method, sender)), Some(call_input))
                }
                None => (None, None),
            };
            (input, Some(CallChannels::new(stream, call_input)))
        };
        let origin = CallOrigin::Client {
            connection: &self.connection,
            closing: self.closing.as_ref(),
            fallback_trace: self.fallback_trace.as_ref(),
            channels,
        };
        let call = match self
            .dispatch
            .start_call(handler, &id, &token, params, origin)
            .await
        {
            Ok(call) => call,
            Err(error) => return Err((id, error)),
        };
        let closing = self.closing.clone().filter(|_| operation.cancellable);
        self.in_flight.insert(
            id.clone(),
            InFlight {
                token: token.clone(),
                cancellable: operation.cancellable,
                credits,
                input,
            },
        );
        let (outgoing, completed) = (self.outgoing.clone(), self.completed.clone());
        let form = call.form.unwrap_or_else(|| self.form());
        // Each call keeps its own task (the audit's E1-4, kept by #1898):
        // the Connection goes on reading while a handler waits, a
        // `$/cancel` reaches the call at once, and [`MAX_IN_FLIGHT`] caps
        // how many there are.
        self.owner.spawn(async move {
            let line = call
                .into_line(operation.name, &id, &token, closing.as_ref(), form)
                .await;
            // Ended before its answer is sent: the Client may reuse the id
            // as soon as the answer arrives, and `still_in_flight` then
            // finds this end waiting.
            let _ = completed.send(Told::CallEnded(id)).await;
            let _ = outgoing.send(line.into()).await;
        });
        Ok(())
    }

    /// Group-routing stage of `rpc`'s dispatch (ADRs 0055, 0132 and 0140):
    /// entered only when this engine belongs to a Daemon group. Checks the
    /// cached group Run index (or asks the Lead Daemon to place a new/resumed
    /// Run), forwards raw request bytes without decoding into a `Value` copy,
    /// writes the owner's raw response line straight back via [`Line::copying`]
    /// (zero extra encodes), and falls through to local execution when this
    /// Group member owns the call.
    async fn call_group_routed(
        &mut self,
        id: RequestId,
        handler: &Handler,
        params: Option<&str>,
    ) -> Result<(), (RequestId, CallError)> {
        let group_routing = handler.operation().group_routing();
        if matches!(group_routing, GroupRouting::Local) {
            return self.call(id, handler, params).await;
        }
        let run_id = extract_run_id_or_session_fast(params, &self.dispatch.runs_of_calls);
        if run_id
            .as_ref()
            .is_some_and(|run_id| self.connection.engine.is_coordinated_locally(run_id))
        {
            return self.call(id, handler, params).await;
        }
        let placement = match group_routing {
            GroupRouting::Local | GroupRouting::RunOwner => None,
            GroupRouting::Placement => (!has_partitions_param(params)).then(|| {
                extract_placement_request(
                    params,
                    self.connection.settings.get(),
                    self.connection
                        .engine
                        .group_router()
                        .map(|r| r.member_name().to_owned())
                        .unwrap_or_default(),
                )
            }),
        };
        if run_id.is_none() && placement.is_none() {
            return self.call(id, handler, params).await;
        }
        let Some(router) = self.connection.engine.group_router() else {
            return self.call(id, handler, params).await;
        };
        let token = self.owner.token().child_token();
        let operation = handler.operation();
        let handler = handler.clone();
        let params_raw = params.map(str::to_owned);
        let surface = self
            .connection
            .surface
            .get()
            .copied()
            .unwrap_or(Surface::Rust);
        let forwarded = ForwardedCall {
            id: id.clone(),
            method: operation.name.to_owned(),
            params_raw: params_raw.clone(),
            surface,
            form: self.form(),
            behind_gateway: self
                .connection
                .behind_gateway
                .get()
                .copied()
                .unwrap_or(false),
            answers_as_a_person: self.connection.answers_as_a_person(),
            acting_for_model: surface.acts_for_model(),
        };
        self.in_flight.insert(
            id.clone(),
            InFlight {
                token: token.clone(),
                cancellable: operation.cancellable,
                credits: None,
                input: None,
            },
        );
        let dispatch = Arc::clone(&self.dispatch);
        let connection = Arc::clone(&self.connection);
        let (outgoing, completed) = (self.outgoing.clone(), self.completed.clone());
        let closing = self.closing.clone().filter(|_| operation.cancellable);
        let form = self.form();
        let fallback_trace = self.fallback_trace.clone();
        self.owner.spawn(async move {
            let line = route_or_run_locally(
                router,
                forwarded,
                run_id,
                placement,
                &dispatch,
                connection,
                &handler,
                &id,
                &token,
                params_raw.as_deref(),
                closing.as_ref(),
                form,
                fallback_trace.as_ref(),
            )
            .await;
            let _ = completed.send(Told::CallEnded(id)).await;
            let _ = outgoing.send(line).await;
        });
        Ok(())
    }

    /// Group ownership guard for Run-scoped streaming operations beyond
    /// `events.subscribe` (ADR 0055): entered only when this engine belongs to
    /// a Daemon group. Uses the zero-copy [`extract_streaming_run_id_fast`]
    /// scan over `"run_id"` and `"export_id"` so operations carrying only
    /// `session_id`/`page_id`/`download_id` stay unaffected, fast-paths
    /// locally coordinated and locally owned Runs with zero network round
    /// trips, and answers `run_moved { run_id, owner, advertise_url }` before
    /// starting local stream execution when another Group member owns the Run.
    async fn call_streaming_group_guarded(
        &mut self,
        id: RequestId,
        handler: &Handler,
        params: Option<&str>,
    ) -> Result<(), (RequestId, CallError)> {
        let operation = handler.operation();
        if operation.name == EVENTS_SUBSCRIBE.name
            || matches!(operation.group_routing(), GroupRouting::Local)
        {
            return self.call(id, handler, params).await;
        }
        let Some(run_id) = extract_streaming_run_id_fast(params, &self.dispatch.runs_of_calls)
        else {
            return self.call(id, handler, params).await;
        };
        if self.connection.engine.is_coordinated_locally(&run_id) {
            return self.call(id, handler, params).await;
        }
        let Some(router) = self.connection.engine.group_router() else {
            return self.call(id, handler, params).await;
        };
        let token = self.owner.token().child_token();
        let credits = Credits::new();
        let stream = CallStream::new(
            CallNotifier::new(id.clone(), self.outgoing.clone()),
            credits.clone(),
        );
        let closing = self.closing.clone().filter(|_| operation.cancellable);
        self.in_flight.insert(
            id.clone(),
            InFlight {
                token: token.clone(),
                cancellable: operation.cancellable,
                credits: Some(credits),
                input: None,
            },
        );
        let call = StreamingGuardCall {
            router,
            run_id,
            stream,
            dispatch: Arc::clone(&self.dispatch),
            connection: Arc::clone(&self.connection),
            handler: handler.clone(),
            id: id.clone(),
            token,
            params_raw: params.map(str::to_owned),
            closing,
            form: self.form(),
            fallback_trace: self.fallback_trace.clone(),
        };
        let (outgoing, completed) = (self.outgoing.clone(), self.completed.clone());
        self.owner.spawn(async move {
            let line = verify_and_run_streaming_locally(call).await;
            let _ = completed.send(Told::CallEnded(id)).await;
            let _ = outgoing.send(line.into()).await;
        });
        Ok(())
    }

    /// Whether the call `id` names is still in flight, once every call that
    /// ended was taken out: a call ends before its answer is sent, so the
    /// id of a call whose answer the Client read is free again (JSON-RPC
    /// 2.0), however the session's loop was scheduled.
    fn still_in_flight(&mut self, id: &RequestId) -> bool {
        while let Ok(told) = self.completions.try_recv() {
            self.told(told);
        }
        self.in_flight.contains_key(id)
    }

    /// Takes in what one of its tasks told: a call that ended gives its
    /// place in flight back, and a panic of one of its own tasks ends the
    /// Connection.
    fn told(&mut self, told: Told) {
        match told {
            Told::CallEnded(id) => {
                self.in_flight.remove(&id);
            }
            Told::OwnTaskPanicked => self.own_task_panicked = true,
        }
    }

    /// Imports certificate pins synced from the driving engine into this
    /// Browser host's known-certificates store before `run.start` runs
    /// (ADR 0042; ticket #754).
    async fn seed_cert_pins(&self, notification: &Call) {
        #[derive(serde::Deserialize)]
        struct SeededPin {
            host: String,
            spki_sha256: String,
            pinned_at: String,
            run_id: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Params {
            person: String,
            pins: Vec<SeededPin>,
        }
        let Some(Params { person, pins }) = read_params(notification) else {
            tracing::debug!("a `$/cert_pins` notification was unreadable");
            return;
        };
        let store = self.connection.engine.known_certificates();
        for entry in pins {
            let Some(key) = crate::known_certificates::KeyHash::from_text(&entry.spki_sha256)
            else {
                continue;
            };
            let Ok(pinned_at) = entry.pinned_at.parse::<jiff::Timestamp>() else {
                continue;
            };
            let run_id = entry
                .run_id
                .as_deref()
                .and_then(|raw| goodfetch_protocol::run::RunId::parse(raw).ok());
            if let Err(error) = store
                .seed_pin(&person, &entry.host, &key, run_id.as_ref(), pinned_at)
                .await
            {
                tracing::warn!(host = %entry.host, %error, "could not seed synced certificate pin on Browser host");
            }
        }
    }

    fn seed_blocking_off(&self, notification: &Call) {
        #[derive(serde::Deserialize)]
        struct Params {
            run_id: String,
            domains: Vec<String>,
        }
        let Some(Params { run_id, domains }) = read_params(notification) else {
            tracing::debug!("a `$/blocking_off_learned` notification was unreadable");
            return;
        };
        let Ok(run_id) = RunId::parse(&run_id) else {
            return;
        };
        self.connection.engine.blocking_off().seed(&run_id, domains);
    }

    pub(super) fn notification(&mut self, notification: Call) {
        if notification.method() == CREDIT {
            self.credit(&notification);
            return;
        }
        if notification.method() != CANCEL {
            self.input(notification);
            return;
        }
        let Some(CancelParams { id }) = read_params(&notification) else {
            tracing::debug!("a `$/cancel` without a call's id is ignored");
            return;
        };
        if let Some(call) = self.in_flight.get(&id)
            && call.cancellable
        {
            record_cancel(CANCEL);
            call.token.cancel();
        }
    }

    /// Hands an input notification to the call in flight it names, which
    /// takes it; any other is ignored.
    fn input(&mut self, notification: Call) {
        #[derive(serde::Deserialize)]
        struct Named {
            id: RequestId,
        }
        let taker = read_params::<Named>(&notification)
            .and_then(|Named { id }| self.in_flight.get_mut(&id))
            .and_then(|call| call.input.as_mut())
            .filter(|(method, _)| *method == notification.method());
        if let Some((_, sender)) = taker {
            sender.hand_over(notification.into_params());
        } else {
            tracing::debug!("an unknown notification is ignored");
        }
    }

    /// Adds a `$/credit`'s credits to the call it names; one for a call no
    /// longer in flight, or for one that does not stream, is ignored.
    fn credit(&self, notification: &Call) {
        let Some(CreditParams { id, credits }) = read_params(notification) else {
            tracing::debug!("a `$/credit` that is not one is ignored");
            return;
        };
        if let Some(call_credits) = self
            .in_flight
            .get(&id)
            .and_then(|call| call.credits.as_ref())
        {
            call_credits.grant(credits);
        }
    }

    /// Sends a line; `false` once the writer is gone.
    pub(super) async fn send(&self, line: Vec<u8>) -> bool {
        self.outgoing.send(line.into()).await.is_ok()
    }
}

impl Session<'_> {
    /// The form its Client writes names in (ADR 0099), which a failure's
    /// marked names are spelled in; the catalog's own names before the
    /// `hello` declared one.
    pub(super) fn form(&self) -> Form {
        self.connection.form.get().copied().unwrap_or(Form::Catalog)
    }

    /// `method` as a record names it: a name of the catalog, `hello` or
    /// `$/cancel`, or [`UNKNOWN_METHOD`] for any other, which a Client
    /// wrote and no log keeps (ADR 0132's bounded values).
    fn named<'method>(&self, method: &'method str) -> &'method str {
        let known = method == HELLO
            || method == CANCEL
            || self.dispatch.handlers.contains_key(method)
            || foxhound_names::OPERATIONS.contains(&method);
        if known { method } else { UNKNOWN_METHOD }
    }

    /// Logs the listener's refusal of the Connection, with its reason, and
    /// records it in the Audit log.
    async fn refused(&self, reason: RefusalReason) {
        self.connection
            .engine
            .refusals()
            .refused(self.listener, reason)
            .await;
    }
}

/// A notification's params, read as `P` where they are; none when they
/// are no `P`.
fn read_params<P: serde::de::DeserializeOwned>(notification: &Call) -> Option<P> {
    serde_json::from_str(notification.params()?).ok()
}

/// `too_many_calls`: the Connection holds [`MAX_IN_FLIGHT`] calls in flight,
/// so one more is refused, the Connection still reading everything else.
fn too_many_calls() -> CallError {
    CallError::new(
        &TOO_MANY_CALLS,
        format!(
            "The Connection already has {MAX_IN_FLIGHT} calls in flight: make the call again once one of them ended"
        ),
        &TooManyCallsDetails {
            max: u64::try_from(MAX_IN_FLIGHT).unwrap_or(u64::MAX),
        },
    )
}

/// Which Connection supplies the call's channels and Trace context. A peer
/// has no live Client to cancel a call. HTTP Records use the request owner's
/// token and a collector instead of a Connection writer.
pub(super) enum CallOrigin<'a> {
    Client {
        connection: &'a Arc<ConnectionContext>,
        closing: Option<&'a Closing>,
        fallback_trace: Option<&'a TraceContext>,
        channels: Option<CallChannels>,
    },
    GroupLocal {
        connection: Arc<ConnectionContext>,
        fallback_trace: Option<&'a TraceContext>,
    },
    Forwarded {
        connection: Arc<ConnectionContext>,
        acting_for_model: bool,
    },
    HttpRecords {
        connection: Arc<ConnectionContext>,
        stream: CallStream,
        fallback_trace: Option<&'a TraceContext>,
    },
}

#[derive(Clone, Copy)]
enum DispatchPolicy<'a> {
    Client {
        connection: &'a Arc<ConnectionContext>,
        closing: Option<&'a Closing>,
        fallback_trace: Option<&'a TraceContext>,
    },
    GroupLocal {
        fallback_trace: Option<&'a TraceContext>,
    },
    Forwarded {
        acting_for_model: bool,
    },
    HttpRecords {
        fallback_trace: Option<&'a TraceContext>,
    },
}

impl<'a> CallOrigin<'a> {
    fn split(
        self,
    ) -> (
        Arc<ConnectionContext>,
        Option<CallChannels>,
        DispatchPolicy<'a>,
    ) {
        match self {
            Self::Client {
                connection,
                closing,
                fallback_trace,
                channels,
            } => (
                Arc::clone(connection),
                channels,
                DispatchPolicy::Client {
                    connection,
                    closing,
                    fallback_trace,
                },
            ),
            Self::GroupLocal {
                connection,
                fallback_trace,
            } => (
                connection,
                None,
                DispatchPolicy::GroupLocal { fallback_trace },
            ),
            Self::Forwarded {
                connection,
                acting_for_model,
            } => (
                connection,
                None,
                DispatchPolicy::Forwarded { acting_for_model },
            ),
            Self::HttpRecords {
                connection,
                stream,
                fallback_trace,
            } => (
                connection,
                Some(CallChannels::new(Some(stream), None)),
                DispatchPolicy::HttpRecords { fallback_trace },
            ),
        }
    }
}

pub(super) struct Dispatched {
    pub(super) answer: CallWatch<tracing::instrument::Instrumented<GuardAnswer>>,
    pub(super) span: tracing::Span,
    cancel_mode: CancelMode,
    form: Option<Form>,
}

fn trace_for<'a>(
    meta: Option<&'a TraceContext>,
    fallback: Option<&'a TraceContext>,
) -> Option<&'a TraceContext> {
    meta.filter(|meta| meta.traceparent.is_some() || meta.tracestate.is_some())
        .or(fallback)
}

impl Dispatch {
    /// Prepares local guard prerequisites in arrival order and starts the
    /// handler before returning, so a handler arms its waits before the
    /// Connection reads the next message (ADR 0080). Only its owned answer
    /// crosses into the task. The handler's one params read also supplies the
    /// preamble.
    pub(super) async fn start_call(
        &self,
        handler: &Handler,
        id: &RequestId,
        token: &CancellationToken,
        params: Option<&str>,
        origin: CallOrigin<'_>,
    ) -> Result<Dispatched, CallError> {
        let prepared = handler.prepare().await;
        let (connection, channels, policy) = origin.split();
        let operation = handler.operation();
        let forwarded_for_model = match policy {
            DispatchPolicy::Forwarded { acting_for_model } => acting_for_model,
            _ => false,
        };
        let connection_for_model = connection
            .surface
            .get()
            .is_some_and(|surface| surface.acts_for_model());
        let context = CallContext::new(connection, operation, id.clone(), token.clone(), channels)
            .with_call_meta(forwarded_for_model, None);
        let arrived = Arrived::new(params, self.work());
        let started = prepared.call(arrived.params(), context)?;
        // The Records query is constructed here, with no wire metadata.
        // Its request span takes only the HTTP headers, never query fields.
        let preamble = match policy {
            DispatchPolicy::HttpRecords { .. } => Preamble::default(),
            DispatchPolicy::Client { .. }
            | DispatchPolicy::GroupLocal { .. }
            | DispatchPolicy::Forwarded { .. } => arrived.preamble()?,
        };
        let acting_for_model =
            connection_for_model || forwarded_for_model || preamble.acting_for_model;
        let meta = preamble.meta.as_ref();
        let (trace, form, cancellable) = match policy {
            DispatchPolicy::Client { fallback_trace, .. } => (
                trace_for(meta, fallback_trace),
                preamble.form,
                operation.cancellable && !preamble.raw,
            ),
            DispatchPolicy::GroupLocal { fallback_trace } => (
                trace_for(meta, fallback_trace),
                preamble.form,
                operation.cancellable,
            ),
            DispatchPolicy::Forwarded { .. } => (meta, preamble.form, false),
            DispatchPolicy::HttpRecords { fallback_trace } => (fallback_trace, None, false),
        };
        let span = trace::server_span(operation.name, id, &preamble.ids, trace);
        let settles_cancellation = started.settles_cancellation;
        // Only direct Client calls use the raw mark and record their own
        // cancellation in the Run trace (ADR 0099).
        let answer = if let DispatchPolicy::Client {
            connection,
            closing,
            ..
        } = policy
            && preamble.raw
        {
            let [run, session] = preamble.ids.map(|named| named.map(Cow::into_owned));
            RawCall {
                operation: operation.name,
                arrived_at: connection.engine.clock().timestamp(),
                named: Named {
                    run,
                    session,
                    page: arrived.params().page().map(Cow::into_owned),
                },
                connection: Arc::clone(connection),
                runs_of_calls: Arc::clone(&self.runs_of_calls),
                cancelled: operation.cancellable.then(|| token.clone()),
                settles_cancellation,
                closing: closing.filter(|_| operation.cancellable).cloned(),
            }
            .recorded(started.answer)
        } else {
            started.answer
        };
        let answer = if acting_for_model {
            Box::pin(trace::model_call(answer))
        } else {
            answer
        };
        Ok(Dispatched {
            answer: CallWatch {
                answer: answer.instrument(span.clone()),
                metrics: self.metrics.clone(),
            },
            span,
            cancel_mode: cancel_mode(cancellable, settles_cancellation),
            form,
        })
    }
}

/// A call's answer under its watch (ADR 0148): a panic while its handler
/// is polled is caught there and answered [`engine_panicked`].
///
/// Hand-written rather than `catch_unwind().map(…)`, whose two layers cost
/// every call on E1's path (ADR 0140) more than the one catch they hold.
pub(super) struct CallWatch<F> {
    answer: F,
    metrics: Metrics,
}

impl<F> Future for CallWatch<F>
where
    F: Future<Output = Result<Answered, CallError>> + Unpin,
{
    type Output = Result<Answered, CallError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let watch = self.get_mut();
        let answer = &mut watch.answer;
        std::panic::catch_unwind(AssertUnwindSafe(|| Pin::new(answer).poll(context)))
            .unwrap_or_else(|_| Poll::Ready(Err(engine_panicked(&watch.metrics))))
    }
}

/// `engine_panicked` for a call whose handler panicked, counted on
/// `metrics` ([`crash_report::engine_panicked`]). Made where the panic was
/// caught, on the thread that panicked.
pub(super) fn engine_panicked(metrics: &Metrics) -> CallError {
    crash_report::engine_panicked(
        metrics,
        PanicEnded::Call,
        "The engine hit a bug in Goodfetch while it served this call, which ended the call; its Connection goes on",
    )
}

/// Returns a [`LocalDispatcher`] that executes forwarded unary peer calls
/// locally through `dispatch`, preserving `_meta` Trace context in
/// [`trace::server_span`] and returning the exact raw JSON-RPC reply line
/// (ADRs 0055, 0132 and 0140).
pub(crate) fn local_dispatcher(
    dispatch: Arc<Dispatch>,
    runs: Runs,
    events: Events,
    engine: EngineContext,
    daemon_dispatch: DaemonDispatchSlot,
) -> Arc<dyn LocalDispatcher> {
    Arc::new(RpcLocalDispatcher {
        dispatch,
        runs,
        events,
        engine,
        daemon_dispatch,
    })
}

struct RpcLocalDispatcher {
    dispatch: Arc<Dispatch>,
    runs: Runs,
    events: Events,
    engine: EngineContext,
    daemon_dispatch: DaemonDispatchSlot,
}

impl LocalDispatcher for RpcLocalDispatcher {
    fn dispatch(&self, call: ForwardedCall) -> Pin<Box<dyn Future<Output = Vec<u8>> + Send>> {
        let dispatch = Arc::clone(&self.dispatch);
        let runs = self.runs.with_behind_gateway(call.behind_gateway);
        let events = self.events.clone();
        let engine = self.engine.clone();
        let daemon_dispatch = self.daemon_dispatch.clone();
        Box::pin(async move {
            if let Some(error) = check_collie_recipe_operation_params(
                &runs,
                &dispatch.identity,
                call.behind_gateway,
                call.method.as_str(),
                call.params_raw.as_deref(),
            )
            .await
            {
                record(call.method.as_str(), Some(error.code()));
                return failure_line(Some(call.id), &error, call.form);
            }
            let Some(handler) = dispatch.handlers.get(call.method.as_str()).cloned() else {
                let error = CallError::protocol(
                    ProtocolFailure::MethodNotFound,
                    format!("no Product carries the operation `{}`", call.method),
                );
                return failure_line(Some(call.id), &error, call.form);
            };
            let operation = handler.operation();
            let answers_as_a_person = call.answers_as_a_person && !call.acting_for_model;
            if operation.reach == Reach::PersonOnly && !answers_as_a_person {
                let error = person_required(&call.method, dispatch.identity.product);
                return failure_line(Some(call.id), &error, call.form);
            }
            let (client, _requests) = Client::new();
            let (daemon, exposed) = match daemon_dispatch.get() {
                Some(dispatch) => (Some(Arc::clone(&dispatch.side)), dispatch.exposed),
                None => (None, engine.daemon_exposed()),
            };
            let connection = Arc::new(ConnectionContext {
                identity: Arc::clone(&dispatch.identity),
                client,
                surface: OnceLock::from(call.surface),
                principal: OnceLock::from(Principal::of(if answers_as_a_person {
                    Carriage::Local
                } else {
                    Carriage::Remote
                })),
                form: OnceLock::from(call.form),
                behind_gateway: OnceLock::from(call.behind_gateway),
                settings: OnceLock::from(Map::new()),
                registered: OnceLock::from(Map::new()),
                sdk_handlers: OnceLock::from(BTreeMap::new()),
                drivers: Arc::clone(&dispatch.drivers),
                attempt_stagings: Arc::clone(&dispatch.attempt_stagings),
                runs_of_calls: Arc::clone(&dispatch.runs_of_calls),
                runs,
                events,
                engine,
                daemon,
                exposed,
                browser_host: false,
                log: ConnectionLog::none(),
            });
            let token = CancellationToken::new();
            let origin = CallOrigin::Forwarded {
                connection,
                acting_for_model: call.acting_for_model,
            };
            match dispatch
                .start_call(
                    &handler,
                    &call.id,
                    &token,
                    call.params_raw.as_deref(),
                    origin,
                )
                .await
            {
                Ok(started) => {
                    let effective_form = started.form.unwrap_or(call.form);
                    started
                        .into_line(operation.name, &call.id, &token, None, effective_form)
                        .await
                }
                Err(error) => {
                    record(operation.name, Some(error.code()));
                    failure_line(Some(call.id), &error, call.form)
                }
            }
        })
    }
}

/// Returns `true` when raw JSON `params` carries a non-null `"partitions"`
/// field (used to let the multi-Partition coordinator handle placement instead
/// of single-Run placement).
fn has_partitions_param(params: Option<&str>) -> bool {
    use serde::Deserializer as _;
    use serde::de::{IgnoredAny, MapAccess, Visitor};

    struct PartitionsVisitor;
    impl<'de> Visitor<'de> for PartitionsVisitor {
        type Value = bool;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut found = false;
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                if key == "partitions" {
                    let value = map.next_value::<Option<IgnoredAny>>()?;
                    found = value.is_some();
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found)
        }
    }

    let Some(text) = params else {
        return false;
    };
    let mut de = serde_json::Deserializer::from_str(text);
    de.deserialize_map(PartitionsVisitor).unwrap_or(false)
}

/// Refuses a Foxhound-only `method` whose raw JSON `params` targets any live
/// Run whose Recipe manifest names Collie (ADR 0096). Zero work when no
/// Collie-named Recipe Run is live or `method` is not Foxhound-only.
async fn check_collie_recipe_operation_params(
    runs: &Runs,
    identity: &Identity,
    behind_gateway: bool,
    method: &str,
    params: Option<&str>,
) -> Option<CallError> {
    if !runs.has_collie_recipe_runs() || !foxhound_names::OPERATIONS.contains(&method) {
        return None;
    }
    let run_ids = extract_run_ids_fast(params);
    collie_recipe_operation_error(runs, identity, behind_gateway, method, &run_ids).await
}

/// Refuses a Foxhound-only `method` targeting any live Run in `run_ids` whose
/// Recipe manifest names Collie (ADR 0096).
pub(super) async fn collie_recipe_operation_error(
    runs: &Runs,
    identity: &Identity,
    behind_gateway: bool,
    method: &str,
    run_ids: &[RunId],
) -> Option<CallError> {
    if !runs.has_collie_recipe_runs() || !foxhound_names::OPERATIONS.contains(&method) {
        return None;
    }
    for run_id in run_ids {
        let Ok(run) = runs.live(run_id.clone()).await else {
            continue;
        };
        let Some(recipe) = run.identity.recipe() else {
            continue;
        };
        if recipe.product.contains(Product::Foxhound) {
            continue;
        }
        let (message, details) = identity.not_in_product_for_recipe(
            &recipe.name,
            recipe.product,
            method,
            Product::Foxhound,
            behind_gateway,
        );
        return Some(CallError::new(&NOT_IN_PRODUCT, message, &details));
    }
    None
}

/// Deserializes a JSON string as `Some(Cow<'de, str>)` without allocating on
/// unescaped strings, while cleanly consuming and ignoring any non-string JSON
/// value (`null`, bool, number, array, object) so `MapAccess` stays synchronized.
struct StrOrIgnore<'de>(Option<Cow<'de, str>>);

impl<'de> serde::Deserialize<'de> for StrOrIgnore<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};

        struct StrOrIgnoreVisitor;
        impl<'de> Visitor<'de> for StrOrIgnoreVisitor {
            type Value = Option<Cow<'de, str>>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
                Ok(Some(Cow::Borrowed(value)))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(Some(Cow::Owned(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(Some(Cow::Owned(value)))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }

        deserializer.deserialize_any(StrOrIgnoreVisitor).map(Self)
    }
}

/// Two optional borrowed/owned top-level string fields extracted by
/// [`extract_two_string_fields`].
struct TwoStringFields<'de> {
    primary: Option<Cow<'de, str>>,
    secondary: Option<Cow<'de, str>>,
}

/// Zero-copy top-level scan of raw JSON object `text` for two named string
/// fields without allocating a `serde_json::Value` tree or counting
/// `MessageDecodes` (E1).
fn extract_two_string_fields<'de>(
    text: &'de str,
    primary_key: &'static str,
    secondary_key: &'static str,
) -> Option<TwoStringFields<'de>> {
    use serde::Deserializer as _;
    use serde::de::{IgnoredAny, MapAccess, Visitor};

    struct TwoFieldVisitor {
        primary_key: &'static str,
        secondary_key: &'static str,
    }
    impl<'de> Visitor<'de> for TwoFieldVisitor {
        type Value = TwoStringFields<'de>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut primary = None;
            let mut secondary = None;
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                if key == self.primary_key {
                    primary = map.next_value::<StrOrIgnore<'de>>()?.0;
                } else if key == self.secondary_key {
                    secondary = map.next_value::<StrOrIgnore<'de>>()?.0;
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(TwoStringFields { primary, secondary })
        }
    }

    let mut de = serde_json::Deserializer::from_str(text);
    de.deserialize_map(TwoFieldVisitor {
        primary_key,
        secondary_key,
    })
    .ok()
}

/// Zero-copy top-level scan of raw JSON `params` for `"run_id"`, falling back
/// to `"export_id"` resolved through `runs_of_calls` (covering `export.stream`,
/// `export.save_as`, and `static_export.save_as`), without allocating a
/// `serde_json::Value` tree or counting `MessageDecodes` (E1).
fn extract_streaming_run_id_fast(
    params: Option<&str>,
    runs_of_calls: &[Arc<dyn RunOfCall>],
) -> Option<RunId> {
    let text = params?;
    let TwoStringFields {
        primary: raw_run,
        secondary: raw_export,
    } = extract_two_string_fields(text, "run_id", "export_id")?;
    if let Some(raw) = raw_run
        && let Ok(run_id) = RunId::parse(&raw)
    {
        return Some(run_id);
    }
    let export_id = raw_export?;
    runs_of_calls
        .iter()
        .find_map(|runs| runs.export_run(&export_id))
}

/// Zero-copy top-level scan of raw JSON `params` for `"run_id"`, falling back
/// to `"session_id"` resolved through `runs_of_calls`, without allocating a
/// `serde_json::Value` tree or counting `MessageDecodes` (E1).
fn extract_run_id_or_session_fast(
    params: Option<&str>,
    runs_of_calls: &[Arc<dyn RunOfCall>],
) -> Option<RunId> {
    let text = params?;
    let TwoStringFields {
        primary: raw_run,
        secondary: raw_session,
    } = extract_two_string_fields(text, "run_id", "session_id")?;
    if let Some(raw) = raw_run
        && let Ok(run_id) = RunId::parse(&raw)
    {
        return Some(run_id);
    }
    let session = raw_session?;
    runs_of_calls
        .iter()
        .find_map(|runs| runs.session_run(&session))
}

/// Zero-copy top-level scan of raw JSON `params` for `"run_id"` and `"runs"`
/// entries (used by `dataset.query` and `record.search`) without allocating a
/// `serde_json::Value` tree or counting `MessageDecodes` (E1).
fn extract_run_ids_fast(params: Option<&str>) -> Vec<RunId> {
    use serde::Deserializer as _;
    use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};

    struct RunsSeqVisitor<'a>(&'a mut Vec<RunId>);
    impl<'de> Visitor<'de> for RunsSeqVisitor<'_> {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array of run IDs")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while let Some(item) = seq.next_element::<Option<String>>()? {
                if let Some(raw) = item
                    && let Ok(run_id) = RunId::parse(&raw)
                {
                    self.0.push(run_id);
                }
            }
            Ok(())
        }
    }

    struct RunsField<'a>(&'a mut Vec<RunId>);
    impl<'de> serde::de::DeserializeSeed<'de> for RunsField<'_> {
        type Value = ();

        fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
            de.deserialize_seq(RunsSeqVisitor(self.0))
        }
    }

    struct RunIdsVisitor;
    impl<'de> Visitor<'de> for RunIdsVisitor {
        type Value = Vec<RunId>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut found = Vec::new();
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                if key == "run_id" {
                    if let Ok(Some(raw)) = map.next_value::<Option<String>>()
                        && let Ok(run_id) = RunId::parse(&raw)
                    {
                        found.push(run_id);
                    }
                } else if key == "runs" {
                    let _ = map.next_value_seed(RunsField(&mut found));
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found)
        }
    }

    let Some(text) = params else {
        return Vec::new();
    };
    let mut de = serde_json::Deserializer::from_str(text);
    de.deserialize_map(RunIdsVisitor).unwrap_or_default()
}

#[derive(serde::Deserialize, Default)]
struct RawTraceContext {
    #[serde(default)]
    traceparent: Option<String>,
    #[serde(default)]
    tracestate: Option<String>,
    #[serde(default)]
    form: Option<Form>,
    #[serde(default)]
    acting_for_model: bool,
}

#[derive(serde::Deserialize, Default)]
struct RawMetaOnly {
    #[serde(rename = "_meta", default)]
    meta: Option<RawTraceContext>,
}

fn inject_trace_meta(params_raw: Option<&str>, context: &TraceContext) -> String {
    let mut obj = params_raw
        .and_then(|raw| serde_json::from_str::<Map<String, Value>>(raw).ok())
        .unwrap_or_default();
    let meta = obj
        .entry(goodfetch_protocol::jsonrpc::META.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(meta_obj) = meta {
        match &context.traceparent {
            Some(tp) => {
                meta_obj.insert("traceparent".to_owned(), Value::String(tp.clone()));
            }
            None => {
                meta_obj.remove("traceparent");
            }
        }
        match &context.tracestate {
            Some(ts) => {
                meta_obj.insert("tracestate".to_owned(), Value::String(ts.clone()));
            }
            None => {
                meta_obj.remove("tracestate");
            }
        }
    }
    serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".to_owned())
}

/// Extracts placement hints (`group_member` pin, `session.source`,
/// `egress.local_addresses`, required browsers and plugins) from a
/// start/resume call's raw JSON params.
fn extract_placement_request(
    params: Option<&str>,
    connection_settings: Option<&Map<String, Value>>,
    receiving_member: String,
) -> PlacementRequest {
    #[derive(serde::Deserialize, Default)]
    struct RawHint {
        #[serde(default)]
        group_member: Option<String>,
        #[serde(default)]
        settings: Map<String, Value>,
    }

    let hint = params
        .and_then(|text| serde_json::from_str::<RawHint>(text).ok())
        .unwrap_or_default();
    let session_source = setting_value(&hint.settings, connection_settings, "session", "source")
        .and_then(|v| serde_json::from_value::<SessionSource>(v.clone()).ok());
    let session_sources = lookup_session_pool_sources(&hint.settings, connection_settings)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<SessionSource>(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let required_local_addresses = setting_value(
        &hint.settings,
        connection_settings,
        "egress",
        "local_addresses",
    )
    .and_then(Value::as_array)
    .map(|items| {
        items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    })
    .unwrap_or_default();
    let mut required_browsers = Vec::new();
    if let Some(exe) = setting_value(
        &hint.settings,
        connection_settings,
        "browser",
        "executable_path",
    )
    .and_then(Value::as_str)
    {
        let lower = exe.to_ascii_lowercase();
        for name in ["chrome", "chromium", "edge", "brave", "firefox", "safari"] {
            if lower.contains(name) {
                required_browsers.push(name.to_owned());
            }
        }
    }
    let required_plugins = setting_value(&hint.settings, connection_settings, "plugins", "enabled")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    PlacementRequest {
        receiving_member,
        group_member: hint.group_member,
        session_source,
        session_sources,
        required_browsers,
        required_plugins,
        required_local_addresses,
        ..PlacementRequest::default()
    }
}

fn lookup_session_pool_sources<'a>(
    run: &'a Map<String, Value>,
    connection: Option<&'a Map<String, Value>>,
) -> Option<&'a Value> {
    let lookup = |map: &'a Map<String, Value>| {
        map.get("session.pool.sources")
            .or_else(|| map.get("session.pool").and_then(|v| v.get("sources")))
            .or_else(|| {
                map.get("session").and_then(Value::as_object).and_then(|s| {
                    s.get("pool.sources")
                        .or_else(|| s.get("pool").and_then(|p| p.get("sources")))
                })
            })
    };
    lookup(run).or_else(|| connection.and_then(lookup))
}

#[expect(
    clippy::too_many_arguments,
    reason = "group-routing dispatch helper carrying trace spans and local fallback"
)]
async fn route_or_run_locally(
    router: Arc<dyn crate::engine_context::GroupRouter>,
    mut forwarded: ForwardedCall,
    run_id: Option<RunId>,
    placement: Option<PlacementRequest>,
    dispatch: &Dispatch,
    connection: Arc<ConnectionContext>,
    handler: &Handler,
    id: &RequestId,
    token: &CancellationToken,
    params_raw: Option<&str>,
    closing: Option<&Closing>,
    form: Form,
    fallback_trace: Option<&TraceContext>,
) -> Line {
    let operation = handler.operation();
    let ids: trace::Ids<'_> = [
        run_id
            .as_ref()
            .map(|r| std::borrow::Cow::Borrowed(r.as_str())),
        None,
    ];
    let raw_meta = params_raw
        .and_then(|raw| serde_json::from_str::<RawMetaOnly>(raw).ok())
        .and_then(|m| m.meta);
    let mut effective_form = form;
    if let Some(ref meta) = raw_meta {
        if meta.acting_for_model {
            forwarded.acting_for_model = true;
            forwarded.answers_as_a_person = false;
        }
        if let Some(override_form) = meta.form {
            forwarded.form = override_form;
            effective_form = override_form;
        }
    }
    let incoming_meta = raw_meta.map(|m| TraceContext {
        traceparent: m.traceparent,
        tracestate: m.tracestate,
    });
    let effective_meta = trace_for(incoming_meta.as_ref(), fallback_trace);
    let server_span = trace::server_span(operation.name, id, &ids, effective_meta);
    let client_span = server_span.in_scope(|| trace::client_span(operation.name));
    if let Some(sent_ctx) = trace::sent(&client_span) {
        forwarded.params_raw = Some(inject_trace_meta(
            forwarded.params_raw.as_deref(),
            &sent_ctx,
        ));
    } else if incoming_meta.is_none()
        && let Some(fallback) = fallback_trace
    {
        forwarded.params_raw = Some(inject_trace_meta(forwarded.params_raw.as_deref(), fallback));
    }
    let call_future = router
        .route_unary(forwarded, run_id, placement)
        .instrument(client_span)
        .instrument(server_span);
    let outcome = if operation.cancellable {
        tokio::select! {
            biased;
            outcome = call_future => outcome,
            () = token.cancelled() => Err(closing
                .and_then(Closing::error)
                .unwrap_or_else(cancelled_by_client)),
        }
    } else {
        call_future.await
    };
    match outcome {
        Ok(RoutedCall::Forwarded(bytes)) => {
            record(operation.name, None);
            Line::copying(bytes)
        }
        Ok(RoutedCall::Local) => {
            let origin = CallOrigin::GroupLocal {
                connection,
                fallback_trace,
            };
            match dispatch
                .start_call(handler, id, token, params_raw, origin)
                .await
            {
                Ok(started) => {
                    let local_form = started.form.unwrap_or(effective_form);
                    started
                        .into_line(operation.name, id, token, closing, local_form)
                        .await
                        .into()
                }
                Err(error) => {
                    record(operation.name, Some(error.code()));
                    failure_line(Some(id.clone()), &error, effective_form).into()
                }
            }
        }
        Err(error) => {
            record(operation.name, Some(error.code()));
            failure_line(Some(id.clone()), &error, effective_form).into()
        }
    }
}

struct StreamingGuardCall {
    router: Arc<dyn crate::engine_context::GroupRouter>,
    run_id: RunId,
    stream: CallStream,
    dispatch: Arc<Dispatch>,
    connection: Arc<ConnectionContext>,
    handler: Handler,
    id: RequestId,
    token: CancellationToken,
    params_raw: Option<String>,
    closing: Option<Closing>,
    form: Form,
    fallback_trace: Option<TraceContext>,
}

async fn verify_and_run_streaming_locally(call: StreamingGuardCall) -> Vec<u8> {
    let StreamingGuardCall {
        router,
        run_id,
        stream,
        dispatch,
        connection,
        handler,
        id,
        token,
        params_raw,
        closing,
        form,
        fallback_trace,
    } = call;
    let operation = handler.operation();
    let check = if operation.cancellable {
        tokio::select! {
            biased;
            res = router.verify_streaming_run_ownership(run_id) => res,
            () = token.cancelled() => Err(closing
                .as_ref()
                .and_then(Closing::error)
                .unwrap_or_else(cancelled_by_client)),
        }
    } else {
        router.verify_streaming_run_ownership(run_id).await
    };
    if let Err(error) = check {
        record(operation.name, Some(error.code()));
        return failure_line(Some(id), &error, form);
    }
    let origin = CallOrigin::Client {
        connection: &connection,
        closing: closing.as_ref(),
        fallback_trace: fallback_trace.as_ref(),
        channels: Some(CallChannels::new(Some(stream), None)),
    };
    match dispatch
        .start_call(&handler, &id, &token, params_raw.as_deref(), origin)
        .await
    {
        Ok(started) => {
            let call_form = started.form.unwrap_or(form);
            started
                .into_line(operation.name, &id, &token, closing.as_ref(), call_form)
                .await
        }
        Err(error) => {
            record(operation.name, Some(error.code()));
            failure_line(Some(id), &error, form)
        }
    }
}

/// How [`Dispatched::into_line`] handles token cancellation.
#[derive(Clone, Copy)]
enum CancelMode {
    /// Not cancellable (or cancellation already wrapped by `RawCall`).
    None,
    /// Abort by dropping `answer` when `token` cancels.
    Abort,
    /// Let `answer` observe `token` and settle cancellation before returning.
    Settle,
}

fn cancel_mode(cancellable: bool, settles_cancellation: bool) -> CancelMode {
    if !cancellable {
        CancelMode::None
    } else if settles_cancellation {
        CancelMode::Settle
    } else {
        CancelMode::Abort
    }
}

impl Dispatched {
    async fn into_line(
        self,
        method: &str,
        id: &RequestId,
        token: &CancellationToken,
        closing: Option<&Closing>,
        form: Form,
    ) -> Vec<u8> {
        let Self {
            answer,
            span,
            cancel_mode,
            ..
        } = self;
        let answered = match cancel_mode {
            CancelMode::None => answer.await,
            CancelMode::Abort => tokio::select! {
                biased;
                answered = answer => answered,
                () = token.cancelled() => Err(closing
                    .and_then(Closing::error)
                    .unwrap_or_else(cancelled_by_client)),
            },
            CancelMode::Settle => resolve_settled_cancel(answer.await, token, closing),
        };
        let line = match answered {
            Ok(answered) => {
                record(method, None);
                answered.into_line()
            }
            Err(error) => {
                record(method, Some(error.code()));
                trace::record_failure(&span, error.code(), error.wire_code());
                failure_line(Some(id.clone()), &error, form)
            }
        };
        drop(span);
        line
    }
}

fn setting_value<'a>(
    run: &'a Map<String, Value>,
    connection: Option<&'a Map<String, Value>>,
    section: &str,
    key: &str,
) -> Option<&'a Value> {
    let dotted = format!("{section}.{key}");
    let lookup = |map: &'a Map<String, Value>| {
        map.get(&dotted).or_else(|| {
            map.get(section)
                .and_then(Value::as_object)
                .and_then(|s| s.get(key))
        })
    };
    lookup(run).or_else(|| connection.and_then(lookup))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_protocol::audit::Listener;
    use goodfetch_protocol::catalog::{
        HandlerRequest, Operation, OperationClass, OperationKind, Product, Reach, Stability,
        schema_of,
    };
    use goodfetch_protocol::connection::{Form, ProductVersion, Surface};
    use goodfetch_protocol::jsonrpc::RequestId;
    use goodfetch_test_support::TestEnv;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::{mpsc, oneshot};

    use super::{Access, Dispatch, ForwardedCall, Line, Session, local_dispatcher, open_context};
    use crate::client::{Client, ClientRequestError};
    use crate::clock::Clock;
    use crate::composition::{CallContext, Composition, Contribution, DaemonDispatch, Handler};
    use crate::engine::{Dependencies, Engine};
    use crate::entropy::Entropy;
    use crate::home::{Home, RunStateLocation};
    use crate::log::ConnectionLog;
    use crate::mask::Masks;
    use crate::metrics::Metrics;
    use crate::politeness::PolitenessOptions;
    use crate::product::{Channel, Identity};
    use crate::run_state::RunStateOptions;
    use crate::secrets::Keychain;
    use crate::sync::Mutex;
    use crate::tasks::{BlockingPolicy, TaskOwner};
    use crate::transport::{self, Network};

    const GRAB_CLIENT: Operation = Operation {
        name: "test.grab_client",
        description: "Hands out the Connection's Client handle.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    static LATE_REQUEST: HandlerRequest = HandlerRequest {
        name: "test.late",
        description: "test handler request",
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        stability: Stability::Stable,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
    };

    /// Issue 2594: a send permit reserved on `Client`'s outgoing requests
    /// channel before `serve_carried` drops `Session` still resolves its reply
    /// oneshot when sent while a `Client` handle remains alive.
    #[test]
    fn serve_carried_drains_a_client_request_permit_reserved_before_end() {
        let env = TestEnv::new();
        let resolved = goodfetch_test_support::runtime().block_on(async {
            let identity = Identity {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.1.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let SessionParts {
                client,
                engine_owner,
                lines,
                writer,
                ..
            } = start_session_parts(&env, &identity).await;

            let pending = client.send::<Value>(&LATE_REQUEST, &json!({})).await;
            drop(lines);
            drop(writer);
            let outcome = match pending {
                Ok(mut pending) => {
                    tokio::time::timeout(Duration::from_secs(1), pending.answer()).await
                }
                Err(_) => Ok(Err(ClientRequestError::Gone)),
            };
            drop(client);
            engine_owner.wait().await;
            outcome
        });

        assert!(
            matches!(resolved, Ok(Err(_))),
            "in-flight client request after Session ended must resolve with Gone, got {resolved:?}"
        );
    }

    struct SessionParts {
        client: Client,
        runs: crate::runs::Runs,
        events: crate::events::Events,
        engine_ctx: crate::engine_context::EngineContext,
        engine_owner: TaskOwner,
        lines: tokio::io::Lines<BufReader<transport::ConnectionReader>>,
        writer: transport::ConnectionWriter,
    }

    /// Starts a minimal attached engine and extracts `(Client, Runs, Events, EngineContext)`
    /// through a round-trip handler call for testing `Session` directly.
    async fn start_session_parts(env: &TestEnv, identity: &Identity) -> SessionParts {
        start_session_with(env, identity, Composition::default()).await
    }

    async fn start_session_with(
        env: &TestEnv,
        identity: &Identity,
        test_contributions: Composition,
    ) -> SessionParts {
        start_session_with_governor(env, identity, test_contributions, None).await
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test runs on the paused Clock and seeded Entropy (ADR 0059)"
    )]
    async fn start_session_with_governor(
        env: &TestEnv,
        identity: &Identity,
        test_contributions: Composition,
        governor_system: Option<crate::governor::System>,
    ) -> SessionParts {
        let slot = Arc::new(Mutex::new(None));
        let (tx, rx) = oneshot::channel();
        *slot.lock() = Some(tx);
        let slot_handler = Arc::clone(&slot);
        let composition = test_contributions.with(crate::contribution()).with(
            Contribution::new("test").with_handler(Handler::new(
                &GRAB_CLIENT,
                move |_: Value, context: CallContext| {
                    let slot = Arc::clone(&slot_handler);
                    async move {
                        if let Some(tx) = slot.lock().take() {
                            let _ = tx.send((
                                context.client().clone(),
                                context.runs().clone(),
                                context.events().clone(),
                                context.engine().clone(),
                            ));
                        }
                        Ok(json!({}))
                    }
                },
            )),
        );
        let mut engine = Engine::new(identity.clone(), &composition).unwrap();
        if let Some(system) = governor_system {
            engine = engine.with_governor(system);
        }
        let deps = Dependencies {
            home: Home::new(env.home().to_owned()),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
        };
        let (network, dialer) = transport::in_memory();
        let engine_owner = TaskOwner::root(BlockingPolicy::Inline);
        engine_owner.spawn(async move {
            let _ = engine.run_attached(Network::InMemory(network), deps).await;
        });

        let conn = dialer.connect().await.unwrap();
        let (reader, mut writer) = conn.split();
        let mut lines = BufReader::new(reader).lines();
        for request in [
            json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "cli",
                    "needs": "collie",
                    "product_version": "0.1.0",
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "test.grab_client",
                "params": {}
            }),
        ] {
            writer
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
            let _ = lines.next_line().await.unwrap();
        }
        let (client, runs, events, engine_ctx) = rx.await.unwrap();
        SessionParts {
            client,
            runs,
            events,
            engine_ctx,
            engine_owner,
            lines,
            writer,
        }
    }

    /// Dropping `Session` must release `opened_client` (Daemon client count
    /// and presence) before dropping `outgoing`, so the peer never sees writer
    /// EOF while the Daemon still counts the Connection as open.
    #[test]
    fn session_drops_opened_client_before_outgoing_closes() {
        struct DropOrderProbe {
            outgoing_rx: Arc<Mutex<mpsc::Receiver<Line>>>,
            outgoing_closed_on_drop: Arc<Mutex<bool>>,
        }

        impl Drop for DropOrderProbe {
            fn drop(&mut self) {
                *self.outgoing_closed_on_drop.lock() = self.outgoing_rx.lock().is_closed();
            }
        }

        let env = TestEnv::new();
        let (outgoing_closed_on_drop, outgoing_closed_after_session_drop) =
            goodfetch_test_support::runtime().block_on(async {
                let identity = Identity {
                    product: Product::Collie,
                    product_version: ProductVersion::parse("0.1.0").unwrap(),
                    channel: Channel::CratesIo,
                };
                let SessionParts {
                    client: _,
                    runs,
                    events,
                    engine_ctx,
                    engine_owner,
                    lines,
                    writer,
                } = start_session_parts(&env, &identity).await;

                let dispatch = Arc::new(Dispatch {
                    identity: Arc::new(identity),
                    handlers: Composition::default().handlers().unwrap(),
                    drivers: Arc::new(BTreeMap::new()),
                    log_events: None,
                    masks: Masks::new(),
                    metrics: Metrics::default(),
                    runs_of_calls: Arc::from([]),
                    watched_sessions: Arc::from([]),
                    attempt_stagings: Arc::from([]),
                    http_records_operation: None,
                });
                let (client, requests) = Client::new();
                let access = Access::Attached(None);
                let (connection, state) = open_context(
                    &dispatch,
                    client,
                    runs,
                    events,
                    engine_ctx,
                    None,
                    &access,
                    ConnectionLog::none(),
                );
                let (outgoing, outgoing_rx) = mpsc::channel(1);
                let outgoing_rx = Arc::new(Mutex::new(outgoing_rx));
                let outgoing_closed_on_drop = Arc::new(Mutex::new(false));
                let (completed, completions) = mpsc::channel(1);
                let session_owner = TaskOwner::root(BlockingPolicy::Inline);
                let session = Session {
                    dispatch,
                    owner: &session_owner,
                    outgoing,
                    completed,
                    completions,
                    own_task_panicked: false,
                    in_flight: BTreeMap::new(),
                    state,
                    connection,
                    requests,
                    pending: BTreeMap::new(),
                    opened_client: Some(Box::new(DropOrderProbe {
                        outgoing_rx: Arc::clone(&outgoing_rx),
                        outgoing_closed_on_drop: Arc::clone(&outgoing_closed_on_drop),
                    })),
                    access,
                    listener: Listener::Stdio,
                    opening: None,
                    closing: None,
                    fallback_trace: None,
                    single_request: false,
                    setup_only: false,
                    named_token: None,
                };

                drop(session);
                let closed_on_drop = *outgoing_closed_on_drop.lock();
                let closed_after = outgoing_rx.lock().is_closed();

                drop(lines);
                drop(writer);
                engine_owner.wait().await;
                (closed_on_drop, closed_after)
            });

        assert!(
            !outgoing_closed_on_drop,
            "opened_client must drop before outgoing closes (EOF)"
        );
        assert!(
            outgoing_closed_after_session_drop,
            "outgoing must be closed once Session finishes dropping"
        );
    }

    static FORWARDED_CRAWL_START: Operation = Operation {
        name: "crawl.start",
        description: "test stub for crawl.start",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    static FORWARDED_DATASET_QUERY: Operation = Operation {
        name: "dataset.query",
        description: "test stub for dataset.query",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    /// A Daemon-group forwarded call arriving at `RpcLocalDispatcher::dispatch`
    /// on a Foxhound Group member that owns a live Collie-named Recipe Run must
    /// enforce `check_collie_recipe_operation` for both `"run_id"` and `"runs"`
    /// params, refusing Foxhound-only operations with recipe-worded
    fn forwarded_test_dispatch(identity: Identity) -> Arc<Dispatch> {
        let composition = Composition::default().with(crate::contribution()).with(
            Contribution::new("test-foxhound-fwd")
                .with_handler(Handler::new(
                    &FORWARDED_CRAWL_START,
                    |_: Value, _: CallContext| async move { Ok(json!({ "ok": true })) },
                ))
                .with_handler(Handler::new(
                    &FORWARDED_DATASET_QUERY,
                    |_: Value, _: CallContext| async move { Ok(json!({ "rows": [] })) },
                )),
        );
        test_dispatch(identity, &composition)
    }

    fn test_dispatch(identity: Identity, composition: &Composition) -> Arc<Dispatch> {
        Arc::new(Dispatch {
            identity: Arc::new(identity),
            handlers: composition.handlers().unwrap(),
            drivers: Arc::new(BTreeMap::new()),
            log_events: None,
            masks: Masks::new(),
            metrics: Metrics::default(),
            runs_of_calls: Arc::from([]),
            watched_sessions: Arc::from([]),
            attempt_stagings: Arc::from([]),
            http_records_operation: composition.http_records_operation(),
        })
    }

    fn forwarded_call(id: i64, method: &str, params_raw: &str) -> ForwardedCall {
        ForwardedCall {
            id: RequestId::Number(id),
            method: method.to_owned(),
            params_raw: Some(params_raw.to_owned()),
            surface: Surface::Cli,
            form: Form::Cli,
            behind_gateway: false,
            answers_as_a_person: true,
            acting_for_model: false,
        }
    }

    /// `not_in_product` while still allowing non-recipe Runs (ADR 0096).
    #[test]
    fn forwarded_call_refuses_foxhound_operation_on_collie_recipe_run() {
        let env = TestEnv::new();
        let (crawl_reply, query_reply, normal_reply) =
            goodfetch_test_support::runtime().block_on(async {
                let identity = Identity {
                    product: Product::Foxhound,
                    product_version: ProductVersion::parse("0.1.0").unwrap(),
                    channel: Channel::CratesIo,
                };
                let SessionParts {
                    client: _,
                    runs,
                    events,
                    engine_ctx,
                    engine_owner,
                    mut lines,
                    mut writer,
                } = start_session_parts(&env, &identity).await;

                for request in [
                    json!({
                        "jsonrpc": "2.0", "id": 10, "method": "run.start",
                        "params": {
                            "run_id": "r-collie-fwd",
                            "recipe": {
                                "version": "0.1", "name": "prices", "product": "collie",
                                "entry": { "program": "index.js" },
                                "runtime": { "language": "node", "version": "24" },
                            }
                        }
                    }),
                    json!({ "jsonrpc": "2.0", "id": 11, "method": "run.start", "params": { "run_id": "r-normal-fwd" } }),
                ] {
                    writer.write_all(format!("{request}\n").as_bytes()).await.unwrap();
                    writer.flush().await.unwrap();
                    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert!(reply.get("result").is_some(), "expected ok start: {reply}");
                }

                let dispatcher = local_dispatcher(
                    forwarded_test_dispatch(identity),
                    runs,
                    events,
                    engine_ctx,
                    super::DaemonDispatchSlot::default(),
                );
                let crawl_bytes = dispatcher.dispatch(forwarded_call(100, "crawl.start", r#"{"run_id":"r-collie-fwd"}"#)).await;
                let query_bytes = dispatcher.dispatch(forwarded_call(101, "dataset.query", r#"{"sql":"SELECT 1","runs":["r-collie-fwd"]}"#)).await;
                let normal_bytes = dispatcher.dispatch(forwarded_call(102, "crawl.start", r#"{"run_id":"r-normal-fwd"}"#)).await;

                for (id, run_id) in [(12, "r-collie-fwd"), (13, "r-normal-fwd")] {
                    let finish = json!({ "jsonrpc": "2.0", "id": id, "method": "run.finish", "params": { "run_id": run_id } });
                    writer.write_all(format!("{finish}\n").as_bytes()).await.unwrap();
                    writer.flush().await.unwrap();
                    let _ = lines.next_line().await.unwrap();
                }

                drop(dispatcher);
                drop(lines);
                drop(writer);
                engine_owner.wait().await;
                (
                    serde_json::from_slice::<Value>(&crawl_bytes).unwrap(),
                    serde_json::from_slice::<Value>(&query_bytes).unwrap(),
                    serde_json::from_slice::<Value>(&normal_bytes).unwrap(),
                )
            });

        for (label, reply, expected_op) in [
            ("crawl.start", &crawl_reply, "crawl.start"),
            ("dataset.query", &query_reply, "dataset.query"),
        ] {
            let data = &reply["error"]["data"];
            assert_eq!(data["code"], json!("not_in_product"), "{label}: {reply}");
            assert_eq!(data["product"], json!("collie"), "{label}: {reply}");
            assert_eq!(data["needs"], json!("foxhound"), "{label}: {reply}");
            assert_eq!(data["recipe"], json!("prices"), "{label}: {reply}");
            assert_eq!(data["requested"], json!(expected_op), "{label}: {reply}");
        }
        assert_eq!(
            normal_reply["result"],
            json!({ "ok": true }),
            "non-recipe run must not be refused: {normal_reply}"
        );
    }

    struct StubDaemonSide {
        token: String,
        accounts: bool,
        closing: super::Closing,
        reject_open: bool,
    }

    impl super::DaemonSide for StubDaemonSide {
        fn token(&self) -> &str {
            &self.token
        }

        fn authenticates(
            &self,
            _token: &str,
            _exposed: bool,
        ) -> crate::composition::Answering<'_, super::TokenAcceptance> {
            Box::pin(async { super::TokenAcceptance::Program })
        }

        fn requires_setup(&self) -> bool {
            false
        }

        fn complete_setup(
            &self,
            _code: String,
            _surface: Surface,
        ) -> crate::composition::Answering<
            '_,
            Result<goodfetch_protocol::daemon::DaemonSetupResult, super::CallError>,
        > {
            Box::pin(async {
                Err(super::CallError::protocol(
                    super::ProtocolFailure::InvalidParams,
                    "stub",
                ))
            })
        }

        fn closing(&self) -> &super::Closing {
            &self.closing
        }

        fn opened(
            &self,
            _surface: Surface,
            _holding: crate::composition::Holding,
        ) -> Box<dyn Send + Sync> {
            if self.reject_open {
                self.closing.close(super::CallError::new(
                    &goodfetch_protocol::connection::CALL_CANCELLED,
                    "the Daemon stopped before `hello` could complete",
                    &goodfetch_protocol::connection::CallCancelledDetails {
                        by: goodfetch_protocol::connection::CancelledBy::Client,
                        closed: Some(goodfetch_protocol::connection::ClosedValue::Connection),
                        person: None,
                    },
                ));
            }
            Box::new(())
        }

        fn refusing(&self) -> crate::composition::Answering<'_, bool> {
            Box::pin(async { false })
        }

        fn status(
            &self,
        ) -> crate::composition::Answering<'_, goodfetch_protocol::daemon::DaemonState> {
            Box::pin(async { unreachable!("stub daemon status unused") })
        }

        fn health(
            &self,
        ) -> crate::composition::Answering<'_, goodfetch_protocol::daemon::DaemonHealth> {
            Box::pin(async { unreachable!("stub daemon health unused") })
        }

        fn stop(
            &self,
            _closing: super::CallError,
        ) -> crate::composition::Answering<'_, goodfetch_protocol::daemon::DaemonStopping> {
            Box::pin(async { unreachable!("stub daemon stop unused") })
        }

        fn live_view(&self) -> crate::live_view::LiveView {
            unreachable!("stub daemon live_view unused")
        }

        fn serves_accounts(&self) -> bool {
            self.accounts
        }
    }

    static INSPECT_CONTEXT: Operation = Operation {
        name: "test.inspect_context",
        description: "test stub inspecting forwarded CallContext",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    fn stub_daemon_dispatch(accounts: bool, exposed: bool) -> Arc<DaemonDispatch> {
        Arc::new(DaemonDispatch {
            side: Arc::new(StubDaemonSide {
                token: String::from("stub-token"),
                accounts,
                closing: super::Closing::default(),
                reject_open: false,
            }),
            exposed,
        })
    }

    #[derive(Clone, Copy)]
    enum RequestPath {
        Attached,
        GroupLocal,
        Forwarded,
        Records,
    }

    impl SessionParts {
        async fn request(&mut self, method: &str, params: &Value) -> Value {
            let request = json!({"jsonrpc": "2.0", "id": 42, "method": method, "params": params});
            self.writer
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            self.writer.flush().await.unwrap();
            let line = self.lines.next_line().await.unwrap().unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(reply["id"], 42);
            assert!(reply.get("result").is_some(), "{reply}");
            reply["result"].clone()
        }
    }

    fn inspected(params: &Value, context: &CallContext) -> Value {
        json!({
            "id": context.id(), "surface": context.surface(), "run": params["run_id"],
            "raw": crate::trace::in_raw_call(), "has_meta": params.get("_meta").is_some(),
        })
    }

    async fn inspect_records(identity: Identity, session: &SessionParts) -> Value {
        const RECORDS: Operation = Operation {
            name: "run.records",
            kind: OperationKind::Sequence,
            cancellable: true,
            ..GRAB_CLIENT
        };
        let handler = Handler::new(&RECORDS, |params: Value, context: CallContext| async move {
            let stream = context.stream();
            let _ = stream.spend(1).await;
            let record = inspected(&params, &context);
            let _ = stream.notify_record("$/record", 1, &record).await;
            Ok(Value::Null)
        });
        let composition = Composition::default().with(
            Contribution::new("records")
                .with_http_records_operation(&RECORDS)
                .with_handler(handler.streaming()),
        );
        let context = super::super::http::HttpContext {
            dispatch: test_dispatch(identity, &composition),
            runs: session.runs.clone(),
            events: session.events.clone(),
            daemon: Arc::clone(&stub_daemon_dispatch(false, false).side),
            exposed: false,
            engine: session.engine_ctx.clone(),
        };
        let request = super::super::http::HttpRecordsRequest {
            hello: None,
            run_id: super::RunId::parse("dispatch").unwrap(),
            dataset: "prices".into(),
            from: 1,
            to: Some(1),
            fallback_trace: None,
        };
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let answer = super::super::http::serve_http_records(context, request, &owner).await;
        owner.stop().await;
        assert_eq!(answer.status, super::super::http::HttpStatus::Ok);
        let body: Value = serde_json::from_slice(&answer.body.unwrap()).unwrap();
        body["records"][0].clone()
    }

    #[rstest::rstest]
    #[case::attached(RequestPath::Attached, 42, "cli", true)]
    #[case::group_local(RequestPath::GroupLocal, 42, "cli", false)]
    #[case::forwarded(RequestPath::Forwarded, 42, "cli", false)]
    #[case::records(RequestPath::Records, 1, "http_listener", false)]
    fn handlers_receive_the_call_context_of_their_request(
        #[case] path: RequestPath,
        #[case] id: i64,
        #[case] surface: &str,
        #[case] raw: bool,
    ) {
        let env = TestEnv::new();
        let actual =
            goodfetch_test_support::runtime().block_on(async {
                let identity = Identity {
                    product: Product::Foxhound,
                    product_version: ProductVersion::parse("0.1.0").unwrap(),
                    channel: Channel::CratesIo,
                };
                let handler = Handler::new(
                    &INSPECT_CONTEXT,
                    |params: Value, context: CallContext| async move {
                        Ok(inspected(&params, &context))
                    },
                );
                let composition = Composition::default()
                    .with(crate::group::contribution())
                    .with(Contribution::new("inspect").with_handler(handler));
                let mut session = start_session_with(&env, &identity, composition).await;
                if matches!(path, RequestPath::GroupLocal) {
                    session
                        .request(
                            "group.init",
                            &json!({"name":"lead","peer_address":"127.0.0.1:0"}),
                        )
                        .await;
                }
                let params = json!({"run_id":"dispatch", "_meta":{"raw":true}});
                let observed = match path {
                    RequestPath::Attached | RequestPath::GroupLocal => {
                        session.request(INSPECT_CONTEXT.name, &params).await
                    }
                    RequestPath::Forwarded => {
                        let dispatcher = session.engine_ctx.local_dispatcher().unwrap();
                        let call = forwarded_call(42, INSPECT_CONTEXT.name, &params.to_string());
                        let reply: Value =
                            serde_json::from_slice(&dispatcher.dispatch(call).await).unwrap();
                        assert_eq!(reply["id"], 42);
                        reply["result"].clone()
                    }
                    RequestPath::Records => inspect_records(identity, &session).await,
                };
                let SessionParts {
                    client,
                    runs,
                    events,
                    engine_ctx,
                    engine_owner,
                    lines,
                    writer,
                } = session;
                drop((client, runs, events, engine_ctx, lines, writer));
                engine_owner.wait().await;
                observed
            });
        assert_eq!(
            actual,
            json!({
                "id": id, "surface": surface, "run": "dispatch", "raw": raw, "has_meta": false,
            })
        );
    }

    /// Forwarded group calls dispatched through [`RpcLocalDispatcher`] must
    /// inherit the owning Daemon's `DaemonSide` (`serves_accounts`) and
    /// `exposed` state rather than dropping them to `None` / `false` (#2365).
    #[test]
    fn forwarded_call_propagates_daemon_accounts_and_exposed_state() {
        let env = TestEnv::new();
        let (attached, pre_serve, accounts_on, accounts_off) = goodfetch_test_support::runtime()
            .block_on(async {
                let identity = Identity {
                    product: Product::Collie,
                    product_version: ProductVersion::parse("0.1.0").unwrap(),
                    channel: Channel::CratesIo,
                };
                let SessionParts {
                    client: _,
                    runs,
                    events,
                    engine_ctx,
                    engine_owner,
                    lines,
                    writer,
                } = start_session_parts(&env, &identity).await;

                let composition = Composition::default().with(crate::contribution()).with(
                    Contribution::new("test-fwd-daemon-ctx").with_handler(Handler::new(
                        &INSPECT_CONTEXT,
                        |_: Value, context: CallContext| async move {
                            Ok(json!({
                                "is_daemon": context.is_daemon(),
                                "serves_accounts": context.serves_accounts(),
                                "exposed": context.exposed(),
                            }))
                        },
                    )),
                );
                let dispatch = Arc::new(Dispatch {
                    identity: Arc::new(identity),
                    handlers: composition.handlers().unwrap(),
                    drivers: Arc::new(BTreeMap::new()),
                    log_events: None,
                    masks: Masks::new(),
                    metrics: Metrics::default(),
                    runs_of_calls: Arc::from([]),
                    watched_sessions: Arc::from([]),
                    attempt_stagings: Arc::from([]),
                    http_records_operation: None,
                });
                let daemon_dispatch = super::DaemonDispatchSlot::default();
                let dispatcher = local_dispatcher(
                    dispatch,
                    runs,
                    events,
                    engine_ctx.clone(),
                    daemon_dispatch.clone(),
                );

                let inspect = |id| {
                    let dispatcher = Arc::clone(&dispatcher);
                    async move {
                        let bytes = dispatcher
                            .dispatch(forwarded_call(id, "test.inspect_context", "{}"))
                            .await;
                        serde_json::from_slice::<Value>(&bytes).unwrap()["result"].clone()
                    }
                };

                let attached = inspect(1).await;

                // Before daemon::serve installs DaemonSide, pre-wired daemon flags still protect calls.
                engine_ctx.set_daemon_flags(true, true);
                let pre_serve = inspect(2).await;

                // Once daemon::serve installs DaemonSide + exposed, forwarded calls inherit both.
                engine_ctx.set_daemon_flags(false, false);
                daemon_dispatch.set(Some(stub_daemon_dispatch(true, true)));
                let accounts_on = inspect(3).await;

                daemon_dispatch.set(Some(stub_daemon_dispatch(false, false)));
                let accounts_off = inspect(4).await;

                daemon_dispatch.clear();
                engine_ctx.clear_runtime_handles();
                drop(dispatcher);
                drop(lines);
                drop(writer);
                engine_owner.wait().await;
                (attached, pre_serve, accounts_on, accounts_off)
            });

        assert_eq!(
            attached,
            json!({ "is_daemon": false, "serves_accounts": false, "exposed": false })
        );
        assert_eq!(
            pre_serve,
            json!({ "is_daemon": false, "serves_accounts": true, "exposed": true })
        );
        assert_eq!(
            accounts_on,
            json!({ "is_daemon": true, "serves_accounts": true, "exposed": true })
        );
        assert_eq!(
            accounts_off,
            json!({ "is_daemon": true, "serves_accounts": false, "exposed": false })
        );
    }

    /// A locally-coordinated Run ID (such as a Partitioned crawl ID held in
    /// `CrawlRegistry` rather than `run_index`) must short-circuit
    /// `Session::call_group_routed` locally on `run.resume` and `run.report`
    /// even when a non-Lead Group member has strictly higher headroom, never
    /// placing it remotely, never poisoning `route_cache`, and never answering
    /// `run_moved` (ADRs 0054, 0055 and 0087).
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test writes temporary operator policy and synthetic /proc files before engine startup"
    )]
    fn locally_coordinated_run_resume_and_report_stay_local_when_worker_has_higher_headroom() {
        #[derive(Debug)]
        struct AmpleDisk;

        impl crate::governor::FilesystemSource for AmpleDisk {
            fn identify(&self, _folder: &std::path::Path) -> Option<u64> {
                Some(1)
            }

            fn read(
                &self,
                _folder: &std::path::Path,
            ) -> Option<crate::governor::FilesystemReading> {
                Some(crate::governor::FilesystemReading {
                    size: 1 << 40,
                    free: 1 << 39,
                    inodes: None,
                })
            }
        }

        let env_lead = TestEnv::new();
        let env_worker = TestEnv::new();
        let proc = tempfile::TempDir::new().unwrap();
        let cgroup = proc.path().join("cgroup");
        for (rel, body) in [
            (
                "proc/meminfo",
                "MemTotal: 8388608 kB\nMemAvailable: 6291456 kB\n".to_owned(),
            ),
            ("proc/self/smaps_rollup", "Pss: 32768 kB\n".to_owned()),
            (
                "proc/self/stat",
                "1 (engine) S 1 1 1 0 -1 0 0 0 0 0 0 0\n".to_owned(),
            ),
            ("proc/self/cgroup", "0::/pod.scope\n".to_owned()),
            (
                "proc/self/mountinfo",
                format!(
                    "48 22 0:30 / {} rw - cgroup2 cgroup2 rw\n",
                    cgroup.display()
                ),
            ),
            (
                "cgroup/pod.scope/memory.max",
                format!("{}\n", 256_u64 << 20),
            ),
        ] {
            let path = proc.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            channel: Channel::CratesIo,
        };
        for env in [&env_lead, &env_worker] {
            let files = crate::settings::SettingsFiles::of(
                &Home::new(env.home().to_owned()),
                &identity.product_version,
            );
            std::fs::create_dir_all(files.operator_policy().parent().unwrap()).unwrap();
            std::fs::write(
                files.operator_policy(),
                "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n",
            )
            .unwrap();
        }
        goodfetch_test_support::runtime().block_on(async {
            let make_guard = |member: &'static str| -> crate::composition::Guard {
                Arc::new(move |op, _params, typed, context| {
                    let run_id = match op.name {
                        "run.resume" => typed
                            .get::<goodfetch_protocol::checkpoint::RunResumeParams>()
                            .map(|p| p.run_id.as_str().to_owned()),
                        "run.report" => typed
                            .get::<goodfetch_protocol::run::RunParams>()
                            .map(|p| p.run_id.as_str().to_owned()),
                        _ => None,
                    }?;
                    let method = op.name;
                    let context = context.clone();
                    Some(Box::pin(async move {
                        let payload = json!({
                            "run_id": run_id,
                            "method": method,
                            "served_by": member,
                        });
                        crate::composition::Answered::encode(&context, &payload)
                    }))
                })
            };

            let lead_composition = Composition::default()
                .with(crate::group::contribution())
                .with(
                    Contribution::new("coordinated-lead")
                        .with_local_run_coordinator(Arc::new(|run_id| {
                            run_id.as_str() == "pc-coordinated"
                        }))
                        .with_operation_guard(
                            &["run.resume", "run.report"],
                            make_guard("a-lead"),
                            || None::<std::future::Ready<Result<(), crate::call_error::CallError>>>,
                        ),
                );
            let worker_composition = Composition::default()
                .with(crate::group::contribution())
                .with(
                    Contribution::new("coordinated-worker")
                        .with_local_run_coordinator(Arc::new(|run_id| {
                            run_id.as_str() == "pc-coordinated"
                        }))
                        .with_operation_guard(
                            &["run.resume", "run.report"],
                            make_guard("z-worker"),
                            || None::<std::future::Ready<Result<(), crate::call_error::CallError>>>,
                        ),
                );

            let mut lead = start_session_with(&env_lead, &identity, lead_composition).await;
            let worker_system = crate::governor::System::linux_files(proc.path().join("proc"))
                .with_filesystems(Arc::new(AmpleDisk));
            let mut worker = start_session_with_governor(
                &env_worker,
                &identity,
                worker_composition,
                Some(worker_system),
            )
            .await;

            // Ensure the worker's governor has sampled positive synthetic headroom
            // before joining so its initial push_headroom report gives it
            // strictly higher headroom than the unsampled Lead (headroom 0).
            let mut worker_info = worker.engine_ctx.governor().system_info();
            let _ = worker_info.wait_for(Option::is_some).await;

            let formed = lead
                .request(
                    "group.init",
                    &json!({"name": "a-lead", "peer_address": "127.0.0.1:0"}),
                )
                .await;
            let lead_addr = formed["peer_address"].as_str().unwrap().to_owned();
            let authority_key = formed["authority_key"].as_str().unwrap().to_owned();
            let minted = lead.request("group.token", &json!({})).await;
            let token = minted["token"].as_str().unwrap().to_owned();
            let _joined = worker
                .request(
                    "group.join",
                    &json!({
                        "name": "z-worker",
                        "lead": lead_addr,
                        "authority_key": authority_key,
                        "peer_address": "127.0.0.1:0",
                        "token": token,
                    }),
                )
                .await;

            // Wait until Lead's directory ranks `z-worker` strictly ahead of
            // `a-lead` (since `"a-lead" < "z-worker"`, this only holds once
            // `z-worker`'s strictly higher headroom report has landed).
            let lead_peer = lead.engine_ctx.group_peer().unwrap();
            let mut worker_leads = false;
            for _ in 0..100 {
                let eligible = lead_peer
                    .eligible_members(goodfetch_protocol::group::PlacementRequest::default())
                    .await
                    .unwrap();
                if eligible.first().map(|m| m.member.as_str()) == Some("z-worker") {
                    worker_leads = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                worker_leads,
                "z-worker must rank ahead of a-lead by strictly higher headroom"
            );

            // Non-coordinated Run ID still places on the higher-headroom worker.
            let single_resumed = lead
                .request("run.resume", &json!({"run_id": "single-run"}))
                .await;
            assert_eq!(single_resumed["served_by"], "z-worker", "{single_resumed}");

            // Locally-coordinated Run ID must stay local on Lead for both
            // `run.resume` and `run.report`, never poisoning route_cache or
            // returning `run_moved`.
            let resumed = lead
                .request("run.resume", &json!({"run_id": "pc-coordinated"}))
                .await;
            assert_eq!(resumed["served_by"], "a-lead", "{resumed}");
            let reported = lead
                .request("run.report", &json!({"run_id": "pc-coordinated"}))
                .await;
            assert_eq!(reported["served_by"], "a-lead", "{reported}");

            let drop_session = |session: SessionParts| async move {
                let SessionParts {
                    client,
                    runs,
                    events,
                    engine_ctx,
                    engine_owner,
                    lines,
                    writer,
                } = session;
                drop((client, runs, events, engine_ctx, lines, writer));
                engine_owner.wait().await;
            };
            drop(lead_peer);
            drop_session(worker).await;
            drop_session(lead).await;
        });
    }

    fn stopping_http_context(
        dispatch: Arc<Dispatch>,
        session: &SessionParts,
    ) -> super::super::http::HttpContext {
        super::super::http::HttpContext {
            dispatch,
            runs: session.runs.clone(),
            events: session.events.clone(),
            daemon: Arc::new(StubDaemonSide {
                token: String::from("stub-token"),
                accounts: false,
                closing: super::Closing::default(),
                reject_open: true,
            }),
            exposed: false,
            engine: session.engine_ctx.clone(),
        }
    }

    fn stopping_http_composition(
        rpc_op: &'static Operation,
        records_op: &'static Operation,
        rpc_executed: &Arc<crate::sync::AtomicBool>,
        records_executed: &Arc<crate::sync::AtomicBool>,
    ) -> Composition {
        let rpc_flag = Arc::clone(rpc_executed);
        let records_flag = Arc::clone(records_executed);
        Composition::default().with(
            Contribution::new("http-stopping")
                .with_http_records_operation(records_op)
                .with_handler(Handler::new(rpc_op, move |_: Value, _: CallContext| {
                    let rpc_flag = Arc::clone(&rpc_flag);
                    async move {
                        rpc_flag.store(true, crate::sync::Ordering::SeqCst);
                        Ok(json!({ "ran": true }))
                    }
                }))
                .with_handler(
                    Handler::new(records_op, move |_: Value, _: CallContext| {
                        let records_flag = Arc::clone(&records_flag);
                        async move {
                            records_flag.store(true, crate::sync::Ordering::SeqCst);
                            Ok(Value::Null)
                        }
                    })
                    .streaming(),
                ),
        )
    }

    /// Both HTTP listener callers of `DaemonSide::opened()` (`POST /v1/rpc`
    /// and `GET /v1/runs/.../records`) must check `closing().error()` and
    /// return `503 Service Unavailable` with `call_cancelled` without
    /// dispatching the handler when `idle_stopping` / `Stopping` already
    /// committed.
    #[test]
    fn http_rpc_and_records_reject_without_dispatching_when_daemon_is_stopping() {
        const NON_CANCELLABLE_OP: Operation = Operation {
            name: "test.must_not_run_when_stopping",
            cancellable: false,
            ..GRAB_CLIENT
        };
        const RECORDS_OP: Operation = Operation {
            name: "run.records",
            kind: OperationKind::Sequence,
            cancellable: true,
            ..GRAB_CLIENT
        };

        let env = TestEnv::new();
        let rpc_executed = Arc::new(crate::sync::AtomicBool::new(false));
        let records_executed = Arc::new(crate::sync::AtomicBool::new(false));
        let (rpc_answer, records_answer) = goodfetch_test_support::runtime().block_on(async {
            let identity = Identity {
                product: Product::Foxhound,
                product_version: ProductVersion::parse("0.1.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let composition = stopping_http_composition(
                &NON_CANCELLABLE_OP,
                &RECORDS_OP,
                &rpc_executed,
                &records_executed,
            );
            let session = start_session_parts(&env, &identity).await;
            let dispatch = test_dispatch(identity.clone(), &composition);

            let rpc_request = super::super::http::HttpRequest {
                hello: goodfetch_protocol::connection::HelloParams {
                    protocol_version: goodfetch_protocol::catalog::PROTOCOL_VERSION,
                    surface: Surface::HttpListener,
                    client_surface: None,
                    needs: Some(Product::Foxhound),
                    product_version: identity.product_version.clone(),
                    token: None,
                    form: Some(Form::Catalog),
                    log_level: None,
                    settings: serde_json::Map::new(),
                    handlers: BTreeMap::new(),
                    keep_daemon_alive: false,
                },
                body: json!({
                    "jsonrpc": "2.0", "id": 1,
                    "method": NON_CANCELLABLE_OP.name, "params": {}
                })
                .to_string()
                .into_bytes(),
                fallback_trace: None,
            };
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let rpc_answer = super::super::http::serve_http_request(
                stopping_http_context(Arc::clone(&dispatch), &session),
                rpc_request,
                &owner,
            )
            .await;
            let records_answer = super::super::http::serve_http_records(
                stopping_http_context(dispatch, &session),
                super::super::http::HttpRecordsRequest {
                    hello: None,
                    run_id: super::RunId::parse("stopping-run").unwrap(),
                    dataset: "prices".into(),
                    from: 1,
                    to: Some(10),
                    fallback_trace: None,
                },
                &owner,
            )
            .await;
            owner.stop().await;

            let SessionParts {
                client,
                runs,
                events,
                engine_ctx,
                engine_owner,
                lines,
                writer,
            } = session;
            drop((client, runs, events, engine_ctx, lines, writer));
            engine_owner.wait().await;
            (rpc_answer, records_answer)
        });

        assert!(!rpc_executed.load(crate::sync::Ordering::SeqCst));
        assert!(!records_executed.load(crate::sync::Ordering::SeqCst));
        let assert_rejected = |answer: super::super::http::HttpAnswer| {
            assert_eq!(
                answer.status,
                super::super::http::HttpStatus::ServiceUnavailable
            );
            let body: Value = serde_json::from_slice(&answer.body.unwrap()).unwrap();
            assert_eq!(
                body["error"]["data"]["code"],
                json!("call_cancelled"),
                "{body}"
            );
        };
        assert_rejected(rpc_answer);
        assert_rejected(records_answer);
    }

    /// On a Group member, Run-scoped streaming operations carrying top-level
    /// `run_id` or `export_id` (`run.records`, `export.stream`, `export.save_as`,
    /// `static_export.save_as`, `page.body`, `checkpoint.stream`,
    /// `trace.stream`, `key_value_store.keys`) answer
    /// `run_moved { run_id, owner, advertise_url }` before starting
    /// local execution, while locally coordinated Runs and `session_id`/`page_id`
    /// streaming operations without `run_id` execute locally (ADR 0055).
    #[test]
    fn run_scoped_streaming_calls_answer_run_moved_before_local_execution_while_unscoped_streams_run_locally()
     {
        use std::pin::Pin;

        use goodfetch_protocol::catalog::OperationKind;
        use goodfetch_protocol::jsonrpc::ProtocolFailure;
        use goodfetch_protocol::run::RunId;

        use crate::call_error::CallError;

        const RUN_RECORDS_OP: Operation = Operation {
            name: "run.records",
            kind: OperationKind::Sequence,
            cancellable: true,
            ..GRAB_CLIENT
        };
        const EXPORT_STREAM_OP: Operation = Operation {
            name: "export.stream",
            kind: OperationKind::Sequence,
            cancellable: true,
            ..GRAB_CLIENT
        };
        const EXPORT_SAVE_AS_OP: Operation = Operation {
            name: "export.save_as",
            kind: OperationKind::Sequence,
            cancellable: true,
            ..GRAB_CLIENT
        };
        const STATIC_EXPORT_SAVE_AS_OP: Operation = Operation {
            name: "static_export.save_as",
            kind: OperationKind::Sequence,
            cancellable: true,
            ..GRAB_CLIENT
        };
        const PAGE_ON_OP: Operation = Operation {
            name: "page.on",
            kind: OperationKind::Event,
            cancellable: true,
            ..GRAB_CLIENT
        };
        const UNSCOPED_SAVE_AS_OP: Operation = Operation {
            name: "test.save_as",
            kind: OperationKind::Sequence,
            cancellable: true,
            ..GRAB_CLIENT
        };

        struct StubExportRunLookup;
        impl super::RunOfCall for StubExportRunLookup {
            fn page_run<'a>(
                &'a self,
                _page_id: &'a str,
            ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
                Box::pin(std::future::ready(None))
            }

            fn session_run(&self, _session_id: &str) -> Option<RunId> {
                None
            }

            fn export_run(&self, export_id: &str) -> Option<RunId> {
                let (run, _) = export_id.rsplit_once(".export-")?;
                RunId::parse(run).ok()
            }
        }

        struct StubStreamRouter {
            remote_run: RunId,
            advertise_url: Option<String>,
        }

        impl crate::engine_context::GroupRouter for StubStreamRouter {
            fn route_unary(
                &self,
                _call: crate::engine_context::ForwardedCall,
                _run_id: Option<RunId>,
                _placement: Option<goodfetch_protocol::group::PlacementRequest>,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<crate::engine_context::RoutedCall, CallError>>
                        + Send,
                >,
            > {
                Box::pin(async { Ok(crate::engine_context::RoutedCall::Local) })
            }

            fn verify_streaming_run_ownership(
                &self,
                run_id: RunId,
            ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>> {
                let remote_run = self.remote_run.clone();
                let advertise_url = self.advertise_url.clone();
                Box::pin(async move {
                    if run_id == remote_run {
                        Err(CallError::new(
                            &goodfetch_protocol::group::RUN_MOVED,
                            format!("Run `{run_id}` moved to Group member `worker-b`."),
                            &goodfetch_protocol::group::RunMovedDetails {
                                run_id,
                                owner: Some("worker-b".to_owned()),
                                advertise_url,
                            },
                        ))
                    } else {
                        Ok(())
                    }
                })
            }

            fn route_events(
                &self,
                _run_id: RunId,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<crate::engine_context::EventsRoute, CallError>>
                        + Send,
                >,
            > {
                Box::pin(async { Ok(crate::engine_context::EventsRoute::Local) })
            }

            fn forward_events(
                &self,
                _owner: String,
                _peer_address: String,
                _params: goodfetch_protocol::events::EventsSubscribeParams,
                _for_model: bool,
            ) -> crate::engine_context::ForwardedEventsFuture {
                Box::pin(async {
                    Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "unused",
                    ))
                })
            }

            fn route_live_view(
                &self,
                _session: goodfetch_protocol::page::SessionId,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<crate::engine_context::LiveViewRoute, CallError>>
                        + Send,
                >,
            > {
                Box::pin(async {
                    Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "unused",
                    ))
                })
            }

            fn open_live_view_relay(
                &self,
                _owner: String,
                _peer_address: String,
                _session: goodfetch_protocol::page::SessionId,
                _screen: goodfetch_protocol::live_view::LiveViewScreen,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<crate::engine_context::LiveViewRelay, CallError>>
                        + Send,
                >,
            > {
                Box::pin(async {
                    Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "unused",
                    ))
                })
            }

            fn verify_live_view_token(
                &self,
                _session: &goodfetch_protocol::page::SessionId,
                _token: &str,
            ) -> bool {
                false
            }

            fn handoff_after_drain(
                &self,
                _deadline: tokio::time::Instant,
            ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
                Box::pin(async {})
            }

            #[expect(
                clippy::unnecessary_literal_bound,
                reason = "GroupRouter::member_name trait signature returns &str"
            )]
            fn member_name(&self) -> &str {
                "lead-a"
            }
        }

        let env = TestEnv::new();
        let executed = Arc::new(crate::sync::AtomicUsize::new(0));
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            channel: Channel::CratesIo,
        };
        goodfetch_test_support::runtime().block_on(async {
            let mut contribution = Contribution::new("streaming-guard-test")
                .with_run_of_call(Arc::new(StubExportRunLookup))
                .with_local_run_coordinator(Arc::new(|run_id| {
                    run_id.as_str() == "run-coordinated-local"
                }));
            for op in [
                &RUN_RECORDS_OP,
                &EXPORT_STREAM_OP,
                &EXPORT_SAVE_AS_OP,
                &STATIC_EXPORT_SAVE_AS_OP,
                &PAGE_ON_OP,
                &UNSCOPED_SAVE_AS_OP,
            ] {
                let count = Arc::clone(&executed);
                contribution = contribution.with_handler(
                    Handler::new(op, move |_: Value, _: CallContext| {
                        let count = Arc::clone(&count);
                        async move {
                            count.fetch_add(1, crate::sync::Ordering::SeqCst);
                            Ok(json!({ "local": true }))
                        }
                    })
                    .streaming(),
                );
            }
            let composition = Composition::default().with(contribution);
            let mut session = start_session_with(&env, &identity, composition).await;
            session
                .engine_ctx
                .set_group_router(Some(Arc::new(StubStreamRouter {
                    remote_run: RunId::parse("run-remote-b").unwrap(),
                    advertise_url: Some("ws://127.0.0.1:9443".to_owned()),
                })));

            let remote_export_id = format!("run-remote-b.export-1-{}", "a".repeat(64));
            let guarded_cases = [
                ("run.records", json!({ "run_id": "run-remote-b" })),
                ("export.stream", json!({ "export_id": remote_export_id })),
                ("export.save_as", json!({ "export_id": remote_export_id })),
                (
                    "static_export.save_as",
                    json!({ "export_id": remote_export_id }),
                ),
                ("page.body", json!({ "run_id": "run-remote-b" })),
                ("checkpoint.stream", json!({ "run_id": "run-remote-b" })),
                ("trace.stream", json!({ "run_id": "run-remote-b" })),
                ("key_value_store.keys", json!({ "run_id": "run-remote-b" })),
            ];
            for (idx, (method, params)) in guarded_cases.into_iter().enumerate() {
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": 100 + idx,
                    "method": method,
                    "params": params,
                });
                session
                    .writer
                    .write_all(format!("{req}\n").as_bytes())
                    .await
                    .unwrap();
                session.writer.flush().await.unwrap();
                let line = session.lines.next_line().await.unwrap().unwrap();
                let reply: Value = serde_json::from_str(&line).unwrap();
                let err = &reply["error"];
                assert_eq!(err["data"]["code"], json!("run_moved"), "{method}: {reply}");
                assert_eq!(err["data"]["owner"], json!("worker-b"), "{method}: {reply}");
                assert_eq!(
                    err["data"]["advertise_url"],
                    json!("ws://127.0.0.1:9443"),
                    "{method}: {reply}"
                );
            }
            assert_eq!(
                executed.load(crate::sync::Ordering::SeqCst),
                0,
                "local streaming handlers must never execute for remote-owned Runs"
            );

            // Locally coordinated Run bypasses the router and executes locally.
            let local_coord = session
                .request("run.records", &json!({ "run_id": "run-coordinated-local" }))
                .await;
            assert_eq!(local_coord, json!({ "local": true }));

            // Streaming ops without top-level `run_id` stay unaffected.
            let page_on = session
                .request("page.on", &json!({ "page_id": "p-1" }))
                .await;
            assert_eq!(page_on, json!({ "local": true }));
            let dl_unscoped = session
                .request("test.save_as", &json!({ "download_id": "d-1" }))
                .await;
            assert_eq!(dl_unscoped, json!({ "local": true }));
            assert_eq!(executed.load(crate::sync::Ordering::SeqCst), 3);

            let SessionParts {
                client,
                runs,
                events,
                engine_ctx,
                engine_owner,
                lines,
                writer,
            } = session;
            drop((client, runs, events, engine_ctx, lines, writer));
            engine_owner.wait().await;
        });
    }

    #[test]
    fn extract_run_id_or_session_fast_resolves_run_id_and_falls_back_to_session_id() {
        use std::pin::Pin;

        use goodfetch_protocol::run::RunId;

        use super::{RunOfCall, extract_run_id_or_session_fast, extract_streaming_run_id_fast};

        struct StubSessionLookup;
        impl RunOfCall for StubSessionLookup {
            fn page_run<'a>(
                &'a self,
                _page_id: &'a str,
            ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
                Box::pin(std::future::ready(None))
            }

            fn session_run(&self, session_id: &str) -> Option<RunId> {
                session_id
                    .split_once('.')
                    .and_then(|(run, _)| RunId::parse(run).ok())
            }

            fn export_run(&self, export_id: &str) -> Option<RunId> {
                export_id
                    .rsplit_once(".export-")
                    .and_then(|(run, _)| RunId::parse(run).ok())
            }
        }

        let resolvers: Vec<Arc<dyn RunOfCall>> = vec![Arc::new(StubSessionLookup)];

        assert_eq!(
            extract_run_id_or_session_fast(
                Some(r#"{"run_id":"run-direct-1","session_id":"run-other.session-1"}"#),
                &resolvers,
            ),
            Some(RunId::parse("run-direct-1").unwrap()),
        );
        assert_eq!(
            extract_run_id_or_session_fast(
                Some(r#"{"session_id":"run-from-session-2.session-7","events":["page"]}"#),
                &resolvers,
            ),
            Some(RunId::parse("run-from-session-2").unwrap()),
        );
        assert_eq!(
            extract_run_id_or_session_fast(
                Some(r#"{"session_id":{"nested":[1,true,null]},"run_id":"run-after-non-string"}"#),
                &resolvers,
            ),
            Some(RunId::parse("run-after-non-string").unwrap()),
        );
        assert_eq!(
            extract_run_id_or_session_fast(
                Some(r#"{"run_id":42,"session_id":"run-after-bad-run.session-3"}"#),
                &resolvers,
            ),
            Some(RunId::parse("run-after-bad-run").unwrap()),
        );
        assert_eq!(
            extract_streaming_run_id_fast(
                Some(r#"{"run_id":null,"export_id":"run-from-export-9.export-1-abc"}"#),
                &resolvers,
            ),
            Some(RunId::parse("run-from-export-9").unwrap()),
        );
        assert_eq!(
            extract_run_id_or_session_fast(Some(r#"{"page_id":"page-1"}"#), &resolvers),
            None,
        );
        assert_eq!(extract_run_id_or_session_fast(None, &resolvers), None);
    }

    #[test]
    fn inject_trace_meta_leaves_malformed_non_object_meta_intact() {
        let context = goodfetch_protocol::jsonrpc::TraceContext {
            traceparent: Some("00-0123456789abcdef0123456789abcdef-0123456789abcdef-01".to_owned()),
            tracestate: None,
        };
        let forwarded =
            super::inject_trace_meta(Some(r#"{"_meta":"bad","run_id":"r1"}"#), &context);
        let parsed: Value = serde_json::from_str(&forwarded).unwrap();
        assert_eq!(parsed["_meta"], json!("bad"));
        assert_eq!(parsed["run_id"], json!("r1"));

        let valid = super::inject_trace_meta(
            Some(r#"{"_meta":{"form":"tool","acting_for_model":true},"run_id":"r1"}"#),
            &context,
        );
        let valid_parsed: Value = serde_json::from_str(&valid).unwrap();
        assert_eq!(valid_parsed["_meta"]["form"], json!("tool"));
        assert_eq!(valid_parsed["_meta"]["acting_for_model"], json!(true));
        assert_eq!(
            valid_parsed["_meta"]["traceparent"],
            json!("00-0123456789abcdef0123456789abcdef-0123456789abcdef-01")
        );
    }
}
