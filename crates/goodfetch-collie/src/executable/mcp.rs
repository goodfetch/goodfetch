//! `goodfetch-collie mcp` (and `goodfetch-foxhound mcp`): serves the Model
//! Context Protocol over stdio by default, or over Streamable HTTP with
//! `--http [ADDRESS]` (ADRs 0011, 0017, 0024, 0041, 0067, 0070, 0090;
//! spec #608). Connects to a running or configured Daemon when available, or
//! runs the engine in-process (`--attached` and `--daemon` force either).
//! Over stdio, stdout carries only JSON-RPC lines; over `--http`, stdout
//! carries only the single `{ address, token }` startup record printed by the
//! CLI's writer; logs always go to stderr through `tracing`.

mod connector;
mod docs;

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use connector::{
    DaemonConnector, DiscoveredMcpDaemon, InMemoryConnector, McpDaemonContext,
    handle_mcp_daemon_open_error, in_memory_link_config, open_verified_daemon_link,
    resolve_connect_timeout,
};
use goodfetch_collie_client::ConnectTimeout;
use goodfetch_engine::audit::{AuditLog, Origin};
use goodfetch_engine::daemon::{DaemonOptions, Drain, Holds, NoHandover};
use goodfetch_engine::endpoint::{Refusals, Termination};
use goodfetch_engine::ops::Ops;
use goodfetch_engine::settings::{Resolved, SettingsError, get_or_default};
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_engine::tls::ServingCertificate;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_mcp::continuation::{ContinuationClock, ContinuationConfig, ContinuationLimits};
use goodfetch_mcp::engine::{EngineConnector, EngineLink, SharedEngineConnector};
use goodfetch_mcp::oauth::{
    EpochSecondsClock, OAuthConfig, OAuthResourceServer, SharedOAuthMetadataFetcher,
};
use goodfetch_mcp::profiles::{ProfileName, ResolvedProfile, code_mode_declarations};
use goodfetch_mcp::resources::{EmbeddedSkillFile, ResourceStore};
use goodfetch_mcp::server::{McpServer, ServerOptions};
use goodfetch_mcp::transports::{
    self, BoundHttpServer, DEFAULT_HTTP_BIND, HttpAuth, HttpOAuthFetcher, HttpRefusalRecorder,
    HttpServerConfig, HttpTls, HttpTlsAcceptor, SharedRefusalRecorder, SharedTlsAcceptor,
};
use goodfetch_protocol::audit::{Actor, Listener, RefusalReason, TLS_TERMINATED_UPSTREAM};
use goodfetch_protocol::catalog::{Product, Setting};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::{TLS_CERT_FILE, TLS_KEY_FILE, TLS_UPSTREAM};
use goodfetch_protocol::mcp::{
    CONTINUATION_ENABLED, CONTINUATION_MAX_CONCURRENT_CALLS, CONTINUATION_MAX_READ_BYTES,
    CONTINUATION_MAX_RETAINED_BYTES, CONTINUATION_MAX_WAIT_MS, CONTINUATION_RETENTION_MS,
    OAUTH_AUDIENCE, OAUTH_ISSUER, PROFILE,
};
use goodfetch_protocol::settings::SettingsLayer;
use secrecy::SecretString;
use serde::Serialize;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::daemon::{Failure, Machine, tls as daemon_tls};
use super::engine_choice::{Choice, EngineFlags};
use super::output;
use super::skills::Skills;
use crate::runtime::{self, Threads};

/// Arguments for the `mcp` command.
#[derive(Clone, Debug, clap::Args)]
pub(super) struct Arguments {
    /// Tool profile to serve (overrides `mcp.profile`).
    #[arg(long, value_name = "NAME")]
    pub(super) profile: Option<String>,
    /// Enable Code mode (`code_mode_run`) alongside the active profile, with
    /// `goodfetch://code-mode/declarations` trimmed strictly to that profile.
    #[arg(long)]
    pub(super) code_mode: bool,
    /// Serve MCP over Streamable HTTP instead of stdio, binding `ADDRESS`
    /// (`127.0.0.1:0` by default). Prints one `{ address, token }` JSON record
    /// on stdout before serving.
    #[arg(
        long,
        value_name = "ADDRESS",
        num_args = 0..=1,
        default_missing_value = DEFAULT_HTTP_BIND
    )]
    pub(super) http: Option<String>,
    #[command(flatten)]
    pub(super) engine: EngineFlags,
}

/// Startup record printed once on stdout by `mcp --http` before serving
/// (ADRs 0011, 0017, 0067; issues 1365 and 1367). Remote OAuth 2.1 servers
/// omit `token` because they hold no shared secret.
#[derive(Serialize)]
struct HttpStartupRecord {
    address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

/// Resolves the MCP profile from `--profile`, an explicitly configured
/// `mcp.profile`, or the Product's default (`browser` for Collie, `crawl` for
/// Foxhound).
fn resolve_profile(
    product: Product,
    flag: Option<&str>,
    settings: Option<&goodfetch_engine::settings::Resolved>,
) -> Result<ProfileName, (&'static str, String, u8)> {
    if let Some(raw) = flag {
        let Some(parsed) = ProfileName::parse(raw) else {
            let valid = ProfileName::for_product(product)
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err((
                "setting_invalid",
                format!("unknown MCP profile `{raw}` (expected one of: {valid})"),
                2,
            ));
        };
        if !product.contains(parsed.product()) {
            return Err((
                "not_in_product",
                format!(
                    "MCP profile `{raw}` requires {} (not available in {})",
                    parsed.product().name(),
                    product.name()
                ),
                10,
            ));
        }
        return Ok(parsed);
    }
    let configured_explicit = settings
        .and_then(|resolved| resolved.effective(&PROFILE))
        .is_some_and(|effective| effective.layer != SettingsLayer::Default);
    if configured_explicit {
        let configured: &str = get_or_default(settings, &PROFILE);
        if let Some(parsed) =
            ProfileName::parse(configured).filter(|profile| product.contains(profile.product()))
        {
            return Ok(parsed);
        }
    }
    Ok(ProfileName::default_for(product))
}

fn build_resources(product: Product, version: &str, skills: Skills) -> ResourceStore {
    let skill_files = skills
        .files()
        .iter()
        .map(|file| EmbeddedSkillFile {
            path: file.path.to_owned(),
            contents: file.contents.to_vec(),
        })
        .collect();
    ResourceStore::from_embedded(product, version, docs::embedded_docs(product), skill_files)
}

fn build_continuation_config(
    settings: Option<&goodfetch_engine::settings::Resolved>,
    clock: goodfetch_engine::clock::Clock,
) -> Option<ContinuationConfig> {
    let enabled: bool = get_or_default(settings, &CONTINUATION_ENABLED);
    if !enabled {
        return None;
    }
    let duration_ms = |setting| {
        settings
            .and_then(|s| s.get::<Option<Duration>>(setting))
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    };
    let limits = ContinuationLimits {
        retention_ms: duration_ms(&CONTINUATION_RETENTION_MS),
        max_concurrent_calls: settings
            .and_then(|s| s.get::<Option<u64>>(&CONTINUATION_MAX_CONCURRENT_CALLS)),
        max_retained_bytes: settings
            .and_then(|s| s.get::<Option<u64>>(&CONTINUATION_MAX_RETAINED_BYTES)),
        max_read_bytes: settings.and_then(|s| s.get::<Option<u64>>(&CONTINUATION_MAX_READ_BYTES)),
        max_wait_ms: duration_ms(&CONTINUATION_MAX_WAIT_MS),
    };
    let cont_clock = ContinuationClock::new(move || {
        u64::try_from(
            clock
                .wall()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX)
    });
    Some(ContinuationConfig {
        limits,
        clock: cont_clock,
    })
}

fn build_server_options(
    arguments: &Arguments,
    engine: &Engine,
    settings: Option<&goodfetch_engine::settings::Resolved>,
    clock: goodfetch_engine::clock::Clock,
    skills: Skills,
) -> Result<ServerOptions, (&'static str, String, u8)> {
    let product = engine.identity().product;
    let version = engine.identity().product_version.to_string();
    let profile_name = resolve_profile(product, arguments.profile.as_deref(), settings)?;
    let mut profile = ResolvedProfile::for_product(product, profile_name);
    let mut resources = build_resources(product, &version, skills);
    if arguments.code_mode {
        profile = profile.with_code_mode(product, profile_name);
        resources.insert_code_mode_declarations(code_mode_declarations(product, profile_name));
    }
    let continuation = build_continuation_config(settings, clock);
    if continuation
        .as_ref()
        .is_some_and(|cfg| cfg.limits.is_configured())
    {
        profile = profile.with_continuation();
    }
    Ok(ServerOptions {
        product,
        version,
        profile,
        resources,
        continuation,
    })
}

/// Parses an `--http` bind address (`127.0.0.1:0`, `[::1]:8080`, or `localhost:<port>`).
fn parse_http_bind(raw: &str) -> Result<SocketAddr, String> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Some(port_str) = raw
        .strip_prefix("localhost:")
        .or_else(|| raw.strip_prefix("LOCALHOST:"))
        && let Ok(port) = port_str.parse::<u16>()
    {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    Err(format!(
        "setting_invalid: `--http` address `{raw}` is not a valid `host:port` socket address"
    ))
}

struct AuditRefusalRecorder {
    refusals: Refusals,
}

impl HttpRefusalRecorder for AuditRefusalRecorder {
    fn record(&self, reason: RefusalReason) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.refusals.refused(Listener::McpHttp, reason).await;
        })
    }
}

struct ServingCertificateAcceptor {
    certificate: ServingCertificate,
    owner: Arc<TaskOwner>,
}

impl HttpTlsAcceptor for ServingCertificateAcceptor {
    fn acceptor(&self) -> Pin<Box<dyn Future<Output = tokio_rustls::TlsAcceptor> + Send + '_>> {
        Box::pin(async move { self.certificate.acceptor(&self.owner).await })
    }
}

fn setting_layer(settings: &Resolved, setting: &Setting) -> SettingsLayer {
    settings
        .effective(setting)
        .map_or(SettingsLayer::Default, |effective| effective.layer)
}

fn resolve_http_security(
    bind: SocketAddr,
    settings: &Resolved,
) -> Result<(Termination, Option<OAuthConfig>), SettingsError> {
    let termination = daemon_tls::open_termination(settings)?;
    let issuer = settings
        .get::<Option<&str>>(&OAUTH_ISSUER)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let audience = settings
        .get::<Option<&str>>(&OAUTH_AUDIENCE)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if !bind.ip().is_loopback() {
        if matches!(termination, Termination::Plain) {
            return Err(SettingsError::Invalid {
                key: TLS_CERT_FILE.name.to_owned(),
                layer: None,
                reason: format!(
                    "`{bind}` is not a loopback address: remote `mcp --http` requires TLS; set `{}` and `{}`, or `{}` behind an ingress that terminates TLS",
                    TLS_CERT_FILE.name, TLS_KEY_FILE.name, TLS_UPSTREAM.name
                ),
            });
        }
        let Some(issuer) = issuer else {
            return Err(SettingsError::Invalid {
                key: OAUTH_ISSUER.name.to_owned(),
                layer: Some(setting_layer(settings, &OAUTH_ISSUER)),
                reason: format!(
                    "`{bind}` is not a loopback address: remote `mcp --http` requires OAuth 2.1; set `{}` and `{}` in user configuration or an Operator policy",
                    OAUTH_ISSUER.name, OAUTH_AUDIENCE.name
                ),
            });
        };
        let Some(audience) = audience else {
            return Err(SettingsError::Invalid {
                key: OAUTH_AUDIENCE.name.to_owned(),
                layer: Some(setting_layer(settings, &OAUTH_AUDIENCE)),
                reason: format!(
                    "`{bind}` is not a loopback address: remote `mcp --http` requires OAuth 2.1; set `{}` alongside `{}` in user configuration or an Operator policy",
                    OAUTH_AUDIENCE.name, OAUTH_ISSUER.name
                ),
            });
        };
        let oauth = parse_oauth_config(settings, issuer, audience)?;
        return Ok((termination, Some(oauth)));
    }

    match (issuer, audience) {
        (None, None) => Ok((termination, None)),
        (Some(_), None) => Err(SettingsError::Invalid {
            key: OAUTH_AUDIENCE.name.to_owned(),
            layer: Some(setting_layer(settings, &OAUTH_AUDIENCE)),
            reason: format!(
                "`{}` is set without `{}`: set both keys or unset `{}`",
                OAUTH_ISSUER.name, OAUTH_AUDIENCE.name, OAUTH_ISSUER.name
            ),
        }),
        (None, Some(_)) => Err(SettingsError::Invalid {
            key: OAUTH_ISSUER.name.to_owned(),
            layer: Some(setting_layer(settings, &OAUTH_ISSUER)),
            reason: format!(
                "`{}` is set without `{}`: set both keys or unset `{}`",
                OAUTH_AUDIENCE.name, OAUTH_ISSUER.name, OAUTH_AUDIENCE.name
            ),
        }),
        (Some(issuer), Some(audience)) => {
            let oauth = parse_oauth_config(settings, issuer, audience)?;
            Ok((termination, Some(oauth)))
        }
    }
}

fn parse_oauth_config(
    settings: &Resolved,
    issuer: &str,
    audience: &str,
) -> Result<OAuthConfig, SettingsError> {
    OAuthConfig::new(issuer, audience).map_err(|err| {
        let setting = if err.key == OAUTH_ISSUER.name {
            &OAUTH_ISSUER
        } else {
            &OAUTH_AUDIENCE
        };
        SettingsError::Invalid {
            key: err.key.to_owned(),
            layer: Some(setting_layer(settings, setting)),
            reason: err.reason,
        }
    })
}

/// Runs the MCP server over stdio (default) or Streamable HTTP (`--http`).
pub(super) fn run(
    arguments: &Arguments,
    engine: &Engine,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    skills: Skills,
) -> ExitCode {
    let settings = machine.settings().ok();
    let choice = arguments.engine.choice();
    let product = engine.identity().product;
    let product_version = engine.identity().product_version.clone();
    let server_options =
        match build_server_options(arguments, engine, settings, dependencies.clock, skills) {
            Ok(options) => options,
            Err((code, message, exit)) => {
                tracing::error!(code, "{message}");
                return ExitCode::from(exit);
            }
        };

    let connect_timeout = match resolve_connect_timeout(std::env::current_dir()) {
        Ok(timeout) => timeout,
        Err(error) => return Failure::of(error.to_error_object()).report(),
    };

    let daemon = match choice {
        Choice::Attached => None,
        Choice::Daemon => match machine.daemon_for_mcp(true) {
            Ok(Some(found)) => Some(DiscoveredMcpDaemon::from(found)),
            Ok(None) => {
                tracing::error!("no Daemon could be started or reached");
                return ExitCode::FAILURE;
            }
            Err(failure) => return failure.report(),
        },
        Choice::Auto => match machine.daemon_for_mcp(false) {
            Ok(found) => found.map(DiscoveredMcpDaemon::from),
            Err(failure) => return failure.report(),
        },
    };

    if let Some(raw_bind) = arguments.http.as_deref() {
        return run_http(
            raw_bind,
            choice,
            daemon,
            server_options,
            engine,
            dependencies,
            machine,
            product,
            product_version,
            connect_timeout,
        );
    }

    run_stdio(
        choice,
        daemon,
        server_options,
        engine,
        dependencies,
        settings,
        machine,
        product,
        product_version,
        connect_timeout,
    )
}

enum McpServeOutcome {
    Ok,
    Failure(Failure),
    Error(String),
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs the stdio MCP transport with already-resolved CLI, engine, and Daemon parameters"
)]
fn run_stdio(
    choice: Choice,
    daemon: Option<DiscoveredMcpDaemon>,
    server_options: ServerOptions,
    engine: &Engine,
    dependencies: Dependencies,
    settings: Option<&goodfetch_engine::settings::Resolved>,
    machine: &Machine<'_>,
    product: Product,
    product_version: ProductVersion,
    connect_timeout: ConnectTimeout,
) -> ExitCode {
    let daemon_context = McpDaemonContext::from_machine(machine, connect_timeout);
    let rt = runtime::multi_thread(Threads::of(settings));

    let served = rt.block_on(async {
        if let Some(discovered) = daemon {
            match open_verified_daemon_link(discovered, &daemon_context, &Handle::current()).await {
                Ok((link, _resolved)) => {
                    let server = McpServer::new(server_options, link);
                    return match transports::serve_stdio(server).await {
                        Ok(()) => McpServeOutcome::Ok,
                        Err(err) => McpServeOutcome::Error(err.to_string()),
                    };
                }
                Err(error) => {
                    if let Err(failure) = handle_mcp_daemon_open_error(
                        choice,
                        error,
                        &daemon_context,
                        &Handle::current(),
                    )
                    .await
                    {
                        return McpServeOutcome::Failure(failure);
                    }
                }
            }
        }

        let (network, dialer) = transport::in_memory();
        let connector = InMemoryConnector {
            dialer,
            config: in_memory_link_config(product, product_version, None),
        };
        let serve_task = async {
            let link = connector.connect().await.map_err(|err| err.to_string())?;
            let server = McpServer::new(server_options, link);
            transports::serve_stdio(server)
                .await
                .map_err(|err| err.to_string())
        };
        let (engine_res, mcp_res) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            serve_task,
        );
        if let Err(error) = engine_res {
            tracing::debug!(%error, "in-process engine stopped");
        }
        match mcp_res {
            Ok(()) => McpServeOutcome::Ok,
            Err(err) => McpServeOutcome::Error(err),
        }
    });

    // Tokio's stdin reads on a blocking thread that only new input wakes.
    rt.shutdown_background();
    match served {
        McpServeOutcome::Ok => ExitCode::SUCCESS,
        McpServeOutcome::Failure(failure) => failure.report(),
        McpServeOutcome::Error(error) => {
            tracing::error!(%error, "the MCP server failed");
            ExitCode::FAILURE
        }
    }
}

fn build_http_auth(
    oauth_config: Option<OAuthConfig>,
    clock: goodfetch_engine::clock::Clock,
) -> Result<(HttpAuth, Option<String>), String> {
    if let Some(oauth_config) = oauth_config {
        let now = EpochSecondsClock::new(move || {
            clock
                .wall()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        });
        let fetcher = SharedOAuthMetadataFetcher::new(HttpOAuthFetcher::new(&[]));
        let oauth = Arc::new(OAuthResourceServer::new(oauth_config, fetcher, now));
        return Ok((HttpAuth::OAuth(oauth), None));
    }
    let launch_token = transports::new_launch_token()
        .map_err(|error| format!("could not generate per-launch MCP HTTP token: {error}"))?;
    Ok((
        HttpAuth::LaunchToken(SecretString::from(launch_token.clone())),
        Some(launch_token),
    ))
}

async fn activate_http_tls(
    termination: Termination,
    bind: SocketAddr,
    audit: &AuditLog,
    clock: goodfetch_engine::clock::Clock,
    audit_owner: &TaskOwner,
) -> HttpTls {
    match termination {
        Termination::Plain => HttpTls::Plain,
        Termination::Tls(certificate) => {
            HttpTls::Direct(SharedTlsAcceptor::new(ServingCertificateAcceptor {
                certificate,
                owner: Arc::new(audit_owner.child()),
            }))
        }
        Termination::Upstream(proxies) => {
            let trusted: Vec<String> = proxies.iter().map(ToString::to_string).collect();
            let origin = Origin {
                actor: Actor::Engine,
                surface: None,
                layer: None,
                run_id: None,
            };
            let details = serde_json::json!({
                "address": bind.to_string(),
                "trusted_proxies": trusted,
            });
            if let Err(error) = audit
                .record(
                    &origin,
                    &TLS_TERMINATED_UPSTREAM,
                    details,
                    clock.timestamp(),
                )
                .await
            {
                tracing::error!(
                    %error,
                    "the Audit log did not record that MCP HTTP TLS is terminated upstream"
                );
            }
            HttpTls::Upstream(proxies)
        }
    }
}

async fn probe_daemon_for_http(
    choice: Choice,
    daemon: Option<DiscoveredMcpDaemon>,
    context: &McpDaemonContext,
) -> Result<Option<(EngineLink, DiscoveredMcpDaemon)>, Failure> {
    let Some(discovered) = daemon else {
        return Ok(None);
    };
    let handle = Handle::current();
    match open_verified_daemon_link(discovered, context, &handle).await {
        Ok((link, resolved)) => Ok(Some((link, resolved))),
        Err(error) => {
            handle_mcp_daemon_open_error(choice, error, context, &handle).await?;
            Ok(None)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "dispatches the Streamable HTTP MCP server onto either a verified Daemon or an in-process engine"
)]
async fn serve_http_probed_engine(
    choice: Choice,
    daemon: Option<DiscoveredMcpDaemon>,
    daemon_context: McpDaemonContext,
    bind: SocketAddr,
    auth: HttpAuth,
    tls: HttpTls,
    startup_token: Option<String>,
    server_options: ServerOptions,
    engine: &Engine,
    dependencies: Dependencies,
    product: Product,
    product_version: ProductVersion,
    refusal_recorder: SharedRefusalRecorder,
    shutdown: CancellationToken,
) -> McpServeOutcome {
    match probe_daemon_for_http(choice, daemon, &daemon_context).await {
        Err(failure) => McpServeOutcome::Failure(failure),
        Ok(Some((verified_link, resolved_daemon))) => match serve_http_on_daemon(
            bind,
            auth,
            tls,
            startup_token,
            verified_link,
            resolved_daemon,
            daemon_context,
            server_options,
            refusal_recorder,
            shutdown,
        )
        .await
        {
            Ok(()) => McpServeOutcome::Ok,
            Err(err) => McpServeOutcome::Error(err),
        },
        Ok(None) => match Box::pin(serve_http_in_process(
            bind,
            auth,
            tls,
            startup_token,
            server_options,
            engine,
            dependencies,
            product,
            product_version,
            refusal_recorder,
            shutdown,
        ))
        .await
        {
            Ok(()) => McpServeOutcome::Ok,
            Err(err) => McpServeOutcome::Error(err),
        },
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs the Streamable HTTP MCP transport with already-resolved CLI, engine, and Daemon parameters"
)]
fn run_http(
    raw_bind: &str,
    choice: Choice,
    daemon: Option<DiscoveredMcpDaemon>,
    server_options: ServerOptions,
    engine: &Engine,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    product: Product,
    product_version: ProductVersion,
    connect_timeout: ConnectTimeout,
) -> ExitCode {
    let bind = match parse_http_bind(raw_bind) {
        Ok(addr) => addr,
        Err(message) => {
            tracing::error!(code = "setting_invalid", "{message}");
            return ExitCode::FAILURE;
        }
    };
    let settings = match machine.settings() {
        Ok(settings) => settings,
        Err(failure) => return failure.report(),
    };
    let (termination, oauth_config) = match resolve_http_security(bind, settings) {
        Ok(resolved) => resolved,
        Err(error) => {
            tracing::error!(code = error.code(), "{error}");
            return ExitCode::FAILURE;
        }
    };
    let (auth, startup_token) = match build_http_auth(oauth_config, dependencies.clock) {
        Ok(built) => built,
        Err(error) => {
            tracing::error!("{error}");
            return ExitCode::FAILURE;
        }
    };

    let daemon_context = McpDaemonContext::from_machine(machine, connect_timeout);
    let rt = runtime::multi_thread(Threads::of(Some(settings)));
    let served = rt.block_on(async {
        let audit_owner = TaskOwner::root(dependencies.blocking);
        let audit = AuditLog::of(
            &dependencies.home,
            dependencies.run_state.vfs.clone(),
            Arc::new(audit_owner.child()),
        );
        let refusals = Refusals::new(
            audit.clone(),
            dependencies.clock,
            Arc::new(audit_owner.child()),
        );
        let refusal_recorder = SharedRefusalRecorder::new(AuditRefusalRecorder { refusals });
        let tls =
            activate_http_tls(termination, bind, &audit, dependencies.clock, &audit_owner).await;

        let shutdown = CancellationToken::new();
        let signals = ShutdownSignals::listening();
        let signal_ct = shutdown.clone();
        audit_owner.spawn(async move {
            signals.wait(signal_ct.clone()).await;
            signal_ct.cancel();
        });

        let result = serve_http_probed_engine(
            choice,
            daemon,
            daemon_context,
            bind,
            auth,
            tls,
            startup_token,
            server_options,
            engine,
            dependencies,
            product,
            product_version,
            refusal_recorder,
            shutdown.clone(),
        )
        .await;

        shutdown.cancel();
        audit_owner.stop().await;
        result
    });

    rt.shutdown_background();
    match served {
        McpServeOutcome::Ok => ExitCode::SUCCESS,
        McpServeOutcome::Failure(failure) => failure.report(),
        McpServeOutcome::Error(error) => {
            tracing::error!(%error, "the MCP HTTP server failed");
            ExitCode::FAILURE
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "binds and serves the Streamable HTTP MCP server backed by a hello-verified Daemon"
)]
async fn serve_http_on_daemon(
    bind: SocketAddr,
    auth: HttpAuth,
    tls: HttpTls,
    startup_token: Option<String>,
    verified_link: EngineLink,
    resolved_daemon: DiscoveredMcpDaemon,
    daemon_context: McpDaemonContext,
    server_options: ServerOptions,
    refusal_recorder: SharedRefusalRecorder,
    shutdown: CancellationToken,
) -> Result<(), String> {
    let (daemon_connector, initial_link) = DaemonConnector::new(
        resolved_daemon,
        daemon_context,
        Handle::current(),
        Some(verified_link),
    );
    let connector = SharedEngineConnector::new(daemon_connector);
    let bound = match BoundHttpServer::bind(
        HttpServerConfig {
            bind,
            auth,
            tls,
            refusals: Some(refusal_recorder),
            cancellation: shutdown,
        },
        server_options,
        connector,
    )
    .await
    {
        Ok(bound) => bound,
        Err(err) => {
            if let Some(unused) = initial_link.lock().take() {
                unused.close().await;
            }
            return Err(err.to_string());
        }
    };
    output::json(&HttpStartupRecord {
        address: bound.url().to_owned(),
        token: startup_token,
    });
    let result = bound.serve().await.map_err(|err| err.to_string());
    if let Some(unused) = initial_link.lock().take() {
        unused.close().await;
    }
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "binds and serves the Streamable HTTP MCP server backed by an in-process multi-session engine"
)]
async fn serve_http_in_process(
    bind: SocketAddr,
    auth: HttpAuth,
    tls: HttpTls,
    startup_token: Option<String>,
    server_options: ServerOptions,
    engine: &Engine,
    dependencies: Dependencies,
    product: Product,
    product_version: ProductVersion,
    refusal_recorder: SharedRefusalRecorder,
    shutdown: CancellationToken,
) -> Result<(), String> {
    let internal_token = transports::new_launch_token()
        .map_err(|err| format!("could not generate internal engine token: {err}"))?;
    let (network, dialer) = transport::in_memory();
    let (listener, endpoint) = Network::InMemory(network)
        .listen_at(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .map_err(|err| format!("in-process engine listener failed: {err}"))?;
    let connector = SharedEngineConnector::new(InMemoryConnector {
        dialer,
        config: in_memory_link_config(product, product_version, Some(internal_token.clone())),
    });
    let bound = BoundHttpServer::bind(
        HttpServerConfig {
            bind,
            auth,
            tls,
            refusals: Some(refusal_recorder),
            cancellation: shutdown.clone(),
        },
        server_options,
        connector,
    )
    .await
    .map_err(|err| err.to_string())?;

    let shutdown_for_ready = shutdown.clone();
    let http_shutdown = shutdown.clone();
    let daemon_options = DaemonOptions {
        token: internal_token,
        endpoint,
        pid: std::process::id(),
        idle_timeout: Duration::from_secs(3600),
        keep_alive: true,
        holds: Holds::new(),
        succession: Arc::new(NoHandover),
        drain: Drain {
            asked: Some(shutdown),
            grace: Duration::from_secs(2),
        },
        install: None,
        ops: Ops {
            listener: None,
            browsers: None,
        },
        websocket: None,
        accounts: None,
        live_view: None,
        http_listener: None,
    };

    let address = bound.url().to_owned();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let serve_http = async move {
        tokio::select! {
            () = http_shutdown.cancelled() => Ok(()),
            ready = ready_rx => match ready {
                Ok(()) => bound.serve().await,
                Err(_) => Ok(()),
            },
        }
    };
    let (engine_end, http_res) = tokio::join!(
        engine.run_daemon_announcing(listener, dependencies, daemon_options, move || {
            if shutdown_for_ready.is_cancelled() {
                return Err(());
            }
            output::json(&HttpStartupRecord {
                address,
                token: startup_token,
            });
            let _ = ready_tx.send(());
            Ok(())
        }),
        serve_http,
    );
    tracing::debug!(?engine_end, "in-process MCP engine stopped");
    http_res.map_err(|err| err.to_string())
}

/// Shutdown signals for `mcp --http`, installed before startup readiness is
/// announced so an immediate `SIGTERM`/`SIGINT` (Unix) or Ctrl-C /
/// `CTRL_BREAK_EVENT` (Windows, ADR 0093) never races listener registration.
struct ShutdownSignals {
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    /// `CTRL_BREAK_EVENT`, which a process group receives where Unix sends
    /// `SIGTERM`/`SIGINT` (ADR 0093).
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
}

impl ShutdownSignals {
    #[cfg(unix)]
    fn listening() -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        Self {
            interrupt: signal(SignalKind::interrupt()).ok(),
            terminate: signal(SignalKind::terminate()).ok(),
        }
    }

    #[cfg(windows)]
    fn listening() -> Self {
        Self {
            ctrl_c: tokio::signal::windows::ctrl_c().ok(),
            ctrl_break: tokio::signal::windows::ctrl_break().ok(),
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn listening() -> Self {
        Self {}
    }

    async fn wait(mut self, shutdown: CancellationToken) {
        #[cfg(unix)]
        {
            tokio::select! {
                () = shutdown.cancelled() => {}
                () = received(self.interrupt.as_mut().map(tokio::signal::unix::Signal::recv)) => {}
                () = received(self.terminate.as_mut().map(tokio::signal::unix::Signal::recv)) => {}
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                () = shutdown.cancelled() => {}
                () = received(self.ctrl_c.as_mut().map(tokio::signal::windows::CtrlC::recv)) => {}
                () = received(self.ctrl_break.as_mut().map(tokio::signal::windows::CtrlBreak::recv)) => {}
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            tokio::select! {
                () = shutdown.cancelled() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
    }
}

/// Resolves once the signal `listening` waits for arrives; never when the
/// signal could not be registered or its stream ended.
#[cfg(any(unix, windows))]
async fn received(listening: Option<impl Future<Output = Option<()>>>) {
    let arrived = match listening {
        Some(listening) => listening.await.is_some(),
        None => false,
    };
    if !arrived {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    #[test]
    fn shutdown_signal_helper_resolves_only_on_delivered_signal_and_honors_cancellation() {
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(
            pin!(received(Some(std::future::ready(Some(()))))).poll(&mut cx),
            Poll::Ready(())
        );
        assert_eq!(
            pin!(received(Some(std::future::ready(None)))).poll(&mut cx),
            Poll::Pending
        );
        assert_eq!(
            pin!(received(None::<std::future::Ready<Option<()>>>)).poll(&mut cx),
            Poll::Pending
        );

        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let shutdown = CancellationToken::new();
            let signals = ShutdownSignals::listening();
            shutdown.cancel();
            signals.wait(shutdown).await;
        });
    }
}
