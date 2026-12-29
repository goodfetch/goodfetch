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
use goodfetch_engine::settings::Resolved;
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
pub(super) fn resolve_connect_timeout(
    settings: Option<&Resolved>,
    cwd: io::Result<PathBuf>,
) -> Result<ConnectTimeout, Error> {
    discovery::resolve_mcp_connect_timeout(settings, cwd)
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
            connect_timeout,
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
        remaining.remaining(),
    );

    let connect_and_hello = async {
        let connection = connect_target(&current.target).await.map_err(|err| {
            McpDaemonOpenError::Unreachable {
                target: current.target.clone(),
                remote: current.remote,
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
    let tasks = TaskTracker::new();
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
                if current.pid.is_some() {
                    let replacement = discovery::wait_for_handover_pick(
                        &context.home,
                        &context.identity.product_version,
                        current.pid,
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
                    let left = discovery::rest(context.connect_timeout, context.clock, started)
                        .map_err(|err| {
                            McpDaemonOpenError::DeadlineExceeded(Box::new(err.to_error_object()))
                        })?;
                    let sleep_for = left
                        .remaining()
                        .map_or(HANDOVER_POLL, |dur| HANDOVER_POLL.min(dur));
                    tokio::time::sleep(sleep_for).await;
                    let home = context.home.clone();
                    let version = context.identity.product_version.clone();
                    if let Ok(Ok(Some(found))) = tasks
                        .spawn_blocking_on(
                            move || discovery::running_local_daemon(&home, &version),
                            handle,
                        )
                        .await
                    {
                        current = DiscoveredMcpDaemon::from_runtime_file(found);
                    }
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
///   `choice == Choice::Auto` and a **local** Daemon refused by Product/version
///   or was unreachable.
/// - Returns `Err(Failure)` (failing closed, with [`Failure::DaemonRefused`]
///   for exit code `DAEMON_REFUSED` under `Choice::Daemon`) for all remote
///   Daemons, `Choice::Daemon`, handover timeouts, and other refusals.
pub(super) fn handle_mcp_daemon_open_error(
    choice: Choice,
    error: McpDaemonOpenError,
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
            message,
        } => {
            if remote {
                return Err(Failure::of(unreachable(
                    message,
                    "Start the Daemon `GOODFETCH_URL` names with the matching `GOODFETCH_TOKEN`, or unset `GOODFETCH_URL` to use this machine's engine.",
                )));
            }
            if choice == Choice::Daemon {
                return Err(Failure::of(unreachable(
                    message,
                    "Restart the Daemon with `daemon restart` and try again.",
                )));
            }
            tracing::warn!(%target, "{message}; running engine in-process");
            Ok(())
        }
        McpDaemonOpenError::Refused(error)
        | McpDaemonOpenError::DeadlineExceeded(error)
        | McpDaemonOpenError::DiscoveryFailed(error) => Err(Failure::of(*error)),
    }
}

pub(super) struct DaemonConnector {
    current: Mutex<DiscoveredMcpDaemon>,
    initial_link: Arc<Mutex<Option<EngineLink>>>,
    context: McpDaemonContext,
    handle: Handle,
}

impl DaemonConnector {
    pub(super) fn new(
        daemon: DiscoveredMcpDaemon,
        context: McpDaemonContext,
        handle: Handle,
        initial_link: Option<EngineLink>,
    ) -> (Self, Arc<Mutex<Option<EngineLink>>>) {
        let initial_link = Arc::new(Mutex::new(initial_link));
        let connector = Self {
            current: Mutex::new(daemon),
            initial_link: Arc::clone(&initial_link),
            context,
            handle,
        };
        (connector, initial_link)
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
            let initial = self.current.lock().clone();
            let (link, resolved) = open_verified_daemon_link(initial, &self.context, &self.handle)
                .await
                .map_err(McpDaemonOpenError::into_engine_link_error)?;
            *self.current.lock() = resolved;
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
    use serde_json::{Map, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::runtime::{self, Threads};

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
            resolve_connect_timeout(None, Ok(dir.path().to_path_buf()))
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
            resolve_connect_timeout(None, Ok(nested_dir))
                .unwrap()
                .remaining(),
            Some(Duration::from_millis(350))
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test writes invalid temporary goodfetch.toml files before any async worker runs"
    )]
    fn resolve_connect_timeout_rejects_unreadable_cwd_malformed_file_and_invalid_values() {
        let err = resolve_connect_timeout(
            None,
            Err(io::Error::new(io::ErrorKind::NotFound, "missing cwd")),
        )
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::SETTING_INVALID);

        for (contents, expected) in [
            ("not = [valid toml", ErrorCode::SETTING_INVALID),
            (
                "version = \"99.0\"\n\n[settings.timeout]\nconnect = 500\n",
                ErrorCode::FORMAT_VERSION_UNSUPPORTED,
            ),
            (
                "version = \"0.1\"\n\n[settings.timeout]\nconnect = 0\n",
                ErrorCode::SETTING_INVALID,
            ),
            (
                "version = \"0.1\"\n\n[settings.timeout]\nconnect = \"fast\"\n",
                ErrorCode::SETTING_INVALID,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("goodfetch.toml"), contents).unwrap();
            let err = resolve_connect_timeout(None, Ok(dir.path().to_path_buf())).unwrap_err();
            assert_eq!(err.code(), expected, "contents={contents:?} err={err:?}");
        }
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
            let identity = Identity {
                product: Product::Collie,
                product_version: version.clone(),
                channel: Channel::CratesIo,
            };
            let settings = SettingsFiles::of(&home, &version).machine_settings(Product::Collie);
            let env = BTreeMap::new();
            let machine = Machine {
                identity: &identity,
                home: &home,
                environment: &env,
                executable: Some(PathBuf::from("/usr/local/bin/goodfetch-collie")),
                clock: Clock::system(),
                settings: &settings,
            };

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
                let mut reply = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": hello.id,
                    "error": {
                        "code": -32000,
                        "message": "refused for handover",
                        "data": {
                            "code": "protocol_version_unsupported",
                            "retryable": false,
                            "handover": true,
                            "fix": "Wait for replacement."
                        }
                    }
                }))
                .unwrap();
                reply.push(b'\n');
                write.write_all(&reply).await.unwrap();
                write.flush().await.unwrap();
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
                let mut ok_reply = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": hello2.id,
                    "result": {
                        "protocol_version": "0.1",
                        "product": "collie",
                        "product_version": "0.1.0",
                        "engine_instance": "replacement-pick",
                        "timeouts": []
                    }
                }))
                .unwrap();
                ok_reply.push(b'\n');
                write2.write_all(&ok_reply).await.unwrap();
                write2.flush().await.unwrap();
                let _ = lines2.next_line().await;
            });

            let ctx = McpDaemonContext::from_machine(
                &machine,
                ConnectTimeout::after(Duration::from_secs(3)),
            );
            let (connector, _unused) = DaemonConnector::new(
                DiscoveredMcpDaemon::from_runtime_file(old_file),
                ctx,
                Handle::current(),
                None,
            );
            let link = connector
                .connect()
                .await
                .expect("DaemonConnector must follow handover to replacement pick");
            link.close().await;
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
}
