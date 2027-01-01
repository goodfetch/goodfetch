//! Consolidated Compatibility corpus writer (ADR 0066; spec #4185, issue 4198):
//! dispatches all 26 product format writers from a single binary so `xtask compat`
//! builds and links once instead of 26 separate example executables.
//!
//! Usage:
//! - `compat-writer --list` prints every supported format name, one per line.
//! - `compat-writer <format> <folder>` writes that format's `head/` corpus into `<folder>`.
#![expect(
    clippy::print_stdout,
    reason = "test-only corpus writer CLI lists supported formats on stdout (ADR 0066)"
)]

mod support;

mod accounts_store;
mod audit_log;
mod browser_cache;
mod clean_up_rules;
mod export;
mod installed_executables;
mod known_certificates;
mod notification_payload;
mod operator_policy;
mod peer_protocol;
mod plugin_lockfile;
mod plugin_manifest;
mod plugin_protocol;
mod politeness_file;
mod politeness_store;
mod protocol;
mod published_catalog;
mod recipe_manifest;
mod response_cache;
mod run_index;
mod run_state;
mod run_trace;
mod session_export;
mod usage_ledger;
mod user_configuration;
mod warc;

use std::path::PathBuf;

const FORMATS: &[&str] = &[
    "accounts-store",
    "audit-log",
    "browser-cache",
    "clean-up-rules",
    "export",
    "installed-executables",
    "known-certificates",
    "notification-payload",
    "operator-policy",
    "peer-protocol",
    "plugin-lockfile",
    "plugin-manifest",
    "plugin-protocol",
    "politeness-file",
    "politeness-store",
    "protocol",
    "published-catalog",
    "recipe-manifest",
    "response-cache",
    "run-index",
    "run-state",
    "run-trace",
    "session-export",
    "usage-ledger",
    "user-configuration",
    "warc",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let first = args
        .next()
        .ok_or("usage: compat-writer --list | compat-writer <format> <folder>")?;
    if first == "--list" {
        for format in FORMATS {
            println!("{format}");
        }
        return Ok(());
    }
    let format = first
        .into_string()
        .map_err(|_| "format name must be valid UTF-8")?;
    let output = PathBuf::from(
        args.next()
            .ok_or("usage: compat-writer <format> <folder>")?,
    );
    match format.as_str() {
        "accounts-store" => accounts_store::run(output),
        "audit-log" => audit_log::run(output),
        "browser-cache" => {
            browser_cache::run(output);
            Ok(())
        }
        "clean-up-rules" => {
            clean_up_rules::run(output);
            Ok(())
        }
        "export" => {
            export::run(output);
            Ok(())
        }
        "installed-executables" => {
            installed_executables::run(output);
            Ok(())
        }
        "known-certificates" => known_certificates::run(output),
        "notification-payload" => {
            notification_payload::run(output);
            Ok(())
        }
        "operator-policy" => {
            operator_policy::run(output);
            Ok(())
        }
        "peer-protocol" => {
            peer_protocol::run(output);
            Ok(())
        }
        "plugin-lockfile" => {
            plugin_lockfile::run(output);
            Ok(())
        }
        "plugin-manifest" => {
            plugin_manifest::run(output);
            Ok(())
        }
        "plugin-protocol" => {
            plugin_protocol::run(output);
            Ok(())
        }
        "politeness-file" => politeness_file::run(output),
        "politeness-store" => {
            politeness_store::run(output);
            Ok(())
        }
        "protocol" => protocol::run(output),
        "published-catalog" => {
            published_catalog::run(output);
            Ok(())
        }
        "recipe-manifest" => {
            recipe_manifest::run(output);
            Ok(())
        }
        "response-cache" => response_cache::run(output),
        "run-index" => run_index::run(output),
        "run-state" => run_state::run(output),
        "run-trace" => {
            run_trace::run(output);
            Ok(())
        }
        "session-export" => {
            session_export::run(output);
            Ok(())
        }
        "usage-ledger" => usage_ledger::run(output),
        "user-configuration" => {
            user_configuration::run(output);
            Ok(())
        }
        "warc" => {
            warc::run(output);
            Ok(())
        }
        other => Err(format!("unknown compat format `{other}`").into()),
    }
}
