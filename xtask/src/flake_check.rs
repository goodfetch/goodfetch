//! Fast isolated diagnostic flake replay (`just flake-check <runner> <test-id>`;
//! ADR 0064; spec #4186, issue 4204 — Pillar 3 of the zero-retry foundation).
//!
//! Runs 5 isolated repetitions (default) of a single failing test under locked
//! `retries = 0`, verifying each repetition against fresh JUnit XML positive
//! execution proof (`run_once_verified`), recording each repetition's exact
//! `GOODFETCH_ORDER_SEED` and `GOODFETCH_TEST_SEED`, reporting the pass/fail/
//! inconclusive split and classification (`deterministic-pass`,
//! `deterministic-fail`, `flaky`, or `inconclusive`), and never writing or
//! modifying any gate verdict or `goodfetch-gate-runs/` record.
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
use crate::junit::{self, Ending, TestCase};
use crate::output;
use crate::phase_env::{PhaseEnv, probe_systemd_scope_for_phase_env, wrap_command_for_phase_env};
use crate::runners::{self, Runner, TestId};

/// Synthetic Vitest JUnit classname emitted for unhandled rejections/errors
/// outside any test case; cannot be replayed by test name (`F-12`).
pub(crate) const VITEST_UNHANDLED_ERRORS_CLASSNAME: &str = "vitest unhandled errors";
const VITEST_UNHANDLED_ERRORS_PREFIX: &str = "vitest unhandled errors > ";

/// Returns `true` when a Vitest JUnit `<testcase>` classname or composite test
/// ID represents a synthetic `vitest unhandled errors` entry that cannot be
/// targeted by `--testNamePattern`.
pub(crate) fn is_vitest_unhandled_error(runner: Runner, classname: &str) -> bool {
    if runner != Runner::Vitest {
        return false;
    }
    let trimmed = classname.trim();
    trimmed.eq_ignore_ascii_case(VITEST_UNHANDLED_ERRORS_CLASSNAME)
        || trimmed
            .get(..VITEST_UNHANDLED_ERRORS_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(VITEST_UNHANDLED_ERRORS_PREFIX))
}

/// Outcome of a single replay iteration verified against fresh JUnit XML (`F-12`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReplayOutcome {
    /// Fresh JUnit XML positively proved the intended test executed and passed.
    Passed,
    /// Replay failed (either intended test failed in JUnit with
    /// `junit_failed: true`, or runner exited non-zero after executing the
    /// intended test with `junit_failed: false`).
    Failed { exit_code: i32, junit_failed: bool },
    /// Replay did not positively prove the intended test executed in fresh JUnit XML
    /// (zero matching cases, missing/malformed JUnit, or test was skipped).
    Inconclusive { exit_code: i32, reason: String },
}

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

/// Derives the `IterationSeeds` pair for one replay iteration, pinning
/// `entropy_seed` to `captured_test_seed` on iteration 1 when present (`F-04`)
/// so replays reproduce the exact failing `goodfetch-test-seed=` first.
pub(crate) fn iteration_seeds_with_captured_test_seed(
    base_seed: u64,
    iteration: u32,
    captured_test_seed: Option<u64>,
) -> IterationSeeds {
    let mut seeds = iteration_seeds(base_seed, iteration);
    if iteration == 1
        && let Some(seed) = captured_test_seed
    {
        seeds.entropy_seed = seed;
    }
    seeds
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
    /// Optional exact `GOODFETCH_TEST_SEED` captured from JUnit failure/output
    /// (`goodfetch-test-seed=<n>`) to replay on iteration 1 (`F-04`).
    #[arg(long)]
    test_seed: Option<u64>,
    /// Optional Cargo profile forwarded to `cargo nextest run --cargo-profile`.
    #[arg(long)]
    cargo_profile: Option<String>,
    /// Emit machine-readable JSON summary instead of plain text.
    #[arg(long)]
    json: bool,
}

/// Overall classification of the isolated replay.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Classification {
    DeterministicPass,
    DeterministicFail,
    Flaky,
    Inconclusive,
}

impl Classification {
    const fn name(self) -> &'static str {
        match self {
            Self::DeterministicPass => "deterministic-pass",
            Self::DeterministicFail => "deterministic-fail",
            Self::Flaky => "flaky",
            Self::Inconclusive => "inconclusive",
        }
    }
}

/// Verified outcome of one isolated repetition.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RepetitionOutcome {
    Passed,
    Failed,
    Inconclusive,
}

impl RepetitionOutcome {
    const fn label(self) -> &'static str {
        match self {
            Self::Passed => "PASS",
            Self::Failed => "FAIL",
            Self::Inconclusive => "INCONCLUSIVE",
        }
    }
}

/// Result of one isolated repetition.
#[derive(Serialize, Clone, Debug)]
pub(crate) struct Repetition {
    pub(crate) iteration: u32,
    pub(crate) outcome: RepetitionOutcome,
    pub(crate) passed: bool,
    pub(crate) exit_code: i32,
    pub(crate) order_seed: u64,
    pub(crate) entropy_seed: u64,
    pub(crate) duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) inconclusive_reason: Option<String>,
}

/// Full structured report produced by `xtask flake-check`.
#[derive(Serialize, Clone, Debug)]
pub(crate) struct Report {
    pub(crate) runner: String,
    pub(crate) test_id: String,
    pub(crate) count: u32,
    pub(crate) passed: u32,
    pub(crate) failed: u32,
    pub(crate) inconclusive: u32,
    pub(crate) classification: Classification,
    pub(crate) repetitions: Vec<Repetition>,
}

/// Executes `xtask flake-check`: strictly read-only with respect to gate
/// records and verdicts, requiring fresh JUnit XML positive proof that the
/// target test executed on every repetition.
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
        } = iteration_seeds_with_captured_test_seed(base_seed, iteration, arguments.test_seed);
        let started = Instant::now();
        let replay_outcome = run_once_verified(
            runner,
            &test,
            &environment.root,
            &environment.cargo,
            cargo_profile,
            order_seed,
            entropy_seed,
            iteration,
            None,
            None,
            false,
        )?;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (outcome, passed, exit_code, inconclusive_reason) = match replay_outcome {
            ReplayOutcome::Passed => (RepetitionOutcome::Passed, true, 0, None),
            ReplayOutcome::Failed { exit_code, .. } => {
                (RepetitionOutcome::Failed, false, exit_code, None)
            }
            ReplayOutcome::Inconclusive { exit_code, reason } => (
                RepetitionOutcome::Inconclusive,
                false,
                exit_code,
                Some(reason),
            ),
        };
        repetitions.push(Repetition {
            iteration,
            outcome,
            passed,
            exit_code,
            order_seed,
            entropy_seed,
            duration_ms,
            inconclusive_reason,
        });
    }

    let passed = u32::try_from(
        repetitions
            .iter()
            .filter(|r| r.outcome == RepetitionOutcome::Passed)
            .count(),
    )
    .unwrap_or(0);
    let failed = u32::try_from(
        repetitions
            .iter()
            .filter(|r| r.outcome == RepetitionOutcome::Failed)
            .count(),
    )
    .unwrap_or(0);
    let inconclusive = u32::try_from(
        repetitions
            .iter()
            .filter(|r| r.outcome == RepetitionOutcome::Inconclusive)
            .count(),
    )
    .unwrap_or(0);
    let classification = classify(passed, failed, inconclusive, count);
    let report = Report {
        runner: runner.name().to_owned(),
        test_id: test.to_string(),
        count,
        passed,
        failed,
        inconclusive,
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

fn classify(passed: u32, failed: u32, inconclusive: u32, count: u32) -> Classification {
    if inconclusive > 0 || passed.saturating_add(failed) != count {
        Classification::Inconclusive
    } else if passed == count {
        Classification::DeterministicPass
    } else if failed == count {
        Classification::DeterministicFail
    } else {
        Classification::Flaky
    }
}

fn default_base_seed() -> u64 {
    let now = jiff::Timestamp::now();
    u64::try_from(now.as_millisecond()).unwrap_or(1)
}

/// Builds one isolated single-test runner [`Command`] (without JUnit replay
/// verification files) for profiling or custom execution in a given `root`.
#[expect(
    clippy::too_many_arguments,
    reason = "single-test replay command builder mirrors run_once_verified inputs"
)]
pub(crate) fn build_replay_command(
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
    swarm_t3: bool,
) -> Command {
    let existing_rustflags = std::env::var("RUSTFLAGS").ok();
    let existing_encoded_rustflags = std::env::var("CARGO_ENCODED_RUSTFLAGS").ok();
    let existing_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let cargo_env = CargoEnv {
        rustflags: existing_rustflags.as_deref(),
        encoded_rustflags: existing_encoded_rustflags.as_deref(),
        target_dir: existing_target_dir.as_deref(),
    };
    let mut command = build_command_with_junit(
        runner,
        test,
        root,
        cargo,
        cargo_profile,
        order_seed,
        cargo_env,
        swarm_t3,
        None,
    );
    command
        .current_dir(root)
        .env("GOODFETCH_ORDER_SEED", order_seed.to_string())
        .env("GOODFETCH_TEST_SEED", entropy_seed.to_string())
        .env("GOODFETCH_FLAKE_CHECK_ITERATION", iteration.to_string())
        .env("GOODFETCH_TEST_SUITE", "pre-merge");
    if let Some(manifest) = test_tools {
        command.env("GOODFETCH_TEST_TOOLS", manifest);
    }
    wrap_command_for_phase_env(
        command,
        phase_env,
        probe_systemd_scope_for_phase_env(phase_env),
    )
}

/// Runs one isolated replay iteration and requires fresh JUnit XML positive
/// proof that the intended test case actually executed (`F-12`).
#[expect(
    clippy::too_many_arguments,
    reason = "single-iteration verified runner inputs are distinct values from triage/bisect"
)]
pub(crate) fn run_once_verified(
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
    swarm_t3: bool,
) -> Result<ReplayOutcome> {
    let existing_rustflags = std::env::var("RUSTFLAGS").ok();
    let existing_encoded_rustflags = std::env::var("CARGO_ENCODED_RUSTFLAGS").ok();
    let existing_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let cargo_env = CargoEnv {
        rustflags: existing_rustflags.as_deref(),
        encoded_rustflags: existing_encoded_rustflags.as_deref(),
        target_dir: existing_target_dir.as_deref(),
    };
    let junit_dir = tempfile::tempdir().context("creating temporary replay JUnit folder")?;
    let replay_junit_path = match runner {
        Runner::Nextest => {
            let path = nextest_replay_junit_path(root, test, cargo_env);
            let _ = std::fs::remove_file(&path);
            path
        }
        Runner::Vitest | Runner::Playwright | Runner::Pytest => {
            junit_dir.path().join(format!("{}.xml", runner.name()))
        }
    };
    let mut command = build_command_with_junit(
        runner,
        test,
        root,
        cargo,
        cargo_profile,
        order_seed,
        cargo_env,
        swarm_t3,
        Some(&replay_junit_path),
    );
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
    let exit_code = status.code().unwrap_or(1);
    Ok(verify_replay_junit(
        runner,
        test,
        &replay_junit_path,
        exit_code,
    ))
}

/// Resolves Cargo's target directory anchored against `root` when
/// `CARGO_TARGET_DIR` is relative, matching Cargo's own resolution in `root`.
fn resolve_target_dir(root: &Path, existing_target_dir: Option<&Path>) -> PathBuf {
    match existing_target_dir.filter(|path| !path.as_os_str().is_empty()) {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => root.join(path),
        None => root.join("target"),
    }
}

fn nextest_replay_junit_path(root: &Path, test: &TestId, cargo_env: CargoEnv<'_>) -> PathBuf {
    let target_dir = if is_simulation_test(test) {
        simulation_target_dir(root, cargo_env.target_dir)
    } else {
        resolve_target_dir(root, cargo_env.target_dir)
    };
    target_dir.join("nextest/ci/junit.xml")
}

/// Checks whether `case` in a fresh replay JUnit XML proves `test` executed.
fn replay_case_matches(runner: Runner, test: &TestId, case: &TestCase) -> bool {
    if is_vitest_unhandled_error(runner, &case.classname) {
        return false;
    }
    if case.test == test.as_str() {
        return true;
    }
    runner == Runner::Vitest
        && !case.classname.is_empty()
        && format!("{} > {}", case.classname, case.test) == test.as_str()
}

/// Verifies a replay iteration's fresh JUnit XML positively proves `test`
/// executed (`F-12`). Zero matching cases, missing/malformed JUnit, or skipped
/// outcomes classify as `ReplayOutcome::Inconclusive` — never `Passed`.
pub(crate) fn verify_replay_junit(
    runner: Runner,
    test: &TestId,
    junit_path: &Path,
    exit_code: i32,
) -> ReplayOutcome {
    if !junit_path.is_file() {
        return ReplayOutcome::Inconclusive {
            exit_code,
            reason: format!(
                "replay produced no fresh JUnit XML at `{}` (exit={exit_code}); cannot prove `{}` executed",
                junit_path.display(),
                test.as_str()
            ),
        };
    }
    let xml = match std::fs::read_to_string(junit_path) {
        Ok(xml_body) => xml_body,
        Err(err) => {
            return ReplayOutcome::Inconclusive {
                exit_code,
                reason: format!(
                    "failed to read fresh replay JUnit `{}`: {err}",
                    junit_path.display()
                ),
            };
        }
    };
    let cases = match junit::test_cases(runner.name(), &xml) {
        Ok(cases) => cases,
        Err(err) => {
            return ReplayOutcome::Inconclusive {
                exit_code,
                reason: format!(
                    "fresh replay JUnit `{}` is malformed: {err:#}",
                    junit_path.display()
                ),
            };
        }
    };
    let matched: Vec<&TestCase> = cases
        .iter()
        .filter(|case| replay_case_matches(runner, test, case))
        .collect();
    if matched.is_empty() {
        return ReplayOutcome::Inconclusive {
            exit_code,
            reason: format!(
                "fresh replay JUnit `{}` contained 0 matching test cases for `{}` (total cases={}; exit={exit_code})",
                junit_path.display(),
                test.as_str(),
                cases.len()
            ),
        };
    }
    if matched.iter().any(|case| case.ending == Ending::Failed) {
        return ReplayOutcome::Failed {
            exit_code: if exit_code == 0 { 1 } else { exit_code },
            junit_failed: true,
        };
    }
    if matched.iter().all(|case| case.ending == Ending::Skipped) {
        return ReplayOutcome::Inconclusive {
            exit_code,
            reason: format!(
                "target test `{}` was skipped (not executed) in fresh replay JUnit `{}`",
                test.as_str(),
                junit_path.display()
            ),
        };
    }
    if exit_code == 0 {
        ReplayOutcome::Passed
    } else {
        ReplayOutcome::Failed {
            exit_code,
            junit_failed: false,
        }
    }
}

/// Ambient Cargo environment captured at the process boundary so `build_command`
/// stays deterministic and independent of host env in unit tests (ADR 0059).
#[derive(Clone, Copy, Default)]
struct CargoEnv<'a> {
    rustflags: Option<&'a str>,
    encoded_rustflags: Option<&'a str>,
    target_dir: Option<&'a Path>,
}

/// Whether a `nextest` test ID targets a deterministic simulation scenario
/// compiled only under `--cfg tokio_unstable` in `target/simulation/`.
pub(crate) fn is_simulation_test(test: &TestId) -> bool {
    test.nextest_name().starts_with("simulation::")
        || test.nextest_binary() == "goodfetch-simulation"
}

/// Derives scoped `cargo nextest run` package/target flags from a nextest
/// `binary_id` so replays compile and run only the target crate/binary instead
/// of cold-building `--workspace`. Falls back to `--workspace` only when
/// `binary_id` is empty or unparsable.
fn nextest_package_args(binary_id: &str) -> Vec<String> {
    let trimmed = binary_id.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return vec!["--workspace".to_owned()];
    }
    if let Some((pkg, target)) = trimmed.split_once("::") {
        if pkg.is_empty() || pkg.contains('/') {
            return vec!["--workspace".to_owned()];
        }
        if let Some(bin) = target
            .strip_prefix("bin/")
            .filter(|name| !name.is_empty() && !name.contains('/'))
        {
            return vec![
                "-p".to_owned(),
                pkg.to_owned(),
                "--bin".to_owned(),
                bin.to_owned(),
            ];
        }
        if let Some(example) = target
            .strip_prefix("example/")
            .filter(|name| !name.is_empty() && !name.contains('/'))
        {
            return vec![
                "-p".to_owned(),
                pkg.to_owned(),
                "--example".to_owned(),
                example.to_owned(),
            ];
        }
        if let Some(bench) = target
            .strip_prefix("bench/")
            .filter(|name| !name.is_empty() && !name.contains('/'))
        {
            return vec![
                "-p".to_owned(),
                pkg.to_owned(),
                "--bench".to_owned(),
                bench.to_owned(),
            ];
        }
        if !target.is_empty() && !target.contains('/') && !target.contains("::") {
            return vec![
                "-p".to_owned(),
                pkg.to_owned(),
                "--test".to_owned(),
                target.to_owned(),
            ];
        }
        return vec!["-p".to_owned(), pkg.to_owned()];
    }
    if trimmed.contains('/') {
        return vec!["--workspace".to_owned()];
    }
    vec!["-p".to_owned(), trimmed.to_owned(), "--lib".to_owned()]
}

/// Returns `true` when `tokens` already enables `tokio_unstable` via
/// `--cfg tokio_unstable` or `--cfg=tokio_unstable`.
fn has_tokio_unstable_cfg<'a>(tokens: impl Iterator<Item = &'a str>) -> bool {
    let mut prev_is_cfg = false;
    for token in tokens {
        if token == "--cfg=tokio_unstable" || (prev_is_cfg && token == "tokio_unstable") {
            return true;
        }
        prev_is_cfg = token == "--cfg";
    }
    false
}

/// Appends `--cfg tokio_unstable` to `RUSTFLAGS` unless already present.
fn simulation_rustflags(existing: Option<&str>) -> String {
    let trimmed = existing.map_or("", str::trim);
    if trimmed.is_empty() {
        "--cfg tokio_unstable".to_owned()
    } else if has_tokio_unstable_cfg(trimmed.split_whitespace()) {
        trimmed.to_owned()
    } else {
        format!("{trimmed} --cfg tokio_unstable")
    }
}

/// Appends `\x1f--cfg\x1ftokio_unstable` to `CARGO_ENCODED_RUSTFLAGS` unless
/// already present.
fn simulation_encoded_rustflags(existing: &str) -> String {
    if existing.is_empty() {
        "--cfg\x1ftokio_unstable".to_owned()
    } else if has_tokio_unstable_cfg(existing.split('\x1f')) {
        existing.to_owned()
    } else {
        format!("{existing}\x1f--cfg\x1ftokio_unstable")
    }
}

/// Resolves the isolated `simulation` Cargo target directory matching
/// `just simulate` (`${CARGO_TARGET_DIR:-<root>/target}/simulation`).
fn simulation_target_dir(root: &Path, existing_target_dir: Option<&Path>) -> PathBuf {
    let base = resolve_target_dir(root, existing_target_dir);
    if base.file_name() == Some(OsStr::new("simulation")) {
        base
    } else {
        base.join("simulation")
    }
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "runner command builder takes explicit boundary inputs to stay host-env independent"
)]
fn build_command(
    runner: Runner,
    test: &TestId,
    root: &Path,
    cargo: &std::ffi::OsStr,
    cargo_profile: Option<&str>,
    order_seed: u64,
    cargo_env: CargoEnv<'_>,
    swarm_t3: bool,
) -> Command {
    build_command_with_junit(
        runner,
        test,
        root,
        cargo,
        cargo_profile,
        order_seed,
        cargo_env,
        swarm_t3,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "runner command builder takes explicit boundary inputs to stay host-env independent"
)]
fn build_command_with_junit(
    runner: Runner,
    test: &TestId,
    root: &Path,
    cargo: &std::ffi::OsStr,
    cargo_profile: Option<&str>,
    order_seed: u64,
    cargo_env: CargoEnv<'_>,
    swarm_t3: bool,
    replay_junit_path: Option<&Path>,
) -> Command {
    let mut cmd = match runner {
        Runner::Nextest => {
            let filter = format!(
                "binary_id(={}) & test(={})",
                test.nextest_binary(),
                test.nextest_name()
            );
            let mut cmd = crate::child_cargo::command(cargo);
            cmd.args(["nextest", "run"]);
            cmd.args(nextest_package_args(test.nextest_binary()));
            cmd.args(["--profile", "ci"]);
            if replay_junit_path.is_some() {
                cmd.args(["--no-tests", "fail"]);
            }
            if let Some(profile) = cargo_profile {
                cmd.args(["--cargo-profile", profile]);
            }
            if test.nextest_name().starts_with("lazyfs::") {
                cmd.arg("--ignore-default-filter");
            }
            if is_simulation_test(test) {
                if let Some(encoded) = cargo_env.encoded_rustflags {
                    cmd.env(
                        "CARGO_ENCODED_RUSTFLAGS",
                        simulation_encoded_rustflags(encoded),
                    );
                } else {
                    cmd.env("RUSTFLAGS", simulation_rustflags(cargo_env.rustflags));
                }
                let sim_target = simulation_target_dir(root, cargo_env.target_dir);
                cmd.env("CARGO_TARGET_DIR", sim_target);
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
            if let Some(junit_path) = replay_junit_path {
                cmd.args([
                    "--reporter=default",
                    "--reporter=junit",
                    &format!("--outputFile.junit={}", junit_path.display()),
                ]);
            }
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
            if let Some(junit_path) = replay_junit_path {
                cmd.env("PLAYWRIGHT_JUNIT_OUTPUT_FILE", junit_path);
            }
            cmd
        }
        Runner::Pytest => {
            let mut cmd = Command::new("uv");
            cmd.args(["run", "pytest", &format!("--randomly-seed={order_seed}")]);
            if let Some(junit_path) = replay_junit_path {
                cmd.arg(format!("--junitxml={}", junit_path.display()));
            }
            cmd.arg(test.as_str());
            cmd
        }
    };
    if swarm_t3 {
        cmd.env("GOODFETCH_SWARM_T3", "1");
    }
    cmd
}

fn render_text(report: &Report) -> String {
    let mut out = String::new();
    if report.inconclusive > 0 {
        let _ = writeln!(
            out,
            "Flake check ({}) {}: {}/{} passed, {}/{} failed, {}/{} inconclusive [{}]",
            report.runner,
            report.test_id,
            report.passed,
            report.count,
            report.failed,
            report.count,
            report.inconclusive,
            report.count,
            report.classification.name()
        );
    } else {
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
    }
    for rep in &report.repetitions {
        let status = rep.outcome.label();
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
        if let Some(reason) = &rep.inconclusive_reason {
            let _ = writeln!(out, "    reason: {reason}");
        }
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
        CargoEnv, IterationSeeds, MAX_SAFE_SEED, PhaseEnv, Runner, TestId, build_command,
        is_simulation_test, iteration_seeds, nextest_package_args, simulation_encoded_rustflags,
        simulation_rustflags, simulation_target_dir, wrap_command_for_phase_env,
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
            cgroup_enforcement: None,
            order_seed: Some(42),
            detect_async_leaks: None,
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
            cgroup_enforcement: None,
            order_seed: Some(7),
            detect_async_leaks: None,
        };
        let unwrapped = wrap_command_for_phase_env(inner, Some(&env), false);
        assert_eq!(unwrapped.get_program(), "cargo");

        let mut inner2 = Command::new("cargo");
        inner2.arg("test");
        let seed_only = PhaseEnv {
            allowed_cpus: None,
            memory_high: None,
            cpu_quota: None,
            cgroup_enforcement: None,
            order_seed: Some(7),
            detect_async_leaks: None,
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
            simulation_rustflags(Some("--cfg  tokio_unstable")),
            "--cfg  tokio_unstable"
        );
        assert_eq!(
            simulation_rustflags(Some("--cfg=tokio_unstable")),
            "--cfg=tokio_unstable"
        );
        assert_eq!(
            simulation_rustflags(Some("-D warnings --cfg=tokio_unstable")),
            "-D warnings --cfg=tokio_unstable"
        );
    }

    #[test]
    fn simulation_encoded_rustflags_appends_unit_separated_cfg_without_duplicating() {
        assert_eq!(simulation_encoded_rustflags(""), "--cfg\x1ftokio_unstable");
        assert_eq!(
            simulation_encoded_rustflags("-D\x1fwarnings"),
            "-D\x1fwarnings\x1f--cfg\x1ftokio_unstable"
        );
        assert_eq!(
            simulation_encoded_rustflags("-D\x1fwarnings\x1f--cfg\x1ftokio_unstable"),
            "-D\x1fwarnings\x1f--cfg\x1ftokio_unstable"
        );
        assert_eq!(
            simulation_encoded_rustflags("-D\x1fwarnings\x1f--cfg=tokio_unstable"),
            "-D\x1fwarnings\x1f--cfg=tokio_unstable"
        );
    }

    #[test]
    fn nextest_package_args_scopes_to_package_and_target_and_falls_back_on_unparsable() {
        assert_eq!(
            nextest_package_args("goodfetch-engine::it"),
            vec!["-p", "goodfetch-engine", "--test", "it"]
        );
        assert_eq!(
            nextest_package_args("goodfetch-collie::it"),
            vec!["-p", "goodfetch-collie", "--test", "it"]
        );
        assert_eq!(
            nextest_package_args("xtask::it_heavy_fixtures"),
            vec!["-p", "xtask", "--test", "it_heavy_fixtures"]
        );
        assert_eq!(
            nextest_package_args("goodfetch-simulation"),
            vec!["-p", "goodfetch-simulation", "--lib"]
        );
        assert_eq!(
            nextest_package_args("goodfetch-engine"),
            vec!["-p", "goodfetch-engine", "--lib"]
        );
        assert_eq!(
            nextest_package_args("goodfetch-collie::bin/collie"),
            vec!["-p", "goodfetch-collie", "--bin", "collie"]
        );
        assert_eq!(
            nextest_package_args("xtask::bin/xtask"),
            vec!["-p", "xtask", "--bin", "xtask"]
        );
        assert_eq!(
            nextest_package_args("goodfetch-foxhound::example/counts"),
            vec!["-p", "goodfetch-foxhound", "--example", "counts"]
        );
        assert_eq!(
            nextest_package_args("goodfetch-engine::bench/dispatch"),
            vec!["-p", "goodfetch-engine", "--bench", "dispatch"]
        );
        assert_eq!(
            nextest_package_args("goodfetch-engine::unknown/sub"),
            vec!["-p", "goodfetch-engine"]
        );
        assert_eq!(
            nextest_package_args("goodfetch-engine::bin/"),
            vec!["-p", "goodfetch-engine"]
        );
        assert_eq!(nextest_package_args(""), vec!["--workspace"]);
        assert_eq!(nextest_package_args("   "), vec!["--workspace"]);
        assert_eq!(nextest_package_args("::it"), vec!["--workspace"]);
        assert_eq!(nextest_package_args("bad/pkg"), vec!["--workspace"]);
        assert_eq!(nextest_package_args("bad/pkg::it"), vec!["--workspace"]);
        assert_eq!(nextest_package_args("pkg with space"), vec!["--workspace"]);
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
        assert_eq!(
            simulation_target_dir(root, Some(Path::new("target-t3"))),
            PathBuf::from("/repo/target-t3/simulation")
        );
        assert_eq!(
            simulation_target_dir(root, Some(Path::new("target-t3/simulation"))),
            PathBuf::from("/repo/target-t3/simulation")
        );
    }

    #[test]
    fn nextest_replay_junit_path_anchors_relative_target_dir_against_root() {
        let root = Path::new("/repo/bisect-worktree");
        let regular = TestId::parse(Runner::Nextest, "goodfetch-engine::it governor::basic")
            .expect("valid regular test");
        let sim = TestId::parse(
            Runner::Nextest,
            "goodfetch-engine::it simulation::control_state::fault_plans",
        )
        .expect("valid simulation test");
        let rel_env = CargoEnv {
            target_dir: Some(Path::new("target-t3")),
            ..CargoEnv::default()
        };
        assert_eq!(
            super::nextest_replay_junit_path(root, &regular, rel_env),
            PathBuf::from("/repo/bisect-worktree/target-t3/nextest/ci/junit.xml")
        );
        assert_eq!(
            super::nextest_replay_junit_path(root, &sim, rel_env),
            PathBuf::from("/repo/bisect-worktree/target-t3/simulation/nextest/ci/junit.xml")
        );
    }

    #[test]
    fn is_vitest_unhandled_error_matches_exact_and_prefixed_but_not_bare_name() {
        assert!(super::is_vitest_unhandled_error(
            Runner::Vitest,
            "vitest unhandled errors"
        ));
        assert!(super::is_vitest_unhandled_error(
            Runner::Vitest,
            "  Vitest Unhandled Errors > Unhandled Rejection "
        ));
        assert!(!super::is_vitest_unhandled_error(
            Runner::Vitest,
            "Unhandled Rejection"
        ));
        assert!(!super::is_vitest_unhandled_error(
            Runner::Nextest,
            "vitest unhandled errors > Unhandled Rejection"
        ));
    }

    #[test]
    fn build_command_configures_tokio_unstable_scoped_pkg_and_swarm_t3_for_simulation_tests() {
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
            CargoEnv::default(),
            true,
        );
        let args: Vec<&str> = cmd
            .get_args()
            .map(|a| a.to_str().expect("utf-8 arg"))
            .collect();
        assert!(
            !args.contains(&"--workspace")
                && args
                    .windows(4)
                    .any(|w| w == ["-p", "goodfetch-engine", "--test", "it"]),
            "simulation replay must scope to -p <pkg> --test <target> instead of --workspace: {args:?}"
        );
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        assert!(
            envs.iter().any(|(k, v)| {
                *k == OsStr::new("RUSTFLAGS") && *v == Some(OsStr::new("--cfg tokio_unstable"))
            }),
            "simulation test command must enable --cfg tokio_unstable: {envs:?}"
        );
        let expected_target_dir = Path::new("/repo").join("target").join("simulation");
        assert!(
            envs.iter().any(|(k, v)| {
                *k == OsStr::new("CARGO_TARGET_DIR") && *v == Some(expected_target_dir.as_os_str())
            }),
            "simulation test command must set CARGO_TARGET_DIR to {}: {envs:?}",
            expected_target_dir.display()
        );
        assert!(
            envs.iter().any(|(k, v)| {
                *k == OsStr::new("GOODFETCH_SWARM_T3") && *v == Some(OsStr::new("1"))
            }),
            "swarm_t3=true must propagate GOODFETCH_SWARM_T3=1: {envs:?}"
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
            CargoEnv::default(),
            false,
        );
        let regular_args: Vec<&str> = regular_cmd
            .get_args()
            .map(|a| a.to_str().expect("utf-8 arg"))
            .collect();
        assert!(
            !regular_args.contains(&"--workspace")
                && regular_args
                    .windows(4)
                    .any(|w| w == ["-p", "goodfetch-engine", "--test", "it"]),
            "non-simulation nextest replay must scope to -p <pkg> --test <target> instead of --workspace: {regular_args:?}"
        );
        assert!(
            !regular_cmd
                .get_envs()
                .any(|(k, _)| k == OsStr::new("RUSTFLAGS")),
            "non-simulation nextest command must not override RUSTFLAGS"
        );
    }

    #[rstest]
    #[case::lib(
        "goodfetch-engine governor::tests::basic",
        &["-p", "goodfetch-engine", "--lib"][..],
        "binary_id(=goodfetch-engine) & test(=governor::tests::basic)",
    )]
    #[case::integration(
        "goodfetch-engine::it durable::basic",
        &["-p", "goodfetch-engine", "--test", "it"][..],
        "binary_id(=goodfetch-engine::it) & test(=durable::basic)",
    )]
    #[case::bin(
        "goodfetch-collie::bin/goodfetch-collie cli::parses_flags",
        &["-p", "goodfetch-collie", "--bin", "goodfetch-collie"][..],
        "binary_id(=goodfetch-collie::bin/goodfetch-collie) & test(=cli::parses_flags)",
    )]
    #[case::example(
        "goodfetch-foxhound::example/counts counts::smoke",
        &["-p", "goodfetch-foxhound", "--example", "counts"][..],
        "binary_id(=goodfetch-foxhound::example/counts) & test(=counts::smoke)",
    )]
    #[case::bench(
        "goodfetch-engine::bench/dispatch bench::smoke",
        &["-p", "goodfetch-engine", "--bench", "dispatch"][..],
        "binary_id(=goodfetch-engine::bench/dispatch) & test(=bench::smoke)",
    )]
    #[case::simulation(
        "goodfetch-simulation::it simulation::faults::basic",
        &["-p", "goodfetch-simulation", "--test", "it"][..],
        "binary_id(=goodfetch-simulation::it) & test(=simulation::faults::basic)",
    )]
    fn build_command_scopes_every_nextest_target_without_workspace(
        #[case] test_id: &str,
        #[case] expected_scope: &[&str],
        #[case] expected_filter: &str,
    ) {
        let parsed = TestId::parse(Runner::Nextest, test_id).expect("valid nextest id");
        let cmd = build_command(
            Runner::Nextest,
            &parsed,
            Path::new("/repo"),
            OsStr::new("cargo"),
            None,
            42,
            CargoEnv::default(),
            false,
        );
        let args: Vec<&str> = cmd
            .get_args()
            .map(|a| a.to_str().expect("utf-8 arg"))
            .collect();
        assert!(
            !args.contains(&"--workspace"),
            "nextest replay for `{test_id}` must not emit --workspace: {args:?}"
        );
        assert!(
            args.windows(expected_scope.len())
                .any(|w| w == expected_scope),
            "expected scope {expected_scope:?} in {args:?}"
        );
        assert!(
            args.windows(2).any(|w| w == ["-E", expected_filter]),
            "expected filter `-E {expected_filter}` in {args:?}"
        );
    }

    #[test]
    fn build_command_preserves_encoded_rustflags_for_goodfetch_simulation_unit_tests() {
        let sim_unit = TestId::parse(
            Runner::Nextest,
            "goodfetch-simulation clock::tests::monotonic",
        )
        .expect("valid goodfetch-simulation unit test id");
        assert!(is_simulation_test(&sim_unit));
        let encoded_cmd = build_command(
            Runner::Nextest,
            &sim_unit,
            Path::new("/repo"),
            OsStr::new("cargo"),
            None,
            42,
            CargoEnv {
                rustflags: Some("-C opt-level=1"),
                encoded_rustflags: Some("-D\x1fwarnings"),
                target_dir: Some(Path::new("/vol/slot-6")),
            },
            false,
        );
        let encoded_args: Vec<&str> = encoded_cmd
            .get_args()
            .map(|a| a.to_str().expect("utf-8 arg"))
            .collect();
        assert!(
            encoded_args
                .windows(3)
                .any(|w| w == ["-p", "goodfetch-simulation", "--lib"]),
            "goodfetch-simulation lib test must scope to -p goodfetch-simulation --lib: {encoded_args:?}"
        );
        let encoded_envs: Vec<(&OsStr, Option<&OsStr>)> = encoded_cmd.get_envs().collect();
        assert!(
            encoded_envs.iter().any(|(k, v)| {
                *k == OsStr::new("CARGO_ENCODED_RUSTFLAGS")
                    && *v == Some(OsStr::new("-D\x1fwarnings\x1f--cfg\x1ftokio_unstable"))
            }),
            "must append to CARGO_ENCODED_RUSTFLAGS when set: {encoded_envs:?}"
        );
        assert!(
            !encoded_envs
                .iter()
                .any(|(k, _)| *k == OsStr::new("RUSTFLAGS")),
            "must not set RUSTFLAGS when CARGO_ENCODED_RUSTFLAGS is set: {encoded_envs:?}"
        );
        assert!(
            !encoded_envs
                .iter()
                .any(|(k, _)| *k == OsStr::new("GOODFETCH_SWARM_T3")),
            "swarm_t3=false must not set GOODFETCH_SWARM_T3: {encoded_envs:?}"
        );
    }

    #[test]
    fn iteration_seeds_with_captured_test_seed_pins_iteration_one_only() {
        let iter1 = super::iteration_seeds_with_captured_test_seed(100, 1, Some(42_424_242));
        let iter2 = super::iteration_seeds_with_captured_test_seed(100, 2, Some(42_424_242));
        assert_eq!(iter1.entropy_seed, 42_424_242);
        assert_ne!(iter2.entropy_seed, 42_424_242);
        assert_eq!(iter2, iteration_seeds(100, 2));
    }

    #[test]
    fn verify_replay_junit_requires_fresh_positive_match_and_never_passes_zero_match() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.xml");
        let test = TestId::parse(Runner::Pytest, "tests/test_zero.py::test_vanished").unwrap();

        assert!(matches!(
            super::verify_replay_junit(Runner::Pytest, &test, &missing, 0),
            super::ReplayOutcome::Inconclusive { .. }
        ));

        let empty_xml = dir.path().join("empty.xml");
        std::fs::write(&empty_xml, r#"<testsuites tests="0" failures="0"/>"#).unwrap();
        assert!(matches!(
            super::verify_replay_junit(Runner::Pytest, &test, &empty_xml, 0),
            super::ReplayOutcome::Inconclusive { .. }
        ));

        let skipped_xml = dir.path().join("skipped.xml");
        std::fs::write(
            &skipped_xml,
            r#"<testsuites tests="1"><testsuite name="pytest"><testcase classname="tests.test_zero" name="test_vanished"><skipped/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        assert!(matches!(
            super::verify_replay_junit(Runner::Pytest, &test, &skipped_xml, 0),
            super::ReplayOutcome::Inconclusive { .. }
        ));

        let passed_xml = dir.path().join("passed.xml");
        std::fs::write(
            &passed_xml,
            r#"<testsuites tests="1"><testsuite name="pytest"><testcase classname="tests.test_zero" name="test_vanished" time="0.01"/></testsuite></testsuites>"#,
        )
        .unwrap();
        assert_eq!(
            super::verify_replay_junit(Runner::Pytest, &test, &passed_xml, 0),
            super::ReplayOutcome::Passed
        );

        let failed_xml = dir.path().join("failed.xml");
        std::fs::write(
            &failed_xml,
            r#"<testsuites tests="1" failures="1"><testsuite name="pytest"><testcase classname="tests.test_zero" name="test_vanished" time="0.01"><failure message="boom">trace</failure></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        assert_eq!(
            super::verify_replay_junit(Runner::Pytest, &test, &failed_xml, 1),
            super::ReplayOutcome::Failed {
                exit_code: 1,
                junit_failed: true,
            }
        );
        assert_eq!(
            super::verify_replay_junit(Runner::Pytest, &test, &failed_xml, 0),
            super::ReplayOutcome::Failed {
                exit_code: 1,
                junit_failed: true,
            }
        );
        assert_eq!(
            super::verify_replay_junit(Runner::Pytest, &test, &failed_xml, 125),
            super::ReplayOutcome::Failed {
                exit_code: 125,
                junit_failed: true,
            }
        );
        assert_eq!(
            super::verify_replay_junit(Runner::Pytest, &test, &passed_xml, 101),
            super::ReplayOutcome::Failed {
                exit_code: 101,
                junit_failed: false,
            }
        );

        let unhandled = TestId::parse(Runner::Vitest, "Unhandled Rejection").unwrap();
        let unhandled_xml = dir.path().join("vitest.xml");
        std::fs::write(
            &unhandled_xml,
            r#"<testsuites tests="1"><testsuite name="vitest unhandled errors"><testcase classname="vitest unhandled errors" name="Unhandled Rejection" time="0.01"/></testsuite></testsuites>"#,
        )
        .unwrap();
        assert!(matches!(
            super::verify_replay_junit(Runner::Vitest, &unhandled, &unhandled_xml, 0),
            super::ReplayOutcome::Inconclusive { .. }
        ));
    }

    #[test]
    fn classify_treats_any_inconclusive_iteration_as_inconclusive() {
        assert_eq!(
            super::classify(5, 0, 0, 5),
            super::Classification::DeterministicPass
        );
        assert_eq!(
            super::classify(0, 5, 0, 5),
            super::Classification::DeterministicFail
        );
        assert_eq!(super::classify(3, 2, 0, 5), super::Classification::Flaky);
        assert_eq!(
            super::classify(0, 0, 5, 5),
            super::Classification::Inconclusive
        );
        assert_eq!(
            super::classify(4, 0, 1, 5),
            super::Classification::Inconclusive
        );
        assert_eq!(
            super::classify(0, 4, 1, 5),
            super::Classification::Inconclusive
        );
        assert_eq!(
            super::classify(2, 2, 1, 5),
            super::Classification::Inconclusive
        );
    }

    #[test]
    fn render_text_reports_inconclusive_reasons_without_quarantine_helper() {
        let report = super::Report {
            runner: "vitest".to_owned(),
            test_id: "sdk > typo".to_owned(),
            count: 2,
            passed: 0,
            failed: 0,
            inconclusive: 2,
            classification: super::Classification::Inconclusive,
            repetitions: vec![
                super::Repetition {
                    iteration: 1,
                    outcome: super::RepetitionOutcome::Inconclusive,
                    passed: false,
                    exit_code: 0,
                    order_seed: 101,
                    entropy_seed: 201,
                    duration_ms: 5,
                    inconclusive_reason: Some("0 matching test cases".to_owned()),
                },
                super::Repetition {
                    iteration: 2,
                    outcome: super::RepetitionOutcome::Inconclusive,
                    passed: false,
                    exit_code: 0,
                    order_seed: 102,
                    entropy_seed: 202,
                    duration_ms: 4,
                    inconclusive_reason: Some("0 matching test cases".to_owned()),
                },
            ],
        };
        let rendered = super::render_text(&report);
        assert!(
            rendered.contains("0/2 passed, 0/2 failed, 2/2 inconclusive [inconclusive]")
                && rendered.contains("run 1/2: INCONCLUSIVE (exit=0,")
                && rendered.contains("reason: 0 matching test cases")
                && !rendered.contains("Quarantine triage helper"),
            "{rendered}"
        );
    }

    #[test]
    fn build_command_falls_back_to_workspace_for_unparsable_nextest_binary() {
        let unparsable =
            TestId::parse(Runner::Nextest, "::it orphan::test").expect("contains space");
        let cmd = build_command(
            Runner::Nextest,
            &unparsable,
            Path::new("/repo"),
            OsStr::new("cargo"),
            None,
            42,
            CargoEnv::default(),
            false,
        );
        let args: Vec<&str> = cmd
            .get_args()
            .map(|a| a.to_str().expect("utf-8 arg"))
            .collect();
        assert!(
            args.contains(&"--workspace"),
            "unparsable nextest binary_id must fall back to --workspace: {args:?}"
        );
    }
}
