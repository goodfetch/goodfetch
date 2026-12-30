//! The Daemon's lifetime (ADRs 0024, 0036, 0078 and 0098): one engine of a
//! user's major that several Clients share, each Connection taken from its
//! listener and opened by a `hello` carrying its per-launch token, each
//! Client's Runs its own, stopped when that Client's Connection ends, but
//! for a CLI command's, which outlive it. It stops after
//! `daemon.idle_timeout` with no Client connected and no such Run live,
//! read on the `Clock`, unless it is kept alive (`--keep-alive`, a [`Held`]
//! Schedule, an installed service); it stops when `daemon.stop` asks; and when it is
//! not its major's pick, it hands over to the pick once it hosts no live
//! Run and no Client that holds it, or when it refuses a Client by Product
//! or version while idle, the refusal then telling that Client to wait for
//! the pick. Its state belongs to its loop, the one place it changes, as
//! the engine's transition table says (ADR 0128): a Connection asks the
//! loop to stop it or to hand over, on a bounded channel, and an end that
//! comes once another is decided changes nothing.
//!
//! A failed accept ends that one attempt: it is logged and the Daemon goes
//! on accepting, at once after a stream it had to drop, and waiting a
//! little longer before each new attempt while accepts keep failing, as
//! they do while the process has no descriptor left.
//! Only a listener closed for good ends the Daemon, as a listener failure,
//! once its Runs drained as on a requested drain, within the drain grace.
//! A panic in a part every Run shares ends it too (ADR 0148), once its
//! Runs drained the same way, or at once when its Run registry is what
//! panicked.
//!
//! Which executable is the pick, and what a handover takes on the machine
//! (the start lock, the runtime file), is the [`Succession`] its starter
//! gives it; [`files`] holds the machine's side: the runtime file, the
//! locks and the token.
//!
//! It answers `daemon.health` from the checks its ops listener's probes
//! make, and serves that listener when its starter opened one (ADR 0050);
//! it records its connected Clients and whether it drains in the runtime's
//! metrics.
//!
//! Size: one concern, the Daemon's loop and each end it comes to, which
//! share its state; the machine's side is in [`files`] and [`service`].

mod attached_live_view;
pub mod files;
mod program_tokens;
pub mod service;
pub mod setup;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{
    CALL_CANCELLED, CallCancelledDetails, CancelledBy, ClosedValue, PanicEnded, ProductVersion,
    Surface,
};
use goodfetch_protocol::daemon::{
    DaemonEndpoint, DaemonHealth, DaemonParams, DaemonSetupParams, DaemonSetupResult, DaemonState,
    DaemonStopping, HEALTH, NOT_A_DAEMON, NotADaemonDetails, SETUP, STATUS, STOP, SetupRefusal,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::accounts::{AccountsStore, NamedTokenGrant, NamedTokenLookup};
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::composition::{
    Answering, CallContext, Closing, DaemonDispatch, DaemonSide, Handler, Holding, TokenAcceptance,
};
use crate::endpoint::{Authorities, Exposure, same_token};
use crate::engine_context::EngineContext;
use crate::events::Events;
use crate::http_listener::{self, HttpListenerOptions};
use crate::live_view::LiveView;
use crate::mask::Redaction;
use crate::metrics::Metrics;
use crate::ops::{self, Health, Ops};
use crate::product::{Channel, Identity};
use crate::rpc::{self, Dispatch};
use crate::run_state::install::InstallDatabase;
use crate::runs::{ConnectionId, Draining, Runs};
use crate::sync::{AtomicBool, AtomicU64, Ordering};
use crate::tasks::{OwnerKind, TaskOwner};
use crate::transition::engine::{self as table, EngineEvent, EngineState, InvalidEngineTransition};
use crate::transport::{Connection, DaemonListener, TransportError};

use self::program_tokens::ProgramTokens;
use self::setup::{DaemonSetup, SetupConfig, setup_required_error};

/// How many ended Connections wait for the Daemon's loop to receive them
/// before the next one's task waits for room.
const ENDED_CONNECTIONS: usize = 16;

/// How many asks of its Connections (`daemon.stop`, a refusal's handover)
/// wait for the Daemon's loop before the next asker waits for room.
const ASKS: usize = 1;

/// Synthetic [`ConnectionId`] for internal daemon-side dispatch handles that
/// are not client connections (forwarded group calls and the HTTP listener).
const INTERNAL_CONNECTION_ID: ConnectionId = u64::MAX;

/// What a Daemon runs with beside its engine's [`Dependencies`](crate::Dependencies).
pub struct DaemonOptions {
    /// The per-launch token every `hello` must carry, from the OS
    /// generator ([`crate::endpoint::new_token`]).
    pub token: String,
    /// Where it listens, as its runtime file names it.
    pub endpoint: DaemonEndpoint,
    /// Its process ID.
    pub pid: u32,
    /// `daemon.idle_timeout`.
    pub idle_timeout: Duration,
    /// Whether it never stops idle: `--keep-alive`, or an installed service.
    pub keep_alive: bool,
    /// What keeps it from stopping idle while held, such as an enabled
    /// Schedule of the active major (area 10).
    pub holds: Holds,
    /// Which executable is its major's pick, and how it hands over.
    pub succession: Arc<dyn Succession>,
    /// How it drains: when its starter asks, as `daemon run` does on
    /// `SIGTERM` (ADR 0049), and once its listener is closed for good.
    pub drain: Drain,
    /// The install database it keeps every Run's run state in, in the
    /// per-install layout (`run_state.layout`, ADR 0002); none in the
    /// per-run layout.
    pub install: Option<InstallDatabase>,
    /// What it checks its health with, and its ops listener (ADR 0050).
    pub ops: Ops,
    /// Whether its listener also carries the protocol over WebSocket, as
    /// an Exposed Daemon's address does (ADR 0049): the names a handshake's
    /// `Host` may carry, and the certificate it serves TLS with, if it
    /// does; none for a Daemon on the machine.
    pub websocket: Option<Exposure>,
    /// Its Accounts store, opened once as it starts, when it has accounts
    /// (`accounts.enabled`, ADR 0149); none for a Daemon whose person is
    /// the OS user.
    pub accounts: Option<AccountsStore>,
    /// Where its Live view channels open (ADR 0031), as `live_view.enabled`
    /// was when it started; none while it is off.
    pub live_view: Option<LiveViewAt>,
    /// Its HTTP JSON-RPC listener (`POST /v1/rpc`, ADR 0027), when
    /// `http_listener.enabled` is on; none while it is off.
    pub http_listener: Option<HttpListenerOptions>,
}

/// Where a Daemon's Live view channels open: always a WebSocket on
/// `daemon.address`, with no listener of their own (ADR 0049's note of
/// 2026-11-01).
pub enum LiveViewAt {
    /// Its own listener at this address, which carries WebSocket: the
    /// foreground or an Exposed Daemon's.
    Listener(SocketAddr),
    /// `daemon.address`, which a machine's Daemon opens at loopback beside
    /// its socket for Live view channels alone, at this address.
    Address(DaemonListener, SocketAddr),
}

impl LiveViewAt {
    fn address(&self) -> SocketAddr {
        match self {
            Self::Listener(address) | Self::Address(_, address) => *address,
        }
    }
}

/// How a Daemon drains (ADR 0049): once `asked` is cancelled, or its
/// listener is closed for good, it takes no Run, stops each live Run at its
/// next safe point with a Checkpoint, resumable by its Run ID, and ends
/// once every one stopped or `grace` passed on its `Clock`, whichever comes
/// first; a Run that reached no safe point by then stays resumable from its
/// run file.
#[derive(Clone, Debug)]
pub struct Drain {
    /// Cancelled when the Daemon must drain, as `daemon run` asks on
    /// `SIGTERM`; none for a Daemon on the machine, which no starter asks.
    pub asked: Option<CancellationToken>,
    /// `daemon.drain_grace`.
    pub grace: Duration,
}

/// Which executable is the Daemon's major's pick, and what a handover takes
/// on the machine (ADR 0098). Both are blocking, and run on the tasks
/// module's blocking policy.
pub trait Succession: Send + Sync {
    /// Whether this Daemon is its major's pick now.
    fn is_pick(&self) -> bool;
    /// Begins the handover: takes what keeps a starter from racing it (the
    /// start lock) and unpublishes this Daemon (its runtime file), so the
    /// next Client to look waits for, or starts, the pick. What it answers
    /// lives until the Daemon's end, which hands it back.
    fn begin_handover(&self) -> Box<dyn Send>;
}

/// The caller chose this executable for the Daemon's whole lifetime,
/// as for a foreground Daemon or an in-process MCP server (ADR 0098).
pub struct NoHandover;

impl Succession for NoHandover {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

/// Why a Daemon stopped.
pub enum DaemonEnd {
    /// No Client was connected for `daemon.idle_timeout`.
    Idle,
    /// `daemon.stop` asked it to.
    Stopped,
    /// It handed over to its major's pick, which its caller now starts with
    /// what [`Succession::begin_handover`] answered.
    HandedOver(Box<dyn Send>),
    /// Its listener was closed for good, and it drained.
    ListenerFailed,
    /// It drained, as its starter asked.
    Drained,
    /// A part every Run shares panicked (ADR 0148): it drained, or, when
    /// its Runs' registry is what panicked, stopped at once.
    Panicked,
}

impl std::fmt::Debug for DaemonEnd {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Idle => "Idle",
            Self::Stopped => "Stopped",
            Self::HandedOver(_) => "HandedOver",
            Self::ListenerFailed => "ListenerFailed",
            Self::Drained => "Drained",
            Self::Panicked => "Panicked",
        })
    }
}

/// What keeps a Daemon from stopping idle while any [`Held`] lives: the
/// hook through which Schedules (area 10) keep it running.
#[derive(Clone, Debug)]
pub struct Holds(Arc<watch::Sender<u32>>);

impl Default for Holds {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(0)))
    }
}

impl Holds {
    /// No hold yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// A hold, which keeps the Daemon from stopping idle until it drops.
    #[must_use]
    pub fn hold(&self) -> Held {
        self.0.send_modify(|count| *count += 1);
        Held(Arc::clone(&self.0))
    }

    fn held(&self) -> bool {
        *self.0.borrow() > 0
    }

    fn subscribe(&self) -> watch::Receiver<u32> {
        self.0.subscribe()
    }
}

/// One hold on a Daemon.
#[derive(Debug)]
pub struct Held(Arc<watch::Sender<u32>>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
    }
}

/// What the engine gives the Daemon to serve its Connections with.
pub(crate) struct Serving {
    pub(crate) dispatch: Arc<Dispatch>,
    pub(crate) runs: Runs,
    pub(crate) events: Events,
    /// What the engine gives every call and listener, its clock among
    /// them.
    pub(crate) engine: EngineContext,
    /// The runtime's metrics.
    pub(crate) metrics: Metrics,
    /// One-time setup configuration for an Exposed Daemon, if any (ADR 0049).
    pub(crate) setup: Option<SetupConfig>,
}

/// The Clients connected now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Presence {
    /// Every connected Client, as `daemon.status` counts them.
    clients: u32,
    /// Those that hold off the idle stop and a handover to the major's
    /// pick.
    holding: u32,
    /// Monotonic count of holding Clients opened so far, so `wait_until_idle`
    /// resets `daemon.idle_timeout` even if a short-lived Client opens and
    /// closes between two `watch` polls while unauthenticated `opening`
    /// traffic never resets the idle deadline.
    activity: u64,
    /// Main-listener Connections accepted and still completing their `hello`
    /// (bounded by `timeout.hello`), so `EngineEvent::Idle` cannot race ahead
    /// of `accept_open` and kill a newly opened Client mid-RPC.
    opening: u32,
    /// Set atomically once the Daemon's loop commits to stopping for idle
    /// while no Client, opening Connection, hold, or outliving Run is active.
    idle_stopping: bool,
}

impl Presence {
    /// What one Client counts toward each figure. A Kennel that only
    /// observes holds nothing off (ADR 0141).
    fn of_one(holding: Holding) -> Self {
        Self {
            clients: 1,
            holding: u32::from(holding == Holding::Holds),
            activity: 0,
            opening: 0,
            idle_stopping: false,
        }
    }

    fn add(&mut self, one: Self) {
        self.clients += one.clients;
        self.holding += one.holding;
        if one.holding > 0 {
            self.activity = self.activity.wrapping_add(1);
        }
    }

    fn remove(&mut self, one: Self) {
        self.clients = self.clients.saturating_sub(one.clients);
        self.holding = self.holding.saturating_sub(one.holding);
    }
}

/// What a Connection asks of the Daemon's loop.
enum Ask {
    /// `daemon.stop`, from this Connection, closing the others with this
    /// error for their calls in flight.
    Stop(ConnectionId, CallError),
    /// A refusal by Product or version on this Connection: whether the
    /// Daemon hands over to its major's pick on it, which it has then
    /// begun.
    HandOver(ConnectionId, oneshot::Sender<bool>),
}

/// Why the Daemon's loop ends.
enum Ending {
    /// `daemon.stop`, from this Connection, closing the others with this
    /// error for their calls in flight.
    Stop(ConnectionId, CallError),
    /// A handover, which [`Succession::begin_handover`] began, decided on
    /// a refusal on this Connection, if one asked it.
    HandOver(Box<dyn Send>, Option<ConnectionId>),
}

/// The Daemon's state that each of its Connections reaches.
struct Shared {
    identity: Arc<Identity>,
    token: Arc<str>,
    endpoint: DaemonEndpoint,
    pid: u32,
    idle_timeout: Duration,
    keep_alive: bool,
    holds: Holds,
    /// One hold for each Connection whose live Runs outlive it, until
    /// they end; not the kept-alive `daemon status` shows, which those
    /// Runs show as live.
    runs_held: Holds,
    succession: Arc<dyn Succession>,
    websocket: Option<Arc<Exposure>>,
    accounts: Option<Arc<AccountsStore>>,
    live_view: LiveView,
    /// Where its Live view channels open, if they do.
    live_view_at: Option<SocketAddr>,
    /// Where its HTTP JSON-RPC listener listens, if enabled.
    http_listener_at: Option<SocketAddr>,
    /// What the engine gives every call, its settings among them.
    engine: EngineContext,
    presence: watch::Sender<Presence>,
    runs: Runs,
    health: Health,
    metrics: Metrics,
    blocking: TaskOwner,
    /// What the Connections ask of the Daemon's loop.
    asks: mpsc::Sender<Ask>,
    /// Where the Daemon is, as its loop, which alone changes it, last
    /// said.
    state: watch::Receiver<EngineState>,
    /// One-time setup gate for an Exposed Daemon, if any (ADR 0049).
    setup: Option<DaemonSetup>,
    /// Live program tokens declared in `daemon.program_tokens` (ADR 0049).
    program_tokens: ProgramTokens,
}

/// Live-view runtime and bound listener addresses attached to [`Shared`].
struct SharedListeners {
    live_view: LiveView,
    live_view_at: Option<SocketAddr>,
    http_listener_at: Option<SocketAddr>,
}

impl SharedListeners {
    fn new(
        live_view: LiveView,
        live_view_at: Option<SocketAddr>,
        http_listener_at: Option<SocketAddr>,
    ) -> Self {
        Self {
            live_view,
            live_view_at,
            http_listener_at,
        }
    }
}

impl Shared {
    fn new(
        serving: &Serving,
        options: DaemonOptions,
        blocking: TaskOwner,
        asks: mpsc::Sender<Ask>,
        state: watch::Receiver<EngineState>,
        listeners: SharedListeners,
    ) -> Self {
        let health = Health::new(
            serving.runs.clone(),
            options.ops.browsers,
            Arc::new(blocking.child()),
            serving.engine.clone(),
        );
        let setup = serving.setup.clone().map(|config| {
            DaemonSetup::open(
                config,
                serving.engine.clock(),
                serving.engine.audit().clone(),
                blocking.child(),
                serving.dispatch.masks.for_run(Redaction::On),
            )
        });
        let per_major = serving
            .engine
            .home()
            .per_major(&serving.dispatch.identity.product_version);
        let program_tokens = ProgramTokens::new(
            &per_major,
            serving.engine.clone(),
            blocking.child(),
            serving.dispatch.masks.for_run(Redaction::On),
        );
        Self {
            identity: Arc::clone(&serving.dispatch.identity),
            token: Arc::from(options.token),
            endpoint: options.endpoint,
            pid: options.pid,
            idle_timeout: options.idle_timeout,
            keep_alive: options.keep_alive,
            holds: options.holds,
            runs_held: Holds::new(),
            succession: options.succession,
            websocket: options.websocket.map(Arc::new),
            accounts: options.accounts.map(Arc::new),
            live_view: listeners.live_view,
            live_view_at: listeners.live_view_at,
            http_listener_at: listeners.http_listener_at,
            engine: serving.engine.clone(),
            presence: watch::Sender::new(Presence::default()),
            runs: serving.runs.clone(),
            health,
            metrics: serving.metrics.clone(),
            blocking,
            asks,
            state,
            setup,
            program_tokens,
        }
    }

    fn kept_alive(&self) -> bool {
        self.keep_alive || self.holds.held()
    }

    fn live_view_url(&self) -> Option<String> {
        let at = self.live_view_at?;
        let (scheme, host) = match &self.websocket {
            Some(exposure) => {
                let scheme = match exposure.termination {
                    crate::endpoint::Termination::Plain => "ws",
                    crate::endpoint::Termination::Tls(_)
                    | crate::endpoint::Termination::Upstream(_) => "wss",
                };
                let host = exposure.authorities.advertised(at);
                (scheme, host)
            }
            None => ("ws", at.to_string()),
        };
        Some(format!(
            "{scheme}://{host}{}",
            goodfetch_protocol::live_view::CHANNEL_PATH
        ))
    }

    async fn authenticates(&self, token: &str, exposed: bool) -> TokenAcceptance {
        if same_token(token, &self.token) {
            return TokenAcceptance::Program;
        }
        if exposed {
            if self.program_tokens.authenticates(token).await {
                return TokenAcceptance::Program;
            }
            if let Some(setup) = &self.setup
                && setup.accepts_setup_code_at_hello(token)
            {
                return TokenAcceptance::SetupOnly;
            }
        }
        if let Some(accounts) = &self.accounts {
            let lookup = Arc::clone(accounts);
            let candidate = secrecy::SecretString::from(token.to_owned());
            let found = self
                .blocking
                .blocking(move || lookup.named_token_record(NamedTokenLookup::Secret(&candidate)))
                .await;
            if let Ok(Some(record)) = found
                && !record.revoked
            {
                return TokenAcceptance::NamedToken(NamedTokenGrant {
                    name: Arc::from(record.name),
                    scope: record.scope,
                    revocations: accounts.revocations(),
                });
            }
        }
        TokenAcceptance::Rejected
    }

    fn requires_setup(&self) -> bool {
        self.setup.as_ref().is_some_and(DaemonSetup::requires_setup)
    }

    async fn complete_setup(
        &self,
        code: &str,
        surface: Surface,
    ) -> Result<DaemonSetupResult, CallError> {
        let Some(setup) = &self.setup else {
            return Err(setup_required_error(
                SetupRefusal::AlreadyCompleted,
                "this Daemon does not require one-time setup",
            ));
        };
        setup.complete(code, surface).await
    }

    /// Whether no Client that holds off a handover is connected and no Run
    /// is live.
    async fn nothing_holds_off_a_handover(&self) -> bool {
        self.presence.borrow().holding == 0 && self.runs.live_count().await == 0
    }

    /// Hands over when this Daemon, in `state`, is idle but for Kennels
    /// that only observe, and is not its major's pick: what the handover
    /// began with, which ends the Daemon's loop, whose step this is.
    async fn hand_over_if_not_the_pick(
        &self,
        state: &watch::Sender<EngineState>,
    ) -> Option<Box<dyn Send>> {
        if !self.nothing_holds_off_a_handover().await {
            return None;
        }
        self.hand_over_unless_the_pick(state).await
    }

    /// Hands over when this Daemon, in `state`, found the Run index raised
    /// past itself and has no live Run, whatever Clients are connected
    /// (ADR 0098): it takes no new Run, so only its major's pick serves
    /// them. What the handover began with, as
    /// [`Self::hand_over_if_not_the_pick`].
    async fn hand_over_if_locked_out(
        &self,
        state: &watch::Sender<EngineState>,
        lockout: &Lockout,
    ) -> Option<Box<dyn Send>> {
        if !lockout.with_no_live_run() {
            return None;
        }
        self.hand_over_unless_the_pick(state).await
    }

    /// Hands over when this Daemon, in `state`, is not its major's pick.
    async fn hand_over_unless_the_pick(
        &self,
        state: &watch::Sender<EngineState>,
    ) -> Option<Box<dyn Send>> {
        let succession = Arc::clone(&self.succession);
        if self.blocking.blocking(move || succession.is_pick()).await {
            return None;
        }
        match transition(state, EngineEvent::HandOver) {
            Ok(EngineState::HandingOver) => {}
            // A draining or stopping Daemon hands nothing over.
            Ok(
                EngineState::Attached
                | EngineState::Serving
                | EngineState::Draining
                | EngineState::Stopping,
            )
            | Err(_) => return None,
        }
        let succession = Arc::clone(&self.succession);
        Some(
            self.blocking
                .blocking(move || succession.begin_handover())
                .await,
        )
    }

    fn connection_side(
        self: &Arc<Self>,
        connection: ConnectionId,
        closing: Closing,
        opening: Option<Arc<AtomicBool>>,
    ) -> Arc<dyn DaemonSide> {
        Arc::new(ConnectionSide {
            shared: Arc::clone(self),
            connection,
            closing,
            token: Arc::clone(&self.token),
            live_view: self.live_view.clone(),
            opening,
        })
    }

    fn daemon_dispatch(self: &Arc<Self>) -> Arc<DaemonDispatch> {
        Arc::new(DaemonDispatch {
            side: self.connection_side(INTERNAL_CONNECTION_ID, Closing::default(), None),
            exposed: self.websocket.is_some(),
        })
    }

    fn begin_opening(self: &Arc<Self>) -> OpeningGuard {
        self.presence.send_modify(|presence| {
            presence.opening += 1;
        });
        OpeningGuard {
            shared: Arc::clone(self),
            active: Arc::new(AtomicBool::new(true)),
        }
    }

    fn end_opening(&self, active: &AtomicBool) {
        if active.swap(false, Ordering::AcqRel) {
            self.presence.send_modify(|presence| {
                presence.opening = presence.opening.saturating_sub(1);
            });
        }
    }

    fn try_begin_idle_stop(&self) -> bool {
        if self.keep_alive || *self.state.borrow() != EngineState::Serving {
            return false;
        }
        let mut won = false;
        self.presence.send_if_modified(|presence| {
            if presence.holding == 0
                && presence.opening == 0
                && !self.holds.held()
                && !self.runs_held.held()
            {
                presence.idle_stopping = true;
                won = true;
                true
            } else {
                false
            }
        });
        won
    }

    fn open_client(
        &self,
        surface: Surface,
        holding: Holding,
        opening: Option<&AtomicBool>,
        closing: &Closing,
    ) -> Box<dyn Send + Sync> {
        let was_opening = opening.is_some_and(|flag| flag.swap(false, Ordering::AcqRel));
        let counted = Presence::of_one(holding);
        let mut rejected = false;
        self.presence.send_modify(|presence| {
            if was_opening {
                presence.opening = presence.opening.saturating_sub(1);
            }
            if presence.idle_stopping
                || *self.state.borrow() == EngineState::Stopping
                || closing.error().is_some()
            {
                rejected = true;
            } else {
                presence.add(counted);
            }
        });
        if rejected {
            closing.close(connection_closed(
                CancelledBy::Client,
                None,
                "the Daemon stopped before `hello` could complete",
            ));
            return Box::new(());
        }
        self.metrics.clients(surface, 1);
        Box::new(Opened {
            presence: self.presence.clone(),
            metrics: self.metrics.clone(),
            surface,
            counted,
        })
    }

    async fn request_handover(&self, connection: ConnectionId) -> bool {
        let (answer, answered) = oneshot::channel();
        let asked = Ask::HandOver(connection, answer);
        if self.asks.send(asked).await.is_ok()
            && let Ok(began) = answered.await
        {
            return began;
        }
        // The loop decides nothing more: a handover it decided goes
        // on, and the Client waits for it too.
        *self.state.borrow() == EngineState::HandingOver
    }

    async fn status(&self) -> DaemonState {
        let presence = *self.presence.borrow();
        // Turned off since the Daemon started, its listener opens no
        // channel, as each channel reads the setting again.
        let live_view = match self.live_view_at {
            Some(at) if crate::live_view::enabled(self.engine.settings()).await => Some(at),
            _ => None,
        };
        DaemonState {
            product: self.identity.product,
            product_version: self.identity.product_version.clone(),
            pid: self.pid,
            endpoint: self.endpoint.clone(),
            clients: presence.clients,
            live_runs: count(self.runs.live_count().await),
            kept_alive: self.kept_alive(),
            idle_timeout: u64::try_from(self.idle_timeout.as_millis()).unwrap_or(u64::MAX),
            accounts: self.accounts.is_some(),
            heap: crate::heap::live(),
            live_view,
            http_listener: self.http_listener_at,
        }
    }

    async fn check_health(&self) -> DaemonHealth {
        self.health.check().await
    }

    async fn request_stop(&self, connection: ConnectionId, closing: CallError) -> DaemonStopping {
        let live_runs = count(self.runs.live_count().await);
        // Once the loop decides nothing more, the Daemon ends anyway.
        let _ = self.asks.send(Ask::Stop(connection, closing)).await;
        DaemonStopping { live_runs }
    }

    /// Records in the Audit log, when the Daemon is exposed behind TLS
    /// terminated upstream, that choice (ADR 0049).
    async fn record_termination(&self, serving: &Serving) {
        if let Some(exposure) = &self.websocket {
            let address = self.endpoint.to_string();
            exposure
                .record_upstream(serving.engine.audit(), address, serving.engine.now())
                .await;
        }
    }

    /// Serves the ops endpoint on `ops` when its starter opened one (ADR 0050),
    /// a task of `owner`'s.
    fn serve_ops(&self, ops: Option<ops::OpsOptions>, serving: &Serving, owner: &TaskOwner) {
        if let Some(ops) = ops {
            let (health, engine) = (self.health.clone(), serving.engine.clone());
            owner.spawn(ops::serve(ops, health, owner.part("ops endpoint"), engine));
        }
    }

    fn hold_outliving_run(&self) -> Held {
        self.runs_held.hold()
    }

    fn access_for(&self, door: Door, side: Arc<dyn DaemonSide>) -> rpc::Access {
        match (door, &self.websocket) {
            (Door::LiveView(authorities), _) => rpc::Access::LiveView(side, authorities),
            (Door::Listener, Some(exposure)) => rpc::Access::Exposed(side, Arc::clone(exposure)),
            (Door::Listener, None) => rpc::Access::Daemon(side),
        }
    }

    fn lockout(&self) -> Lockout {
        Lockout::of(&self.runs)
    }

    async fn stop_tasks(&self) {
        self.live_view.stop().await;
        self.blocking.stop().await;
    }

    fn cancel_blocking(&self) -> usize {
        self.blocking.cancel();
        self.blocking.running()
    }

    /// Resolves once no Client that holds off the idle stop has been connected
    /// (none but Kennels that only observe), and nothing has kept the Daemon
    /// alive, neither a hold nor a live Run that outlived the CLI command that
    /// started it, for `daemon.idle_timeout` on `clock`; never when it is kept
    /// alive by `--keep-alive` or a service.
    async fn wait_until_idle(&self, clock: Clock) {
        if self.keep_alive {
            return std::future::pending().await;
        }
        let mut presence = self.presence.subscribe();
        let mut holds = self.holds.subscribe();
        let mut runs_held = self.runs_held.subscribe();
        let mut last_activity = presence.borrow().activity;
        let mut deadline: Option<Instant> = None;
        loop {
            let current = *presence.borrow_and_update();
            let hold_changed =
                holds.has_changed().unwrap_or(false) || runs_held.has_changed().unwrap_or(false);
            let held = *holds.borrow_and_update() + *runs_held.borrow_and_update();
            if current.activity != last_activity || hold_changed {
                last_activity = current.activity;
                deadline = None;
            }
            if current.holding > 0 || held > 0 {
                deadline = None;
                tokio::select! {
                    biased;
                    _ = presence.changed() => {}
                    _ = holds.changed() => {}
                    _ = runs_held.changed() => {}
                }
            } else {
                let until = *deadline.get_or_insert_with(|| {
                    crate::waits::saturating_deadline(clock.now(), self.idle_timeout)
                });
                if current.opening > 0 {
                    tokio::select! {
                        biased;
                        _ = presence.changed() => {}
                        _ = holds.changed() => { deadline = None; }
                        _ = runs_held.changed() => { deadline = None; }
                    }
                } else if clock.now() >= until {
                    return;
                } else {
                    tokio::select! {
                        biased;
                        _ = presence.changed() => {}
                        _ = holds.changed() => { deadline = None; }
                        _ = runs_held.changed() => { deadline = None; }
                        () = clock.sleep_until(until) => return,
                    }
                }
            }
        }
    }
}

/// What a Daemon locked out of the Run index watches to hand over once it
/// has no live Run: its count of live Runs and whether it is locked out.
struct Lockout {
    live: watch::Receiver<usize>,
    locked_out: watch::Receiver<bool>,
}

impl Lockout {
    fn of(runs: &Runs) -> Self {
        Self {
            live: runs.live_changes(),
            locked_out: runs.locked_out_of_the_index(),
        }
    }

    /// Once either changes; never once neither can.
    async fn changed(&mut self) {
        tokio::select! {
            Ok(()) = self.live.changed() => {}
            Ok(()) = self.locked_out.changed() => {}
            else => std::future::pending().await,
        }
    }

    /// Whether the Daemon is locked out and has no live Run.
    fn with_no_live_run(&self) -> bool {
        *self.locked_out.borrow() && *self.live.borrow() == 0
    }
}

/// Applies `event` to the Daemon's `state`, as the engine's table says:
/// its next state, or why it is refused, logged when only a bug causes it.
/// Only the Daemon's loop holds `state`.
fn transition(
    state: &watch::Sender<EngineState>,
    event: EngineEvent,
) -> Result<EngineState, InvalidEngineTransition> {
    let from = *state.borrow();
    let next = table::engine(from, event).map_err(InvalidEngineTransition::logged)?;
    tracing::debug!(
        target: "goodfetch::transition",
        machine = "engine",
        from = ?from,
        event = ?event,
        to = ?next,
        "engine transition"
    );
    state.send_replace(next);
    Ok(next)
}

/// One Connection's view of the Daemon.
struct ConnectionSide {
    shared: Arc<Shared>,
    connection: ConnectionId,
    closing: Closing,
    token: Arc<str>,
    live_view: LiveView,
    opening: Option<Arc<AtomicBool>>,
}

/// Releases an accepted Connection's pre-`hello` hold if it closes or is
/// cancelled before transitioning to an opened Client or Live view channel.
struct OpeningGuard {
    shared: Arc<Shared>,
    active: Arc<AtomicBool>,
}

impl Drop for OpeningGuard {
    fn drop(&mut self) {
        self.shared.end_opening(&self.active);
    }
}

/// A Client counted while it is open.
struct Opened {
    presence: watch::Sender<Presence>,
    metrics: Metrics,
    surface: Surface,
    counted: Presence,
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.metrics.clients(self.surface, -1);
        self.presence
            .send_modify(|presence| presence.remove(self.counted));
    }
}

impl DaemonSide for ConnectionSide {
    fn token(&self) -> &str {
        &self.token
    }

    fn authenticates(&self, token: &str, exposed: bool) -> Answering<'_, TokenAcceptance> {
        let token = token.to_owned();
        Box::pin(async move { self.shared.authenticates(&token, exposed).await })
    }

    fn requires_setup(&self) -> bool {
        self.shared.requires_setup()
    }

    fn complete_setup(
        &self,
        code: String,
        surface: Surface,
    ) -> Answering<'_, Result<DaemonSetupResult, CallError>> {
        Box::pin(async move { self.shared.complete_setup(&code, surface).await })
    }

    fn closing(&self) -> &Closing {
        &self.closing
    }

    fn opened(&self, surface: Surface, holding: Holding) -> Box<dyn Send + Sync> {
        self.shared
            .open_client(surface, holding, self.opening.as_deref(), &self.closing)
    }

    fn refusing(&self) -> Answering<'_, bool> {
        Box::pin(self.shared.request_handover(self.connection))
    }

    fn status(&self) -> Answering<'_, DaemonState> {
        Box::pin(self.shared.status())
    }

    fn health(&self) -> Answering<'_, DaemonHealth> {
        Box::pin(self.shared.check_health())
    }

    fn stop(&self, closing: CallError) -> Answering<'_, DaemonStopping> {
        Box::pin(self.shared.request_stop(self.connection, closing))
    }

    fn live_view(&self) -> LiveView {
        if let Some(opening) = &self.opening {
            self.shared.end_opening(opening);
        }
        self.live_view.clone()
    }

    fn live_view_url(&self) -> Option<String> {
        self.shared.live_view_url()
    }

    fn serves_accounts(&self) -> bool {
        self.shared.accounts.is_some()
    }
}

fn count(live: usize) -> u32 {
    u32::try_from(live).unwrap_or(u32::MAX)
}

/// Serves the HTTP JSON-RPC listener when its starter enabled one (ADR 0027),
/// a task of `owner`'s.
fn serve_http_listener(
    options: Option<HttpListenerOptions>,
    serving: &Serving,
    shared: &Arc<Shared>,
    next_connection_id: &Arc<AtomicU64>,
    opened: mpsc::Sender<(ConnectionId, Closing)>,
    ended: mpsc::Sender<ConnectionId>,
    owner: &TaskOwner,
) {
    let Some(options) = options else {
        return;
    };
    let daemon = shared.connection_side(INTERNAL_CONNECTION_ID, Closing::default(), None);
    let shared_for_connection = Arc::clone(shared);
    let open_connection: Arc<dyn Fn(ConnectionId, Closing) -> Arc<dyn DaemonSide> + Send + Sync> =
        Arc::new(move |connection, closing| {
            shared_for_connection.connection_side(connection, closing, None)
        });
    let shared_for_hold = Arc::clone(shared);
    let context = http_listener::DaemonContext {
        dispatch: Arc::clone(&serving.dispatch),
        runs: serving.runs.clone(),
        events: serving.events.clone(),
        engine: serving.engine.clone(),
        daemon,
        open_connection,
        opened,
        ended,
        next_connection_id: Arc::clone(next_connection_id),
        hold_outliving: Arc::new(move || Box::new(shared_for_hold.hold_outliving_run())),
    };
    owner.spawn(http_listener::serve(
        options,
        context,
        owner.part("HTTP listener"),
    ));
}

async fn start_auxiliaries(
    auxiliaries: (Option<ops::OpsOptions>, Option<HttpListenerOptions>),
    serving: &Serving,
    shared: &Arc<Shared>,
    next_connection_id: &Arc<AtomicU64>,
    ended: mpsc::Sender<ConnectionId>,
    owner: &TaskOwner,
) -> mpsc::Receiver<(ConnectionId, Closing)> {
    let (ops, http_listener) = auxiliaries;
    serving.metrics.draining(false);
    shared.record_termination(serving).await;
    if let Some(http) = &http_listener {
        let scheme = match &http.exposure.termination {
            crate::endpoint::Termination::Tls(_) | crate::endpoint::Termination::Upstream(_) => {
                "https"
            }
            crate::endpoint::Termination::Plain => "http",
        };
        let authority = http.exposure.authorities.advertised(http.bound);
        serving
            .engine
            .set_http_listener_origin(format!("{scheme}://{authority}"));
        http.exposure
            .record_upstream(
                serving.engine.audit(),
                http.bound.to_string(),
                serving.engine.now(),
            )
            .await;
    }
    shared.serve_ops(ops, serving, owner);
    owner.spawn(crate::notification::run_cookie_expiry_monitor(
        serving.engine.clone(),
        serving.dispatch.identity.product,
        owner.token().clone(),
    ));
    let (http_opened, http_opened_rx) = mpsc::channel::<(ConnectionId, Closing)>(64);
    serve_http_listener(
        http_listener,
        serving,
        shared,
        next_connection_id,
        http_opened,
        ended,
        owner,
    );
    http_opened_rx
}

async fn drain_if_entered(
    serving: &Serving,
    state: &watch::Sender<EngineState>,
    event: EngineEvent,
    grace: Duration,
    asked_of_the_loop: &mut mpsc::Receiver<Ask>,
) -> Option<Instant> {
    if !matches!(transition(state, event), Ok(EngineState::Draining)) {
        return None;
    }
    decide_no_more(asked_of_the_loop);
    Some(
        drain_runs(serving, state, grace, |effects_by| {
            serving.runs.drain(effects_by)
        })
        .await,
    )
}

/// Atomically confirms the Daemon is still idle and transitions it to
/// `EngineState::Stopping`; returns `false` if activity resumed in the race
/// window so the caller resets its idle wait.
fn enter_idle_stop(
    shared: &Shared,
    state: &watch::Sender<EngineState>,
    asked_of_the_loop: &mut mpsc::Receiver<Ask>,
) -> bool {
    if !shared.try_begin_idle_stop() {
        return false;
    }
    let _ = transition(state, EngineEvent::Idle);
    decide_no_more(asked_of_the_loop);
    true
}

/// Serves every Connection of `listener` until the Daemon stops, its tasks
/// those of children of `owner`.
pub(crate) async fn serve(
    serving: Serving,
    listener: DaemonListener,
    mut options: DaemonOptions,
    owner: &TaskOwner,
) -> DaemonEnd {
    let Drain { asked, grace } = options.drain.clone();
    let auxiliaries = (options.ops.listener.take(), options.http_listener.take());
    let http_listener_at = auxiliaries.1.as_ref().map(|options| options.bound);
    let asked = drain_asked(asked);
    tokio::pin!(asked);
    let (asks, mut asked_of_the_loop) = mpsc::channel(ASKS);
    // Where the Daemon is: only this loop changes it, and a handover is
    // one of its steps, so at most one begins.
    let (state, seen) = watch::channel(EngineState::Serving);
    let clock = serving.engine.clock();
    let (live_view, live_view_at, mut live_view_accepts) =
        live_view_of(&serving, owner, clock, options.live_view.take());
    let shared = Arc::new(Shared::new(
        &serving,
        options,
        owner.part("Daemon's shared state"),
        asks,
        seen,
        SharedListeners::new(live_view, live_view_at, http_listener_at),
    ));
    wire_live_view_bridges(&serving, &shared, clock);
    serving
        .engine
        .set_daemon_dispatch(Some(shared.daemon_dispatch()));
    let next = Arc::new(AtomicU64::new(0));
    let (ended, mut endings_of_connections) = mpsc::channel::<ConnectionId>(ENDED_CONNECTIONS);
    let mut http_opened_rx =
        start_auxiliaries(auxiliaries, &serving, &shared, &next, ended.clone(), owner).await;
    let connections_owner = owner.part("Daemon's listener");
    let mut open: BTreeMap<ConnectionId, Closing> = BTreeMap::new();
    let idle = shared.wait_until_idle(clock);
    tokio::pin!(idle);
    let mut accepts =
        Accepts::new(listener, clock).with_settings(serving.engine.settings().clone());
    let (mut drain_asked, mut panic_told) = (false, false);
    let mut panicked = std::pin::pin!(owner.panicked());
    let mut lockout = shared.lockout();
    let end = loop {
        tokio::select! {
            biased;
            Some((id, closing)) = http_opened_rx.recv() => { open.insert(id, closing); }
            Some(ask) = asked_of_the_loop.recv() => {
                if let Some(ending) = decide(ask, &shared, &state).await { break ending; }
            }
            Some(connection) = endings_of_connections.recv() => {
                let _ = transition(&state, EngineEvent::ClientLost);
                open.remove(&connection);
                if let Some(begun) = shared.hand_over_if_not_the_pick(&state).await {
                    break Ending::HandOver(begun, None);
                }
            }
            () = lockout.changed() => {
                if let Some(begun) = shared.hand_over_if_locked_out(&state, &lockout).await {
                    break Ending::HandOver(begun, None);
                }
            }
            () = &mut idle => {
                if enter_idle_stop(&shared, &state, &mut asked_of_the_loop) {
                    drop((accepts, live_view_accepts));
                    return finish(DaemonEnd::Idle, &connections_owner, &shared).await;
                }
                idle.set(shared.wait_until_idle(clock));
            }
            () = &mut asked, if !drain_asked => {
                drain_asked = true;
                // A drain once a handover is decided changes nothing.
                if let Ok(EngineState::Draining) = transition(&state, EngineEvent::Drain) {
                    decide_no_more(&mut asked_of_the_loop);
                    let until = drain_for_signal(&serving, &state, grace).await;
                    drop((accepts, live_view_accepts));
                    return finish_by(DaemonEnd::Drained, &connections_owner, &shared, clock, until).await;
                }
            }
            () = &mut panicked, if !panic_told => {
                panic_told = true;
                if let Some(until) = stopped_on_panic(&serving, owner, &state, grace, &mut asked_of_the_loop).await {
                    drop((accepts, live_view_accepts));
                    return finish_by(DaemonEnd::Panicked, &connections_owner, &shared, clock, until).await;
                }
            }
            accepted = accepts.next() => match accepted {
                Ok(connection) => admit(&mut open, &next, |id| serve_connection(&serving, &shared, &connections_owner, connection, id, ended.clone(), Door::Listener)),
                Err(NoMoreConnections::DialersGone) => {}
                Err(NoMoreConnections::ListenerClosed(error)) => {
                    tracing::error!(%error, "the Daemon's listener is closed: it drains its runs and stops");
                    if let Some(until) = drain_if_entered(&serving, &state, EngineEvent::ListenerFailed, grace, &mut asked_of_the_loop).await {
                        drop((accepts, live_view_accepts));
                        return finish_by(DaemonEnd::ListenerFailed, &connections_owner, &shared, clock, until).await;
                    }
                }
            },
            (connection, door) = next_live_view(&mut live_view_accepts) => admit(&mut open, &next, |id| serve_connection(&serving, &shared, &connections_owner, connection, id, ended.clone(), door)),
        }
    };
    decide_no_more(&mut asked_of_the_loop);
    drop((accepts, live_view_accepts));
    let stop_grace = serving.engine.waits().await.daemon_stop_grace;
    let end = closed_for(end, &open, &mut endings_of_connections, clock, stop_grace).await;
    finish(end, &connections_owner, &shared).await
}

fn wire_live_view_bridges(serving: &Serving, shared: &Shared, clock: Clock) {
    let runs_held = shared.runs_held.clone();
    shared
        .live_view
        .grants()
        .set_idle_hold(Arc::new(move || Box::new(runs_held.hold())));
    serving.engine.set_attached_live_view_router(Some(Arc::new(
        attached_live_view::AttachedLiveView::new(
            serving.runs.clone(),
            Arc::clone(&serving.dispatch.identity),
            clock,
            serving.engine.settings().clone(),
            crate::tasks::TaskStarter::clone(shared.live_view.owner()),
        ),
    )));
}

/// Once `asked` asks the Daemon to drain; never without it.
async fn drain_asked(asked: Option<CancellationToken>) {
    match asked {
        Some(asked) => asked.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Drains live Runs for a `SIGTERM`/signal drain and, when the drain classifies
/// as a `StatefulSet` scale-down removal, hands off eligible Checkpoints before
/// the drain grace expires (ADR 0055).
async fn drain_for_signal(
    serving: &Serving,
    state: &watch::Sender<EngineState>,
    grace: Duration,
) -> Instant {
    let until = drain_runs(serving, state, grace, |effects_by| {
        serving.runs.drain(effects_by)
    })
    .await;
    if let Some(router) = serving.engine.group_router() {
        router.handoff_after_drain(until).await;
    }
    until
}

/// The Daemon's end for `ending`, once the Connections in `open` it closes
/// for it, all but the one that asked, have closed: told on `ended`, each
/// within its time on `clock`.
async fn closed_for(
    ending: Ending,
    open: &BTreeMap<ConnectionId, Closing>,
    ended: &mut mpsc::Receiver<ConnectionId>,
    clock: Clock,
    stop_grace: Duration,
) -> DaemonEnd {
    match ending {
        Ending::HandOver(begun, asking) => {
            // The refused Client that asked reads its refusal, which tells
            // it to wait for the pick, before its Connection closes.
            if let Some(asking) = asking {
                let closing = connection_closed(
                    CancelledBy::Client,
                    None,
                    "the Daemon handed over to its major's pick on another Client's refused `hello`, closing the call's Connection",
                );
                close_all_but(open, asking, &closing, ended, clock, stop_grace).await;
            }
            DaemonEnd::HandedOver(begun)
        }
        Ending::Stop(asking, closing) => {
            close_all_but(open, asking, &closing, ended, clock, stop_grace).await;
            DaemonEnd::Stopped
        }
    }
}

/// `call_cancelled` for a call in flight on a Connection the Daemon closes
/// on the ask of another Client, `by`, which acts for `person` when known
/// (ADR 0113).
fn connection_closed(by: CancelledBy, person: Option<String>, message: &str) -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        message,
        &CallCancelledDetails {
            by,
            closed: Some(ClosedValue::Connection),
            person,
        },
    )
}

/// What `daemon.stop` closes the Daemon's other Connections with: a
/// person's Client stops it for the person it acts for (ADR 0031), any
/// other Client, a remote one claiming a person's surface too (ADR 0149),
/// as a Client.
fn closed_by_stop(context: &CallContext) -> CallError {
    let (by, person) = if context.answers_as_a_person() {
        (CancelledBy::Person, Some(context.person()))
    } else {
        (CancelledBy::Client, None)
    };
    connection_closed(
        by,
        person,
        "another Client stopped the Daemon, closing the call's Connection",
    )
}

/// What a panic in a part every Run shares under `owner` does to the
/// Daemon in `state`, as a step of its loop (ADR 0148): it logs the part
/// and counts the panic, decides no more of what its Connections ask, and
/// drains its Runs within `grace`, unless its Runs' registry is what
/// panicked, when it stops at once; if it now stops, the moment its stop
/// ends by, `grace` after the panic.
async fn stopped_on_panic(
    serving: &Serving,
    owner: &TaskOwner,
    state: &watch::Sender<EngineState>,
    grace: Duration,
    asked_of_the_loop: &mut mpsc::Receiver<Ask>,
) -> Option<Instant> {
    let part = owner.panicked_part();
    let draining = match transition(
        state,
        EngineEvent::panicked(serving.runs.registry_panicked()),
    ) {
        Ok(EngineState::Draining) => true,
        Ok(EngineState::Stopping) => false,
        // Its loop serves until a handover is decided, which ends it.
        Ok(EngineState::Attached | EngineState::Serving | EngineState::HandingOver) => {
            return None;
        }
        // Refused, which was logged.
        Err(_) => return None,
    };
    tracing::error!(
        part,
        draining,
        "a part every Run shares panicked: the Daemon stops, draining its runs while its Run registry runs, else at once for its next start to reconcile them"
    );
    serving.metrics.panicked(PanicEnded::Engine);
    decide_no_more(asked_of_the_loop);
    if draining {
        Some(drain_runs(serving, state, grace, |_| serving.runs.drain_on_panic()).await)
    } else {
        Some(serving.engine.clock().now() + grace)
    }
}

/// Decides what a Connection asked, as a step of the Daemon's loop in
/// `state`: the loop's end, if it ends it.
async fn decide(ask: Ask, shared: &Shared, state: &watch::Sender<EngineState>) -> Option<Ending> {
    match ask {
        Ask::Stop(asking, closing) => match transition(state, EngineEvent::StopAsked) {
            Ok(EngineState::Stopping) => Some(Ending::Stop(asking, closing)),
            // A stop once a handover or a drain is decided changes nothing.
            Ok(
                EngineState::Attached
                | EngineState::Serving
                | EngineState::HandingOver
                | EngineState::Draining,
            )
            | Err(_) => None,
        },
        Ask::HandOver(asking, answer) => {
            let begun = shared.hand_over_if_not_the_pick(state).await;
            let _ = answer.send(begun.is_some());
            begun.map(|begun| Ending::HandOver(begun, Some(asking)))
        }
    }
}

/// Ends what the Daemon's loop decides, once it decided its end: a later
/// ask fails at once, and one still waiting is dropped, so its asker reads
/// the Daemon's state instead of an answer.
fn decide_no_more(asks: &mut mpsc::Receiver<Ask>) {
    asks.close();
    while asks.try_recv().is_ok() {}
}

/// Why a listener gives no Connection any more.
pub(crate) enum NoMoreConnections {
    /// Every in-memory dialer is gone.
    DialersGone,
    /// It was closed for good, as the OS said with this failure.
    ListenerClosed(TransportError),
}

/// The Connections an engine takes from a listener, a Daemon's or an
/// Attached engine's private endpoint's, past each failed accept.
pub(crate) struct Accepts {
    listener: DaemonListener,
    clock: Clock,
    settings: Option<crate::settings::Settings>,
    /// Whether the listener gives no Connection any more.
    ended: bool,
    /// How many accepts failed in a row.
    failed: u32,
    /// When it accepts again, after accepts that failed in a row.
    again_at: Option<Instant>,
}

impl Accepts {
    pub(crate) fn new(listener: DaemonListener, clock: Clock) -> Self {
        Self {
            listener,
            clock,
            settings: None,
            ended: false,
            failed: 0,
            again_at: None,
        }
    }

    /// Attaches the engine's settings so accept-error retry backoffs derive
    /// from `governor.sample_interval` (ADR 0059).
    #[must_use]
    pub(crate) fn with_settings(mut self, settings: crate::settings::Settings) -> Self {
        self.settings = Some(settings);
        self
    }

    /// The next Connection. A failed accept ends that attempt alone: it is
    /// logged, and the next attempt follows, at once after a dropped
    /// stream or one failure, and after a wait once failures repeat. Answers once why the listener
    /// gives no Connection any more, and never resolves after that.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no Connection, and a wait it began ends
    /// when it would have.
    pub(crate) async fn next(&mut self) -> Result<Connection, NoMoreConnections> {
        loop {
            if self.ended {
                return std::future::pending().await;
            }
            if let Some(again_at) = self.again_at {
                self.clock.sleep_until(again_at).await;
                self.again_at = None;
            }
            match self.listener.accept().await {
                Ok(connection) => {
                    self.failed = 0;
                    return Ok(connection);
                }
                Err(TransportError::DialerClosed) => {
                    self.ended = true;
                    return Err(NoMoreConnections::DialersGone);
                }
                // It says nothing of the next: no wait, however many follow.
                Err(TransportError::Stream(error)) => {
                    tracing::warn!(%error, "an accepted stream was dropped: the listener goes on accepting");
                }
                Err(TransportError::Accept(error)) => {
                    self.failed = self.failed.saturating_add(1);
                    let waits = self.settings.as_ref().map_or_else(
                        crate::waits::Waits::catalog_defaults,
                        crate::settings::Settings::waits_now,
                    );
                    let wait = wait_after(
                        self.failed,
                        waits.daemon_first_accept_wait,
                        waits.daemon_longest_accept_wait,
                    );
                    tracing::warn!(
                        %error,
                        retry_in_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
                        "an accept failed: the listener goes on accepting"
                    );
                    self.again_at = (!wait.is_zero())
                        .then(|| crate::waits::saturating_deadline(self.clock.now(), wait));
                }
                // `EngineGone` is a dialer's, never an accept's.
                Err(error @ (TransportError::ListenerClosed(_) | TransportError::EngineGone)) => {
                    self.ended = true;
                    return Err(NoMoreConnections::ListenerClosed(error));
                }
            }
        }
    }
}

/// How long a Daemon waits before it accepts again once `failed` accepts
/// failed in a row: no time after the first, since one failed attempt says
/// nothing of the next, then `first` doubled by each further failure, up to
/// `longest`.
fn wait_after(failed: u32, first: Duration, longest: Duration) -> Duration {
    match failed.checked_sub(2) {
        None => Duration::ZERO,
        Some(doublings) => 1_u32
            .checked_shl(doublings)
            .and_then(|factor| first.checked_mul(factor))
            .map_or(longest, |wait| wait.min(longest)),
    }
}

/// The accepts of `daemon.address` when a machine's Daemon opens it for
/// Live view channels alone, and the names their handshakes are held to.
type LiveViewAccepts = Option<(Accepts, Arc<Authorities>)>;

/// The Daemon's Live view, the address its channels open at, if they do,
/// and the accepts of the listener it opens for them, if it has its own.
fn live_view_of(
    serving: &Serving,
    owner: &TaskOwner,
    clock: Clock,
    at: Option<LiveViewAt>,
) -> (LiveView, Option<SocketAddr>, LiveViewAccepts) {
    let live_view = LiveView::with_settings(
        Arc::clone(&serving.dispatch.watched_sessions),
        &owner.part("Live view"),
        clock,
        Some(serving.engine.settings().clone()),
    )
    .with_audit(serving.engine.audit().clone());
    serving
        .engine
        .set_live_view_handle(Some(Arc::new(live_view.clone())));
    let address = at.as_ref().map(LiveViewAt::address);
    let accepts = match at {
        Some(LiveViewAt::Address(listener, address)) => Some((
            Accepts::new(listener, clock).with_settings(serving.engine.settings().clone()),
            Arc::new(Authorities::loopback(address)),
        )),
        Some(LiveViewAt::Listener(_)) | None => None,
    };
    (live_view, address, accepts)
}

/// The next Connection of `daemon.address` opened for Live view channels,
/// and the door it came by; never once that listener gives none any more,
/// the Daemon going on without Live view channels.
async fn next_live_view(accepts: &mut LiveViewAccepts) -> (Connection, Door) {
    if let Some((listener, authorities)) = accepts {
        match listener.next().await {
            Ok(connection) => return (connection, Door::LiveView(Arc::clone(authorities))),
            Err(NoMoreConnections::DialersGone) => {}
            Err(NoMoreConnections::ListenerClosed(error)) => {
                tracing::warn!(%error, "the Daemon's `daemon.address` for Live view channels is closed: it opens none any more");
            }
        }
        *accepts = None;
    }
    std::future::pending().await
}

/// Which listener took a Connection.
enum Door {
    /// The Daemon's own.
    Listener,
    /// `daemon.address`, opened for Live view channels alone, held to
    /// these names.
    LiveView(Arc<Authorities>),
}

/// Serves the next Connection, `next`, with `serve`, keeping how it is
/// closed in `open`.
fn admit(
    open: &mut BTreeMap<ConnectionId, Closing>,
    next: &AtomicU64,
    serve: impl FnOnce(ConnectionId) -> Closing,
) {
    let id = next.fetch_add(1, Ordering::Relaxed);
    open.insert(id, serve(id));
}

/// Serves `connection` as the Daemon's Connection `id`, a task of
/// `connections`, telling `ended` once it closes; how the Daemon closes it
/// under its calls in flight, which then answer before it closes. The
/// Daemon's end stops it at once.
fn serve_connection(
    serving: &Serving,
    shared: &Arc<Shared>,
    connections: &TaskOwner,
    connection: Connection,
    id: ConnectionId,
    ended: mpsc::Sender<ConnectionId>,
    door: Door,
) -> Closing {
    let token = connections.token().child_token();
    let closing = Closing::default();
    let opening = matches!(door, Door::Listener).then(|| shared.begin_opening());
    let live_view_hold = matches!(door, Door::LiveView(_)).then(|| shared.hold_outliving_run());
    let side = shared.connection_side(
        id,
        closing.clone(),
        opening.as_ref().map(|guard| Arc::clone(&guard.active)),
    );
    let access = shared.access_for(door, side);
    let shared = Arc::clone(shared);
    let (dispatch, runs, events, engine) = (
        Arc::clone(&serving.dispatch),
        serving.runs.on_connection(id),
        serving.events.clone(),
        serving.engine.clone(),
    );
    let its_owner = connections.child_for(OwnerKind::Connection);
    let cancelled = token.clone();
    connections.spawn(async move {
        let served = rpc::serve(
            dispatch,
            connection,
            &its_owner,
            runs.clone(),
            events,
            access,
            engine,
        );
        tokio::select! {
            biased;
            () = cancelled.cancelled() => {}
            _ = served => {}
        }
        drop(opening);
        drop(live_view_hold);
        its_owner.stop().await;
        let outliving = runs.stop_connection(id).await;
        // A Run that outlives the CLI command that started it holds the
        // Daemon from its idle stop until it ends, so it runs to its end
        // with no Client connected (ADR 0024's #1183 note).
        let held = (!outliving.is_empty()).then(|| shared.hold_outliving_run());
        // Once the Daemon's loop stops receiving, during a drain or at the
        // Daemon's end, its channel may stay full: the Daemon's end cancels
        // this Connection's token, which ends the wait for room.
        tokio::select! {
            biased;
            _ = ended.send(id) => {}
            () = cancelled.cancelled() => {}
        }
        if let Some(held) = held {
            tokio::select! {
                biased;
                () = cancelled.cancelled() => {}
                () = outliving.ended() => {}
            }
            drop(held);
        }
    });
    closing
}

/// Closes every Connection of `open` but `asking`, which asked for the
/// Daemon's end, with `daemon.stop` or a refused `hello`, their calls in
/// flight raising `closing`: that Client reads the answer and closes, and
/// one that does not is closed after the grace.
async fn close_all_but(
    open: &BTreeMap<ConnectionId, Closing>,
    asking: ConnectionId,
    closing: &CallError,
    endings_of_connections: &mut mpsc::Receiver<ConnectionId>,
    clock: Clock,
    stop_grace: Duration,
) {
    for (connection, closed) in open {
        if *connection != asking {
            closed.close(closing.clone());
        }
    }
    let closed = async {
        while let Some(connection) = endings_of_connections.recv().await {
            if connection == asking {
                return;
            }
        }
    };
    tokio::select! {
        () = closed => {}
        () = clock.sleep(stop_grace) => {}
    }
}

/// Drains the Daemon's Runs through `drain`, waiting at most `grace` for
/// them to stop, after which the Daemon, which was `Draining`, is
/// `Stopping`; answers when that grace ends. `drain` is given the end of
/// the grace's first half, by which each Run's wait for its declared
/// Effects ends, leaving the second half to the Runs' ends and Checkpoints
/// (ADR 0049's note of 2026-11-23). Once the grace passed it asks its Runs'
/// registry nothing more, which a panic may have wedged (ADR 0148): it
/// counts the Runs not stopped from the drain's own answer.
async fn drain_runs<Drains: Future<Output = Draining>>(
    serving: &Serving,
    state: &watch::Sender<EngineState>,
    grace: Duration,
    drain: impl FnOnce(Instant) -> Drains,
) -> Instant {
    serving.metrics.draining(true);
    let clock = serving.engine.clock();
    let now = clock.now();
    let until = now + grace;
    let mut grace_ends = std::pin::pin!(clock.sleep_until(until));
    tokio::select! {
        draining = drain(now + grace / 2) => {
            tracing::info!(
                live_runs = draining.count(),
                "the Daemon drains: it takes no run and checkpoints each live run"
            );
            tokio::select! {
                () = draining.ended() => tracing::info!("the Daemon drained every run"),
                () = &mut grace_ends => tracing::warn!(
                    live_runs = draining.not_ended(),
                    "the drain grace passed: each run not yet at a safe point stays resumable from its run file"
                ),
            }
        }
        () = &mut grace_ends => tracing::warn!(
            "the drain grace passed and the Daemon's Run registry did not answer its drain: each live run stays resumable from its run file"
        ),
    }
    let _ = transition(state, EngineEvent::Drained);
    until
}

/// Closes every Connection, then answers `end`.
async fn finish(end: DaemonEnd, connections: &TaskOwner, shared: &Shared) -> DaemonEnd {
    connections.stop().await;
    shared.stop_tasks().await;
    tracing::info!(end = ?end, "the Daemon stops");
    end
}

/// [`finish`], waiting for its Connections and its shared blocking work
/// only until `until` on `clock`, the end of its drain grace: a Connection
/// still closing then, as one whose Runs' stop waits on a wedged registry,
/// keeps the Daemon no longer; it and the blocking work, cancelled, are
/// left to its process's exit.
async fn finish_by(
    end: DaemonEnd,
    connections: &TaskOwner,
    shared: &Shared,
    clock: Clock,
    until: Instant,
) -> DaemonEnd {
    let closed = async {
        connections.stop().await;
        shared.stop_tasks().await;
    };
    tokio::select! {
        () = closed => {}
        () = clock.sleep_until(until) => {
            let blocking = shared.cancel_blocking();
            tracing::warn!(
                connections = connections.running(),
                blocking,
                "the drain grace passed before the Daemon's Connections and blocking work stopped: it stops without them"
            );
        }
    }
    tracing::info!(end = ?end, "the Daemon stops");
    end
}

/// How a Client the Daemon refused runs its own Product's executable.
#[derive(Clone, Copy, Debug)]
pub enum RefusedExecutable<'a> {
    /// The executable it would run attached, at this path: an SDK's, the
    /// CLI's or the MCP server's.
    Path(&'a std::path::Path),
    /// None: a Rust program, which links the engine through its Product's
    /// crate.
    Linked,
}

/// A Client a Daemon refused by Product or version while it could not hand
/// over (ADR 0098).
#[derive(Clone, Copy, Debug)]
pub struct RefusedClient<'a> {
    /// The Client's own Product.
    pub product: Product,
    /// Its Product version.
    pub version: &'a ProductVersion,
    /// Its executable.
    pub executable: RefusedExecutable<'a>,
    /// The channel its Product came from, whose install commands the fix
    /// names.
    pub channel: Channel,
    /// Whether its executable would be its major's pick once it ran.
    pub would_be_pick: bool,
}

/// What a refusal's `fix` adds for `client` (ADR 0098): its own Product's
/// `daemon restart` at its version, given by its path, a Rust Client's
/// install of that executable first; and, where that executable would
/// still not be the pick, Foxhound at its version or newer.
pub fn refusal_fix(client: &RefusedClient<'_>) -> String {
    let name = client.product.name();
    let version = client.version;
    let mut fix = match client.executable {
        RefusedExecutable::Path(path) => {
            let path = path.display().to_string();
            let path = if path.contains(char::is_whitespace) {
                format!("\"{path}\"")
            } else {
                path
            };
            format!("Run `{path} daemon restart` to restart the Daemon on its major's pick.")
        }
        RefusedExecutable::Linked => format!(
            "Install {name}'s executable at {version} (`{}`), then run its `daemon restart` to restart the Daemon on its major's pick.",
            client.channel.install_command(client.product)
        ),
    };
    if !client.would_be_pick {
        let install = client.channel.install_command(Product::Foxhound);
        let _ = write!(
            fix,
            " {name}'s executable would still not run the Daemon while a Foxhound of the major is installed: install Foxhound {version} or newer (`{install}`) and run its `daemon restart`."
        );
    }
    fix
}

/// The `daemon.*` and Daemon-owned Live view grant handlers.
pub(crate) fn handlers() -> [Handler; 6] {
    [
        Handler::new(
            &STATUS,
            |_: DaemonParams, context: CallContext| async move {
                Ok::<_, CallError>(daemon_of(&context, STATUS.name)?.status().await)
            },
        ),
        Handler::new(&STOP, |_: DaemonParams, context: CallContext| async move {
            let closing = closed_by_stop(&context);
            Ok::<_, CallError>(daemon_of(&context, STOP.name)?.stop(closing).await)
        }),
        Handler::new(
            &HEALTH,
            |_: DaemonParams, context: CallContext| async move {
                Ok::<_, CallError>(daemon_of(&context, HEALTH.name)?.health().await)
            },
        ),
        Handler::new(
            &SETUP,
            |params: DaemonSetupParams, context: CallContext| async move {
                let daemon = daemon_of(&context, SETUP.name)?;
                daemon
                    .complete_setup(params.code.expose().to_owned(), context.surface())
                    .await
            },
        ),
        Handler::new(
            &goodfetch_protocol::live_view::SESSION_GRANT_LIVE_VIEW,
            grant_live_view,
        ),
        Handler::new(
            &goodfetch_protocol::live_view::SESSION_REVOKE_LIVE_VIEW,
            revoke_live_view,
        ),
    ]
}

fn validate_grant_ttl(
    requested: Duration,
    resolved: Option<&crate::settings::Resolved>,
) -> Result<(), CallError> {
    use goodfetch_protocol::live_view::GRANT_MAX_TTL;
    use goodfetch_protocol::settings::{
        SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer,
    };

    let max_ttl: Duration = crate::settings::get_or_default(resolved, &GRANT_MAX_TTL);
    let (layer, origin) = resolved
        .and_then(|r| r.effective(&GRANT_MAX_TTL))
        .map_or((SettingsLayer::Default, None), |e| (e.layer, e.origin));
    let max_ttl_ms = u64::try_from(max_ttl.as_millis()).unwrap_or(u64::MAX);
    let limit = SettingLimit {
        key: GRANT_MAX_TTL.name.to_owned(),
        value: max_ttl_ms.into(),
        layer,
        origin,
    };
    if requested.is_zero() {
        return Err(CallError::new(
            &SETTING_INVALID,
            "Live view grant `ttl` must be at least 1 ms",
            &SettingInvalidDetails {
                key: GRANT_MAX_TTL.name.to_owned(),
                layer: Some(layer),
                reason: "ttl must be greater than 0 ms".to_owned(),
                limit: Some(limit),
                fix: Some("give a positive `ttl` within `live_view.grant.max_ttl`".to_owned()),
            },
        ));
    }
    if requested > max_ttl {
        let requested_ms = u64::try_from(requested.as_millis()).unwrap_or(u64::MAX);
        return Err(CallError::new(
            &SETTING_INVALID,
            format!(
                "Live view grant `ttl` ({requested_ms} ms) exceeds `live_view.grant.max_ttl` ({max_ttl_ms} ms)"
            ),
            &SettingInvalidDetails {
                key: GRANT_MAX_TTL.name.to_owned(),
                layer: Some(layer),
                reason: format!(
                    "requested ttl ({requested_ms} ms) exceeds live_view.grant.max_ttl ({max_ttl_ms} ms)"
                ),
                limit: Some(limit),
                fix: Some(format!(
                    "request a `ttl` of at most {max_ttl_ms} ms, or raise `live_view.grant.max_ttl`"
                )),
            },
        ));
    }
    Ok(())
}

async fn resolve_live_view_enabled_settings(
    context: &CallContext,
) -> Result<
    (
        Arc<crate::settings::MachineSettings>,
        goodfetch_protocol::settings::SettingsLayer,
    ),
    CallError,
> {
    use goodfetch_protocol::live_view::ENABLED;
    use goodfetch_protocol::settings::{
        CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SETTING_INVALID,
        SettingInvalidDetails, SettingsLayer,
    };

    let machine = context.engine().settings().snapshot().await;
    let resolved = machine.resolved().map_err(|error| {
        CallError::new(
            &SETTING_INVALID,
            format!("Live view settings cannot be resolved: {error}"),
            &SettingInvalidDetails {
                key: ENABLED.name.to_owned(),
                layer: None,
                reason: error.to_string(),
                limit: None,
                fix: Some(
                    "fix the invalid machine configuration or Operator policy file and retry"
                        .to_owned(),
                ),
            },
        )
    })?;
    let live_view_enabled: bool = crate::settings::get_or_default(Some(resolved), &ENABLED);
    let enabled_layer = resolved
        .effective(&ENABLED)
        .map_or(SettingsLayer::Default, |e| e.layer);
    if !live_view_enabled {
        return Err(CallError::new(
            &CAPABILITY_UNAVAILABLE,
            "Live view is disabled (`live_view.enabled = false`), so no grant can be issued",
            &CapabilityUnavailableDetails {
                key: ENABLED.name.to_owned(),
                layer: enabled_layer,
                kind: "live_view".to_owned(),
                fix: "set `live_view.enabled = true` and restart the Daemon".to_owned(),
            },
        ));
    }
    Ok((machine, enabled_layer))
}

async fn forward_attached_grant(
    to_daemon: Arc<dyn crate::engine_context::ToTheDaemon>,
    params: &goodfetch_protocol::live_view::SessionGrantLiveViewParams,
    context: &CallContext,
) -> Result<goodfetch_protocol::live_view::LiveViewGrant, CallError> {
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::live_view::{LiveViewGrant, SESSION_GRANT_LIVE_VIEW};

    let owns_session = context
        .engine()
        .attached_live_view_handle::<LiveView>()
        .is_some_and(|lv| lv.session_tabs_and_run(&params.session_id).is_some());
    if !owns_session {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "no open Session of this engine is `{}`",
                params.session_id.0
            ),
        ));
    }
    let raw_params = serde_json::to_value(params)
        .expect("invariant: `SessionGrantLiveViewParams` encodes as JSON");
    let answer = to_daemon
        .forward(
            Arc::clone(context.engine().owner()),
            &SESSION_GRANT_LIVE_VIEW,
            raw_params,
            (context.surface(), context.form()),
        )
        .await?;
    serde_json::from_value::<LiveViewGrant>(answer).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("the Daemon returned an unreadable Live view grant: {error}"),
        )
    })
}

async fn grant_live_view(
    params: goodfetch_protocol::live_view::SessionGrantLiveViewParams,
    context: CallContext,
) -> Result<goodfetch_protocol::live_view::LiveViewGrant, CallError> {
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::live_view::{ENABLED, SESSION_GRANT_LIVE_VIEW};
    use goodfetch_protocol::settings::{CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails};

    let attached_daemon = if context.daemon().is_none() {
        let Some(to_daemon) = context
            .engine()
            .daemon()
            .filter(|_| context.runs().has_attached_owner())
            .cloned()
        else {
            return Err(not_a_daemon(SESSION_GRANT_LIVE_VIEW.name));
        };
        Some(to_daemon)
    } else {
        None
    };

    let (machine, enabled_layer) = resolve_live_view_enabled_settings(&context).await?;
    validate_grant_ttl(params.ttl, machine.resolved().ok())?;

    let mut origins = Vec::with_capacity(params.origins.len());
    for raw in &params.origins {
        let normalized = crate::live_view::validate_origin(raw)
            .map_err(|reason| CallError::protocol(ProtocolFailure::InvalidParams, reason))?;
        origins.push(normalized);
    }

    if let Some(to_daemon) = attached_daemon {
        return forward_attached_grant(to_daemon, &params, &context).await;
    }

    let daemon = daemon_of(&context, SESSION_GRANT_LIVE_VIEW.name)?;
    let Some(url) = daemon.live_view_url() else {
        return Err(CallError::new(
            &CAPABILITY_UNAVAILABLE,
            "This Daemon has no Live view listener open; enable `live_view.enabled` and restart the Daemon",
            &CapabilityUnavailableDetails {
                key: ENABLED.name.to_owned(),
                layer: enabled_layer,
                kind: "live_view".to_owned(),
                fix: "enable `live_view.enabled` and restart the Daemon".to_owned(),
            },
        ));
    };

    let live_view = daemon.live_view();
    let watched = match live_view.session_tabs_and_run(&params.session_id) {
        Some(local) => Some(local),
        None => {
            attached_live_view::watch_attached_session(&params.session_id, &context, &live_view)
                .await?
        }
    };
    let Some((tabs, run_id)) = watched else {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "no open Session of this Daemon is `{}`",
                params.session_id.0
            ),
        ));
    };

    let actor = crate::audit::Origin {
        actor: Actor::ClientSurface {
            surface: context.surface(),
        },
        surface: Some(context.surface()),
        layer: None,
        run_id: run_id.clone(),
    };

    live_view
        .grants()
        .issue(
            params.session_id,
            run_id,
            tabs,
            params.mode,
            params.ttl,
            origins,
            url,
            actor,
        )
        .await
}

async fn revoke_live_view(
    params: goodfetch_protocol::live_view::SessionRevokeLiveViewParams,
    context: CallContext,
) -> Result<goodfetch_protocol::live_view::LiveViewGrantRevoked, CallError> {
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::live_view::{LiveViewGrantRevoked, SESSION_REVOKE_LIVE_VIEW};

    let Some(daemon) = context.daemon() else {
        let Some(to_daemon) = context
            .engine()
            .daemon()
            .filter(|_| context.runs().has_attached_owner())
            .cloned()
        else {
            return Err(not_a_daemon(SESSION_REVOKE_LIVE_VIEW.name));
        };
        let tasks = Arc::clone(context.engine().owner());
        if !to_daemon.is_running(Arc::clone(&tasks)).await {
            return Ok(LiveViewGrantRevoked {
                id: params.grant_id,
                revoked: false,
            });
        }
        let raw_params = serde_json::to_value(&params)
            .expect("invariant: `SessionRevokeLiveViewParams` encodes as JSON");
        let answer = to_daemon
            .forward(
                tasks,
                &SESSION_REVOKE_LIVE_VIEW,
                raw_params,
                (context.surface(), context.form()),
            )
            .await?;
        return serde_json::from_value::<LiveViewGrantRevoked>(answer).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("the Daemon returned an unreadable grant revocation answer: {error}"),
            )
        });
    };

    let actor = crate::audit::Origin {
        actor: Actor::ClientSurface {
            surface: context.surface(),
        },
        surface: Some(context.surface()),
        layer: None,
        run_id: None,
    };
    let revoked = daemon
        .live_view()
        .grants()
        .revoke(&params.session_id, &params.grant_id, actor)
        .await;
    Ok(LiveViewGrantRevoked {
        id: params.grant_id,
        revoked,
    })
}

fn not_a_daemon(operation: &str) -> CallError {
    CallError::new(
        &NOT_A_DAEMON,
        format!("`{operation}` asks a Daemon, and this engine is an Attached engine."),
        &NotADaemonDetails {
            operation: operation.to_owned(),
        },
    )
}

fn daemon_of<'a>(
    context: &'a CallContext,
    operation: &str,
) -> Result<&'a Arc<dyn DaemonSide>, CallError> {
    context.daemon().ok_or_else(|| not_a_daemon(operation))
}

#[cfg(test)]
mod tests;
