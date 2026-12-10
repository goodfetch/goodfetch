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

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context as _, Result, bail};

use crate::rss;

/// Layer 3 competitive host patterns that PGO training workloads must never touch.
pub(crate) const LAYER3_COMPETITIVE_HOSTS: [&str; 5] = [
    "polite-",
    "rendered.localhost",
    "realistic.localhost",
    "article.localhost",
    "page-load.test",
];

/// Metadata descriptor for one PGO training or held-out validation workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkloadDescriptor {
    /// Stable workload identifier.
    pub(crate) id: &'static str,
    /// Product exercised (`"foxhound"` or `"collie"`).
    pub(crate) product: &'static str,
    /// Host exercised by this workload (empty for IPC-only probes with no HTTP host).
    pub(crate) host: &'static str,
    /// URL path prefix exercised by this workload (empty for IPC-only probes).
    pub(crate) path_prefix: &'static str,
    /// Deterministic workload seed (0 for IPC-only probes).
    pub(crate) seed: u64,
    /// Workload scale units (pages or probe passes).
    pub(crate) units: u64,
}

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

/// PGO training and strictly out-of-sample held-out validation workloads.
///
/// [`TRAINING`] and [`HELD_OUT`] are mechanically enforced to be disjoint
/// (`HELD_OUT ∩ TRAINING == ∅`, ticket #4454) so `xtask pgo validate` never
/// gates on workloads executed during `xtask pgo train` or page-touch mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Workload {
    /// Foxhound 1,000-page training crawl at catalog defaults (`xtask rss probe`).
    Defaults,
    /// Collie attached-engine idle/IPC training pass (`xtask rss probe`).
    CollieIdle,
    /// Strictly held-out Foxhound 100-page crawl (never executed during training).
    HeldOutCrawl100,
    /// Strictly held-out Collie daemon lifecycle probe (never executed during training).
    HeldOutCollieDaemon,
}

/// Workloads the PGO profile is trained on (`xtask pgo train`).
pub(crate) const TRAINING: [Workload; 2] = [Workload::Defaults, Workload::CollieIdle];

/// Primary training crawl workload used as the non-gating in-sample diagnostic.
pub(crate) const SCENARIO_1: Workload = Workload::Defaults;

/// Non-gating in-sample diagnostic workloads reported separately during validation.
pub(crate) const IN_SAMPLE_DIAGNOSTICS: [Workload; 1] = [SCENARIO_1];

/// Strictly out-of-sample held-out validation workloads (`HELD_OUT ∩ TRAINING == ∅`).
pub(crate) const HELD_OUT: [Workload; 2] =
    [Workload::HeldOutCrawl100, Workload::HeldOutCollieDaemon];

/// Foxhound training crawls mapped for symbol ordering (`TOUCHING ⊆ TRAINING`,
/// strictly disjoint from [`HELD_OUT`]).
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "touch mapping runs on Linux; TOUCHING is still verified by disjointness checks on all platforms"
    )
)]
pub(crate) const TOUCHING: [Workload; 1] = [Workload::Defaults];

impl Workload {
    /// Structured descriptor for disjointness checks and manifest recording.
    pub(crate) const fn descriptor(self) -> WorkloadDescriptor {
        match self {
            Self::Defaults => WorkloadDescriptor {
                id: "foxhound-train-crawl-1000",
                product: "foxhound",
                host: rss::crawl::HOST,
                path_prefix: "/sites/",
                seed: 1574,
                units: 1_000,
            },
            Self::CollieIdle => WorkloadDescriptor {
                id: "collie-train-attached-idle",
                product: "collie",
                host: "",
                path_prefix: "",
                seed: 0,
                units: 1,
            },
            Self::HeldOutCrawl100 => WorkloadDescriptor {
                id: "foxhound-heldout-crawl-100",
                product: "foxhound",
                host: rss::crawl::HOST,
                path_prefix: "/sites/",
                seed: 1574,
                units: 100,
            },
            Self::HeldOutCollieDaemon => WorkloadDescriptor {
                id: "collie-heldout-daemon-idle",
                product: "collie",
                host: "",
                path_prefix: "",
                seed: 0,
                units: 1,
            },
        }
    }

    /// Human-readable name printed by `xtask pgo`.
    pub(crate) fn name(self) -> String {
        match self {
            Self::Defaults => "foxhound training 1000-page defaults crawl".to_owned(),
            Self::CollieIdle => "collie training attached-engine probe".to_owned(),
            Self::HeldOutCrawl100 => "foxhound held-out 100-page crawl".to_owned(),
            Self::HeldOutCollieDaemon => "collie held-out daemon probe".to_owned(),
        }
    }

    /// Runs the workload once against the instrumented/candidate
    /// `executables` and returns its wall time in seconds.
    pub(crate) fn run(self, executables: &Executables<'_>) -> Result<f64> {
        match self {
            Self::Defaults => run_rss_crawl(rss::scenario::Scenario::Crawl1000, executables),
            Self::CollieIdle => {
                run_collie_probe(rss::scenario::Scenario::IdleAttachedEngine, executables)
            }
            Self::HeldOutCrawl100 => run_rss_crawl(rss::scenario::Scenario::Crawl100, executables),
            Self::HeldOutCollieDaemon => {
                run_collie_probe(rss::scenario::Scenario::IdleDaemon, executables)
            }
        }
    }
}

/// Verifies that `training`, `held_out`, and `touching` workload sets are
/// non-empty, duplicate-free, strictly disjoint (`HELD_OUT ∩ TRAINING == ∅`),
/// and that every page-touch workload stays inside `training`.
pub(crate) fn verify_workload_sets_disjoint(
    training: &[Workload],
    held_out: &[Workload],
    touching: &[Workload],
) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();
    if training.is_empty() {
        violations.push("PGO TRAINING workload set must not be empty".to_owned());
    }
    if held_out.is_empty() {
        violations.push("PGO HELD_OUT workload set must not be empty".to_owned());
    }
    if touching.is_empty() {
        violations.push("PGO TOUCHING workload set must not be empty".to_owned());
    }

    let mut train_set = HashSet::new();
    let mut train_ids = HashSet::new();
    for &workload in training {
        let desc = workload.descriptor();
        if !train_set.insert(workload) {
            violations.push(format!(
                "PGO TRAINING contains duplicate workload `{}`",
                desc.id
            ));
        }
        if !train_ids.insert(desc.id) {
            violations.push(format!(
                "PGO TRAINING contains duplicate workload id `{}`",
                desc.id
            ));
        }
    }

    let mut held_out_set = HashSet::new();
    let mut held_out_ids = HashSet::new();
    for &workload in held_out {
        let desc = workload.descriptor();
        if !held_out_set.insert(workload) {
            violations.push(format!(
                "PGO HELD_OUT contains duplicate workload `{}`",
                desc.id
            ));
        }
        if !held_out_ids.insert(desc.id) {
            violations.push(format!(
                "PGO HELD_OUT contains duplicate workload id `{}`",
                desc.id
            ));
        }
        if train_set.contains(&workload) || train_ids.contains(desc.id) {
            violations.push(format!(
                "PGO HELD_OUT workload `{}` overlaps TRAINING (train-on-test leakage)",
                desc.id
            ));
        }
    }

    for &workload in touching {
        let desc = workload.descriptor();
        if !train_set.contains(&workload) {
            violations.push(format!(
                "PGO TOUCHING workload `{}` is not in TRAINING",
                desc.id
            ));
        }
        if held_out_set.contains(&workload) || held_out_ids.contains(desc.id) {
            violations.push(format!(
                "PGO TOUCHING workload `{}` overlaps HELD_OUT (order-file leakage)",
                desc.id
            ));
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Verifies that no training workload host overlaps any reserved Layer 3 host.
pub(crate) fn verify_training_hosts_disjoint(
    training: &[Workload],
    reserved_hosts: &[&str],
) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();
    for &workload in training {
        let desc = workload.descriptor();
        if desc.host.is_empty() {
            continue;
        }
        for &reserved in reserved_hosts {
            if host_overlaps_reserved(desc.host, reserved) {
                violations.push(format!(
                    "PGO training workload `{}` host `{}` overlaps reserved Layer 3 host `{reserved}`",
                    desc.id, desc.host
                ));
            }
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn host_overlaps_reserved(host: &str, reserved: &str) -> bool {
    let host_lower = host.to_ascii_lowercase();
    let reserved_lower = reserved.to_ascii_lowercase();
    if let Some((prefix, suffix)) = reserved_lower.split_once('*') {
        host_lower.starts_with(prefix) && host_lower.ends_with(suffix)
    } else {
        host_lower == reserved_lower || host_lower.contains(&reserved_lower)
    }
}

/// Fail-closed PGO disjointness check invoked by every `xtask pgo` command.
pub(crate) fn verify_workload_disjointness() -> Result<()> {
    let mut violations = Vec::new();
    if let Err(errs) = verify_workload_sets_disjoint(&TRAINING, &HELD_OUT, &TOUCHING) {
        violations.extend(errs);
    }
    if let Err(errs) = verify_training_hosts_disjoint(&TRAINING, &LAYER3_COMPETITIVE_HOSTS) {
        violations.extend(errs);
    }
    if !violations.is_empty() {
        bail!(
            "PGO workload disjointness violation: {}",
            violations.join("; ")
        );
    }
    Ok(())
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

fn run_collie_probe(
    scenario: rss::scenario::Scenario,
    executables: &Executables<'_>,
) -> Result<f64> {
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
        .with_context(|| {
            format!(
                "running xtask rss probe for Collie PGO ({})",
                scenario.name()
            )
        })?;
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
        assert!(
            verify_workload_disjointness().is_ok(),
            "canonical PGO workloads must pass disjointness verification"
        );
        assert_ne!(Workload::Defaults, Workload::HeldOutCrawl100);
        assert_eq!(TRAINING.len(), 2);
        assert_eq!(HELD_OUT.len(), 2);
    }

    #[test]
    fn training_and_held_out_workloads_are_strictly_disjoint() {
        for held_out in HELD_OUT {
            assert!(
                !TRAINING.contains(&held_out),
                "HELD_OUT workload `{held_out:?}` must never appear in TRAINING"
            );
            assert!(
                !TOUCHING.contains(&held_out),
                "HELD_OUT workload `{held_out:?}` must never appear in TOUCHING"
            );
        }
        assert_eq!(
            verify_workload_sets_disjoint(&TRAINING, &HELD_OUT, &TOUCHING),
            Ok(())
        );
    }

    #[test]
    fn disjointness_verifier_rejects_overlapping_training_and_held_out_sets() {
        let overlapping_held_out = [Workload::Defaults, Workload::HeldOutCollieDaemon];
        let errs = verify_workload_sets_disjoint(&TRAINING, &overlapping_held_out, &TOUCHING)
            .expect_err("overlap between TRAINING and HELD_OUT must fail closed");
        assert!(
            errs.iter().any(|e| e.contains("overlaps TRAINING")),
            "expected overlap diagnostic, got {errs:?}"
        );

        let leaking_touch = [Workload::HeldOutCrawl100];
        let touch_errs = verify_workload_sets_disjoint(&TRAINING, &HELD_OUT, &leaking_touch)
            .expect_err("TOUCHING containing a HELD_OUT workload must fail closed");
        assert!(
            touch_errs.iter().any(|e| e.contains("overlaps HELD_OUT")),
            "expected touch overlap diagnostic, got {touch_errs:?}"
        );

        let dup_train = [Workload::Defaults, Workload::Defaults];
        let dup_errs = verify_workload_sets_disjoint(&dup_train, &HELD_OUT, &TOUCHING)
            .expect_err("duplicate TRAINING entries must fail closed");
        assert!(
            dup_errs.iter().any(|e| e.contains("duplicate")),
            "expected duplicate diagnostic, got {dup_errs:?}"
        );
    }
}
