//! `browser-host`: runs a Browser host beside its browser (ADRs 0022, 0095,
//! 0096, 0129 and 0132; issue 753).
//!
//! Marked `collie` and carried by both Products' executables. Under `--listen`,
//! binds the requested address (refusing any non-loopback address without TLS),
//! prints [`BrowserHostReady`] as JSON on stdout once listening, serves one
//! Session in an ephemeral profile folder, wipes that folder once the Session
//! ends, and exits 0. Under `--connect`, connects out to an engine URL
//! (refusing non-loopback without TLS), authenticates with `--token-file`, and
//! serves Sessions until the link ends or a signal arrives.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::home::{OPERATOR_POLICY_FILE, USER_CONFIGURATION_FILE};
use goodfetch_protocol::page::browser_host::{BrowserHostAddress, BrowserHostReady};
use tokio_util::sync::CancellationToken;

use super::daemon::Machine;
use super::output::{self, ColourFlag};
use crate::runtime;

/// Runs a Browser host beside its browser to serve a Session for an engine.
#[derive(Args)]
pub(super) struct Arguments {
    /// Address to listen on (`host:port`, `ws://...`, or `wss://...`).
    /// Serves one Session, wipes its profile, and exits.
    #[arg(
        long,
        value_name = "ADDRESS",
        conflicts_with = "connect",
        required_unless_present = "connect"
    )]
    pub(super) listen: Option<String>,
    /// Engine URL to connect out to (`ws://...` or `wss://...`).
    #[arg(
        long,
        value_name = "ENGINE_URL",
        conflicts_with = "listen",
        required_unless_present = "listen"
    )]
    pub(super) connect: Option<String>,
    /// Path to the file containing the shared authentication token.
    #[arg(long, value_name = "PATH")]
    pub(super) token_file: PathBuf,
    /// Enable the scoped raw CDP lending endpoint (`page.lend()`) on hosted pages.
    #[arg(long)]
    pub(super) allow_raw_cdp: bool,
    #[command(flatten)]
    pub(super) _colour: ColourFlag,
}

/// Runs `browser-host` in `--listen` or `--connect` mode and wipes its
/// ephemeral profile folder before returning.
pub(super) fn run(
    arguments: &Arguments,
    engine: &Engine,
    mut dependencies: Dependencies,
    machine: &Machine<'_>,
) -> ExitCode {
    let token = match read_token_file(&arguments.token_file) {
        Ok(token) => token,
        Err(message) => {
            tracing::error!("{message}");
            return ExitCode::FAILURE;
        }
    };

    let mode = match validate_mode(arguments.listen.as_deref(), arguments.connect.as_deref()) {
        Ok(mode) => mode,
        Err(message) => {
            tracing::error!("{message}");
            return ExitCode::FAILURE;
        }
    };

    let settings = match machine.settings() {
        Ok(settings) => settings,
        Err(failure) => return failure.report(),
    };

    // Under `--listen` (operator-hosted), run in an ephemeral home that is wiped
    // on exit (ADR 0022). Under `--connect` (person's own machine), serve their
    // Profile directory or running browser in place with nothing copied back and
    // nothing wiped (ADR 0056; issue 756).
    let ephemeral = match &mode {
        Mode::Listen(_) => {
            let (ephemeral, ephemeral_home) = match create_ephemeral_home(machine) {
                Ok(pair) => pair,
                Err(message) => {
                    tracing::error!("{message}");
                    return ExitCode::FAILURE;
                }
            };
            dependencies.home = ephemeral_home;
            dependencies.run_state_location = RunStateLocation::PerMajor;
            Some(ephemeral)
        }
        Mode::Connect(_) => None,
    };

    let threads = runtime::Threads::of(Some(settings));
    let runtime = runtime::multi_thread(threads);
    let exit = runtime.block_on(run_async(mode, engine, token, dependencies));
    runtime.shutdown_background();
    // Explicitly wipe the ephemeral profile directory for `--listen` only (ADR 0022).
    if let Some(ephemeral) = ephemeral
        && let Err(error) = ephemeral.close()
    {
        tracing::warn!(%error, "could not remove the Browser host ephemeral profile folder");
    }
    exit
}

async fn run_async(
    mode: Mode,
    engine: &Engine,
    token: String,
    dependencies: Dependencies,
) -> ExitCode {
    let shutdown = CancellationToken::new();
    let signal_cancel = shutdown.clone();
    let finished = CancellationToken::new();
    let signal_done = finished.clone();
    let watch_signal = async move {
        tokio::select! {
            () = signal_done.cancelled() => {}
            () = wait_for_shutdown_signal() => {
                signal_cancel.cancel();
            }
        }
    };
    match mode {
        Mode::Listen(socket_addr) => {
            let (listener, endpoint) = match Network::Os.listen_at(socket_addr).await {
                Ok(bound) => bound,
                Err(error) => {
                    tracing::error!(address = %socket_addr, %error, "the Browser host cannot listen on the requested address");
                    return ExitCode::FAILURE;
                }
            };
            let bound_address = match &endpoint {
                DaemonEndpoint::Tcp(addr) => addr.to_string(),
                DaemonEndpoint::Unix(path) => path.display().to_string(),
            };
            let ready = BrowserHostReady {
                address: bound_address,
                pid: std::process::id(),
                product: engine.identity().product,
                version: engine.identity().product_version.clone(),
            };
            output::json(&ready);
            // Always run `run_browser_host_listen` to completion so every
            // launched browser stops cleanly before `ephemeral.close()`.
            let serve = async {
                let result = engine
                    .run_browser_host_listen(listener, token, dependencies, shutdown)
                    .await;
                finished.cancel();
                result
            };
            let (result, ()) = tokio::join!(serve, watch_signal);
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    tracing::error!(%error, "the Browser host listener failed");
                    ExitCode::FAILURE
                }
            }
        }
        Mode::Connect(socket_addr) => {
            let connection = match transport::connect_daemon(&DaemonEndpoint::Tcp(socket_addr))
                .await
            {
                Ok(connection) => connection,
                Err(error) => {
                    tracing::error!(address = %socket_addr, %error, "the Browser host could not connect to the engine");
                    return ExitCode::FAILURE;
                }
            };
            let serve = async {
                let result = engine
                    .run_browser_host_connect(connection, token, dependencies, shutdown)
                    .await;
                finished.cancel();
                result
            };
            let (result, ()) = tokio::join!(serve, watch_signal);
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(message) => {
                    tracing::error!("{message}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

enum Mode {
    Listen(std::net::SocketAddr),
    Connect(std::net::SocketAddr),
}

fn validate_mode(listen: Option<&str>, connect: Option<&str>) -> Result<Mode, String> {
    if let Some(raw) = listen {
        let parsed = BrowserHostAddress::parse(raw)?;
        if parsed.tls {
            return Err(
                "TLS serving on `browser-host --listen` (`wss://`) is not built yet; use loopback until area 4 brings TLS"
                    .to_owned(),
            );
        }
        let addr = parsed.loopback_socket_addr().ok_or_else(|| {
            format!("refusing non-loopback `--listen` address `{raw}` without TLS")
        })?;
        return Ok(Mode::Listen(addr));
    }
    if let Some(raw) = connect {
        let parsed = BrowserHostAddress::parse(raw)?;
        if parsed.tls {
            return Err(
                "TLS client connections on `browser-host --connect` (`wss://`) are not built yet; use loopback until area 4 brings TLS"
                    .to_owned(),
            );
        }
        let addr = parsed
            .loopback_socket_addr()
            .ok_or_else(|| format!("refusing non-loopback `--connect` URL `{raw}` without TLS"))?;
        return Ok(Mode::Connect(addr));
    }
    Err("pass either `--listen <ADDRESS>` or `--connect <ENGINE_URL>`".to_owned())
}

fn read_token_file(path: &Path) -> Result<String, String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "reading the Browser host token file once at startup before the runtime starts (ADR 0059)"
    )]
    let raw = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "could not read `--token-file` `{}`: {error}",
            path.display()
        )
    })?;
    let trimmed = raw.trim().to_owned();
    if trimmed.is_empty() {
        return Err(format!(
            "`--token-file` `{}` is empty; provide a non-empty shared token",
            path.display()
        ));
    }
    Ok(trimmed)
}

fn create_ephemeral_home(machine: &Machine<'_>) -> Result<(tempfile::TempDir, Home), String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "creating the Browser host ephemeral profile folder once at startup before the runtime starts (ADR 0059)"
    )]
    std::fs::create_dir_all(machine.home.root())
        .map_err(|error| format!("could not prepare Goodfetch home: {error}"))?;
    let ephemeral = tempfile::Builder::new()
        .prefix("browser-host-")
        .tempdir_in(machine.home.root())
        .map_err(|error| format!("could not create ephemeral Browser host folder: {error}"))?;

    let browsers_path = machine.cache_location().root().to_owned();
    let ephemeral_home =
        Home::new(ephemeral.path().to_path_buf()).with_browsers_path(Some(browsers_path));

    // Copy per-major machine configuration and Operator policy files (if
    // present) so settings and locks such as `security.browser_sandbox` and
    // `egress.private_ranges` apply inside the ephemeral home without touching
    // the real Run index (ADR 0022, ADR 0049).
    let src_major = machine.home.per_major(&machine.identity.product_version);
    let dst_major = ephemeral_home.per_major(&machine.identity.product_version);
    copy_if_exists(
        &src_major.join(USER_CONFIGURATION_FILE),
        &dst_major.join(USER_CONFIGURATION_FILE),
    )?;
    copy_if_exists(
        &src_major.join(OPERATOR_POLICY_FILE),
        &dst_major.join(OPERATOR_POLICY_FILE),
    )?;

    Ok((ephemeral, ephemeral_home))
}

#[expect(
    clippy::disallowed_methods,
    reason = "copying optional machine configuration and Operator policy into the Browser host ephemeral folder once at startup (ADR 0059)"
)]
fn copy_if_exists(src: &Path, dst: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(src) {
        Ok(_) => {
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    format!(
                        "could not prepare Browser host configuration folder `{}`: {error}",
                        parent.display()
                    )
                })?;
            }
            std::fs::copy(src, dst).map_err(|error| {
                format!(
                    "could not copy `{}` into Browser host ephemeral home `{}`: {error}",
                    src.display(),
                    dst.display()
                )
            })?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not inspect `{}`: {error}", src.display())),
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let term = signal(SignalKind::terminate());
        let int = signal(SignalKind::interrupt());
        match (term, int) {
            (Ok(mut term), Ok(mut int)) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                }
            }
            _ => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests;
