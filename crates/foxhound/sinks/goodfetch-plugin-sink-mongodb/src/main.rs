//! `goodfetch-plugin-sink-mongodb`: first-party MongoDB Sink process speaking
//! ADR 0033's `sink.*` plugin protocol over stdio JSON-RPC (ADR 0026; issue
//! 1176).
//!
//! Refuses to run (writing nothing to stdout) unless `GOODFETCH_PLUGIN_COOKIE`
//! equals `goodfetch-plugin-protocol`. All diagnostic logs go to stderr via
//! `tracing`; stdout carries strictly newline-delimited JSON-RPC 2.0 frames.

use std::process::ExitCode;
use std::sync::Arc;

use goodfetch_plugin_sink_mongodb::error::StartupError;
use goodfetch_plugin_sink_mongodb::mongo::{DEFAULT_TARGET, MongoBackend, MongoConfig};
use goodfetch_plugin_sink_mongodb::protocol;
use goodfetch_protocol::plugin::{COOKIE, COOKIE_VARIABLE};
use secrecy::SecretString;
use tracing_subscriber::EnvFilter;

/// Environment variable supplying the resolved MongoDB connection URI.
const ENV_DESTINATION: &str = "GOODFETCH_SINK_DESTINATION";
/// Environment variable supplying the target collection name.
const ENV_TARGET: &str = "GOODFETCH_SINK_TARGET";
/// Environment variable supplying an optional explicit database name.
const ENV_DATABASE: &str = "GOODFETCH_SINK_DATABASE";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "goodfetch-plugin-sink-mongodb stopped with error");
            ExitCode::FAILURE
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "Sink process main reads plugin cookie/config env vars and binds stdio JSON-RPC + stderr tracing (ADRs 0033 and 0059)"
)]
fn run() -> Result<(), StartupError> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .init();

    let cookie = std::env::var_os(COOKIE_VARIABLE);
    if cookie.as_deref() != Some(COOKIE.as_ref()) {
        return Err(StartupError(format!(
            "goodfetch-plugin-sink-mongodb is started by Goodfetch: {COOKIE_VARIABLE} is not set"
        )));
    }

    let uri = SecretString::from(std::env::var(ENV_DESTINATION).unwrap_or_default());
    let target = std::env::var(ENV_TARGET)
        .ok()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_TARGET.to_owned());
    let database = std::env::var(ENV_DATABASE)
        .ok()
        .filter(|d| !d.trim().is_empty());

    let runtime = goodfetch_runtime::multi_thread()
        .enable_all()
        .build()
        .map_err(|err| StartupError(format!("failed to build Tokio runtime: {err}")))?;

    let backend = Arc::new(MongoBackend::new(MongoConfig {
        uri,
        database,
        target,
    }));

    runtime.block_on(async move {
        protocol::serve_stdio(tokio::io::stdin(), tokio::io::stdout(), backend)
            .await
            .map_err(|err| StartupError(format!("stdio protocol error: {err}")))
    })
}
