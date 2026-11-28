//! The interrupted-locks check (ADR 0148, ticket #2430): state that a panic
//! interrupted mid-change is never read or changed again.
//!
//! Scans every production Rust file under `crates/` and `proving-ground/`
//! (including future crates) and refuses:
//! - any poison recovery (`PoisonError::into_inner` or `PoisonError`) anywhere
//!   in production code, including `sync` modules;
//! - any `TryLockError::Poisoned` or `Poisoned(` outside a crate's `sync`
//!   module;
//! - any raw `std::sync::{Mutex, RwLock, Condvar}` or
//!   `tokio::sync::{Mutex, RwLock}` outside a crate's `sync` module, so an
//!   `#[expect(clippy::disallowed_types)]` cannot bypass the interrupted-state
//!   rule in a new or existing crate.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::path::Path;

use anyhow::{Context as _, Result};

use crate::check::Finding;
use crate::tree;

/// Path fragments that hold no production code.
const LEFT_OUT: [&str; 10] = [
    "/tests/",
    "/benches/",
    "/examples/",
    "/fuzz/",
    "/build/",
    "/generated/",
    "crates/goodfetch-test-support/",
    "crates/goodfetch-conformance/",
    "crates/goodfetch-test-client/",
    "crates/goodfetch-page/src/egress_relay/terminate_tests.rs",
];

/// Poison-recovery patterns forbidden everywhere in production code.
const POISON_RECOVERY: [&str; 1] = ["PoisonError::into_inner"];

/// Poison-handling patterns forbidden outside a crate's `sync` module.
const POISON_OUTSIDE_SYNC: [&str; 3] = ["PoisonError", "TryLockError::Poisoned", "Poisoned("];

/// Direct lock paths forbidden outside a crate's `sync` module.
const RAW_LOCK_PATHS: [&str; 5] = [
    "std::sync::Mutex",
    "std::sync::RwLock",
    "std::sync::Condvar",
    "tokio::sync::Mutex",
    "tokio::sync::RwLock",
];

/// Lock type names checked inside grouped `use std::sync::{...}` or
/// `use tokio::sync::{...}` imports outside a crate's `sync` module.
const RAW_LOCK_NAMES: [&str; 5] = [
    "Mutex",
    "MutexGuard",
    "RwLock",
    "RwLockReadGuard",
    "Condvar",
];

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for folder in ["crates", "proving-ground"] {
        if !root.join(folder).is_dir() {
            continue;
        }
        for path in tree::files(root, folder)? {
            if !is_production_code(&path) {
                continue;
            }
            let source = std::fs::read_to_string(root.join(&path))
                .with_context(|| format!("reading {path}"))?;
            check_file(&path, &source, &mut findings);
        }
    }
    Ok(findings)
}

fn check_file(path: &str, source: &str, findings: &mut Vec<Finding>) {
    let in_sync = is_sync_module(path);
    for (index, line) in source.lines().enumerate() {
        let code = strip_line_comment(line);
        if code.is_empty() {
            continue;
        }
        let location = format!("{path}:{}", index + 1);
        if POISON_RECOVERY.iter().any(|needle| code.contains(needle)) {
            findings.push(Finding::new(
                "interrupted-lock-poison-recovery",
                location,
                "reads past an interrupted lock via `PoisonError::into_inner`; end the state's owner instead (ADR 0148)",
            ));
            continue;
        }
        if in_sync {
            continue;
        }
        if POISON_OUTSIDE_SYNC
            .iter()
            .any(|needle| code.contains(needle))
        {
            findings.push(Finding::new(
                "interrupted-lock-poison",
                location,
                "handles lock poisoning outside the crate's `sync` module; route locks through `crate::sync` (ADR 0148)",
            ));
            continue;
        }
        if names_raw_lock(code) {
            findings.push(Finding::new(
                "interrupted-lock-raw",
                location,
                "uses a raw `std::sync` or `tokio::sync` lock outside the crate's `sync` module; route locks through `crate::sync` (ADR 0148)",
            ));
        }
    }
}

/// Returns the non-comment prefix of a source line, trimmed.
fn strip_line_comment(line: &str) -> &str {
    let trimmed = line.trim();
    if trimmed.starts_with("//") {
        return "";
    }
    match trimmed.split_once("//") {
        Some((before, _)) => before.trim_end(),
        None => trimmed,
    }
}

/// Whether `code` names a raw `std::sync` or `tokio::sync` lock type.
fn names_raw_lock(code: &str) -> bool {
    if RAW_LOCK_PATHS.iter().any(|needle| code.contains(needle)) {
        return true;
    }
    for prefix in ["std::sync::{", "tokio::sync::{"] {
        if let Some((_, rest)) = code.split_once(prefix) {
            let group = rest.split('}').next().unwrap_or(rest);
            if group
                .split([',', ' ', '\t', '{', '}'])
                .any(|ident| RAW_LOCK_NAMES.contains(&ident))
            {
                return true;
            }
        }
    }
    false
}

/// Whether `path` is a crate's `sync` module (`.../src/sync.rs` or `.../src/sync/...`).
fn is_sync_module(path: &str) -> bool {
    path.ends_with("/src/sync.rs") || path.contains("/src/sync/")
}

/// Whether `path`, relative to the workspace root, is production Rust code.
fn is_production_code(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "rs")
        && !path.ends_with("tests.rs")
        && !path.ends_with("/build.rs")
        && !LEFT_OUT.iter().any(|part| path.contains(part))
}
