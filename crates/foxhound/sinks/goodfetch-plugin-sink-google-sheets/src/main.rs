//! `goodfetch-plugin-sink-google-sheets`: first-party Google Sheets Sink
//! process speaking ADR 0033's `sink.*` JSON-RPC protocol over stdio (ADR
//! 0026; issue 1187).

mod backend;
mod error;

use std::process::ExitCode;

use goodfetch_sink_http::protocol::run_main;

use crate::backend::{DEFAULT_TARGET, GoogleSheetsBackend, PLUGIN_NAME};

fn main() -> ExitCode {
    run_main(PLUGIN_NAME, DEFAULT_TARGET, |env| {
        Ok(GoogleSheetsBackend::from_env(env))
    })
}
