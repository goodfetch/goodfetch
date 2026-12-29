//! Engine connectors and Daemon WebSocket `run_moved` redirect dialer for
//! `goodfetch-collie mcp` / `goodfetch-foxhound mcp` (ADRs 0049, 0055, 0060,
//! 0083; spec #5151, ticket #5159).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use goodfetch_collie_client::transport::{AdvertiseDialError, open_advertise_websocket};
use goodfetch_engine::settings::{
    Resolved, find_project, get_or_default, nested, project_settings,
};
use goodfetch_engine::transport::InMemoryDialer;
use goodfetch_mcp::engine::{
    DialFuture, EngineConnector, EngineLink, EngineLinkConfig, EngineLinkError, RedirectDialError,
    RedirectDialer, SharedRedirectDialer,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::DaemonToken;
use goodfetch_protocol::settings::TIMEOUT_CONNECT;

use super::super::daemon::{DaemonTarget, connect_target};
use crate::engine_choice::ca_file_of;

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
/// `SSL_CERT_FILE` in `environment` via [`ca_file_of`].
pub(super) fn redirect_ca_file(
    target: &DaemonTarget,
    environment: &BTreeMap<OsString, OsString>,
) -> Option<PathBuf> {
    match target {
        DaemonTarget::Tls {
            ca_file: Some(path),
            ..
        } => Some(path.clone()),
        _ => ca_file_of(environment),
    }
}

/// Resolves `timeout.connect` for MCP Daemon redirects: reads the nearest
/// `goodfetch.toml` project file upward from `cwd` (`TIMEOUT_CONNECT` is
/// `Authority::ProjectFileAlone`, ADR 0083) and falls back to machine Settings
/// / the protocol default (30 s).
pub(super) fn resolve_connect_timeout(settings: Option<&Resolved>, cwd: Option<&Path>) -> Duration {
    if let Some(dir) = cwd
        && let Some(project_path) = find_project(dir)
        && let Ok(Some(map)) = project_settings(&project_path)
        && let Some(ms) = nested(&map, TIMEOUT_CONNECT.name)
            .and_then(serde_json::Value::as_u64)
            .filter(|&ms| ms >= 1)
    {
        return Duration::from_millis(ms);
    }
    get_or_default(settings, &TIMEOUT_CONNECT)
}

/// Builds an [`EngineLinkConfig`] for a Daemon Connection with single-hop
/// `run_moved` WebSocket redirection enabled (ADR 0055).
pub(super) fn daemon_link_config(
    product: Product,
    product_version: ProductVersion,
    token: &DaemonToken,
    target: &DaemonTarget,
    environment: &BTreeMap<OsString, OsString>,
    connect_timeout: Duration,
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
        connect_timeout: Some(connect_timeout),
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

pub(super) struct DaemonConnector {
    pub(super) target: DaemonTarget,
    pub(super) config: EngineLinkConfig,
}

impl EngineConnector for DaemonConnector {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>> {
        Box::pin(async move {
            let connection = connect_target(&self.target).await.map_err(|err| {
                EngineLinkError::Transport(format!(
                    "the Daemon at {} does not answer: {err}",
                    self.target
                ))
            })?;
            let (read, write) = connection.split();
            let (link, _hello) =
                EngineLink::connect_split(read, write, self.config.clone()).await?;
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

    use goodfetch_engine::transport::{self, Network};
    use goodfetch_mcp::engine::CallMeta;
    use goodfetch_protocol::daemon::DaemonEndpoint;
    use goodfetch_protocol::group::RUN_MOVED;
    use goodfetch_protocol::jsonrpc::{ErrorObject, Message, TraceContext};
    use serde_json::{Map, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::TaskTracker;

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
            Duration::from_millis(450),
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
            resolve_connect_timeout(None, Some(dir.path())),
            Duration::from_secs(30)
        );

        std::fs::write(
            dir.path().join("goodfetch.toml"),
            "version = \"0.1\"\n\n[settings.timeout]\nconnect = 350\n",
        )
        .unwrap();
        let nested_dir = dir.path().join("sub").join("nested");
        std::fs::create_dir_all(&nested_dir).unwrap();

        assert_eq!(
            resolve_connect_timeout(None, Some(&nested_dir)),
            Duration::from_millis(350)
        );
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
