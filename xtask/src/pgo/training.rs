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
    /// xtask's own `GOODFETCH_*` variables, which the tools run without.
    pub(crate) goodfetch_variables: &'a [OsString],
}

/// Strictly held-out PGO training and validation workloads disjoint from
/// Layer 3's evaluated scenarios (`polite-*.localhost`, `rendered.localhost`,
/// `realistic.localhost`, `article.localhost`, `page-load.test`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Workload {
    /// Held-out Foxhound 1,000-page `scale.test` crawl at catalog defaults (`xtask rss probe`).
    Defaults,
    /// Held-out Foxhound 100-page `scale.test` crawl (`xtask rss probe`).
    Crawl100,
    /// Held-out Collie idle/IPC probe training pass (`xtask rss probe`).
    CollieIdle,
}

/// The strictly held-out workloads the PGO profile is trained on.
pub(crate) const TRAINING: [Workload; 3] =
    [Workload::Defaults, Workload::Crawl100, Workload::CollieIdle];

/// Primary held-out crawl workload used for page-touch mapping.
pub(crate) const SCENARIO_1: Workload = Workload::Defaults;

/// Held-out validation workloads timed during `xtask pgo validate`.
pub(crate) const HELD_OUT: [Workload; 2] = [Workload::Crawl100, Workload::CollieIdle];

impl Workload {
    /// Human-readable name printed by `xtask pgo`.
    pub(crate) fn name(self) -> String {
        match self {
            Self::Defaults => "foxhound held-out 1000-page defaults crawl".to_owned(),
            Self::Crawl100 => "foxhound held-out 100-page crawl".to_owned(),
            Self::CollieIdle => "collie held-out idle probe".to_owned(),
        }
    }

    /// Runs the held-out workload once against the instrumented/candidate
    /// `executables` and returns its wall time in seconds.
    pub(crate) fn run(self, executables: &Executables<'_>) -> Result<f64> {
        match self {
            Self::Defaults => run_rss_crawl(rss::scenario::Scenario::Crawl1000, executables),
            Self::Crawl100 => run_rss_crawl(rss::scenario::Scenario::Crawl100, executables),
            Self::CollieIdle => run_collie_idle_probe(executables),
        }
    }
}

fn run_rss_crawl(scenario: rss::scenario::Scenario, executables: &Executables<'_>) -> Result<f64> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_out_pgo_workloads_are_disjoint_from_layer3_competitive_hosts() {
        let layer3_hosts = [
            "polite-1.localhost",
            "rendered.localhost",
            "realistic.localhost",
            "article.localhost",
            "page-load.test",
        ];
        assert!(
            !layer3_hosts.contains(&rss::crawl::HOST),
            "PGO training host `{}` must stay strictly disjoint from Layer 3 competitive hosts",
            rss::crawl::HOST
        );
        assert_ne!(Workload::Defaults, Workload::Crawl100);
        assert_eq!(TRAINING.len(), 3);
    }
}
