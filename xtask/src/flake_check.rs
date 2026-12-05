//! Fast isolated diagnostic flake replay (`just flake-check <runner> <test-id>`;
//! ADR 0064; spec #4186, issue 4204 — Pillar 3 of the zero-retry foundation).
//!
//! Runs 5 isolated repetitions (default) of a single failing test under locked
//! `retries = 0`, recording each repetition's exact `GOODFETCH_ORDER_SEED` and
//! `GOODFETCH_TEST_SEED`, reporting the pass/fail split and classification
//! (`deterministic-pass`, `deterministic-fail`, or `flaky`), and never writing
//! or modifying any gate verdict or `goodfetch-gate-runs/` record.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-process ban targets async crates (STYLE.md)"
)]

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::environment::Environment;
use crate::output;
use crate::phase_env::{PhaseEnv, probe_systemd_scope_for_phase_env, wrap_command_for_phase_env};
use crate::runners::{self, Runner, TestId};

/// Default number of isolated repetitions for `just flake-check`.
pub(crate) const DEFAULT_REPETITIONS: u32 = 5;

/// Largest seed every language reads exactly (`2^53 - 1 = 9_007_199_254_740_991`,
/// matching `goodfetch_test_support::MAX_SEED` and `vitest.config.ts`).
pub(crate) const MAX_SAFE_SEED: u64 = (1_u64 << 53) - 1;

/// Derived `GOODFETCH_ORDER_SEED` and `GOODFETCH_TEST_SEED` pair for one
/// replay iteration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IterationSeeds {
    pub(crate) order_seed: u64,
    pub(crate) entropy_seed: u64,
}

/// Derives the `IterationSeeds` pair for one replay iteration.
///
/// `entropy_seed` is masked to `0..=MAX_SAFE_SEED` so `goodfetch-test-env`
/// (`GOODFETCH_TEST_SEED`) accepts every generated seed across all `base_seed`
/// inputs.
pub(crate) fn iteration_seeds(base_seed: u64, iteration: u32) -> IterationSeeds {
    let step = u64::from(iteration);
    let order_seed = base_seed.wrapping_add(step);
    let entropy_seed = base_seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(step)
        & MAX_SAFE_SEED;
    IterationSeeds {
        order_seed,
        entropy_seed,
    }
}

/// CLI arguments for `xtask flake-check`.
#[derive(clap::Args)]
pub(crate) struct Arguments {
    /// Runner owning the test (`nextest`, `vitest`, `playwright`, `pytest`).
    #[arg(long, value_enum)]
    runner: Runner,
    /// Test ID as the runner names it.
    #[arg(long = "test")]
    test_id: String,
    /// Number of isolated repetitions to run (defaults to 5).
    #[arg(
        long,
        default_value_t = NonZeroU32::new(DEFAULT_REPETITIONS)
            .expect("invariant: DEFAULT_REPETITIONS is 5")
    )]
    count: NonZeroU32,
    /// Optional base seed; iteration `i` derives distinct order & entropy seeds.
    #[arg(long)]
    seed: Option<u64>,
    /// Optional Cargo profile forwarded to `cargo nextest run --cargo-profile`.
    #[arg(long)]
    cargo_profile: Option<String>,
    /// Emit machine-readable JSON summary instead of plain text.
    #[arg(long)]
    json: bool,
}

/// Overall classification of the 5x isolated replay.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Classification {
    DeterministicPass,
    DeterministicFail,
    Flaky,
}

impl Classification {
    const fn name(self) -> &'static str {
        match self {
            Self::DeterministicPass => "deterministic-pass",
            Self::DeterministicFail => "deterministic-fail",
            Self::Flaky => "flaky",
        }
    }
}

/// Result of one isolated repetition.
#[derive(Serialize, Clone, Debug)]
pub(crate) struct Repetition {
    pub(crate) iteration: u32,
    pub(crate) passed: bool,
    pub(crate) exit_code: i32,
    pub(crate) order_seed: u64,
    pub(crate) entropy_seed: u64,
    pub(crate) duration_ms: u64,
}

/// Full structured report produced by `xtask flake-check`.
#[derive(Serialize, Clone, Debug)]
pub(crate) struct Report {
    pub(crate) runner: String,
    pub(crate) test_id: String,
    pub(crate) count: u32,
    pub(crate) passed: u32,
    pub(crate) failed: u32,
    pub(crate) classification: Classification,
    pub(crate) repetitions: Vec<Repetition>,
}

/// Executes `xtask flake-check`: strictly read-only with respect to gate
/// records and verdicts.
pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    let runner = arguments.runner;
    let test = TestId::parse(runner, &arguments.test_id)?;
    let count = arguments.count.get();
    let base_seed = arguments.seed.unwrap_or_else(default_base_seed);
    let cargo_profile = arguments
        .cargo_profile
        .as_deref()
        .filter(|profile| !profile.trim().is_empty());

    let mut repetitions = Vec::with_capacity(usize::try_from(count).unwrap_or(5));
    for iteration in 1..=count {
        let IterationSeeds {
            order_seed,
            entropy_seed,
        } = iteration_seeds(base_seed, iteration);
        let started = Instant::now();
        let exit_code = run_once(
            runner,
            &test,
            &environment.root,
            &environment.cargo,
            cargo_profile,
            order_seed,
            entropy_seed,
            iteration,
        )?;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        repetitions.push(Repetition {
            iteration,
            passed: exit_code == 0,
            exit_code,
            order_seed,
            entropy_seed,
            duration_ms,
        });
    }

    let passed = u32::try_from(repetitions.iter().filter(|r| r.passed).count()).unwrap_or(0);
    let failed = count.saturating_sub(passed);
    let classification = classify(passed, count);
    let report = Report {
        runner: runner.name().to_owned(),
        test_id: test.to_string(),
        count,
        passed,
        failed,
        classification,
        repetitions,
    };

    if arguments.json {
        output::line(&serde_json::to_string_pretty(&report)?);
    } else {
        output::line(&render_text(&report));
    }

    Ok(if classification == Classification::DeterministicPass {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn classify(passed: u32, count: u32) -> Classification {
    if passed == count {
        Classification::DeterministicPass
    } else if passed == 0 {
        Classification::DeterministicFail
    } else {
        Classification::Flaky
    }
}

fn default_base_seed() -> u64 {
    let now = jiff::Timestamp::now();
    u64::try_from(now.as_millisecond()).unwrap_or(1)
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-iteration runner inputs are distinct values from run()"
)]
pub(crate) fn run_once(
    runner: Runner,
    test: &TestId,
    root: &Path,
    cargo: &std::ffi::OsStr,
    cargo_profile: Option<&str>,
    order_seed: u64,
    entropy_seed: u64,
    iteration: u32,
) -> Result<i32> {
    run_once_with_tools(
        runner,
        test,
        root,
        cargo,
        cargo_profile,
        order_seed,
        entropy_seed,
        iteration,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-iteration runner inputs are distinct values from bisect/run()"
)]
pub(crate) fn run_once_with_tools(
    runner: Runner,
    test: &TestId,
    root: &Path,
    cargo: &std::ffi::OsStr,
    cargo_profile: Option<&str>,
    order_seed: u64,
    entropy_seed: u64,
    iteration: u32,
    test_tools: Option<&Path>,
) -> Result<i32> {
    run_once_with_tools_and_env(
        runner,
        test,
        root,
        cargo,
        cargo_profile,
        order_seed,
        entropy_seed,
        iteration,
        test_tools,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-iteration runner inputs are distinct values from bisect/run()"
)]
pub(crate) fn run_once_with_tools_and_env(
    runner: Runner,
    test: &TestId,
    root: &Path,
    cargo: &std::ffi::OsStr,
    cargo_profile: Option<&str>,
    order_seed: u64,
    entropy_seed: u64,
    iteration: u32,
    test_tools: Option<&Path>,
    phase_env: Option<&PhaseEnv>,
) -> Result<i32> {
    let mut command = build_command(runner, test, root, cargo, cargo_profile, order_seed);
    command
        .current_dir(root)
        .env("GOODFETCH_ORDER_SEED", order_seed.to_string())
        .env("GOODFETCH_TEST_SEED", entropy_seed.to_string())
        .env("GOODFETCH_FLAKE_CHECK_ITERATION", iteration.to_string())
        .env("GOODFETCH_TEST_SUITE", "pre-merge");
    if let Some(manifest) = test_tools {
        command.env("GOODFETCH_TEST_TOOLS", manifest);
    }
    let mut command = wrap_command_for_phase_env(
        command,
        phase_env,
        probe_systemd_scope_for_phase_env(phase_env),
    );
    let status = command.status().with_context(|| {
        format!(
            "running {} for `{test}` (iteration {iteration})",
            runner.name()
        )
    })?;
    Ok(status.code().unwrap_or(1))
}

/// Whether a `nextest` test ID targets a deterministic simulation scenario
/// compiled only under `--cfg tokio_unstable` in `target/simulation/`.
pub(crate) fn is_simulation_test(test: &TestId) -> bool {
    test.nextest_name().starts_with("simulation::")
}

/// Appends `--cfg tokio_unstable` to `RUSTFLAGS` unless already present.
fn simulation_rustflags(existing: Option<&str>) -> String {
    let trimmed = existing.map_or("", str::trim);
    if trimmed.is_empty() {
        "--cfg tokio_unstable".to_owned()
    } else if trimmed
        .split_whitespace()
        .any(|token| token == "tokio_unstable")
    {
        trimmed.to_owned()
    } else {
        format!("{trimmed} --cfg tokio_unstable")
    }
}

/// Resolves the isolated `simulation` Cargo target directory matching
/// `just simulate` (`${CARGO_TARGET_DIR:-<root>/target}/simulation`).
fn simulation_target_dir(root: &Path, existing_target_dir: Option<&Path>) -> PathBuf {
    let base = existing_target_dir
        .filter(|path| !path.as_os_str().is_empty())
        .map_or_else(|| root.join("target"), Path::to_path_buf);
    if base.file_name() == Some(OsStr::new("simulation")) {
        base
    } else {
        base.join("simulation")
    }
}

fn build_command(
    runner: Runner,
    test: &TestId,
    root: &Path,
    cargo: &std::ffi::OsStr,
    cargo_profile: Option<&str>,
    order_seed: u64,
) -> Command {
    match runner {
        Runner::Nextest => {
            let filter = format!(
                "binary_id(={}) & test(={})",
                test.nextest_binary(),
                test.nextest_name()
            );
            let mut cmd = crate::child_cargo::command(cargo);
            cmd.args(["nextest", "run", "--workspace", "--profile", "ci"]);
            if let Some(profile) = cargo_profile {
                cmd.args(["--cargo-profile", profile]);
            }
            if test.nextest_name().starts_with("lazyfs::") {
                cmd.arg("--ignore-default-filter");
            }
            if is_simulation_test(test) {
                let rustflags = simulation_rustflags(std::env::var("RUSTFLAGS").ok().as_deref());
                let existing_target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
                let sim_target = simulation_target_dir(root, existing_target.as_deref());
                cmd.env("RUSTFLAGS", rustflags)
                    .env("CARGO_TARGET_DIR", sim_target);
            }
            cmd.args(["-E", &filter]);
            cmd
        }
        Runner::Vitest => {
            let pattern = runners::vitest_pattern(&[test]);
            let vitest_seed = order_seed & MAX_SAFE_SEED;
            let mut cmd = Command::new("pnpm");
            cmd.args([
                "exec",
                "vitest",
                "run",
                &format!("--sequence.seed={vitest_seed}"),
                &format!("--testNamePattern={pattern}"),
            ]);
            cmd
        }
        Runner::Playwright => {
            let pattern = runners::playwright_pattern(&[test]);
            let mut cmd = Command::new("pnpm");
            cmd.args([
                "exec",
                "playwright",
                "test",
                &format!("--shuffle={order_seed}"),
                &format!("--grep={pattern}"),
            ]);
            cmd
        }
        Runner::Pytest => {
            let mut cmd = Command::new("uv");
            cmd.args([
                "run",
                "pytest",
                &format!("--randomly-seed={order_seed}"),
                test.as_str(),
            ]);
            cmd
        }
    }
}

fn render_text(report: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Flake check ({}) {}: {}/{} passed, {}/{} failed [{}]",
        report.runner,
        report.test_id,
        report.passed,
        report.count,
        report.failed,
        report.count,
        report.classification.name()
    );
    for rep in &report.repetitions {
        let status = if rep.passed { "PASS" } else { "FAIL" };
        let _ = writeln!(
            out,
            "  run {}/{}: {} (exit={}, order_seed={}, entropy_seed={}, {} ms)",
            rep.iteration,
            report.count,
            status,
            rep.exit_code,
            rep.order_seed,
            rep.entropy_seed,
            rep.duration_ms
        );
    }
    if report.classification == Classification::Flaky {
        let _ = writeln!(
            out,
            "Quarantine triage helper:\n  just quarantine-triage {} {:?} <flaky-test-issue-number> --evidence \"{}/{} passed, {}/{} failed\"",
            report.runner, report.test_id, report.passed, report.count, report.failed, report.count
        );
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use rstest::rstest;

    use super::{
        IterationSeeds, MAX_SAFE_SEED, PhaseEnv, Runner, TestId, build_command, is_simulation_test,
        iteration_seeds, simulation_rustflags, simulation_target_dir, wrap_command_for_phase_env,
    };

    #[test]
    fn wrap_command_for_phase_env_applies_systemd_scope_when_enabled() {
        let mut inner = Command::new("cargo");
        inner
            .args(["nextest", "run", "-E", "test(=a)"])
            .env("GOODFETCH_ORDER_SEED", "42");
        let env = PhaseEnv {
            allowed_cpus: Some("0-7".to_owned()),
            memory_high: Some("24G".to_owned()),
            cpu_quota: None,
            order_seed: Some(42),
        };
        let wrapped = wrap_command_for_phase_env(inner, Some(&env), true);
        assert_eq!(wrapped.get_program(), "systemd-run");
        let args: Vec<&str> = wrapped
            .get_args()
            .map(|a| a.to_str().expect("utf-8 arg"))
            .collect();
        assert_eq!(
            args,
            vec![
                "--user",
                "--scope",
                "--quiet",
                "--same-dir",
                "-p",
                "CollectMode=inactive-or-failed",
                "-p",
                "AllowedCPUs=0-7",
                "-p",
                "MemoryAccounting=yes",
                "-p",
                "MemoryHigh=24G",
                "--",
                "cargo",
                "nextest",
                "run",
                "-E",
                "test(=a)",
            ]
        );
        assert!(
            wrapped
                .get_envs()
                .any(|(k, v)| k == "GOODFETCH_ORDER_SEED" && v == Some("42".as_ref()))
        );
    }

    #[test]
    fn wrap_command_for_phase_env_skips_when_disabled_or_empty() {
        let mut inner = Command::new("cargo");
        inner.arg("test");
        let env = PhaseEnv {
            allowed_cpus: Some("0-7".to_owned()),
            memory_high: None,
            cpu_quota: None,
            order_seed: Some(7),
        };
        let unwrapped = wrap_command_for_phase_env(inner, Some(&env), false);
        assert_eq!(unwrapped.get_program(), "cargo");

        let mut inner2 = Command::new("cargo");
        inner2.arg("test");
        let seed_only = PhaseEnv {
            allowed_cpus: None,
            memory_high: None,
            cpu_quota: None,
            order_seed: Some(7),
        };
        let unwrapped2 = wrap_command_for_phase_env(inner2, Some(&seed_only), true);
        assert_eq!(unwrapped2.get_program(), "cargo");
    }

    #[test]
    fn max_safe_seed_matches_test_support_max_seed() {
        assert_eq!(MAX_SAFE_SEED, goodfetch_test_support::MAX_SEED);
        assert_eq!(MAX_SAFE_SEED, 9_007_199_254_740_991);
    }

    #[rstest]
    #[case::zero(0_u64)]
    #[case::one(1_u64)]
    #[case::timestamp_ms(1_796_400_000_000_u64)]
    #[case::max_safe_seed(MAX_SAFE_SEED)]
    #[case::u64_max(u64::MAX)]
    fn iteration_seeds_keep_entropy_within_max_safe_seed_and_vary_per_iteration(
        #[case] base_seed: u64,
    ) {
        let mut order_seeds = BTreeSet::new();
        let mut entropy_seeds = BTreeSet::new();
        for iteration in 1..=5 {
            let IterationSeeds {
                order_seed,
                entropy_seed,
            } = iteration_seeds(base_seed, iteration);
            assert!(
                entropy_seed <= MAX_SAFE_SEED,
                "base_seed={base_seed} iteration={iteration} produced entropy_seed={entropy_seed} > {MAX_SAFE_SEED}"
            );
            assert!(
                order_seeds.insert(order_seed),
                "duplicate order_seed={order_seed} for base_seed={base_seed}"
            );
            assert!(
                entropy_seeds.insert(entropy_seed),
                "duplicate entropy_seed={entropy_seed} for base_seed={base_seed}"
            );
        }
    }

    #[test]
    fn simulation_rustflags_appends_tokio_unstable_without_duplicating() {
        assert_eq!(simulation_rustflags(None), "--cfg tokio_unstable");
        assert_eq!(simulation_rustflags(Some("   ")), "--cfg tokio_unstable");
        assert_eq!(
            simulation_rustflags(Some("-C target-cpu=native")),
            "-C target-cpu=native --cfg tokio_unstable"
        );
        assert_eq!(
            simulation_rustflags(Some("--cfg tokio_unstable")),
            "--cfg tokio_unstable"
        );
        assert_eq!(
            simulation_rustflags(Some("-D warnings --cfg tokio_unstable")),
            "-D warnings --cfg tokio_unstable"
        );
    }

    #[test]
    fn simulation_target_dir_uses_simulation_subdir_without_nesting() {
        let root = Path::new("/repo");
        assert_eq!(
            simulation_target_dir(root, None),
            PathBuf::from("/repo/target/simulation")
        );
        assert_eq!(
            simulation_target_dir(root, Some(Path::new(""))),
            PathBuf::from("/repo/target/simulation")
        );
        assert_eq!(
            simulation_target_dir(root, Some(Path::new("/vol/slot-6"))),
            PathBuf::from("/vol/slot-6/simulation")
        );
        assert_eq!(
            simulation_target_dir(root, Some(Path::new("/vol/slot-6/simulation"))),
            PathBuf::from("/vol/slot-6/simulation")
        );
    }

    #[test]
    fn build_command_configures_tokio_unstable_and_target_dir_for_simulation_tests() {
        let sim_test = TestId::parse(
            Runner::Nextest,
            "goodfetch-engine::it simulation::control_state::fault_plans",
        )
        .expect("valid simulation test id");
        assert!(is_simulation_test(&sim_test));

        let cmd = build_command(
            Runner::Nextest,
            &sim_test,
            Path::new("/repo"),
            OsStr::new("cargo"),
            None,
            42,
        );
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        assert!(
            envs.iter().any(|(k, v)| {
                *k == OsStr::new("RUSTFLAGS")
                    && v.and_then(OsStr::to_str)
                        .is_some_and(|flags| flags.contains("--cfg tokio_unstable"))
            }),
            "simulation test command must enable --cfg tokio_unstable: {envs:?}"
        );
        assert!(
            envs.iter().any(|(k, v)| {
                *k == OsStr::new("CARGO_TARGET_DIR")
                    && v.is_some_and(|dir| {
                        Path::new(dir).file_name() == Some(OsStr::new("simulation"))
                    })
            }),
            "simulation test command must set CARGO_TARGET_DIR to .../simulation: {envs:?}"
        );

        let regular_test = TestId::parse(Runner::Nextest, "goodfetch-engine::it governor::basic")
            .expect("valid regular test id");
        assert!(!is_simulation_test(&regular_test));
        let regular_cmd = build_command(
            Runner::Nextest,
            &regular_test,
            Path::new("/repo"),
            OsStr::new("cargo"),
            None,
            42,
        );
        assert!(
            !regular_cmd
                .get_envs()
                .any(|(k, _)| k == OsStr::new("RUSTFLAGS")),
            "non-simulation nextest command must not override RUSTFLAGS"
        );
    }
}
