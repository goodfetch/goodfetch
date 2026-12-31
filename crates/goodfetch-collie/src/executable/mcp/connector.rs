//! Engine connectors, `hello`-verified Daemon probing with ADR 0098 handover
//! retries, and Daemon WebSocket `run_moved` redirect dialer for
//! `goodfetch-collie mcp` / `goodfetch-foxhound mcp` (ADRs 0049, 0055, 0060,
//! 0080, 0083, and 0098; spec #5151, #5185).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_collie_client::transport::{AdvertiseDialError, open_advertise_websocket};
use goodfetch_collie_client::{ConnectTimeout, Error, ErrorCode};
use goodfetch_engine::sync::Mutex;
use goodfetch_engine::transport::InMemoryDialer;
use goodfetch_mcp::engine::{
    DialFuture, EngineConnector, EngineLink, EngineLinkConfig, EngineLinkError, RedirectDialError,
    RedirectDialer, SharedRedirectDialer,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::{DaemonRuntimeFile, DaemonToken};
use goodfetch_protocol::jsonrpc::ErrorObject;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::super::daemon::{
    DaemonTarget, Failure, FoundDaemon, Machine, MajorsPick, OwnedMachine, connect_target,
};
use super::super::engine_choice::Choice;
use super::super::link::unreachable;
use crate::discovery::{self, DaemonRefusalKind, HANDOVER_POLL, RefusalSurface};

/// WebSocket `run_moved` redirect dialer backed by `goodfetch-collie-client`'s
/// single client socket module (`transport::open_advertise_websocket`, ADRs
/// 0055 and 0060).
pub(super) struct DaemonRedirectDialer {
    ca_file: Option<PathBuf>,
}

impl DaemonRedirectDialer {
    pub(super) const fn new(ca_file: Option<PathBuf>) -> Self {
        Self { ca_file }
    }
}

impl RedirectDialer for DaemonRedirectDialer {
    fn dial<'a>(&'a self, advertise_url: &'a str) -> DialFuture<'a> {
        let url = advertise_url.to_owned();
        let ca_file = self.ca_file.clone();
        Box::pin(async move {
            open_advertise_websocket(&url, ca_file)
                .await
                .map_err(|err| match err {
                    AdvertiseDialError::InvalidUrl => RedirectDialError::InvalidUrl,
                    AdvertiseDialError::Io(io_err) => {
                        RedirectDialError::Transport(io_err.to_string())
                    }
                })
        })
    }
}

/// Resolves the CA bundle for WebSocket `run_moved` redirects: uses the
/// Daemon TLS target's explicit `ca_file` when present, falling back to
/// `SSL_CERT_FILE` in `environment` via [`discovery::ca_file_of`].
pub(super) fn redirect_ca_file(
    target: &DaemonTarget,
    environment: &BTreeMap<OsString, OsString>,
) -> Option<PathBuf> {
    match target {
        DaemonTarget::Tls {
            ca_file: Some(path),
            ..
        } => Some(path.clone()),
        _ => discovery::ca_file_of(environment),
    }
}

/// Resolves and strictly validates `timeout.connect` for MCP Daemon handshakes
/// and redirects through the shared project-file reader and
/// [`ConnectTimeout::with_project`] (ADRs 0080 and 0083).
pub(super) fn resolve_connect_timeout(cwd: io::Result<PathBuf>) -> Result<ConnectTimeout, Error> {
    discovery::resolve_project_connect_timeout(cwd)
}

/// Builds an [`EngineLinkConfig`] for a Daemon Connection with single-hop
/// `run_moved` WebSocket redirection enabled (ADR 0055).
pub(super) fn daemon_link_config(
    product: Product,
    product_version: ProductVersion,
    token: &DaemonToken,
    target: &DaemonTarget,
    environment: &BTreeMap<OsString, OsString>,
    connect_timeout: Option<Duration>,
) -> EngineLinkConfig {
    let ca_file = redirect_ca_file(target, environment);
    EngineLinkConfig {
        product,
        product_version,
        token: Some(token.expose().to_owned()),
        live_view_base_url: None,
        redirect_dialer: Some(SharedRedirectDialer::new(DaemonRedirectDialer::new(
            ca_file,
        ))),
        connect_timeout,
    }
}

/// Builds an [`EngineLinkConfig`] for an in-process Attached engine with no
/// redirect dialer so local in-process MCP runs stay strictly isolated.
pub(super) fn in_memory_link_config(
    product: Product,
    product_version: ProductVersion,
    token: Option<String>,
) -> EngineLinkConfig {
    EngineLinkConfig {
        product,
        product_version,
        token,
        live_view_base_url: None,
        redirect_dialer: None,
        connect_timeout: None,
    }
}

/// A Daemon discovered for MCP, preserving remote vs local identity and local
/// runtime-file PID so ADR 0098 handovers and non-fallback rules apply
/// consistently across stdio, Streamable HTTP startup, and HTTP sessions.
#[derive(Clone)]
pub(super) struct DiscoveredMcpDaemon {
    pub(super) target: DaemonTarget,
    pub(super) token: DaemonToken,
    pub(super) remote: bool,
    pub(super) service: bool,
    pub(super) pid: Option<u32>,
}

impl DiscoveredMcpDaemon {
    pub(super) fn from_runtime_file(found: DaemonRuntimeFile) -> Self {
        Self {
            target: DaemonTarget::Plain(found.endpoint),
            token: found.token,
            remote: false,
            service: false,
            pid: Some(found.pid),
        }
    }
}

impl From<FoundDaemon> for DiscoveredMcpDaemon {
    fn from(found: FoundDaemon) -> Self {
        Self {
            target: found.reach.target,
            token: found.reach.token,
            remote: found.reach.remote,
            service: found.reach.service,
            pid: found.pid,
        }
    }
}

/// Owned machine context shared by MCP stdio startup, HTTP startup probing,
/// and [`DaemonConnector`].
pub(super) struct McpDaemonContext {
    pub(super) machine: OwnedMachine,
    pub(super) majors_pick: MajorsPick,
    pub(super) connect_timeout: ConnectTimeout,
    pub(super) tasks: TaskTracker,
}

impl McpDaemonContext {
    pub(super) fn from_machine(machine: &Machine<'_>, connect_timeout: ConnectTimeout) -> Self {
        Self {
            machine: machine.to_owned_machine(),
            majors_pick: machine.majors_pick(),
            connect_timeout,
            tasks: TaskTracker::new(),
        }
    }

    pub(super) async fn shutdown_tasks(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    fn machine(&self) -> Machine<'_> {
        self.machine.as_machine()
    }

    fn enrich_refusal(&self, error: &mut ErrorObject) {
        let executable = self.machine.executable.clone().unwrap_or_default();
        discovery::enrich_refusal_object(
            error,
            RefusalSurface::Executable {
                product: self.machine.identity.product,
                version: &self.machine.identity.product_version,
                executable: &executable,
                channel: self.machine.identity.channel,
                would_be_pick: self.majors_pick.is_this_executable(),
            },
        );
    }
}

/// Why opening a `hello`-verified MCP [`EngineLink`] to a discovered Daemon
/// failed.
pub(super) enum McpDaemonOpenError {
    /// A local Daemon refused `hello` by Product or protocol version without
    /// handing over; `fix` is already enriched with `<executable> daemon restart`.
    RefusedByProductOrVersion {
        error: Box<ErrorObject>,
        target: DaemonTarget,
    },
    /// A remote Daemon refused `hello`, or a local Daemon refused `hello` for
    /// a non-Product/non-version reason.
    Refused(Box<ErrorObject>),
    /// `timeout.connect` expired during socket/hello handshake or handover wait.
    DeadlineExceeded(Box<ErrorObject>),
    /// The Daemon could not be connected to or closed before answering `hello`.
    Unreachable {
        target: DaemonTarget,
        remote: bool,
        service: bool,
        message: String,
    },
    /// Local Daemon runtime-file discovery failed during handover polling.
    DiscoveryFailed(Box<ErrorObject>),
}

impl McpDaemonOpenError {
    fn into_engine_link_error(self) -> EngineLinkError {
        match self {
            Self::RefusedByProductOrVersion { error, .. }
            | Self::Refused(error)
            | Self::DeadlineExceeded(error)
            | Self::DiscoveryFailed(error) => EngineLinkError::Refused(*error),
            Self::Unreachable { message, .. } => EngineLinkError::Transport(message),
        }
    }
}

async fn connect_and_hello_once(
    current: &DiscoveredMcpDaemon,
    context: &McpDaemonContext,
    remaining: ConnectTimeout,
) -> Result<EngineLink, McpDaemonOpenError> {
    let config = daemon_link_config(
        context.machine.identity.product,
        context.machine.identity.product_version.clone(),
        &current.token,
        &current.target,
        &context.machine.environment,
        context.connect_timeout.remaining(),
    );

    let connect_and_hello = async {
        let connection = connect_target(&current.target).await.map_err(|err| {
            McpDaemonOpenError::Unreachable {
                target: current.target.clone(),
                remote: current.remote,
                service: current.service,
                message: format!("the Daemon at {} does not answer: {err}", current.target),
            }
        })?;
        let (read, write) = connection.split();
        EngineLink::connect_split(read, write, config)
            .await
            .map(|(link, _hello)| link)
            .map_err(|err| match err {
                EngineLinkError::Refused(obj) => McpDaemonOpenError::Refused(Box::new(obj)),
                EngineLinkError::Transport(msg) => McpDaemonOpenError::Unreachable {
                    target: current.target.clone(),
                    remote: current.remote,
                    service: current.service,
                    message: format!("the Daemon at {} failed hello: {msg}", current.target),
                },
            })
    };

    match remaining.remaining() {
        Some(budget) => {
            if let Ok(outcome) = tokio::time::timeout(budget, connect_and_hello).await {
                outcome
            } else {
                let exceeded = remaining
                    .exceeded()
                    .expect("invariant: bounded ConnectTimeout produces deadline_exceeded");
                Err(McpDaemonOpenError::DeadlineExceeded(Box::new(
                    exceeded.to_error_object(),
                )))
            }
        }
        None => connect_and_hello.await,
    }
}

/// Connects to `initial` and exchanges `hello` bounded by
/// `context.connect_timeout`, waiting for the replacement major's pick on
/// local ADR 0098 handovers (`handover: true`) within the same timeout.
pub(super) async fn open_verified_daemon_link(
    initial: DiscoveredMcpDaemon,
    context: &McpDaemonContext,
    handle: &Handle,
) -> Result<(EngineLink, DiscoveredMcpDaemon), McpDaemonOpenError> {
    let started = context.machine.clock.now();
    let mut current = initial;
    loop {
        let remaining = discovery::rest(context.connect_timeout, context.machine.clock, started)
            .map_err(|err| McpDaemonOpenError::DeadlineExceeded(Box::new(err.to_error_object())))?;

        let mut refused = match connect_and_hello_once(&current, context, remaining).await {
            Ok(link) => return Ok((link, current)),
            Err(McpDaemonOpenError::Refused(obj)) => *obj,
            Err(other) => return Err(other),
        };

        if current.remote {
            return Err(McpDaemonOpenError::Refused(Box::new(refused)));
        }

        match discovery::classify_refusal_object(&refused) {
            Some(DaemonRefusalKind::Handover) => {
                if let Some(handed_over_pid) = current.pid {
                    let replacement = discovery::wait_for_handover_pick(
                        &context.machine.home,
                        &context.machine.identity.product_version,
                        handed_over_pid,
                        started,
                        context.connect_timeout,
                        context.machine.clock,
                        handle,
                        &context.tasks,
                    )
                    .await
                    .map_err(|err| {
                        let obj = Box::new(err.to_error_object());
                        if err.code() == ErrorCode::DEADLINE_EXCEEDED {
                            McpDaemonOpenError::DeadlineExceeded(obj)
                        } else {
                            McpDaemonOpenError::DiscoveryFailed(obj)
                        }
                    })?;
                    current = DiscoveredMcpDaemon::from_runtime_file(replacement);
                    continue;
                }
                if current.service {
                    // Per ADR 0098, a service-managed Daemon hands over by stopping
                    // so the next connection to the service socket activates the
                    // pick. Keep retrying the service socket directly within
                    // `timeout.connect` instead of overwriting `service = true`
                    // with a still-stopping Daemon's runtime file.
                    let left =
                        discovery::rest(context.connect_timeout, context.machine.clock, started)
                            .map_err(|err| {
                                McpDaemonOpenError::DeadlineExceeded(Box::new(
                                    err.to_error_object(),
                                ))
                            })?;
                    let sleep_for = left
                        .remaining()
                        .map_or(HANDOVER_POLL, |dur| HANDOVER_POLL.min(dur));
                    let poll = {
                        let _entered = handle.enter();
                        context.machine.clock.sleep(sleep_for)
                    };
                    poll.await;
                    continue;
                }
                context.enrich_refusal(&mut refused);
                return Err(McpDaemonOpenError::RefusedByProductOrVersion {
                    error: Box::new(refused),
                    target: current.target,
                });
            }
            Some(DaemonRefusalKind::NonHandover) => {
                context.enrich_refusal(&mut refused);
                return Err(McpDaemonOpenError::RefusedByProductOrVersion {
                    error: Box::new(refused),
                    target: current.target,
                });
            }
            None => return Err(McpDaemonOpenError::Refused(Box::new(refused))),
        }
    }
}

/// Applies MCP startup policy to a Daemon connection failure:
/// - Returns `Ok(())` (after logging a warning naming cause and fix) ONLY when
///   `choice == Choice::Auto` and either a **local** Daemon refused by
///   Product/version without handing over, or a local non-service Daemon
///   stopped and released its serving lock before `hello`.
/// - Returns `Err(Failure)` (failing closed, with [`Failure::DaemonRefused`]
///   for exit code `DAEMON_REFUSED` under `Choice::Daemon`) for all remote
///   Daemons, installed service sockets, active local Daemons that fail
///   connect/`hello`, `Choice::Daemon`, handover timeouts, discovery errors,
///   and other refusals.
pub(super) async fn handle_mcp_daemon_open_error(
    choice: Choice,
    error: McpDaemonOpenError,
    context: &McpDaemonContext,
    handle: &Handle,
) -> Result<(), Failure> {
    match error {
        McpDaemonOpenError::RefusedByProductOrVersion { error, target } => {
            if choice == Choice::Daemon {
                return Err(Failure::DaemonRefused(*error));
            }
            let fix = error
                .data
                .details
                .get("fix")
                .and_then(Value::as_str)
                .unwrap_or_default();
            tracing::warn!(
                code = error.data.code.as_str(),
                %target,
                "the Daemon refused this MCP server, which runs in-process instead: {} {}",
                error.message,
                fix
            );
            Ok(())
        }
        McpDaemonOpenError::Unreachable {
            target,
            remote,
            service,
            message,
        } => {
            if remote {
                return Err(Failure::of(unreachable(
                    message,
                    "Start the Daemon `GOODFETCH_URL` names with the matching `GOODFETCH_TOKEN`, or unset `GOODFETCH_URL` to use this machine's engine.",
                )));
            }
            if service {
                return Err(Failure::of(unreachable(
                    message,
                    "Run `daemon install` again to repair the service, or `daemon uninstall`.",
                )));
            }
            if choice == Choice::Daemon {
                return Err(Failure::of(unreachable(
                    message,
                    "Restart the Daemon with `daemon restart` and try again.",
                )));
            }
            let home = context.machine.home.clone();
            let version = context.machine.identity.product_version.clone();
            match context
                .tasks
                .spawn_blocking_on(
                    move || discovery::running_local_daemon(&home, &version),
                    handle,
                )
                .await
            {
                Ok(Ok(None)) => {
                    tracing::warn!(
                        %target,
                        "{message}; the local Daemon stopped, so running engine in-process"
                    );
                    Ok(())
                }
                Ok(Ok(Some(_))) | Err(_) => Err(Failure::of(unreachable(
                    message,
                    "Restart the Daemon with `daemon restart` and try again.",
                ))),
                Ok(Err(io_error)) => Err(Failure::of(
                    discovery::unreadable_runtime_file_error(
                        &context.machine.home,
                        &context.machine.identity.product_version,
                        &io_error,
                    )
                    .to_error_object(),
                )),
            }
        }
        McpDaemonOpenError::Refused(error)
        | McpDaemonOpenError::DeadlineExceeded(error)
        | McpDaemonOpenError::DiscoveryFailed(error) => Err(Failure::of(*error)),
    }
}

enum DaemonDiscoveryMode {
    /// Remote Daemon (`GOODFETCH_URL`): retains its configured target and token
    /// across reconnects without reading local `daemon.json`.
    Remote(DiscoveredMcpDaemon),
    /// Local Daemon: re-reads `daemon.json` via [`Machine::daemon_for_mcp`] on
    /// every reconnect so restarted Daemons' fresh 32-byte tokens and endpoints
    /// are picked up (`start_if_stopped` is true only for `--daemon`;
    /// `Choice::Auto` never switches silently to an in-process Attached engine).
    Local { start_if_stopped: bool },
}

impl DaemonDiscoveryMode {
    fn from_discovered(resolved: DiscoveredMcpDaemon, choice: Choice) -> Self {
        if resolved.remote {
            Self::Remote(resolved)
        } else {
            Self::Local {
                start_if_stopped: choice == Choice::Daemon,
            }
        }
    }
}

pub(super) struct DaemonConnectorCleanup {
    initial_link: Arc<Mutex<Option<EngineLink>>>,
    tasks: TaskTracker,
}

impl DaemonConnectorCleanup {
    pub(super) async fn shutdown(self) {
        if let Some(unused) = self.initial_link.lock().take() {
            unused.close().await;
        }
        self.tasks.close();
        self.tasks.wait().await;
    }
}

pub(super) struct DaemonConnector {
    mode: DaemonDiscoveryMode,
    initial_link: Arc<Mutex<Option<EngineLink>>>,
    context: Arc<McpDaemonContext>,
    handle: Handle,
}

impl DaemonConnector {
    pub(super) fn new(
        daemon: DiscoveredMcpDaemon,
        choice: Choice,
        context: McpDaemonContext,
        handle: Handle,
        initial_link: Option<EngineLink>,
    ) -> (Self, DaemonConnectorCleanup) {
        let initial_link = Arc::new(Mutex::new(initial_link));
        let tasks = context.tasks.clone();
        let connector = Self {
            mode: DaemonDiscoveryMode::from_discovered(daemon, choice),
            initial_link: Arc::clone(&initial_link),
            context: Arc::new(context),
            handle,
        };
        (
            connector,
            DaemonConnectorCleanup {
                initial_link,
                tasks,
            },
        )
    }
}

impl Drop for DaemonConnector {
    fn drop(&mut self) {
        self.context.tasks.close();
    }
}

impl EngineConnector for DaemonConnector {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>> {
        Box::pin(async move {
            if let Some(link) = self.initial_link.lock().take()
                && !link.is_closed()
            {
                return Ok(link);
            }
            let initial = match &self.mode {
                DaemonDiscoveryMode::Remote(daemon) => daemon.clone(),
                DaemonDiscoveryMode::Local { start_if_stopped } => {
                    let ctx = Arc::clone(&self.context);
                    let start = *start_if_stopped;
                    let discovered = self
                        .context
                        .tasks
                        .spawn_blocking_on(
                            move || ctx.machine().daemon_for_mcp(start),
                            &self.handle,
                        )
                        .await
                        .map_err(|err| {
                            EngineLinkError::Transport(format!(
                                "local Daemon discovery failed: {err}"
                            ))
                        })?;
                    match discovered {
                        Ok(Some(found)) => DiscoveredMcpDaemon::from(found),
                        Ok(None) => {
                            return Err(EngineLinkError::Transport(
                                "the local Daemon is not running".to_owned(),
                            ));
                        }
                        Err(Failure::Unavailable(message)) => {
                            return Err(EngineLinkError::Transport(message));
                        }
                        Err(other) => {
                            return Err(EngineLinkError::Refused(other.into_error()));
                        }
                    }
                }
            };
            let (link, _resolved) = open_verified_daemon_link(initial, &self.context, &self.handle)
                .await
                .map_err(McpDaemonOpenError::into_engine_link_error)?;
            Ok(link)
        })
    }
}

pub(super) struct InMemoryConnector {
    pub(super) dialer: InMemoryDialer,
    pub(super) config: EngineLinkConfig,
}

impl EngineConnector for InMemoryConnector {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>> {
        Box::pin(async move {
            let connection = self.dialer.connect().await.map_err(|err| {
                EngineLinkError::Transport(format!("in-process engine took no connection: {err}"))
            })?;
            let (read, write) = connection.split();
            let (link, _hello) =
                EngineLink::connect_split(read, write, self.config.clone()).await?;
            Ok(link)
        })
    }
}

#[cfg(test)]
mod tests;
