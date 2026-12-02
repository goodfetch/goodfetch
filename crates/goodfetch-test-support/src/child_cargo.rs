//! Sanitized child-Cargo launcher for integration tests (Spec #4301 / #4305).
//!
//! `cargo test` and `cargo nextest` inject the outer crate's package variables
//! (`CARGO_MANIFEST_DIR`, `CARGO_PKG_NAME`, …) into test processes. A nested
//! Cargo subprocess that inherits them triggers `rerun-if-env-changed` build
//! scripts (such as `ring`), invalidating shared workspace fingerprints and
//! causing repeated rebuilds. Every nested Cargo invocation in test suites
//! therefore starts here so those variables are stripped and, where applicable,
//! an isolated `CARGO_TARGET_DIR` is configured.
#![expect(
    clippy::disallowed_methods,
    reason = "test support launches synchronous Cargo subprocesses outside any async worker (ADR 0062)"
)]

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

/// The variables `cargo run` / `cargo test` / `cargo nextest` set for the
/// process they launch, excluding `CARGO` itself (The Cargo Book, "Environment
/// variables Cargo sets for crates").
pub const RUN_VARIABLES: [&str; 23] = [
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_MANIFEST_LINKS",
    "CARGO_PKG_VERSION",
    "CARGO_PKG_VERSION_MAJOR",
    "CARGO_PKG_VERSION_MINOR",
    "CARGO_PKG_VERSION_PATCH",
    "CARGO_PKG_VERSION_PRE",
    "CARGO_PKG_AUTHORS",
    "CARGO_PKG_NAME",
    "CARGO_PKG_DESCRIPTION",
    "CARGO_PKG_HOMEPAGE",
    "CARGO_PKG_REPOSITORY",
    "CARGO_PKG_LICENSE",
    "CARGO_PKG_LICENSE_FILE",
    "CARGO_PKG_RUST_VERSION",
    "CARGO_PKG_README",
    "CARGO_CRATE_NAME",
    "CARGO_BIN_NAME",
    "CARGO_PRIMARY_PACKAGE",
    "CARGO_TARGET_TMPDIR",
    "CARGO_RUSTC_CURRENT_DIR",
    "OUT_DIR",
];

/// Builds a `Command` for `cargo` with every outer Cargo package run variable
/// stripped so nested Cargo invocations cannot invalidate workspace build
/// fingerprints.
#[must_use]
pub fn command(cargo: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(cargo);
    for name in RUN_VARIABLES {
        cmd.env_remove(name);
    }
    cmd
}

/// Builds a sanitized `Command` for `cargo` with outer Cargo run variables
/// stripped and `CARGO_TARGET_DIR` set to an isolated `target_dir`.
#[must_use]
pub fn command_with_target_dir(cargo: impl AsRef<OsStr>, target_dir: impl AsRef<Path>) -> Command {
    let mut cmd = command(cargo);
    cmd.env("CARGO_TARGET_DIR", target_dir.as_ref());
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_strips_all_cargo_run_variables() {
        let cmd = command("cargo");
        let removed: Vec<&OsStr> = cmd
            .get_envs()
            .filter_map(|(k, v)| v.is_none().then_some(k))
            .collect();
        for name in RUN_VARIABLES {
            assert!(
                removed.contains(&OsStr::new(name)),
                "expected {name} to be removed from child cargo command"
            );
        }
    }

    #[test]
    fn command_with_target_dir_isolates_target_dir_and_strips_run_variables() {
        let dir = Path::new("/tmp/isolated-cargo-target");
        let cmd = command_with_target_dir("cargo", dir);
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        assert!(
            envs.contains(&(OsStr::new("CARGO_TARGET_DIR"), Some(dir.as_os_str()))),
            "expected CARGO_TARGET_DIR to be set to isolated target dir"
        );
        for name in RUN_VARIABLES {
            assert!(
                envs.contains(&(OsStr::new(name), None)),
                "expected {name} to be removed when target_dir is configured"
            );
        }
    }
}
