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
use goodfetch_engine::Identity;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::home::Home;
use goodfetch_engine::settings::{Resolved, SettingsError};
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
    DaemonTarget, Failure, FoundDaemon, Machine, MajorsPick, connect_target,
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
    pub(super) home: Home,
    pub(super) identity: Identity,
    pub(super) executable: Option<PathBuf>,
    pub(super) environment: BTreeMap<OsString, OsString>,
    pub(super) clock: Clock,
    pub(super) majors_pick: MajorsPick,
    pub(super) settings: Result<Resolved, SettingsError>,
    pub(super) connect_timeout: ConnectTimeout,
}

impl McpDaemonContext {
    pub(super) fn from_machine(machine: &Machine<'_>, connect_timeout: ConnectTimeout) -> Self {
        Self {
            home: machine.home.clone(),
            identity: machine.identity.clone(),
            executable: machine.executable.clone(),
            environment: machine.environment.clone(),
            clock: machine.clock,
            majors_pick: machine.majors_pick(),
            settings: machine.settings.clone(),
            connect_timeout,
        }
    }

    fn machine(&self) -> Machine<'_> {
        Machine {
            identity: &self.identity,
            home: &self.home,
            environment: &self.environment,
            executable: self.executable.clone(),
            clock: self.clock,
            settings: &self.settings,
        }
    }

    fn enrich_refusal(&self, error: &mut ErrorObject) {
        let executable = self.executable.clone().unwrap_or_default();
        discovery::enrich_refusal_object(
            error,
            RefusalSurface::Executable {
                product: self.identity.product,
                version: &self.identity.product_version,
                executable: &executable,
                channel: self.identity.channel,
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
        context.identity.product,
        context.identity.product_version.clone(),
        &current.token,
        &current.target,
        &context.environment,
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
    let started = context.clock.now();
    let mut current = initial;
    loop {
        let remaining = discovery::rest(context.connect_timeout, context.clock, started)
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
                        &context.home,
                        &context.identity.product_version,
                        handed_over_pid,
                        started,
                        context.connect_timeout,
                        context.clock,
                        handle,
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
                    let left = discovery::rest(context.connect_timeout, context.clock, started)
                        .map_err(|err| {
                            McpDaemonOpenError::DeadlineExceeded(Box::new(err.to_error_object()))
                        })?;
                    let sleep_for = left
                        .remaining()
                        .map_or(HANDOVER_POLL, |dur| HANDOVER_POLL.min(dur));
                    let poll = {
                        let _entered = handle.enter();
                        tokio::time::sleep(sleep_for)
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
            let home = context.home.clone();
            let version = context.identity.product_version.clone();
            let tasks = TaskTracker::new();
            match tasks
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
                        &context.home,
                        &context.identity.product_version,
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
    tasks: TaskTracker,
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
        let tasks = TaskTracker::new();
        let connector = Self {
            mode: DaemonDiscoveryMode::from_discovered(daemon, choice),
            initial_link: Arc::clone(&initial_link),
            context: Arc::new(context),
            handle,
            tasks: tasks.clone(),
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
        self.tasks.close();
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
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use goodfetch_engine::Channel;
    use goodfetch_engine::daemon::files::DaemonFiles;
    use goodfetch_engine::settings::SettingsFiles;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_mcp::engine::CallMeta;
    use goodfetch_protocol::daemon::DaemonEndpoint;
    use goodfetch_protocol::group::RUN_MOVED;
    use goodfetch_protocol::jsonrpc::{ErrorObject, Message, TraceContext};
    use rstest::rstest;
    use serde_json::{Map, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::runtime::{self, Threads};

    fn test_daemon_context(home: &Home, timeout: ConnectTimeout) -> McpDaemonContext {
        let version = ProductVersion::parse("0.1.0").unwrap();
        let identity = Identity {
            product: Product::Collie,
            product_version: version.clone(),
            channel: Channel::CratesIo,
        };
        let settings = SettingsFiles::of(home, &version).machine_settings(Product::Collie);
        let env = BTreeMap::new();
        let machine = Machine {
            identity: &identity,
            home,
            environment: &env,
            executable: Some(PathBuf::from("/usr/local/bin/goodfetch-collie")),
            clock: Clock::system(),
            settings: &settings,
        };
        McpDaemonContext::from_machine(&machine, timeout)
    }

    async fn send_json_reply(write: &mut (impl tokio::io::AsyncWrite + Unpin), payload: &Value) {
        let mut bytes = serde_json::to_vec(payload).unwrap();
        bytes.push(b'\n');
        write.write_all(&bytes).await.unwrap();
        write.flush().await.unwrap();
    }

    fn handover_refusal_json(id: &goodfetch_protocol::jsonrpc::RequestId, msg: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32000,
                "message": msg,
                "data": {
                    "code": "protocol_version_unsupported",
                    "retryable": false,
                    "handover": true,
                    "fix": "Wait for replacement."
                }
            }
        })
    }

    fn hello_ok_json(id: &goodfetch_protocol::jsonrpc::RequestId, instance: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocol_version": "0.1",
                "product": "collie",
                "product_version": "0.1.0",
                "engine_instance": instance,
                "timeouts": []
            }
        })
    }

    #[test]
    fn redirect_ca_file_prefers_tls_target_and_falls_back_to_ssl_cert_file() {
        let mut env = BTreeMap::new();
        env.insert(
            OsString::from("SSL_CERT_FILE"),
            OsString::from("/etc/ssl/env-ca.pem"),
        );

        let tls_with_ca = DaemonTarget::Tls {
            host: "localhost".to_owned(),
            port: 7878,
            label: "wss://localhost:7878".to_owned(),
            ca_file: Some(PathBuf::from("/etc/ssl/target-ca.pem")),
            loopback_localhost_fallback: false,
        };
        assert_eq!(
            redirect_ca_file(&tls_with_ca, &env),
            Some(PathBuf::from("/etc/ssl/target-ca.pem"))
        );

        let plain = DaemonTarget::Plain(DaemonEndpoint::Tcp(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            7878,
        )));
        assert_eq!(
            redirect_ca_file(&plain, &env),
            Some(PathBuf::from("/etc/ssl/env-ca.pem"))
        );

        let empty_env = BTreeMap::new();
        assert_eq!(redirect_ca_file(&plain, &empty_env), None);

        let cfg = daemon_link_config(
            Product::Collie,
            ProductVersion::parse("0.1.0").unwrap(),
            &DaemonToken::new("tok"),
            &tls_with_ca,
            &env,
            Some(Duration::from_millis(450)),
        );
        assert!(cfg.redirect_dialer.is_some());
        assert_eq!(cfg.connect_timeout, Some(Duration::from_millis(450)));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test writes a temporary goodfetch.toml before any async worker runs"
    )]
    fn resolve_connect_timeout_reads_project_file_and_falls_back_to_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_connect_timeout(Ok(dir.path().to_path_buf()))
                .unwrap()
                .remaining(),
            Some(Duration::from_secs(30))
        );

        std::fs::write(
            dir.path().join("goodfetch.toml"),
            "version = \"0.1\"\n\n[settings.timeout]\nconnect = 350\n",
        )
        .unwrap();
        let nested_dir = dir.path().join("sub").join("nested");
        std::fs::create_dir_all(&nested_dir).unwrap();

        assert_eq!(
            resolve_connect_timeout(Ok(nested_dir)).unwrap().remaining(),
            Some(Duration::from_millis(350))
        );
    }

    #[test]
    fn resolve_connect_timeout_rejects_unreadable_cwd() {
        let err =
            resolve_connect_timeout(Err(io::Error::new(io::ErrorKind::NotFound, "missing cwd")))
                .unwrap_err();
        assert_eq!(err.code(), ErrorCode::SETTING_INVALID);
    }

    #[rstest]
    #[case::malformed_toml("not = [valid toml", ErrorCode::SETTING_INVALID)]
    #[case::unsupported_format_version(
        "version = \"99.0\"\n\n[settings.timeout]\nconnect = 500\n",
        ErrorCode::FORMAT_VERSION_UNSUPPORTED
    )]
    #[case::zero_connect_timeout(
        "version = \"0.1\"\n\n[settings.timeout]\nconnect = 0\n",
        ErrorCode::SETTING_INVALID
    )]
    #[case::non_integer_connect_timeout(
        "version = \"0.1\"\n\n[settings.timeout]\nconnect = \"fast\"\n",
        ErrorCode::SETTING_INVALID
    )]
    fn resolve_connect_timeout_rejects_invalid_project_files(
        #[case] contents: &str,
        #[case] expected: ErrorCode,
    ) {
        let dir = tempfile::tempdir().unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "unit test writes invalid temporary goodfetch.toml files before any async worker runs"
        )]
        std::fs::write(dir.path().join("goodfetch.toml"), contents).unwrap();
        let err = resolve_connect_timeout(Ok(dir.path().to_path_buf())).unwrap_err();
        assert_eq!(err.code(), expected, "contents={contents:?} err={err:?}");
    }

    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "unit test uses a loopback TCP listener to exercise service-socket ADR 0098 handover"
    )]
    fn service_socket_handover_keeps_retrying_service_socket_without_overwriting_flag() {
        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let home = Home::new(dir.path().to_owned());
            let version = ProductVersion::parse("0.1.0").unwrap();
            let files = DaemonFiles::of(&home, &version);
            let _serving_lock = files.serving_lock().unwrap();

            // Publish a still-stopping Daemon's runtime file pointing to a dead port.
            let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dead_addr = dead.local_addr().unwrap();
            drop(dead);
            files
                .publish(&DaemonRuntimeFile {
                    version: version.clone(),
                    pid: 99_999,
                    endpoint: DaemonEndpoint::Tcp(dead_addr),
                    token: DaemonToken::new("stale-stopping-tok"),
                })
                .unwrap();

            // Service socket hands over on attempt 1, then activates the pick on attempt 2.
            let service_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let service_addr = service_listener.local_addr().unwrap();
            let tasks = TaskTracker::new();
            tasks.spawn(async move {
                let (s1, _) = service_listener.accept().await.unwrap();
                let (r1, mut w1) = s1.into_split();
                let line1 = BufReader::new(r1)
                    .lines()
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap();
                let Message::Request(h1) = serde_json::from_str(&line1).unwrap() else {
                    panic!("expected first service hello");
                };
                send_json_reply(
                    &mut w1,
                    &handover_refusal_json(&h1.id, "service Daemon handing over"),
                )
                .await;
                drop(w1);

                let (s2, _) = service_listener.accept().await.unwrap();
                let (r2, mut w2) = s2.into_split();
                let mut lines2 = BufReader::new(r2).lines();
                let second_line = lines2.next_line().await.unwrap().unwrap();
                let Message::Request(h2) = serde_json::from_str(&second_line).unwrap() else {
                    panic!("expected second service hello");
                };
                assert_eq!(h2.params.unwrap()["token"], "service-persistent-tok");
                send_json_reply(&mut w2, &hello_ok_json(&h2.id, "service-replacement-pick")).await;
                let _ = lines2.next_line().await;
            });

            let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
            let initial = DiscoveredMcpDaemon {
                target: DaemonTarget::Plain(DaemonEndpoint::Tcp(service_addr)),
                token: DaemonToken::new("service-persistent-tok"),
                remote: false,
                service: true,
                pid: None,
            };
            let (link, resolved) = open_verified_daemon_link(initial, &ctx, &Handle::current())
                .await
                .unwrap_or_else(|err| {
                    panic!(
                        "service handover must retry service socket instead of dead runtime file: {:?}",
                        err.into_engine_link_error()
                    )
                });
            assert!(resolved.service);
            link.close().await;
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn auto_unreachable_fails_closed_for_active_local_daemon_and_service_and_falls_back_when_stopped()
     {
        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let home = Home::new(dir.path().to_owned());
            let version = ProductVersion::parse("0.1.0").unwrap();
            let files = DaemonFiles::of(&home, &version);
            let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
            let target = DaemonTarget::Plain(DaemonEndpoint::Tcp(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                7878,
            )));

            // 1. Broken service socket always fails closed under Auto.
            let service_err = handle_mcp_daemon_open_error(
                Choice::Auto,
                McpDaemonOpenError::Unreachable {
                    target: target.clone(),
                    remote: false,
                    service: true,
                    message: "service down".to_owned(),
                },
                &ctx,
                &Handle::current(),
            )
            .await
            .expect_err("unreachable service must fail closed under Auto");
            assert_eq!(service_err.into_error().data.code, "daemon_unreachable");

            // 2. Active local Daemon holding serving_lock fails closed under Auto.
            let serving_lock = files.serving_lock().unwrap();
            files
                .publish(&DaemonRuntimeFile {
                    version: version.clone(),
                    pid: 42_424,
                    endpoint: DaemonEndpoint::Tcp(SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::LOCALHOST),
                        7878,
                    )),
                    token: DaemonToken::new("active-tok"),
                })
                .unwrap();
            let active_err = handle_mcp_daemon_open_error(
                Choice::Auto,
                McpDaemonOpenError::Unreachable {
                    target: target.clone(),
                    remote: false,
                    service: false,
                    message: "dropped hello".to_owned(),
                },
                &ctx,
                &Handle::current(),
            )
            .await
            .expect_err("unreachable active local Daemon must fail closed under Auto");
            assert_eq!(active_err.into_error().data.code, "daemon_unreachable");

            // 3. Once the local Daemon stops and releases serving_lock, Auto falls back.
            drop(serving_lock);
            handle_mcp_daemon_open_error(
                Choice::Auto,
                McpDaemonOpenError::Unreachable {
                    target,
                    remote: false,
                    service: false,
                    message: "stopped in race".to_owned(),
                },
                &ctx,
                &Handle::current(),
            )
            .await
            .unwrap_or_else(|err| {
                panic!(
                    "stopped local Daemon allows Auto fallback: {:?}",
                    err.into_error()
                )
            });
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "unit test uses a loopback TCP listener to exercise DaemonConnector ADR 0098 handover"
    )]
    fn daemon_connector_follows_local_adr_0098_handover_within_connect_timeout() {
        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let home = Home::new(dir.path().to_owned());
            let version = ProductVersion::parse("0.1.0").unwrap();

            let old_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let old_addr = old_listener.local_addr().unwrap();
            let new_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let new_addr = new_listener.local_addr().unwrap();

            let tasks = TaskTracker::new();
            let files = DaemonFiles::of(&home, &version);
            let _old_lock = files.serving_lock().unwrap();
            let old_pid = 11_111_u32;
            let new_pid = 22_222_u32;
            let old_file = DaemonRuntimeFile {
                version: version.clone(),
                pid: old_pid,
                endpoint: DaemonEndpoint::Tcp(old_addr),
                token: DaemonToken::new("old-tok"),
            };
            files.publish(&old_file).unwrap();

            // Old Daemon refuses hello with handover: true, then publishes replacement pick.
            let home_for_task = home.clone();
            let version_for_task = version.clone();
            tasks.spawn(async move {
                let (stream, _) = old_listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let line = lines.next_line().await.unwrap().unwrap();
                let Message::Request(hello) = serde_json::from_str(&line).unwrap() else {
                    panic!("expected hello");
                };
                send_json_reply(
                    &mut write,
                    &handover_refusal_json(&hello.id, "refused for handover"),
                )
                .await;
                drop(write);

                // Publish replacement pick runtime file.
                let replacement = DaemonRuntimeFile {
                    version: version_for_task.clone(),
                    pid: new_pid,
                    endpoint: DaemonEndpoint::Tcp(new_addr),
                    token: DaemonToken::new("new-tok"),
                };
                DaemonFiles::of(&home_for_task, &version_for_task)
                    .publish(&replacement)
                    .unwrap();

                let (stream2, _) = new_listener.accept().await.unwrap();
                let (read2, mut write2) = stream2.into_split();
                let mut lines2 = BufReader::new(read2).lines();
                let second_line = lines2.next_line().await.unwrap().unwrap();
                let Message::Request(hello2) = serde_json::from_str(&second_line).unwrap() else {
                    panic!("expected replacement hello");
                };
                assert_eq!(hello2.params.unwrap()["token"], "new-tok");
                send_json_reply(&mut write2, &hello_ok_json(&hello2.id, "replacement-pick")).await;
                let _ = lines2.next_line().await;
            });

            let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
            let (connector, cleanup) = DaemonConnector::new(
                DiscoveredMcpDaemon::from_runtime_file(old_file),
                Choice::Auto,
                ctx,
                Handle::current(),
                None,
            );
            let link = connector
                .connect()
                .await
                .expect("DaemonConnector must follow handover to replacement pick");
            link.close().await;
            cleanup.shutdown().await;
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn in_memory_connector_disables_redirects_and_surfaces_run_moved_unchanged() {
        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let tasks = TaskTracker::new();
            let (network, dialer) = transport::in_memory();
            let (mut listener, _) = Network::InMemory(network)
                .listen_at(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();

            tasks.spawn(async move {
                let conn = listener.accept().await.unwrap();
                let (read, mut write) = conn.split();
                let mut lines = BufReader::new(read).lines();

                // Answer hello.
                let hello_line = lines.next_line().await.unwrap().unwrap();
                let Message::Request(hello) = serde_json::from_str(&hello_line).unwrap() else {
                    panic!("expected hello request");
                };
                let mut reply = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": hello.id,
                    "result": {
                        "protocol_version": "0.1",
                        "product": "collie",
                        "product_version": "0.1.0",
                        "engine_instance": "in-memory-test",
                        "timeouts": []
                    }
                }))
                .unwrap();
                reply.push(b'\n');
                write.write_all(&reply).await.unwrap();
                write.flush().await.unwrap();

                // Answer the tool call with run_moved carrying a valid advertise_url.
                let call_line = lines.next_line().await.unwrap().unwrap();
                let Message::Request(call) = serde_json::from_str(&call_line).unwrap() else {
                    panic!("expected tool call");
                };
                let mut details = Map::new();
                details.insert("run_id".to_owned(), json!("run-1"));
                details.insert("advertise_url".to_owned(), json!("ws://127.0.0.1:9"));
                let err = ErrorObject::from_definition(
                    &RUN_MOVED,
                    "Run moved to another member.".to_owned(),
                    details,
                );
                let mut err_reply = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": call.id,
                    "error": err,
                }))
                .unwrap();
                err_reply.push(b'\n');
                write.write_all(&err_reply).await.unwrap();
                write.flush().await.unwrap();
            });

            let config = in_memory_link_config(
                Product::Collie,
                ProductVersion::parse("0.1.0").unwrap(),
                None,
            );
            assert!(config.redirect_dialer.is_none());
            assert!(config.connect_timeout.is_none());

            let connector = InMemoryConnector { dialer, config };
            let link = connector.connect().await.expect("in-memory connect ok");
            let err = link
                .call(
                    "run.report",
                    Map::new(),
                    TraceContext::default(),
                    None,
                    CallMeta::default(),
                    CancellationToken::new(),
                )
                .await
                .expect_err("InMemoryConnector must surface run_moved unchanged");
            assert_eq!(err.data.code, "run_moved");

            link.close().await;
            tasks.close();
            tasks.wait().await;
        });
    }

    #[expect(
        clippy::disallowed_types,
        reason = "unit test helper binds a loopback TCP listener acting as one scripted Daemon generation"
    )]
    async fn spawn_one_shot_hello_daemon(
        tasks: &TaskTracker,
        expected_token: &'static str,
        instance: &'static str,
    ) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tasks.spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let hello_line = lines.next_line().await.unwrap().unwrap();
            let Message::Request(hello) = serde_json::from_str(&hello_line).unwrap() else {
                panic!("expected hello");
            };
            assert_eq!(hello.params.unwrap()["token"], expected_token);
            send_json_reply(&mut write, &hello_ok_json(&hello.id, instance)).await;
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(Message::Request(req)) = serde_json::from_str(&line) {
                    send_json_reply(
                        &mut write,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req.id,
                            "result": { "instance": instance }
                        }),
                    )
                    .await;
                }
            }
        });
        addr
    }

    #[test]
    fn local_daemon_connector_rediscovers_daemon_json_fresh_token_and_port_on_reconnect() {
        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let home = Home::new(dir.path().to_owned());
            let version = ProductVersion::parse("0.1.0").unwrap();
            let files = DaemonFiles::of(&home, &version);
            let tasks = TaskTracker::new();

            // Generation 1 local Daemon with 32-byte hex token and port 1.
            let token1 = "1111111111111111111111111111111111111111111111111111111111111111";
            let addr1 = spawn_one_shot_hello_daemon(&tasks, token1, "local-gen-1").await;
            let lock1 = files.serving_lock().unwrap();
            let gen1_runtime = DaemonRuntimeFile {
                version: version.clone(),
                pid: 31_001,
                endpoint: DaemonEndpoint::Tcp(addr1),
                token: DaemonToken::new(token1),
            };
            files.publish(&gen1_runtime).unwrap();

            let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
            let (initial_link, resolved1) = open_verified_daemon_link(
                DiscoveredMcpDaemon::from_runtime_file(gen1_runtime),
                &ctx,
                &Handle::current(),
            )
            .await
            .unwrap_or_else(|err| {
                panic!("initial open failed: {:?}", err.into_engine_link_error())
            });

            let (connector, cleanup) = DaemonConnector::new(
                resolved1,
                Choice::Auto,
                ctx,
                Handle::current(),
                Some(initial_link),
            );

            // First connect() reuses the already-open initial link.
            let link1 = connector.connect().await.expect("reuse initial link");
            let r1 = link1
                .call(
                    "run.report",
                    Map::new(),
                    TraceContext::default(),
                    None,
                    CallMeta::default(),
                    CancellationToken::new(),
                )
                .await
                .expect("call on gen 1");
            assert_eq!(r1["instance"], "local-gen-1");
            link1.close().await;
            drop(lock1);

            // Simulate local Daemon restart: new serving lock, brand-new 32-byte token & new port.
            let token2 = "2222222222222222222222222222222222222222222222222222222222222222";
            let addr2 = spawn_one_shot_hello_daemon(&tasks, token2, "local-gen-2").await;
            let _lock2 = files.serving_lock().unwrap();
            files
                .publish(&DaemonRuntimeFile {
                    version: version.clone(),
                    pid: 31_002,
                    endpoint: DaemonEndpoint::Tcp(addr2),
                    token: DaemonToken::new(token2),
                })
                .unwrap();

            // Reconnect MUST re-read daemon.json to pick up token2 and addr2.
            let link2 = connector
                .connect()
                .await
                .expect("rediscover restarted local Daemon");
            let r2 = link2
                .call(
                    "run.report",
                    Map::new(),
                    TraceContext::default(),
                    None,
                    CallMeta::default(),
                    CancellationToken::new(),
                )
                .await
                .expect("call on gen 2");
            assert_eq!(r2["instance"], "local-gen-2");

            link2.close().await;
            cleanup.shutdown().await;
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn choice_auto_fails_closed_when_local_daemon_stopped_and_choice_daemon_attempts_start() {
        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let home = Home::new(dir.path().to_owned());
            let version = ProductVersion::parse("0.1.0").unwrap();
            let files = DaemonFiles::of(&home, &version);
            let tasks = TaskTracker::new();

            let stale_discovered = DiscoveredMcpDaemon {
                target: DaemonTarget::Plain(DaemonEndpoint::Tcp(SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    9,
                ))),
                token: DaemonToken::new("stale-tok"),
                remote: false,
                service: false,
                pid: Some(40_001),
            };

            // 1. Choice::Auto when no local Daemon is running -> fails closed with Transport
            //    (NEVER silently switches to an in-process Attached engine).
            let ctx_auto =
                test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
            let (auto_connector, auto_cleanup) = DaemonConnector::new(
                stale_discovered.clone(),
                Choice::Auto,
                ctx_auto,
                Handle::current(),
                None,
            );
            let stopped_err = auto_connector
                .connect()
                .await
                .expect_err("Auto connector must fail closed when local Daemon is stopped");
            assert!(
                matches!(stopped_err, EngineLinkError::Transport(ref msg) if msg.contains("not running")),
                "unexpected Auto stopped error: {stopped_err:?}"
            );

            // 2. Choice::Daemon when no local Daemon is running invokes `daemon_for_mcp(true)`
            //    (which checks machine settings before starting); an unreadable settings error
            //    surfaces as EngineLinkError::Refused proving the start path ran.
            let mut ctx_daemon =
                test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
            ctx_daemon.settings = Err(SettingsError::Invalid {
                key: "daemon.idle_timeout".to_owned(),
                layer: None,
                reason: "forced invalid machine setting for start-path check".to_owned(),
            });
            let (daemon_connector, daemon_cleanup) = DaemonConnector::new(
                stale_discovered,
                Choice::Daemon,
                ctx_daemon,
                Handle::current(),
                None,
            );
            let start_err = daemon_connector
                .connect()
                .await
                .expect_err("Daemon connector must attempt start path and surface Refused");
            assert!(
                matches!(start_err, EngineLinkError::Refused(ref obj) if obj.data.code == "setting_invalid"),
                "expected setting_invalid Refused from start path, got: {start_err:?}"
            );

            // 3. Once a local Daemon starts and publishes daemon.json, Choice::Auto reconnects.
            let live_token = "3333333333333333333333333333333333333333333333333333333333333333";
            let live_addr = spawn_one_shot_hello_daemon(&tasks, live_token, "local-restarted").await;
            let _serving_lock = files.serving_lock().unwrap();
            files
                .publish(&DaemonRuntimeFile {
                    version,
                    pid: 40_002,
                    endpoint: DaemonEndpoint::Tcp(live_addr),
                    token: DaemonToken::new(live_token),
                })
                .unwrap();

            let link = auto_connector
                .connect()
                .await
                .expect("Auto connector reconnects once local Daemon is running again");
            let reply = link
                .call(
                    "run.report",
                    Map::new(),
                    TraceContext::default(),
                    None,
                    CallMeta::default(),
                    CancellationToken::new(),
                )
                .await
                .expect("call succeeds after local Daemon returns");
            assert_eq!(reply["instance"], "local-restarted");

            link.close().await;
            auto_cleanup.shutdown().await;
            daemon_cleanup.shutdown().await;
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn remote_daemon_connector_retains_configured_url_and_token_ignoring_local_daemon_json() {
        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let home = Home::new(dir.path().to_owned());
            let version = ProductVersion::parse("0.1.0").unwrap();
            let files = DaemonFiles::of(&home, &version);
            let tasks = TaskTracker::new();

            // Publish an unrelated local daemon.json pointing to a dead port with a different token.
            let _local_lock = files.serving_lock().unwrap();
            files
                .publish(&DaemonRuntimeFile {
                    version,
                    pid: 55_555,
                    endpoint: DaemonEndpoint::Tcp(SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::LOCALHOST),
                        9,
                    )),
                    token: DaemonToken::new("local-should-be-ignored"),
                })
                .unwrap();

            let remote_addr =
                spawn_one_shot_hello_daemon(&tasks, "remote-configured-tok", "remote-daemon").await;
            let remote = DiscoveredMcpDaemon {
                target: DaemonTarget::Plain(DaemonEndpoint::Tcp(remote_addr)),
                token: DaemonToken::new("remote-configured-tok"),
                remote: true,
                service: false,
                pid: None,
            };
            let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
            let (connector, cleanup) =
                DaemonConnector::new(remote, Choice::Auto, ctx, Handle::current(), None);

            let link = connector
                .connect()
                .await
                .expect("remote connector must use configured target and token");
            let reply = link
                .call(
                    "run.report",
                    Map::new(),
                    TraceContext::default(),
                    None,
                    CallMeta::default(),
                    CancellationToken::new(),
                )
                .await
                .expect("remote call ok");
            assert_eq!(reply["instance"], "remote-daemon");

            link.close().await;
            cleanup.shutdown().await;
            tasks.close();
            tasks.wait().await;
        });
    }

    #[test]
    fn in_memory_connector_fails_closed_when_attached_engine_stops_without_restarting() {
        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let (network, dialer) = transport::in_memory();
            let (listener, _) = Network::InMemory(network)
                .listen_at(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            // Simulate the in-process Attached engine exiting (dropping its listener).
            drop(listener);

            let connector = InMemoryConnector {
                dialer,
                config: in_memory_link_config(
                    Product::Collie,
                    ProductVersion::parse("0.1.0").unwrap(),
                    None,
                ),
            };
            let err = connector
                .connect()
                .await
                .expect_err("dead in-process Attached engine must never restart in place (ADR 0148)");
            assert!(
                matches!(err, EngineLinkError::Transport(ref msg) if msg.contains("in-process engine")),
                "unexpected InMemoryConnector error: {err:?}"
            );
        });
    }
}
