//! `goodfetch-plugin-sink-box`: first-party Box Files-mode Sink process
//! speaking ADR 0033's `sink.*` JSON-RPC protocol over stdio (ADR 0026; issue
//! 1187).

mod backend;
mod error;

use std::process::ExitCode;

use goodfetch_sink_http::protocol::run_main;

use crate::backend::{BoxBackend, DEFAULT_TARGET, PLUGIN_NAME};

fn main() -> ExitCode {
    run_main(PLUGIN_NAME, DEFAULT_TARGET, |env| {
        Ok(BoxBackend::from_env(env))
    })
}
