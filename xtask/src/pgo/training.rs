//! Strictly held-out PGO training workloads for `xtask pgo` (spec #4144,
//! ticket #4174; ADR 0057's note of 2026-11-14).
//!
//! Relocated out of the retired `xtask::compare` module so `xtask pgo` depends
//! strictly on `goodfetch-bench` and `xtask rss`, and trains exclusively on
//! held-out workloads disjoint from Layer 3 competitive scenarios.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous: PGO training runs blocking child workloads (STYLE.md)"
)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context as _, Result, bail};

use crate::rss;

/// The executables a PGO training or validation workload runs.
#[derive(Clone, Copy)]
pub(crate) struct Executables<'a> {
    pub(crate) proving_ground: &'a Path,
    /// Foxhound's and Collie's Attached engines.
    pub(crate) foxhound: &'a Path,
    pub(crate) collie: &'a Path,
    /// Chrome for Testing's folder.
    pub(crate) browser: &'a Path,
    /// Collie driver path.
    pub(crate) collie_driver: &'a Path,
    /// xtask's own `GOODFETCH_*` variables, which the tools run without.
    pub(crate) goodfetch_variables: &'a [OsString],
}

/// Strictly held-out PGO training and validation workloads disjoint from
/// Layer 3's evaluated scenarios (`polite-*.localhost`, `rendered.localhost`,
/// `realistic.localhost`, `article.localhost`, `page-load.test`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Workload {
    /// Held-out Foxhound resident-memory crawl at catalog defaults (`xtask rss probe`).
    Defaults,
    /// Held-out Foxhound Layer 1 microbenchmark training pass (`http-fetch`).
    FoxhoundMicro,
    /// Held-out Collie idle/IPC probe training pass (`xtask rss probe`).
    CollieIdle,
}

/// The strictly held-out workloads the PGO profile is trained on.
pub(crate) const TRAINING: [Workload; 3] = [
    Workload::Defaults,
    Workload::FoxhoundMicro,
    Workload::CollieIdle,
];

/// Primary held-out crawl workload used for page-touch mapping.
pub(crate) const SCENARIO_1: Workload = Workload::Defaults;

/// Held-out validation workloads timed during `xtask pgo validate`.
pub(crate) const HELD_OUT: [Workload; 2] = [Workload::FoxhoundMicro, Workload::CollieIdle];

impl Workload {
    /// Human-readable name printed by `xtask pgo`.
    pub(crate) fn name(self) -> String {
        match self {
            Self::Defaults => "foxhound held-out defaults crawl".to_owned(),
            Self::FoxhoundMicro => "foxhound held-out micro training".to_owned(),
            Self::CollieIdle => "collie held-out idle probe".to_owned(),
        }
    }

    /// Runs the held-out workload once and returns its wall time in seconds.
    pub(crate) fn run(self, executables: &Executables<'_>) -> Result<f64> {
        match self {
            Self::Defaults => run_rss_defaults(executables),
            Self::FoxhoundMicro => run_bench_micro_training("http-fetch", executables),
            Self::CollieIdle => run_collie_idle_probe(executables),
        }
    }
}

fn run_rss_defaults(executables: &Executables<'_>) -> Result<f64> {
    let scenario = rss::scenario::Scenario::Crawl1000;
    let serving = rss::crawl::serve(executables.proving_ground, "none")?;
    let probe = std::env::current_exe().context("finding xtask's own executable")?;
    let started = Instant::now();
    let mut cmd = Command::new(probe);
    for var in executables.goodfetch_variables {
        cmd.env_remove(var);
    }
    let status = cmd
        .args(["rss", "probe", "--scenario", scenario.name()])
        .args(["--needs", "foxhound", "--address", &serving.address, "--"])
        .arg(executables.foxhound)
        .args(scenario.arguments())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .context("running xtask rss probe for held-out PGO training")?;
    let seconds = started.elapsed().as_secs_f64();
    drop(serving);
    if !status.success() {
        bail!("xtask rss probe of {} failed", scenario.name());
    }
    Ok(seconds)
}

fn run_collie_idle_probe(executables: &Executables<'_>) -> Result<f64> {
    let scenario = rss::scenario::Scenario::IdleAttachedEngine;
    let probe = std::env::current_exe().context("finding xtask's own executable")?;
    let started = Instant::now();
    let mut cmd = Command::new(probe);
    for var in executables.goodfetch_variables {
        cmd.env_remove(var);
    }
    cmd.env("GOODFETCH_BROWSERS_PATH", executables.browser);
    cmd.env("GOODFETCH_COLLIE_DRIVER", executables.collie_driver);
    let status = cmd
        .args(["rss", "probe", "--scenario", scenario.name()])
        .args(["--needs", "collie", "--"])
        .arg(executables.collie)
        .args(scenario.arguments())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .context("running xtask rss probe for held-out Collie PGO training")?;
    let seconds = started.elapsed().as_secs_f64();
    if !status.success() {
        bail!("xtask rss probe of {} failed", scenario.name());
    }
    Ok(seconds)
}

fn run_bench_micro_training(family: &str, executables: &Executables<'_>) -> Result<f64> {
    let started = Instant::now();
    let mut cmd = Command::new("cargo");
    for var in executables.goodfetch_variables {
        cmd.env_remove(var);
    }
    let status = cmd
        .args([
            "run",
            "--quiet",
            "--release",
            "-p",
            "goodfetch-bench",
            "--bin",
            "goodfetch-bench",
            "--",
            "micro",
            family,
            "--mode",
            "counted",
            "--skip-valgrind",
            "--allow-dev-slot",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("running held-out PGO micro training `{family}`"))?;
    if !status.success() {
        bail!("held-out PGO micro training `{family}` failed");
    }
    Ok(started.elapsed().as_secs_f64())
}

/// Locates Chrome for Testing in the local cache if present.
pub(crate) fn browser() -> PathBuf {
    if let Some(explicit) = std::env::var_os("GOODFETCH_BROWSERS_PATH").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let cache = PathBuf::from(&home).join(".cache").join("goodfetch");
        if cache.exists() {
            return cache;
        }
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("goodfetch")
            .join("browsers");
    }
    PathBuf::from(".")
}

/// Resolves the Collie driver location under `goodfetch-bench/competitors/collie`.
pub(crate) fn collie_driver(root: &Path) -> PathBuf {
    root.join("goodfetch-bench")
        .join("competitors")
        .join("collie")
}

/// Computes the exact median of `values`.
pub(crate) fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        f64::midpoint(sorted[mid - 1], sorted[mid])
    }
}
