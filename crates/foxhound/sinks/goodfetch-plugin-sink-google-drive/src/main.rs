//! `goodfetch-plugin-sink-google-drive`: first-party Google Drive Files-mode
//! Sink process speaking ADR 0033's `sink.*` JSON-RPC protocol over stdio
//! (ADR 0026; issue 1187).

mod backend;
mod error;

use std::process::ExitCode;

use goodfetch_sink_http::protocol::run_main;

use crate::backend::{DEFAULT_TARGET, GoogleDriveBackend, PLUGIN_NAME};

fn main() -> ExitCode {
    run_main(PLUGIN_NAME, DEFAULT_TARGET, |env| {
        Ok(GoogleDriveBackend::from_env(env))
    })
}
