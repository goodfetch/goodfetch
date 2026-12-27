//! `daemon run`, the foreground Daemon (ADR 0049): the Product its
//! operator chose, with no pick (ADR 0098), under Docker, Kubernetes or
//! systemd. It writes no runtime file and never stops idle; it listens on
//! `daemon.address`, a loopback address unless it terminates TLS with
//! `daemon.tls.cert_file` and `daemon.tls.key_file`, with newline-delimited
//! JSON-RPC and the protocol over WebSocket, whose handshake must name that
//! address or `localhost` with its port as its `Host` and `Origin`, or over
//! TLS the name or address its Client reached; Clients open with the persistent
//! token of the major's `daemon.token`; it reads `daemon.address` and `daemon.drain_grace` from
//! user configuration and the Operator policy, which
//! `GOODFETCH_DAEMON_ADDRESS` and `GOODFETCH_DAEMON_DRAIN_GRACE` override
//! unless the policy locks them; and its logs are JSON lines on stdout,
//! which `main` set up; under `--json` its `DaemonStatus` comes first,
//! once it listens. It listens for `SIGTERM` and `SIGINT` (Ctrl-C on
//! Windows) before it listens for Clients, and on either it drains: it
//! takes no run, checkpoints each live run as resumable and exits within
//! `daemon.drain_grace`. On Linux it runs under its own reaper (the
//! `reaper` module), which reaps every browser descendant.
//!
//! With `ops.address` set, or `GOODFETCH_OPS_ADDRESS` unless the policy
//! locks it, it serves its ops listener there (ADR 0050): the probes,
//! ready while the pinned browser is in the Browser cache, and `/metrics`
//! behind the ops token of the major's `ops.token`; with
//! `otlp.metrics_endpoint` set, it exports its metrics there.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use crate::executable::output;
use goodfetch_engine::browser_cache::{
    BrowserChoice, BrowserSource, CacheLocation, Pins, Platform, browser_source, entry_present,
    installed_browser_candidates,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::files::DaemonFiles;
use goodfetch_engine::daemon::setup::{self, SetupConfig};
use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds, LiveViewAt, Succession};
use goodfetch_engine::endpoint::{Authorities, Exposure, Termination, new_token};
use goodfetch_engine::ops::{ConfiguredBrowsers, Ops, OpsOptions};
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::{Resolved, SettingsError};
use goodfetch_engine::settings_error::local_settings_error;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{Network, listen_ops};
use goodfetch_engine::{Dependencies, Engine, Identity};
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::daemon::{
    ADDRESS, DRAIN_GRACE, DaemonEndpoint, DaemonStatus, DaemonToken, IDLE_TIMEOUT, SETUP_TOKEN,
    TLS_CERT_FILE, TLS_KEY_FILE, TLS_UPSTREAM,
};
use goodfetch_protocol::live_view::ENABLED as LIVE_VIEW_ENABLED;
use goodfetch_protocol::ops::{ADDRESS as OPS_ADDRESS, OTLP_METRICS_ENDPOINT};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::{
    DAEMON_ADDRESS_VARIABLE as ADDRESS_VARIABLE,
    DAEMON_DRAIN_GRACE_VARIABLE as DRAIN_GRACE_VARIABLE, OPS_ADDRESS_VARIABLE, SETTING_INVALID,
    SettingLimit, SettingsLayer,
};
use tokio_util::sync::CancellationToken;

use super::launched::Stores;
use super::tls::{Terminating, read_termination};
use super::{Failure, Machine, Reach};
use crate::executable::metrics::Export;
use crate::executable::otlp::ToCollector;
use crate::runtime;

/// What the foreground Daemon runs with, from the machine's settings and
/// its environment.
struct Configured {
    address: SocketAddr,
    drain_grace: Duration,
    idle_timeout: Duration,
    /// Where its ops listener listens, if anywhere.
    ops: Option<SocketAddr>,
    /// Where its metrics are exported over OTLP, if anywhere.
    otlp_metrics: Option<String>,
    /// The machine's settings, which choose the run-state layout and the
    /// runtime's threads.
    settings: Resolved,
    /// Where its TLS is terminated.
    termination: Terminating,
    /// Configured `daemon.setup_token` Secret reference, if any (ADR 0049).
    setup_token: Option<(SecretReference, Option<SettingsLayer>)>,
}

/// Why the foreground Daemon did not start: a setting, or a deployment
/// variable, it cannot take.
struct Refused(SettingsError);

impl From<SettingsError> for Refused {
    fn from(error: SettingsError) -> Self {
        Self(error)
    }
}

/// Where a value the foreground Daemon reads came from: a setting's key
/// and the layer that set it, or a deployment variable, of no layer.
struct Source {
    key: String,
    layer: Option<SettingsLayer>,
}

impl Source {
    fn variable(variable: &str) -> Self {
        Self {
            key: variable.to_owned(),
            layer: None,
        }
    }

    fn setting(settings: &Resolved, setting: &Setting) -> Self {
        Self {
            key: setting.name.to_owned(),
            layer: Some(
                settings
                    .effective(setting)
                    .map_or(SettingsLayer::Default, |effective| effective.layer),
            ),
        }
    }

    /// Its value is not valid: `reason`.
    fn invalid(&self, reason: String) -> Refused {
        Refused(SettingsError::Invalid {
            key: self.key.clone(),
            layer: self.layer,
            reason,
        })
    }
}

/// Where a Daemon at `endpoint` opens its Live view channels while
/// `live_view` is on: its own listener on TCP; a Unix socket opens none.
fn live_view_at(endpoint: &DaemonEndpoint, live_view: bool) -> Option<LiveViewAt> {
    match endpoint {
        DaemonEndpoint::Tcp(bound) => live_view.then_some(LiveViewAt::Listener(*bound)),
        DaemonEndpoint::Unix(_) => None,
    }
}

/// Runs the foreground Daemon until it drains or `daemon.stop` stops it.
pub(in crate::executable) fn run(
    engine: &Engine,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    json: bool,
) -> ExitCode {
    match run_inner(engine, dependencies, machine, json) {
        Ok(code) | Err(code) => code,
    }
}

fn run_inner(
    engine: &Engine,
    mut dependencies: Dependencies,
    machine: &Machine<'_>,
    json: bool,
) -> Result<ExitCode, ExitCode> {
    let identity = engine.identity();
    let (configured, termination) = opened(machine).map_err(|Refused(error)| {
        tracing::error!(code = error.code(), "{error}");
        ExitCode::FAILURE
    })?;
    let Stores { install, accounts } =
        Stores::open(machine, &dependencies, Some(&configured.settings), true)
            .map_err(|failure| failure.report())?;
    let files = machine.files();
    let Tokens { token, ops_token } = tokens(&configured, &files)?;
    let is_exposed = !matches!(termination, Termination::Plain)
        || !configured.address.ip().is_loopback()
        || configured.setup_token.is_some();
    let setup_completed_at = read_setup_completed_at(is_exposed, &files)?;
    let export = export(&configured, engine, dependencies.clock)?;
    let engine = engine.clone().with_metrics(export.metrics());
    let browsers = Arc::new(PinnedBrowser::of(identity, machine));
    let pid = std::process::id();
    let runtime = runtime::multi_thread(runtime::Threads::of(Some(&configured.settings)));
    let ended = runtime.block_on(async {
        let (signalled, listener, endpoint) = bind_listener(configured.address).await?;
        let ops = ops_listener(configured.ops, ops_token, &export, &files).await?;
        let http_listener = super::http_listener::open(
            machine,
            &configured.settings,
            &files,
            Some(termination.clone()),
        )
        .await
        .map_err(|failure| failure.report())?;
        let asked = CancellationToken::new();
        let live_view = live_view_at(
            &endpoint,
            configured.settings.get::<bool>(&LIVE_VIEW_ENABLED),
        );
        let engine = prepare_setup(
            engine,
            &configured,
            &mut dependencies,
            &files,
            is_exposed,
            setup_completed_at,
        )
        .await?;
        let options = DaemonOptions {
            token,
            endpoint: endpoint.clone(),
            pid,
            idle_timeout: configured.idle_timeout,
            keep_alive: true,
            holds: Holds::new(),
            succession: Arc::new(TheOperatorsChoice),
            drain: Drain {
                asked: Some(asked.clone()),
                grace: configured.drain_grace,
            },
            install,
            ops: Ops {
                listener: ops,
                browsers: Some(browsers),
            },
            websocket: exposure(&endpoint, termination),
            accounts,
            live_view,
            http_listener,
        };
        let major = machine.major();
        let token_file = files.token_file();
        let identity = identity.clone();
        let drain_grace = configured.drain_grace;
        let asked_for_ready = asked.clone();
        Box::pin(run_until_drained(
            engine,
            listener,
            dependencies,
            options,
            signalled,
            asked,
            move || {
                if asked_for_ready.is_cancelled() {
                    return Err(());
                }
                announce_serving(
                    json,
                    major,
                    &identity,
                    pid,
                    &endpoint,
                    &token_file,
                    drain_grace,
                );
                Ok(())
            },
        ))
        .await
    });
    runtime.shutdown_background();
    // Its last export, before the process exits.
    drop(export);
    Ok(exit_code_for(&ended))
}

async fn run_until_drained(
    engine: Engine,
    listener: goodfetch_engine::transport::DaemonListener,
    dependencies: Dependencies,
    options: DaemonOptions,
    signalled: Signals,
    asked: CancellationToken,
    on_ready: impl FnOnce() -> Result<(), ()> + Send,
) -> Result<Option<DaemonEnd>, ExitCode> {
    let grace = options.drain.grace;
    let deadline = async move {
        let signal = signalled.received().await;
        tracing::info!(signal, "the foreground Daemon was asked to drain");
        asked.cancel();
        // The engine's drain ends within the grace; this bounds what
        // follows it too.
        tokio::time::sleep(grace).await;
    };
    tokio::select! {
        ended = engine.run_daemon_announcing(listener, dependencies, options, on_ready) => {
            Ok(Some(ended.unwrap_or(DaemonEnd::Drained)))
        }
        () = deadline => Ok(None),
    }
}

async fn bind_listener(
    address: std::net::SocketAddr,
) -> Result<
    (
        Signals,
        goodfetch_engine::transport::DaemonListener,
        DaemonEndpoint,
    ),
    ExitCode,
> {
    // Listening for the signals comes first, so one sent as soon as the
    // Daemon reports that it serves is acted on.
    let signalled = Signals::listen().map_err(|error| {
        tracing::error!(%error, "the Daemon cannot listen for SIGTERM");
        ExitCode::FAILURE
    })?;
    let (listener, endpoint) = Network::Os.listen_at(address).await.map_err(|error| {
        tracing::error!(%address, %error, "the Daemon cannot listen at `daemon.address`");
        ExitCode::FAILURE
    })?;
    Ok((signalled, listener, endpoint))
}

fn read_setup_completed_at(
    is_exposed: bool,
    files: &DaemonFiles,
) -> Result<Option<std::time::SystemTime>, ExitCode> {
    if !is_exposed {
        return Ok(None);
    }
    setup::read_marker(&files.setup_file()).map_err(|error| {
        tracing::error!(%error, "the Exposed Daemon's setup marker cannot be read");
        ExitCode::FAILURE
    })
}

fn exit_code_for(ended: &Result<Option<DaemonEnd>, ExitCode>) -> ExitCode {
    match ended {
        Ok(Some(DaemonEnd::ListenerFailed | DaemonEnd::Panicked)) => ExitCode::FAILURE,
        Ok(Some(_)) => ExitCode::SUCCESS,
        Ok(None) => {
            tracing::warn!("the drain grace passed before the Daemon stopped: it exits now");
            ExitCode::FAILURE
        }
        Err(exit) => *exit,
    }
}

fn announce_serving(
    json: bool,
    major: String,
    identity: &Identity,
    pid: u32,
    endpoint: &DaemonEndpoint,
    token_file: &Path,
    drain_grace: Duration,
) {
    announce(json, major, identity, pid, endpoint);
    tracing::info!(
        %endpoint,
        pid,
        product = identity.product.as_str(),
        version = %identity.product_version,
        token_file = %token_file.display(),
        drain_grace = u64::try_from(drain_grace.as_millis()).unwrap_or(u64::MAX),
        "the foreground Daemon serves"
    );
}

/// The Daemon's settings, and where its TLS is terminated, the certificate
/// it serves read when they name one, before it listens.
fn opened(machine: &Machine<'_>) -> Result<(Configured, Termination), Refused> {
    let configured = configured(machine.settings, machine.environment)?;
    let termination = configured.termination.open()?;
    Ok((configured, termination))
}

/// How a Daemon listening at `endpoint` is reached over WebSocket: on TCP,
/// at its own address, its TLS terminated as `termination` says.
fn exposure(endpoint: &DaemonEndpoint, termination: Termination) -> Option<Exposure> {
    match endpoint {
        DaemonEndpoint::Tcp(bound) => Some(Exposure {
            authorities: Authorities::loopback(*bound),
            termination,
        }),
        DaemonEndpoint::Unix(_) => None,
    }
}

/// Under `--json`, prints the Daemon's `DaemonStatus` once it listens at
/// `endpoint`, before its first log line, as a container's tooling reads
/// it: no service, which a foreground Daemon never has.
fn announce(json: bool, major: String, identity: &Identity, pid: u32, endpoint: &DaemonEndpoint) {
    if !json {
        return;
    }
    output::json(&DaemonStatus {
        pid: Some(pid),
        major,
        product: Some(identity.product),
        version: Some(identity.product_version.clone()),
        address: Some(endpoint.to_string()),
        service: None,
    });
}

/// The tokens the foreground Daemon takes: its Clients' persistent token,
/// and the ops token when it opens an ops listener.
struct Tokens {
    token: String,
    ops_token: Option<String>,
}

/// The foreground Daemon's tokens, read or made in `files`.
fn tokens(configured: &Configured, files: &DaemonFiles) -> Result<Tokens, ExitCode> {
    let token = files.persistent_token().map_err(|error| {
        tracing::error!(%error, "the Daemon's persistent token cannot be read or made");
        ExitCode::FAILURE
    })?;
    let ops_token = configured
        .ops
        .map(|_| files.ops_token())
        .transpose()
        .map_err(|error| {
            tracing::error!(%error, "the ops token cannot be read or made");
            ExitCode::FAILURE
        })?;
    Ok(Tokens { token, ops_token })
}

/// The metrics' export `configured` asks for, of `engine`'s Product, its
/// collector reading its client certificate's key through `engine`'s
/// driver.
fn export(configured: &Configured, engine: &Engine, clock: Clock) -> Result<Export, ExitCode> {
    Export::start(
        configured.ops.is_some(),
        configured.otlp_metrics.as_deref().map(|endpoint| {
            (
                endpoint,
                ToCollector::from_collector(
                    engine.otlp_collector(
                        &configured.settings,
                        clock,
                        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
                    ),
                    clock,
                ),
            )
        }),
        engine.identity().product,
    )
    .map_err(|error| {
        tracing::error!(code = SETTING_INVALID.name, %error, "the metrics' export cannot start");
        ExitCode::FAILURE
    })
}

/// The ops listener at `address`, if any, serving `/metrics` to
/// `ops_token` from `export`.
async fn ops_listener(
    address: Option<SocketAddr>,
    ops_token: Option<String>,
    export: &Export,
    files: &DaemonFiles,
) -> Result<Option<OpsOptions>, ExitCode> {
    let Some(address) = address else {
        return Ok(None);
    };
    let listener = listen_ops(address).await.map_err(|error| {
        tracing::error!(%address, %error, "the Daemon cannot listen at `ops.address`");
        ExitCode::FAILURE
    })?;
    tracing::info!(
        address = %listener.local_address().map_or_else(|_| String::new(), |address| address.to_string()),
        token_file = %files.ops_token_file().display(),
        "the ops listener serves"
    );
    Ok(ops_token
        .zip(export.scrape())
        .map(|(token, scrape)| OpsOptions {
            listener,
            token,
            scrape: Arc::new(scrape),
        }))
}

/// `daemon.address`, `daemon.drain_grace` and `daemon.idle_timeout` from
/// the machine's settings, the two deployment variables overriding the
/// first two unless the Operator policy locks them, and the TLS files; the
/// address must be a loopback one unless it serves TLS.
fn configured(
    settings: &Result<Resolved, SettingsError>,
    environment: &BTreeMap<OsString, OsString>,
) -> Result<Configured, Refused> {
    let settings = settings.clone()?;
    let (address, source) = match overridden(&settings, environment, ADDRESS_VARIABLE, &ADDRESS)? {
        Some(address) => (address, Source::variable(ADDRESS_VARIABLE)),
        None => (
            settings.get::<&str>(&ADDRESS).to_owned(),
            Source::setting(&settings, &ADDRESS),
        ),
    };
    let termination = read_termination(&settings)?;
    let address = parse_address(
        &address,
        &source,
        !matches!(termination, Terminating::Plain),
    )?;
    let drain_grace = match overridden(&settings, environment, DRAIN_GRACE_VARIABLE, &DRAIN_GRACE)?
    {
        Some(milliseconds) => milliseconds.parse::<u64>().map(Duration::from_millis).expect(
            "invariant: `identity()`'s environment check refused a drain grace that is no `u64`",
        ),
        None => settings.get(&DRAIN_GRACE),
    };
    let idle_timeout = settings.get(&IDLE_TIMEOUT);
    let ops = match overridden(&settings, environment, OPS_ADDRESS_VARIABLE, &OPS_ADDRESS)? {
        Some(address) => Some((address, Source::variable(OPS_ADDRESS_VARIABLE))),
        None => settings
            .get::<Option<&str>>(&OPS_ADDRESS)
            .map(|address| (address.to_owned(), Source::setting(&settings, &OPS_ADDRESS))),
    }
    .map(|(address, source)| parse_ops_address(&address, &source))
    .transpose()?;
    let otlp_metrics = settings
        .get::<Option<&str>>(&OTLP_METRICS_ENDPOINT)
        .map(str::to_owned);
    let setup_token = settings
        .get::<Option<SecretReference>>(&SETUP_TOKEN)
        .map(|reference| {
            let layer = settings
                .effective(&SETUP_TOKEN)
                .map(|effective| effective.layer);
            (reference, layer)
        });
    Ok(Configured {
        address,
        drain_grace,
        idle_timeout,
        ops,
        otlp_metrics,
        settings,
        termination,
        setup_token,
    })
}

/// Initializes one-time setup for a fresh Exposed Daemon (ADR 0049; #668):
/// loopback plain Daemons without `daemon.setup_token` need no setup; any
/// Exposed Daemon (TLS, upstream TLS, non-loopback address, or configured
/// `daemon.setup_token`) requires setup until completed once and recorded in
/// `daemon-setup.json`. When no `daemon.setup_token` is configured, prints the
/// generated one-time code once before masking it for all subsequent output.
async fn prepare_setup(
    engine: Engine,
    configured: &Configured,
    dependencies: &mut Dependencies,
    files: &DaemonFiles,
    is_exposed: bool,
    setup_completed_at: Option<std::time::SystemTime>,
) -> Result<Engine, ExitCode> {
    if !is_exposed {
        return Ok(engine);
    }
    if let Some(completed_at) = setup_completed_at {
        return Ok(engine.with_exposed_setup(SetupConfig::AlreadyCompleted { completed_at }));
    }
    let marker = files.setup_file();
    let config = if let Some((reference, layer)) = &configured.setup_token {
        let resolved = engine
            .resolve_machine_secret(
                &configured.settings,
                dependencies,
                SETUP_TOKEN.name,
                *layer,
                reference,
            )
            .await
            .map_err(|error| {
                let call = secret_error(&error);
                tracing::error!(code = call.code(), "{error}");
                ExitCode::FAILURE
            })?;
        SetupConfig::configured(resolved, Some(marker))
    } else {
        let code = new_token().map_err(|error| {
            tracing::error!(%error, "the Exposed Daemon's setup code cannot be generated");
            ExitCode::FAILURE
        })?;
        tracing::info!(
            setup_code = %code,
            "the Exposed Daemon requires setup: submit this one-time setup code with `daemon.setup` (expires in 24 hours)"
        );
        SetupConfig::configured(secrecy::SecretString::from(code), Some(marker))
    };
    Ok(engine.with_exposed_setup(config))
}

/// Where the foreground Daemon of the machine's settings is reached, and
/// the persistent token its Clients open with; `None` when no persistent
/// token was ever made, so none ever ran.
///
/// # Errors
///
/// When `daemon.address` is invalid, or the token cannot be read.
pub(super) fn reach(
    settings: &Result<Resolved, SettingsError>,
    environment: &BTreeMap<OsString, OsString>,
    files: &DaemonFiles,
    identity: &Identity,
) -> Result<Option<Reach>, Failure> {
    let configured =
        configured(settings, environment).map_err(|Refused(error)| Failure::Refused {
            error: local_settings_error(&error, identity).to_error_object(),
            operation: None,
        })?;
    let token = files.read_token().map_err(|error| {
        Failure::Unavailable(format!(
            "the Daemon's persistent token cannot be read: {error}"
        ))
    })?;
    let target = match &configured.termination {
        Terminating::Files(files) => crate::executable::link::DaemonTarget::Tls {
            host: configured.address.ip().to_string(),
            port: configured.address.port(),
            label: format!("wss://{}", configured.address),
            ca_file: Some(files.certificate().to_path_buf()),
            loopback_localhost_fallback: configured.address.ip().is_loopback(),
        },
        Terminating::Plain | Terminating::Upstream(_) => {
            crate::executable::link::DaemonTarget::Plain(DaemonEndpoint::Tcp(configured.address))
        }
    };
    Ok(token.map(|token| Reach {
        target,
        token: DaemonToken::new(token),
        service: false,
        remote: false,
    }))
}

/// `address` as the ops listener listens at it: any `host:port`, so a
/// cluster's probes and scrapers reach it.
fn parse_ops_address(address: &str, source: &Source) -> Result<SocketAddr, Refused> {
    address.parse::<SocketAddr>().map_err(|_| {
        source.invalid(format!(
            "`{address}` is no `host:port`; set an address and port such as `0.0.0.0:9464`"
        ))
    })
}

/// The browser `daemon run` launches, as a Run's page does: the build the
/// Product version pins for this platform, in the Browser cache, or the
/// distribution's Chromium where no build is made.
struct PinnedBrowser {
    pins: Pins,
    cache: PathBuf,
    browsers_path: Option<PathBuf>,
    environment: BTreeMap<OsString, OsString>,
}

impl PinnedBrowser {
    fn of(identity: &Identity, machine: &Machine<'_>) -> Self {
        let browsers_path = machine.home.browsers_path().map(Path::to_path_buf);
        Self {
            pins: Pins {
                pinned_by: PinnedBy {
                    product: identity.product,
                    product_version: identity.product_version.clone(),
                },
                artifacts: crate::pinned_artifacts(),
            },
            cache: CacheLocation::new(machine.home.root(), browsers_path.clone())
                .root()
                .to_owned(),
            browsers_path,
            environment: machine.environment.clone(),
        }
    }
}

impl ConfiguredBrowsers for PinnedBrowser {
    fn installed(&self) -> bool {
        match browser_source(
            Platform::current(),
            &BrowserChoice::Default,
            &self.environment,
        ) {
            BrowserSource::Pinned { name, platform, .. } => self
                .pins
                .browser(name, platform)
                .is_some_and(|artifact| entry_present(&self.cache, &artifact.id)),
            BrowserSource::Installed { candidates, .. } => {
                let candidates = installed_browser_candidates(
                    &BrowserChoice::Default,
                    candidates,
                    self.browsers_path.as_deref(),
                );
                candidates.iter().any(|candidate| candidate.is_file())
            }
        }
    }
}

/// The value of the deployment variable `variable`, which overrides the
/// setting `key` unless the Operator policy locks it.
fn overridden(
    settings: &Resolved,
    environment: &BTreeMap<OsString, OsString>,
    variable: &str,
    setting: &Setting,
) -> Result<Option<String>, Refused> {
    let key = setting.name;
    let Some(value) = goodfetch_engine::settings::deployment_variable(environment, variable) else {
        return Ok(None);
    };
    if let Some(effective) = settings
        .effective(setting)
        .filter(|effective| effective.locked_by == Some(SettingsLayer::OperatorPolicy))
    {
        // The variable stands in for the machine's settings, the user
        // configuration, whose value the lock refuses.
        return Err(Refused(SettingsError::Locked {
            key: key.to_owned(),
            layer: SettingsLayer::UserConfiguration,
            limit: SettingLimit {
                key: key.to_owned(),
                value: effective.value.clone(),
                layer: SettingsLayer::OperatorPolicy,
                origin: None,
            },
            fix: format!("`{variable}` sets it: unset `{variable}`, or change the Operator policy"),
        }));
    }
    Ok(Some(text(value)))
}

fn text(value: &OsStr) -> String {
    value.to_string_lossy().into_owned()
}

/// `address` as the foreground Daemon listens at it: a loopback `host:port`,
/// or any `host:port` when its TLS is terminated, by itself or upstream
/// (`terminated`), so no token crosses a network in clear.
fn parse_address(address: &str, source: &Source, terminated: bool) -> Result<SocketAddr, Refused> {
    let parsed = address.parse::<SocketAddr>().map_err(|_| {
        source.invalid(format!(
            "`{address}` is no `host:port`; set an address and port such as `127.0.0.1:7900`"
        ))
    })?;
    if !terminated && !parsed.ip().is_loopback() {
        return Err(source.invalid(format!(
            "`{address}` is not a loopback address: `daemon run` listens elsewhere only when TLS is terminated; set `{}` and `{}`, or `{}` behind an ingress that terminates it, or listen on loopback",
            TLS_CERT_FILE.name, TLS_KEY_FILE.name, TLS_UPSTREAM.name
        )));
    }
    Ok(parsed)
}

/// The foreground Daemon runs the Product its operator chose: it is its own
/// pick, and never hands over (ADR 0098).
struct TheOperatorsChoice;

impl Succession for TheOperatorsChoice {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

/// The signals the foreground Daemon drains on, listened for from its
/// start.
struct Signals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
}

impl Signals {
    #[cfg(unix)]
    fn listen() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    #[cfg(windows)]
    fn listen() -> std::io::Result<Self> {
        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
            ctrl_break: tokio::signal::windows::ctrl_break()?,
        })
    }

    #[cfg(not(any(unix, windows)))]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "listening for OS signals can fail on Unix and Windows: one signature serves all platforms"
    )]
    fn listen() -> std::io::Result<Self> {
        Ok(Self {})
    }

    /// The first one received, by name.
    #[cfg(unix)]
    async fn received(mut self) -> &'static str {
        tokio::select! {
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.interrupt.recv() => "SIGINT",
        }
    }

    #[cfg(windows)]
    async fn received(mut self) -> &'static str {
        tokio::select! {
            _ = self.ctrl_c.recv() => "Ctrl-C",
            _ = self.ctrl_break.recv() => "Ctrl-Break",
        }
    }

    #[cfg(not(any(unix, windows)))]
    async fn received(self) -> &'static str {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl-C"
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::settings::{Layers, SettingsError, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::{Map, Value, json};

    use super::super::tls::read_termination;
    use super::{Source, Terminating, parse_address};

    fn resolve_user(entries: &[(&str, Value)]) -> goodfetch_engine::settings::Resolved {
        let mut nested = Map::new();
        for (key, value) in entries {
            nested.insert((*key).to_owned(), value.clone());
        }
        let user_configuration =
            Values::read(SettingsLayer::UserConfiguration, &nested, Product::Collie).unwrap();
        resolve(
            &Layers {
                user_configuration,
                ..Layers::default()
            },
            Product::Collie,
            Product::Collie,
        )
        .unwrap()
    }

    #[test]
    fn a_loopback_address_is_taken_and_any_other_refused_until_the_daemon_terminates_tls() {
        let source = Source::variable(super::ADDRESS_VARIABLE);
        let addresses = [
            "127.0.0.1:0",
            "[::1]:7900",
            "0.0.0.0:7900",
            "192.0.2.1:7900",
            "nowhere",
        ];
        let codes = |tls| {
            addresses.map(|address| {
                parse_address(address, &source, tls)
                    .map_or_else(|refused| refused.0.code(), |_| "ok")
            })
        };

        assert_eq!(
            [codes(false), codes(true)],
            [
                [
                    "ok",
                    "ok",
                    "setting_invalid",
                    "setting_invalid",
                    "setting_invalid"
                ],
                ["ok", "ok", "ok", "ok", "setting_invalid"]
            ]
        );
    }

    #[test]
    fn the_refusal_of_an_address_that_is_not_loopback_names_the_tls_keys() {
        let source = Source::variable(super::ADDRESS_VARIABLE);

        let refused = parse_address("0.0.0.0:7900", &source, false).map(|_| ());

        let Err(super::Refused(error)) = refused else {
            panic!("`0.0.0.0:7900` was taken without TLS");
        };
        let message = error.to_string();
        assert!(
            [
                "`daemon.tls.cert_file`",
                "`daemon.tls.key_file`",
                "`daemon.tls.upstream`"
            ]
            .iter()
            .all(|key| message.contains(key)),
            "{message}"
        );
    }

    /// TLS is terminated by the Daemon with its files, or upstream with
    /// `daemon.tls.upstream`, never both; `daemon.trusted_proxies` is read
    /// only behind TLS terminated upstream.
    #[test]
    fn tls_is_terminated_by_the_daemon_or_upstream_and_proxies_are_trusted_only_upstream() {
        let read = |entries: &[(&str, Value)]| -> String {
            match read_termination(&resolve_user(entries)) {
                Ok(Terminating::Plain) => "plain".to_owned(),
                Ok(Terminating::Files(_)) => "files".to_owned(),
                Ok(Terminating::Upstream(proxies)) => format!("upstream {}", proxies.len()),
                Err(error) => format!("{}: {error}", error.code()),
            }
        };

        let plain = read(&[]);
        let by_files = read(&[
            ("daemon.tls.cert_file", json!("/etc/daemon/cert.pem")),
            ("daemon.tls.key_file", json!("/etc/daemon/key.pem")),
        ]);
        let by_upstream = read(&[("daemon.tls.upstream", json!(true))]);
        let with_proxies = read(&[
            ("daemon.tls.upstream", json!(true)),
            ("daemon.trusted_proxies", json!(["10.0.0.0/8"])),
        ]);
        let both = read(&[
            ("daemon.tls.cert_file", json!("/etc/daemon/cert.pem")),
            ("daemon.tls.key_file", json!("/etc/daemon/key.pem")),
            ("daemon.tls.upstream", json!(true)),
        ]);
        let proxies_alone = read(&[("daemon.trusted_proxies", json!(["10.0.0.0/8"]))]);

        assert_eq!(
            [plain, by_files, by_upstream, with_proxies],
            ["plain", "files", "upstream 0", "upstream 1"]
        );
        for (refused, named) in [
            (both, ["`daemon.tls.upstream`", "`daemon.tls.cert_file`"]),
            (
                proxies_alone,
                ["`daemon.trusted_proxies`", "`daemon.tls.upstream`"],
            ),
        ] {
            assert!(
                refused.starts_with("setting_invalid")
                    && named.iter().all(|key| refused.contains(key)),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_certificate_file_is_taken_only_with_its_key_file() {
        let read = |certificate: bool, key: bool| {
            let mut entries = Vec::new();
            if certificate {
                entries.push(("daemon.tls.cert_file", json!("/etc/daemon/cert.pem")));
            }
            if key {
                entries.push(("daemon.tls.key_file", json!("/etc/daemon/key.pem")));
            }
            read_termination(&resolve_user(&entries)).map_or_else(
                |error: SettingsError| Err((error.code(), error.to_string())),
                |terminating| Ok(matches!(terminating, Terminating::Files(_))),
            )
        };

        let [none, both, without_key, without_certificate] =
            [(false, false), (true, true), (true, false), (false, true)]
                .map(|(certificate, key)| read(certificate, key));
        assert_eq!((none, both), (Ok(false), Ok(true)));
        for (refused, missing) in [
            (without_key, "`daemon.tls.key_file`"),
            (without_certificate, "`daemon.tls.cert_file`"),
        ] {
            let Err((code, message)) = refused else {
                panic!("one TLS file was taken without the other");
            };
            assert_eq!(
                (code, message.contains(missing)),
                ("setting_invalid", true),
                "{message}"
            );
        }
    }
}
