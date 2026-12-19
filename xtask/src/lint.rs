//! Declarative parallel lint runner (`xtask lint`; spec #4334, #4335).
//!
//! Executes the repository's lint profiles (`all`, `documents`, `drift`,
//! `types`, `fmt`) from a single declarative table (`table.rs`):
//! - Read-only checks run concurrently up to a budget-driven worker width.
//! - Cargo- and target-mutating checks serialize on the exclusive target class.
//! - Keep-going runs every check whose prerequisites passed, skips dependents
//!   of failed checks naming the failing prerequisite, writes per-check logs
//!   under the keep-going step log directory, and appends `substep` timing
//!   records when `GOODFETCH_GATE_TIMING_FILE` is configured.
//! - GitHub token resolution is isolated exclusively to `xtask-quarantine`;
//!   `zizmor` and every other check have `GITHUB_TOKEN`, `GH_TOKEN`, and
//!   `ZIZMOR_GITHUB_TOKEN` scrubbed from their child environments.
//!
//! Size: parallel keep-going scheduler, process launcher, telemetry writer,
//! and unit tests for `xtask lint`.

#![expect(
    clippy::disallowed_methods,
    reason = "xtask is a synchronous CLI binary (not an async crate) and writes per-check logs and timing records directly"
)]
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a synchronous CLI binary without the runtime's async/loom sync module"
)]

mod table;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use anyhow::{Context as _, Result, bail};

use crate::environment::Environment;
use crate::{gate, output};

pub(crate) use table::{CheckSpec, CheckTarget, LintScope, Profile, ResourceClass, TokenScope};

/// Arguments for `xtask lint`.
#[derive(clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flags for xtask lint"
)]
pub(crate) struct Arguments {
    /// Lint profile to run.
    #[arg(long, value_enum, default_value = "all")]
    pub(crate) profile: Profile,
    /// Print the declared checks and prerequisites without running them.
    #[arg(long)]
    pub(crate) list: bool,
    /// Maximum concurrent checks (defaults to the gate resource budget's
    /// allocated CPU count).
    #[arg(long)]
    pub(crate) jobs: Option<usize>,
    /// Cargo profile forwarded to `xtask quarantine check` and
    /// `xtask chromium surfaces check` (defaults to `ci-test` in CI, else `test`).
    #[arg(long)]
    pub(crate) cargo_profile: Option<String>,
    /// Keep-going log directory override (defaults to `GOODFETCH_STEPS_DIR`,
    /// else `target/steps/<label>`).
    #[arg(long)]
    pub(crate) steps_dir: Option<PathBuf>,
    /// TSV timing telemetry file override (defaults to
    /// `GOODFETCH_GATE_TIMING_FILE`).
    #[arg(long)]
    pub(crate) timing_file: Option<PathBuf>,
    /// Prebuilt `xtask` executable path (defaults to `GOODFETCH_XTASK_BIN`,
    /// else the running executable).
    #[arg(long)]
    pub(crate) xtask_bin: Option<PathBuf>,
    /// Optional comma-separated crate names scoping `clippy` to `-p <crate>...`
    /// (supplied only by planned `T1`/`T2` gate runs backed by a signed
    /// ancestor green record).
    #[arg(long, value_delimiter = ',')]
    pub(crate) scope_crates: Vec<String>,
    /// Optional comma-separated `<crate>/<feature>` flags forwarded to scoped
    /// `clippy` to preserve `--unit-graph` parity with `--workspace`.
    #[arg(long, value_delimiter = ',')]
    pub(crate) clippy_features: Vec<String>,
    /// Omit `clippy` when zero workspace crates changed since the signed
    /// ancestor green record.
    #[arg(long)]
    pub(crate) skip_clippy: bool,
    /// Omit `clippy-excluded` when excluded crates and their dependencies are
    /// untouched since the signed ancestor green record.
    #[arg(long)]
    pub(crate) skip_clippy_excluded: bool,
    /// Omit `xtask-codegen` when no codegen input changed since the signed
    /// ancestor green record.
    #[arg(long)]
    pub(crate) skip_codegen: bool,
    /// Omit `xtask-compat` when neither `compat/` nor any compat writer crate
    /// changed since the signed ancestor green record.
    #[arg(long)]
    pub(crate) skip_compat: bool,
}

/// Runtime configuration for [`run_table`].
#[derive(Clone, Debug)]
struct RunnerConfig {
    root: PathBuf,
    label: String,
    max_workers: usize,
    steps_dir: PathBuf,
    outer_run: bool,
    parent_step: Option<String>,
    timing_file: Option<PathBuf>,
    xtask_bin: PathBuf,
    ambient_github_token: Option<String>,
}

/// Outcome of a single check execution.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CheckStatus {
    Passed { log: PathBuf },
    Failed { code: i32, log: PathBuf },
    Skipped { because: String },
}

/// Aggregated summary of a [`run_table`] execution.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RunSummary {
    passed: usize,
    failed: Vec<(String, PathBuf)>,
    skipped: Vec<(String, String)>,
}

impl RunSummary {
    fn is_green(&self) -> bool {
        self.failed.is_empty() && self.skipped.is_empty()
    }
}

/// Entry point for `xtask lint`.
pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    let cargo_profile = arguments
        .cargo_profile
        .as_deref()
        .unwrap_or(if environment.ci { "ci-test" } else { "test" });
    let scope = LintScope {
        clippy: table::ClippyScope::from_cli(
            arguments.scope_crates.clone(),
            arguments.clippy_features.clone(),
            arguments.skip_clippy,
        )?,
        skip_clippy_excluded: arguments.skip_clippy_excluded,
        skip_codegen: arguments.skip_codegen,
        skip_compat: arguments.skip_compat,
    };
    let has_chromium_patches = crate::chromium::has_surface_patches(&environment.root)?;
    let checks = table::checks_for_profile_scoped(
        arguments.profile,
        cargo_profile,
        &scope,
        has_chromium_patches,
    )?;

    if arguments.list || environment.steps_list {
        for check in &checks {
            output::line(&check.list_line());
        }
        return Ok(ExitCode::SUCCESS);
    }

    let label = arguments.profile.label().to_owned();
    let (steps_dir, outer_run) = resolve_steps_dir(
        &environment.root,
        arguments.steps_dir.as_deref(),
        environment.steps_dir.as_deref(),
        &label,
    )?;

    let timing_file = arguments
        .timing_file
        .clone()
        .or_else(|| environment.gate_timing_file.clone())
        .map(|path| environment.path(&path));

    let xtask_bin = resolve_xtask_bin(
        arguments
            .xtask_bin
            .as_deref()
            .or(environment.xtask_bin.as_deref()),
    )?;

    let max_workers = arguments
        .jobs
        .unwrap_or_else(|| gate::allocated_cpus(environment.gate_cores))
        .max(1);

    let config = RunnerConfig {
        root: environment.root.clone(),
        label,
        max_workers,
        steps_dir,
        outer_run,
        parent_step: environment.steps_parent.clone(),
        timing_file,
        xtask_bin,
        ambient_github_token: environment.github_token.clone(),
    };

    let summary = run_table(&checks, &config)?;
    if summary.is_green() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}

fn resolve_steps_dir(
    root: &Path,
    cli_steps_dir: Option<&Path>,
    env_steps_dir: Option<&Path>,
    label: &str,
) -> Result<(PathBuf, bool)> {
    if let Some(dir) = cli_steps_dir {
        let resolved = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            root.join(dir)
        };
        fs::create_dir_all(&resolved)
            .with_context(|| format!("creating steps dir {}", resolved.display()))?;
        fs::write(resolved.join("results"), "")
            .with_context(|| format!("initializing {}/results", resolved.display()))?;
        return Ok((resolved, true));
    }

    if let Some(dir) = env_steps_dir {
        let resolved = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            root.join(dir)
        };
        fs::create_dir_all(&resolved)
            .with_context(|| format!("creating steps dir {}", resolved.display()))?;
        return Ok((resolved, false));
    }

    let default_dir = root.join("target/steps").join(label);
    let dir = if let Ok(path) = prepare_clean_dir(&default_dir) {
        path
    } else {
        let fallback =
            std::env::temp_dir().join(format!("goodfetch-steps-{label}-{}", std::process::id()));
        prepare_clean_dir(&fallback)
            .with_context(|| format!("creating fallback steps dir {}", fallback.display()))?
    };
    fs::write(dir.join("results"), "")
        .with_context(|| format!("initializing {}/results", dir.display()))?;
    Ok((dir, true))
}

fn prepare_clean_dir(dir: &Path) -> Result<PathBuf> {
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    fs::create_dir_all(dir)?;
    Ok(fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()))
}

fn resolve_xtask_bin(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    std::env::current_exe().context("locating running xtask executable")
}

fn validate_table(checks: &[CheckSpec]) -> Result<()> {
    let mut names = BTreeSet::new();
    for check in checks {
        if !names.insert(check.name.as_str()) {
            bail!("duplicate lint check name `{}`", check.name);
        }
    }
    for check in checks {
        for dep in &check.after {
            if !names.contains(dep.as_str()) {
                bail!(
                    "lint check `{}` depends on unknown check `{dep}`",
                    check.name
                );
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum SlotState {
    Pending,
    Running,
    Done(CheckStatus),
}

struct SchedulerState {
    slots: Vec<SlotState>,
    active_workers: usize,
    exclusive_active: bool,
    completed_queue: Vec<(usize, CheckStatus, u64)>,
}

/// Propagates prerequisite failures/skips to pending dependents until fixed point.
fn propagate_skips(
    checks: &[CheckSpec],
    name_to_index: &BTreeMap<&str, usize>,
    slots: &mut [SlotState],
    skipped_now: &mut Vec<(usize, String)>,
) {
    loop {
        let mut progressed = false;
        for (idx, check) in checks.iter().enumerate() {
            if !matches!(slots[idx], SlotState::Pending) {
                continue;
            }
            let failed_dep = check.after.iter().find(|dep| {
                let dep_idx = name_to_index[dep.as_str()];
                matches!(
                    slots[dep_idx],
                    SlotState::Done(CheckStatus::Failed { .. } | CheckStatus::Skipped { .. })
                )
            });
            if let Some(dep) = failed_dep {
                slots[idx] = SlotState::Done(CheckStatus::Skipped {
                    because: dep.clone(),
                });
                skipped_now.push((idx, dep.clone()));
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
}

fn summarize_and_report(
    checks: &[CheckSpec],
    slots: &[SlotState],
    config: &RunnerConfig,
) -> Result<RunSummary> {
    let mut passed = 0usize;
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    for (check, slot) in checks.iter().zip(slots.iter()) {
        match slot {
            SlotState::Done(CheckStatus::Passed { .. }) => passed += 1,
            SlotState::Done(CheckStatus::Failed { log, .. }) => {
                failed.push((check.name.clone(), log.clone()));
            }
            SlotState::Done(CheckStatus::Skipped { because }) => {
                skipped.push((check.name.clone(), because.clone()));
            }
            SlotState::Pending | SlotState::Running => {
                bail!(
                    "lint check `{}` did not finish (dependency cycle?)",
                    check.name
                );
            }
        }
    }

    let summary = RunSummary {
        passed,
        failed,
        skipped,
    };

    if config.outer_run {
        output::line("");
        output::line(&format!(
            "== {}: {} passed, {} failed, {} skipped.",
            config.label,
            summary.passed,
            summary.failed.len(),
            summary.skipped.len()
        ));
        for (name, log) in &summary.failed {
            output::line(&format!("  failed   {name}: {}", log.display()));
        }
        for (name, dep) in &summary.skipped {
            output::line(&format!("  skipped  {name}: {dep} did not pass"));
        }
    } else if !summary.is_green()
        && let Some(parent) = config.parent_step.as_deref()
    {
        append_result_line(&config.steps_dir, "inner", parent, "")?;
    }

    Ok(summary)
}

struct WaveTick {
    to_spawn: Vec<usize>,
    finished: Vec<(usize, CheckStatus, u64)>,
    skipped: Vec<(usize, String)>,
    done: bool,
}

fn advance_scheduler(
    checks: &[CheckSpec],
    name_to_index: &BTreeMap<&str, usize>,
    state: &mut SchedulerState,
    max_workers: usize,
) -> WaveTick {
    let mut finished = Vec::new();
    finished.append(&mut state.completed_queue);
    for (idx, status, _) in &finished {
        if checks[*idx].resource_class == ResourceClass::ExclusiveTarget {
            state.exclusive_active = false;
        }
        state.active_workers = state.active_workers.saturating_sub(1);
        state.slots[*idx] = SlotState::Done(status.clone());
    }

    let mut skipped = Vec::new();
    propagate_skips(checks, name_to_index, &mut state.slots, &mut skipped);

    let mut to_spawn = Vec::new();
    while state.active_workers < max_workers {
        let pick = pick_next_runnable(
            checks,
            name_to_index,
            |idx| matches!(state.slots[idx], SlotState::Pending),
            |idx| {
                matches!(
                    state.slots[idx],
                    SlotState::Done(CheckStatus::Passed { .. })
                )
            },
            state.exclusive_active,
        );
        let Some(idx) = pick else {
            break;
        };
        state.slots[idx] = SlotState::Running;
        state.active_workers += 1;
        if checks[idx].resource_class == ResourceClass::ExclusiveTarget {
            state.exclusive_active = true;
        }
        to_spawn.push(idx);
    }

    let done = state.active_workers == 0 && to_spawn.is_empty();
    WaveTick {
        to_spawn,
        finished,
        skipped,
        done,
    }
}

/// Runs `checks` according to their resource classes and prerequisite edges.
fn run_table(checks: &[CheckSpec], config: &RunnerConfig) -> Result<RunSummary> {
    run_table_with(checks, config, execute_check)
}

fn run_table_with<F>(checks: &[CheckSpec], config: &RunnerConfig, runner: F) -> Result<RunSummary>
where
    F: Fn(&CheckSpec, &RunnerConfig, Option<&str>) -> CheckStatus + Sync,
{
    validate_table(checks)?;

    let name_to_index: BTreeMap<&str, usize> = checks
        .iter()
        .enumerate()
        .map(|(idx, check)| (check.name.as_str(), idx))
        .collect();

    let needs_quarantine_token = checks
        .iter()
        .any(|check| check.token_scope == TokenScope::QuarantineOnly);
    let quarantine_token = if needs_quarantine_token {
        resolve_quarantine_token(config.ambient_github_token.as_deref())
    } else {
        None
    };

    let shared = Mutex::new(SchedulerState {
        slots: vec![SlotState::Pending; checks.len()],
        active_workers: 0,
        exclusive_active: false,
        completed_queue: Vec::new(),
    });
    let woken = Condvar::new();
    let runner_ref = &runner;

    std::thread::scope(|scope| {
        loop {
            let tick = {
                let mut state = shared
                    .lock()
                    .expect("invariant: scheduler mutex is not poisoned");
                advance_scheduler(checks, &name_to_index, &mut state, config.max_workers)
            };

            for (idx, status, elapsed_secs) in tick.finished {
                record_completion(&checks[idx], &status, elapsed_secs, config)?;
            }
            for (idx, dep) in tick.skipped {
                record_skip(&checks[idx], &dep, config)?;
            }

            for idx in tick.to_spawn {
                let check = &checks[idx];
                let token_for_check = match check.token_scope {
                    TokenScope::Scrubbed => None,
                    TokenScope::QuarantineOnly => quarantine_token.as_deref(),
                };
                let shared_ref = &shared;
                let woken_ref = &woken;
                scope.spawn(move || {
                    let started = Instant::now();
                    let status = runner_ref(check, config, token_for_check);
                    let elapsed_secs = started.elapsed().as_secs();
                    let mut state = shared_ref
                        .lock()
                        .expect("invariant: scheduler mutex is not poisoned");
                    state.completed_queue.push((idx, status, elapsed_secs));
                    woken_ref.notify_one();
                });
            }

            if tick.done {
                break;
            }

            let mut state = shared
                .lock()
                .expect("invariant: scheduler mutex is not poisoned");
            while state.completed_queue.is_empty() && state.active_workers > 0 {
                state = woken
                    .wait(state)
                    .expect("invariant: scheduler mutex is not poisoned");
            }
        }
        Ok::<(), anyhow::Error>(())
    })?;

    let state = shared
        .lock()
        .expect("invariant: scheduler mutex is not poisoned");
    summarize_and_report(checks, &state.slots, config)
}

fn pick_next_runnable<FPending, FPassed>(
    checks: &[CheckSpec],
    name_to_index: &BTreeMap<&str, usize>,
    is_pending: FPending,
    is_passed: FPassed,
    exclusive_active: bool,
) -> Option<usize>
where
    FPending: Fn(usize) -> bool,
    FPassed: Fn(usize) -> bool,
{
    let deps_satisfied = |idx: usize| -> bool {
        checks[idx]
            .after
            .iter()
            .all(|dep| is_passed(name_to_index[dep.as_str()]))
    };

    if !exclusive_active
        && let Some(idx) = (0..checks.len()).find(|&idx| {
            is_pending(idx)
                && checks[idx].resource_class == ResourceClass::ExclusiveTarget
                && deps_satisfied(idx)
        })
    {
        return Some(idx);
    }

    (0..checks.len()).find(|&idx| {
        is_pending(idx)
            && checks[idx].resource_class == ResourceClass::ReadOnly
            && deps_satisfied(idx)
    })
}

fn execute_check(
    check: &CheckSpec,
    config: &RunnerConfig,
    quarantine_token: Option<&str>,
) -> CheckStatus {
    let log_path = log_path_for(&config.steps_dir, &check.name);
    let mut combined = Vec::new();
    let code = match &check.target {
        CheckTarget::Xtask(args) => {
            let mut cmd = Process::new(&config.xtask_bin);
            cmd.args(args).current_dir(&config.root);
            apply_token_scope(&mut cmd, check.token_scope, quarantine_token);
            run_captured(cmd, &mut combined)
        }
        CheckTarget::DocsSamples => run_docs_samples(config, &mut combined),
        CheckTarget::Shell(command) => {
            let mut cmd = Process::new("bash");
            cmd.args(["-euo", "pipefail", "-c", command])
                .current_dir(&config.root);
            apply_token_scope(&mut cmd, check.token_scope, quarantine_token);
            run_captured(cmd, &mut combined)
        }
    };

    let _ = fs::write(&log_path, &combined);
    if code == 0 {
        CheckStatus::Passed { log: log_path }
    } else {
        CheckStatus::Failed {
            code,
            log: log_path,
        }
    }
}

fn run_docs_samples(config: &RunnerConfig, combined: &mut Vec<u8>) -> i32 {
    let mut extract = Process::new(&config.xtask_bin);
    extract
        .args(["docs-samples", "extract"])
        .current_dir(&config.root);
    apply_token_scope(&mut extract, TokenScope::Scrubbed, None);
    let extract_code = run_captured(extract, combined);
    if extract_code != 0 {
        return extract_code;
    }

    let mut check = Process::new(&config.xtask_bin);
    check
        .args(["docs-samples", "check"])
        .current_dir(&config.root);
    let lang_check = config.root.join("target/docs-site/language-check.json");
    if lang_check.is_file() {
        check.args(["--language-check", "target/docs-site/language-check.json"]);
    }
    let counts_dir = config.root.join("target/docs-samples/counts");
    if let Ok(entries) = fs::read_dir(&counts_dir) {
        let mut count_files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        count_files.sort();
        for count_file in count_files {
            if let Ok(relative) = count_file.strip_prefix(&config.root) {
                check.arg("--runner-counts").arg(relative);
            } else {
                check.arg("--runner-counts").arg(count_file);
            }
        }
    }
    apply_token_scope(&mut check, TokenScope::Scrubbed, None);
    run_captured(check, combined)
}

fn apply_token_scope(cmd: &mut Process, scope: TokenScope, quarantine_token: Option<&str>) {
    cmd.env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("ZIZMOR_GITHUB_TOKEN");
    if scope == TokenScope::QuarantineOnly
        && let Some(token) = quarantine_token
        && !token.is_empty()
    {
        cmd.env("GITHUB_TOKEN", token);
    }
}

fn resolve_quarantine_token(ambient: Option<&str>) -> Option<String> {
    if let Some(token) = ambient.filter(|t| !t.is_empty()) {
        return Some(token.to_owned());
    }
    let output = Process::new("gh")
        .args(["auth", "token"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if token.is_empty() { None } else { Some(token) }
}

fn run_captured(mut cmd: Process, out: &mut Vec<u8>) -> i32 {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match cmd.output() {
        Ok(output) => {
            out.extend_from_slice(&output.stdout);
            out.extend_from_slice(&output.stderr);
            output.status.code().unwrap_or(1)
        }
        Err(error) => {
            let _ = writeln!(out, "failed to spawn command: {error}");
            127
        }
    }
}

fn log_path_for(steps_dir: &Path, name: &str) -> PathBuf {
    let sanitized: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    steps_dir.join(format!("{sanitized}.log"))
}

fn record_completion(
    check: &CheckSpec,
    status: &CheckStatus,
    elapsed_secs: u64,
    config: &RunnerConfig,
) -> Result<()> {
    match status {
        CheckStatus::Passed { log } => {
            output::line(&format!("== {}: passed ({elapsed_secs}s)", check.name));
            append_result_line(
                &config.steps_dir,
                "passed",
                &check.name,
                &log.display().to_string(),
            )?;
            append_timing_line(config.timing_file.as_deref(), &check.name, elapsed_secs, 0);
        }
        CheckStatus::Failed { code, log } => {
            output::line(&format!(
                "== {}: failed with status {code} (log: {})",
                check.name,
                log.display()
            ));
            if let Ok(diagnostics) = fs::read_to_string(log) {
                for line in diagnostics.lines() {
                    output::line(line);
                }
            }
            append_result_line(
                &config.steps_dir,
                "failed",
                &check.name,
                &log.display().to_string(),
            )?;
            append_timing_line(
                config.timing_file.as_deref(),
                &check.name,
                elapsed_secs,
                *code,
            );
        }
        CheckStatus::Skipped { .. } => {}
    }
    Ok(())
}

fn record_skip(check: &CheckSpec, dep: &str, config: &RunnerConfig) -> Result<()> {
    output::line(&format!(
        "== {}: skipped, because {dep} did not pass",
        check.name
    ));
    append_result_line(
        &config.steps_dir,
        "skipped",
        &check.name,
        &format!("{dep} did not pass"),
    )?;
    Ok(())
}

fn append_result_line(steps_dir: &Path, status: &str, name: &str, detail: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(steps_dir.join("results"))
        .with_context(|| format!("opening {}/results", steps_dir.display()))?;
    writeln!(file, "{status}\t{name}\t{detail}")?;
    Ok(())
}

fn append_timing_line(timing_file: Option<&Path>, name: &str, elapsed_secs: u64, status: i32) {
    let Some(path) = timing_file else {
        return;
    };
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "substep\t{name}\t{elapsed_secs}\t{status}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn pinned_toolchain_channel() -> Option<String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?;
        let text = fs::read_to_string(root.join("rust-toolchain.toml")).ok()?;
        text.lines().find_map(|line| {
            let rest = line
                .trim()
                .strip_prefix("channel")?
                .trim()
                .strip_prefix('=')?;
            Some(rest.trim().trim_matches('"').to_owned())
        })
    }

    #[cfg(unix)]
    fn scrub_cargo_env(checks: Vec<CheckSpec>) -> Vec<CheckSpec> {
        let toolchain_export = pinned_toolchain_channel()
            .map(|ch| format!("export RUSTUP_TOOLCHAIN='{ch}'; "))
            .unwrap_or_default();
        checks
            .into_iter()
            .map(|mut check| {
                if let CheckTarget::Shell(cmd) = check.target {
                    check.target = CheckTarget::Shell(format!(
                        "unset RUSTUP_TOOLCHAIN RUSTFLAGS RUSTDOCFLAGS CARGO_UNSTABLE_BUILD_STD CARGO_TARGET_DIR; {toolchain_export}{cmd}"
                    ));
                }
                check
            })
            .collect()
    }

    fn test_config(root: &Path, max_workers: usize) -> RunnerConfig {
        let steps_dir = root.join("steps");
        fs::create_dir_all(&steps_dir).unwrap();
        RunnerConfig {
            root: root.to_path_buf(),
            label: "test-lint".to_owned(),
            max_workers,
            steps_dir,
            outer_run: true,
            parent_step: None,
            timing_file: Some(root.join("timing.tsv")),
            xtask_bin: PathBuf::from("/bin/true"),
            ambient_github_token: Some("fake-quarantine-token-for-test".to_owned()),
        }
    }

    fn shell_check(
        name: &str,
        after: &[&str],
        resource_class: ResourceClass,
        token_scope: TokenScope,
        cmd: &str,
    ) -> CheckSpec {
        CheckSpec {
            name: name.to_owned(),
            profiles: vec![Profile::All],
            after: after.iter().map(|s| (*s).to_owned()).collect(),
            resource_class,
            token_scope,
            target: CheckTarget::Shell(cmd.to_owned()),
        }
    }

    #[test]
    fn declarative_table_is_valid_across_all_profiles() {
        for profile in [
            Profile::All,
            Profile::Documents,
            Profile::Drift,
            Profile::Types,
            Profile::Fmt,
        ] {
            let checks = table::checks_for_profile(profile, "test");
            assert!(!checks.is_empty(), "profile {profile:?} must have checks");
            validate_table(&checks).unwrap();
        }

        let all = table::checks_for_profile(Profile::All, "test");
        // Verify exclusive target checks are properly classified.
        let exclusive_checks = [
            "clippy",
            "clippy-excluded",
            "xtask-codegen",
            "xtask-compat",
            "xtask-docs-samples",
            "xtask-quarantine",
        ];
        for exclusive in exclusive_checks {
            let entry = all
                .iter()
                .find(|c| c.name == exclusive)
                .unwrap_or_else(|| panic!("missing check {exclusive}"));
            assert_eq!(entry.resource_class, ResourceClass::ExclusiveTarget);
        }
        let quarantine = all
            .iter()
            .find(|c| c.name == "xtask-quarantine")
            .expect("missing check xtask-quarantine");
        assert!(
            quarantine.after.iter().any(|dep| dep == "cargo-lock"),
            "xtask-quarantine must depend on cargo-lock"
        );
        assert!(
            !all.iter().any(|c| c.name == "competitors-install"),
            "competitors-install must not run in routine lint"
        );
        let notices = all
            .iter()
            .find(|c| c.name == "xtask-notices")
            .expect("missing check xtask-notices");
        assert!(
            notices.after.is_empty(),
            "xtask-notices must not depend on competitors-install: {:?}",
            notices.after
        );
        let child_cargo = all
            .iter()
            .find(|c| c.name == "xtask-child-cargo")
            .expect("missing check xtask-child-cargo");
        assert_eq!(child_cargo.resource_class, ResourceClass::ReadOnly);
        assert_eq!(child_cargo.token_scope, TokenScope::Scrubbed);
        let disallowed_methods = all
            .iter()
            .find(|c| c.name == "xtask-disallowed-methods")
            .expect("missing check xtask-disallowed-methods");
        assert_eq!(disallowed_methods.resource_class, ResourceClass::ReadOnly);
        assert_eq!(disallowed_methods.token_scope, TokenScope::Scrubbed);
        let debt_ratchets = all
            .iter()
            .find(|c| c.name == "xtask-debt-ratchets")
            .expect("missing check xtask-debt-ratchets");
        assert_eq!(debt_ratchets.resource_class, ResourceClass::ReadOnly);
        assert_eq!(debt_ratchets.token_scope, TokenScope::Scrubbed);

        // Verify quarantine alone has QuarantineOnly token scope; zizmor is Scrubbed.
        let quarantine_scoped: Vec<&str> = all
            .iter()
            .filter(|c| c.token_scope == TokenScope::QuarantineOnly)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(quarantine_scoped, vec!["xtask-quarantine"]);
        let zizmor = all.iter().find(|c| c.name == "zizmor").unwrap();
        assert_eq!(zizmor.token_scope, TokenScope::Scrubbed);
    }

    #[test]
    fn cli_steps_dir_is_outer_run_and_truncates_stale_results() {
        let dir = tempfile::tempdir().unwrap();
        let cli_dir = dir.path().join("cli-steps");
        fs::create_dir_all(&cli_dir).unwrap();
        fs::write(cli_dir.join("results"), "stale\tline\n").unwrap();

        let (resolved, outer) = resolve_steps_dir(
            dir.path(),
            Some(&cli_dir),
            Some(Path::new("env-dir")),
            "lint",
        )
        .unwrap();
        assert!(outer);
        assert_eq!(resolved, cli_dir);
        assert_eq!(fs::read_to_string(cli_dir.join("results")).unwrap(), "");

        let env_dir = dir.path().join("env-steps");
        fs::create_dir_all(&env_dir).unwrap();
        fs::write(env_dir.join("results"), "existing\tline\n").unwrap();
        let (resolved_env, outer_env) =
            resolve_steps_dir(dir.path(), None, Some(&env_dir), "lint").unwrap();
        assert!(!outer_env);
        assert_eq!(resolved_env, env_dir);
        assert_eq!(
            fs::read_to_string(env_dir.join("results")).unwrap(),
            "existing\tline\n"
        );
    }

    #[test]
    fn worker_width_caps_concurrent_read_only_checks() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let checks: Vec<CheckSpec> = (0..6)
            .map(|idx| {
                shell_check(
                    &format!("ro-{idx}"),
                    &[],
                    ResourceClass::ReadOnly,
                    TokenScope::Scrubbed,
                    "true",
                )
            })
            .collect();

        // A 2-thread barrier forces each pair of checks to overlap deterministically
        // without wall-clock sleeps, proving both concurrency (peak == 2) and the cap.
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let barrier = Barrier::new(2);

        let config = test_config(dir.path(), 2);
        let summary = run_table_with(&checks, &config, |check, cfg, _| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            barrier.wait();
            active.fetch_sub(1, Ordering::SeqCst);
            CheckStatus::Passed {
                log: log_path_for(&cfg.steps_dir, &check.name),
            }
        })
        .unwrap();
        assert!(summary.is_green(), "{summary:?}");
        assert_eq!(summary.passed, 6);
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "worker width 2 must run exactly 2 read-only checks concurrently"
        );
    }

    #[test]
    fn exclusive_target_checks_never_overlap() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let checks = vec![
            shell_check(
                "ex-1",
                &[],
                ResourceClass::ExclusiveTarget,
                TokenScope::Scrubbed,
                "true",
            ),
            shell_check(
                "ex-2",
                &[],
                ResourceClass::ExclusiveTarget,
                TokenScope::Scrubbed,
                "true",
            ),
            shell_check(
                "ex-3",
                &[],
                ResourceClass::ExclusiveTarget,
                TokenScope::Scrubbed,
                "true",
            ),
            shell_check(
                "ro-parallel",
                &[],
                ResourceClass::ReadOnly,
                TokenScope::Scrubbed,
                "true",
            ),
        ];

        let exclusive_active = AtomicUsize::new(0);
        let overlap_detected = AtomicBool::new(false);

        let config = test_config(dir.path(), 4);
        let summary = run_table_with(&checks, &config, |check, cfg, _| {
            if check.resource_class == ResourceClass::ExclusiveTarget {
                if exclusive_active.fetch_add(1, Ordering::SeqCst) != 0 {
                    overlap_detected.store(true, Ordering::SeqCst);
                }
                std::thread::yield_now();
                exclusive_active.fetch_sub(1, Ordering::SeqCst);
            }
            CheckStatus::Passed {
                log: log_path_for(&cfg.steps_dir, &check.name),
            }
        })
        .unwrap();
        assert!(
            !overlap_detected.load(Ordering::SeqCst),
            "exclusive checks overlapped"
        );
        assert!(summary.is_green(), "{summary:?}");
        assert_eq!(summary.passed, 4);
    }

    #[cfg(unix)]
    #[test]
    fn keep_going_runs_siblings_and_skips_transitive_dependents() {
        let dir = tempfile::tempdir().unwrap();
        let sibling_ran = dir.path().join("sibling.ran");

        let checks = vec![
            shell_check(
                "base-fail",
                &[],
                ResourceClass::ReadOnly,
                TokenScope::Scrubbed,
                "echo 'boom' >&2; exit 1",
            ),
            shell_check(
                "dep-1",
                &["base-fail"],
                ResourceClass::ReadOnly,
                TokenScope::Scrubbed,
                "true",
            ),
            shell_check(
                "dep-2",
                &["dep-1"],
                ResourceClass::ReadOnly,
                TokenScope::Scrubbed,
                "true",
            ),
            shell_check(
                "sibling-ok",
                &[],
                ResourceClass::ReadOnly,
                TokenScope::Scrubbed,
                &format!("touch '{}'", sibling_ran.display()),
            ),
        ];

        let config = test_config(dir.path(), 2);
        let summary = run_table(&checks, &config).unwrap();
        assert!(!summary.is_green());
        assert_eq!(summary.passed, 1);
        assert_eq!(summary.failed.len(), 1);
        assert_eq!(summary.failed[0].0, "base-fail");
        assert!(sibling_ran.is_file());
        assert_eq!(
            summary.skipped,
            vec![
                ("dep-1".to_owned(), "base-fail".to_owned()),
                ("dep-2".to_owned(), "dep-1".to_owned()),
            ]
        );

        let log = fs::read_to_string(&summary.failed[0].1).unwrap();
        assert!(log.contains("boom"), "log: {log}");

        let timing = fs::read_to_string(dir.path().join("timing.tsv")).unwrap();
        assert!(timing.contains("substep\tbase-fail\t"), "timing: {timing}");
        assert!(timing.contains("substep\tsibling-ok\t"), "timing: {timing}");
    }

    #[cfg(unix)]
    #[test]
    fn token_scope_isolates_quarantine_and_scrubs_zizmor() {
        let dir = tempfile::tempdir().unwrap();
        let zizmor_out = dir.path().join("zizmor.env");
        let quarantine_out = dir.path().join("quarantine.env");

        let checks = vec![
            shell_check(
                "zizmor",
                &[],
                ResourceClass::ReadOnly,
                TokenScope::Scrubbed,
                &format!(
                    "printf 'GH=%s|GITHUB=%s|ZIZMOR=%s' \"${{GH_TOKEN:-}}\" \"${{GITHUB_TOKEN:-}}\" \"${{ZIZMOR_GITHUB_TOKEN:-}}\" > '{}'",
                    zizmor_out.display()
                ),
            ),
            shell_check(
                "xtask-quarantine",
                &[],
                ResourceClass::ReadOnly,
                TokenScope::QuarantineOnly,
                &format!(
                    "printf 'GH=%s|GITHUB=%s|ZIZMOR=%s' \"${{GH_TOKEN:-}}\" \"${{GITHUB_TOKEN:-}}\" \"${{ZIZMOR_GITHUB_TOKEN:-}}\" > '{}'",
                    quarantine_out.display()
                ),
            ),
        ];

        let config = test_config(dir.path(), 2);
        let summary = run_table(&checks, &config).unwrap();
        assert!(summary.is_green(), "{summary:?}");

        assert_eq!(
            fs::read_to_string(&zizmor_out).unwrap(),
            "GH=|GITHUB=|ZIZMOR="
        );
        assert_eq!(
            fs::read_to_string(&quarantine_out).unwrap(),
            "GH=|GITHUB=fake-quarantine-token-for-test|ZIZMOR="
        );
    }

    #[test]
    fn scoped_lint_table_preserves_all_read_only_checks_and_scopes_only_selected_exclusive_checks()
    {
        use table::ClippyScope;
        let full = table::checks_for_profile(Profile::All, "test");
        let full_read_only: Vec<&str> = full
            .iter()
            .filter(|c| c.resource_class == ResourceClass::ReadOnly)
            .map(|c| c.name.as_str())
            .collect();

        let scope = LintScope {
            clippy: ClippyScope::Crates {
                crates: vec![
                    "goodfetch-crawl".to_owned(),
                    "goodfetch-foxhound".to_owned(),
                ],
                features: vec!["goodfetch-collie/test-util".to_owned()],
            },
            skip_clippy_excluded: true,
            skip_codegen: true,
            skip_compat: true,
        };
        let scoped = table::checks_for_profile_scoped(Profile::All, "test", &scope, false).unwrap();
        validate_table(&scoped).unwrap();

        let scoped_read_only: Vec<&str> = scoped
            .iter()
            .filter(|c| c.resource_class == ResourceClass::ReadOnly)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            scoped_read_only, full_read_only,
            "every ReadOnly lint check must remain in scoped lint"
        );

        let clippy = scoped
            .iter()
            .find(|c| c.name == "clippy")
            .expect("clippy check present");
        assert_eq!(
            clippy.target,
            CheckTarget::Shell(
                "cargo clippy -p goodfetch-crawl -p goodfetch-foxhound --features goodfetch-collie/test-util --all-features -- -D warnings && cargo clippy -p goodfetch-crawl -p goodfetch-foxhound --features goodfetch-collie/test-util --tests --benches --examples --all-features -- -D warnings -A clippy::unwrap_used -A clippy::too_many_lines -A clippy::print_stdout -A clippy::print_stderr".to_owned()
            )
        );
        for skipped in ["clippy-excluded", "xtask-codegen", "xtask-compat"] {
            assert!(
                !scoped.iter().any(|c| c.name == skipped),
                "{skipped} should be omitted when requested"
            );
        }
        // Unrelated ExclusiveTarget checks remain untouched.
        assert!(
            scoped.iter().any(|c| c.name == "xtask-docs-samples"),
            "xtask-docs-samples must remain in scoped lint"
        );
        assert!(
            scoped.iter().any(|c| c.name == "xtask-quarantine"),
            "xtask-quarantine must remain in scoped lint"
        );

        // Skipping clippy removes clippy cleanly and validates.
        let skip_clippy_scope = LintScope {
            clippy: ClippyScope::Skip,
            ..LintScope::default()
        };
        let without_clippy =
            table::checks_for_profile_scoped(Profile::All, "test", &skip_clippy_scope, false)
                .unwrap();
        validate_table(&without_clippy).unwrap();
        assert!(!without_clippy.iter().any(|c| c.name == "clippy"));

        // Invalid CLI flag combinations and shell-injection payloads fail closed.
        assert!(ClippyScope::from_cli(vec!["alpha".to_owned()], Vec::new(), true).is_err());
        assert!(ClippyScope::from_cli(Vec::new(), vec!["alpha/feat".to_owned()], false).is_err());
        for bad in [
            LintScope {
                clippy: ClippyScope::Crates {
                    crates: vec!["bad;rm".to_owned()],
                    features: Vec::new(),
                },
                ..LintScope::default()
            },
            LintScope {
                clippy: ClippyScope::Crates {
                    crates: vec!["alpha".to_owned()],
                    features: vec!["bad$(id)".to_owned()],
                },
                ..LintScope::default()
            },
        ] {
            assert!(
                table::checks_for_profile_scoped(Profile::All, "test", &bad, false).is_err(),
                "expected invalid LintScope {bad:?} to fail closed"
            );
        }
    }

    #[test]
    fn chromium_surfaces_is_read_only_without_patches_and_exclusive_with_patches() {
        let without =
            table::checks_for_profile_scoped(Profile::All, "test", &LintScope::default(), false)
                .unwrap();
        validate_table(&without).unwrap();
        let entry_without = without
            .iter()
            .find(|c| c.name == "xtask-chromium-surfaces")
            .expect("xtask-chromium-surfaces present without patches");
        assert_eq!(entry_without.resource_class, ResourceClass::ReadOnly);
        assert_eq!(entry_without.after, Vec::<String>::new());

        let with =
            table::checks_for_profile_scoped(Profile::All, "test", &LintScope::default(), true)
                .unwrap();
        validate_table(&with).unwrap();
        let entry_with = with
            .iter()
            .find(|c| c.name == "xtask-chromium-surfaces")
            .expect("xtask-chromium-surfaces present with patches");
        assert_eq!(entry_with.resource_class, ResourceClass::ExclusiveTarget);
        assert_eq!(entry_with.after, vec!["cargo-lock"]);

        let dir = tempfile::tempdir().unwrap();
        assert!(!crate::chromium::has_surface_patches(dir.path()).unwrap());
        let patches_dir = dir.path().join("chromium/patches/nested");
        fs::create_dir_all(&patches_dir).unwrap();
        fs::write(patches_dir.join("README.md"), b"not a patch\n").unwrap();
        assert!(!crate::chromium::has_surface_patches(dir.path()).unwrap());
        fs::write(patches_dir.join("0001-surface.patch"), b"diff --git\n").unwrap();
        assert!(crate::chromium::has_surface_patches(dir.path()).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn scoped_clippy_catches_planted_warning_in_scoped_crate_while_skipping_untouched_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |rel: &str, body: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"3\"\n",
        );
        write(
            "alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(
            "beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write("alpha/src/lib.rs", "pub fn alpha() -> u32 { 1 }\n");
        // Planted clippy warning (`clippy::bool_comparison`) in untouched sibling `beta`.
        write(
            "beta/src/lib.rs",
            "pub fn beta(flag: bool) -> bool { flag == true }\n",
        );

        let scope = LintScope {
            clippy: table::ClippyScope::Crates {
                crates: vec!["alpha".to_owned()],
                features: Vec::new(),
            },
            ..LintScope::default()
        };
        let scoped_clippy: Vec<CheckSpec> =
            table::checks_for_profile_scoped(Profile::All, "test", &scope, false)
                .unwrap()
                .into_iter()
                .filter(|c| c.name == "cargo-lock" || c.name == "clippy")
                .collect();

        // Wait: minimal temp workspace has no Cargo.lock, so run only the clippy check directly.
        let clippy_only: Vec<CheckSpec> = scrub_cargo_env(
            scoped_clippy
                .into_iter()
                .filter(|c| c.name == "clippy")
                .map(|mut c| {
                    c.after.clear();
                    c
                })
                .collect(),
        );

        let cfg = test_config(root, 2);
        let pass_summary = run_table(&clippy_only, &cfg).unwrap();
        assert!(
            pass_summary.is_green(),
            "scoped clippy for clean alpha should pass despite beta warning: {pass_summary:?}"
        );

        // Now plant a clippy warning inside scoped `alpha` and prove it fails red.
        write(
            "alpha/src/lib.rs",
            "pub fn alpha(flag: bool) -> bool { flag == true }\n",
        );
        let fail_summary = run_table(&clippy_only, &cfg).unwrap();
        assert!(
            !fail_summary.is_green(),
            "scoped clippy must fail on planted warning in alpha: {fail_summary:?}"
        );
        assert_eq!(fail_summary.failed.len(), 1);
        assert_eq!(fail_summary.failed[0].0, "clippy");
    }

    #[test]
    fn clippy_check_splits_strict_prod_and_relaxed_test_targets() {
        let all = table::checks_for_profile(Profile::All, "test");
        let clippy = all
            .iter()
            .find(|c| c.name == "clippy")
            .expect("clippy check present");
        assert_eq!(
            clippy.target,
            CheckTarget::Shell(
                "cargo clippy --workspace --lib --bins --all-features -- -D warnings && cargo clippy --workspace --tests --benches --examples --all-features -- -D warnings -A clippy::unwrap_used -A clippy::too_many_lines -A clippy::print_stdout -A clippy::print_stderr".to_owned()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn clippy_split_relaxes_unwrap_in_tests_while_denying_unwrap_in_prod() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |rel: &str, body: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"3\"\n\n[workspace.lints.clippy]\nunwrap_used = \"deny\"\nprint_stdout = \"deny\"\nprint_stderr = \"deny\"\n",
        );
        write(
            "alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[lints]\nworkspace = true\n",
        );
        write(
            "beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[lints]\nworkspace = true\n",
        );
        // Binary-only crate must pass crate-scoped split clippy (no `--lib` error).
        write(
            "beta/src/main.rs",
            "fn main() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn bin_test_unwrap() {\n        assert_eq!(std::hint::black_box(Some(2u32)).unwrap(), 2);\n    }\n}\n",
        );
        // Test-only unwrap/print must pass the split clippy check.
        write(
            "alpha/src/lib.rs",
            "pub fn ok() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn allows_test_lints() {\n        let value = std::hint::black_box(Some(1u32));\n        println!(\"out\");\n        eprintln!(\"err\");\n        assert_eq!(value.unwrap(), 1);\n    }\n}\n",
        );

        let bin_scope = LintScope {
            clippy: table::ClippyScope::Crates {
                crates: vec!["beta".to_owned()],
                features: Vec::new(),
            },
            ..LintScope::default()
        };
        let bin_clippy_only: Vec<CheckSpec> = scrub_cargo_env(
            table::checks_for_profile_scoped(Profile::All, "test", &bin_scope, false)
                .unwrap()
                .into_iter()
                .filter(|c| c.name == "clippy")
                .map(|mut c| {
                    c.after.clear();
                    c
                })
                .collect(),
        );

        let cfg = test_config(root, 1);
        let bin_pass_summary = run_table(&bin_clippy_only, &cfg).unwrap();
        assert!(
            bin_pass_summary.is_green(),
            "binary-only crate must pass scoped split clippy: {bin_pass_summary:?}"
        );

        let scope = LintScope {
            clippy: table::ClippyScope::Crates {
                crates: vec!["alpha".to_owned()],
                features: Vec::new(),
            },
            ..LintScope::default()
        };
        let clippy_only: Vec<CheckSpec> = scrub_cargo_env(
            table::checks_for_profile_scoped(Profile::All, "test", &scope, false)
                .unwrap()
                .into_iter()
                .filter(|c| c.name == "clippy")
                .map(|mut c| {
                    c.after.clear();
                    c
                })
                .collect(),
        );

        let pass_summary = run_table(&clippy_only, &cfg).unwrap();
        assert!(
            pass_summary.is_green(),
            "test-only unwrap() must pass split clippy: {pass_summary:?}"
        );

        // Production unwrap() must still fail the strict prod pass.
        write(
            "alpha/src/lib.rs",
            "pub fn bad(v: Option<u32>) -> u32 { v.unwrap() }\n",
        );
        let fail_summary = run_table(&clippy_only, &cfg).unwrap();
        assert!(
            !fail_summary.is_green(),
            "prod unwrap() must fail split clippy: {fail_summary:?}"
        );
    }

    fn expected_relaxed_clippy_flags() -> String {
        let mut flags = String::from("-D warnings");
        for lint in table::CLIPPY_TEST_RELAXED_LINTS {
            flags.push_str(" -A ");
            flags.push_str(lint);
        }
        flags
    }

    #[cfg(unix)]
    #[test]
    fn windows_sh_splits_prod_and_test_clippy_for_workspace_and_package_scopes() {
        use std::os::unix::fs::PermissionsExt as _;

        enum ClippyFailure {
            None,
            Prod,
            Tests,
        }

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask crate sits under repository root");
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let copy_rel = |rel: &str| {
            let dst = root.join(rel);
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::copy(repo_root.join(rel), &dst).unwrap();
        };
        copy_rel("ci/windows.sh");
        copy_rel("ci/container.sh");

        let xwin_env = root.join("ci/windows/xwin-env.sh");
        fs::create_dir_all(xwin_env.parent().unwrap()).unwrap();
        fs::write(&xwin_env, "export XWIN_CRT_VERSION=1 XWIN_SDK_VERSION=1\n").unwrap();

        let bin = root.join("stand-in-bin");
        fs::create_dir_all(&bin).unwrap();
        let write_exec = |name: &str, body: &str| {
            let path = bin.join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let calls_log = root.join("cargo-calls.log");
        write_exec(
            "cargo",
            &format!(
                "#!/usr/bin/env bash\n\
                 if [[ $1 == xwin && $2 == env ]]; then\n\
                   echo 'export XWIN_ENV_READY=1'\n\
                   exit 0\n\
                 fi\n\
                 if [[ $1 == xwin && $2 == --version ]]; then\n\
                   echo 'cargo-xwin 0.0.0'\n\
                   exit 0\n\
                 fi\n\
                 if [[ $1 == run && $* == *'quarantine exclude'* ]]; then\n\
                   echo '{{\"nextest\":[]}}'\n\
                   exit 0\n\
                 fi\n\
                 echo \"cargo $*\" >> '{}'\n\
                 if [[ ${{FAIL_PROD_CLIPPY:-0}} == 1 && $1 == clippy && $* != *--tests* ]]; then\n\
                   exit 101\n\
                 fi\n\
                 if [[ ${{FAIL_TEST_CLIPPY:-0}} == 1 && $1 == clippy && $* == *--tests* ]]; then\n\
                   exit 102\n\
                 fi\n\
                 exit 0\n",
                calls_log.display()
            ),
        );
        write_exec("wine", "#!/usr/bin/env bash\necho 'wine 0.0'\n");
        write_exec("wineserver", "#!/usr/bin/env bash\nexit 0\n");
        write_exec("sccache", "#!/usr/bin/env bash\nexit 0\n");
        write_exec("jq", "#!/usr/bin/env bash\nexit 0\n");

        let path_env = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let target_dir = root.join("target");
        fs::create_dir_all(&target_dir).unwrap();
        let relaxed_flags = expected_relaxed_clippy_flags();

        let run_in_container =
            |args: &[&str], failure: ClippyFailure| -> (Option<i32>, Vec<String>) {
                let _ = fs::remove_file(&calls_log);
                let mut cmd = Process::new("bash");
                cmd.arg(root.join("ci/windows.sh"))
                    .arg("in-container")
                    .args(args)
                    .current_dir(root)
                    .env("PATH", &path_env)
                    .env("CARGO_TARGET_DIR", &target_dir)
                    .env("GOODFETCH_WINE_SKIPS", "");
                match failure {
                    ClippyFailure::None => {}
                    ClippyFailure::Prod => {
                        cmd.env("FAIL_PROD_CLIPPY", "1");
                    }
                    ClippyFailure::Tests => {
                        cmd.env("FAIL_TEST_CLIPPY", "1");
                    }
                }
                let out = cmd.output().expect("run ci/windows.sh in-container");
                let clippy_lines: Vec<String> = fs::read_to_string(&calls_log)
                    .unwrap_or_default()
                    .lines()
                    .filter(|line| line.starts_with("cargo clippy "))
                    .map(ToOwned::to_owned)
                    .collect();
                (out.status.code(), clippy_lines)
            };

        let (ws_code, ws_clippy) = run_in_container(&[], ClippyFailure::None);
        assert_eq!(ws_code, Some(0));
        assert_eq!(
            ws_clippy,
            vec![
                "cargo clippy --locked --target x86_64-pc-windows-msvc --workspace --lib --bins --all-features -- -D warnings".to_owned(),
                format!(
                    "cargo clippy --locked --target x86_64-pc-windows-msvc --workspace --tests --benches --examples --all-features -- {relaxed_flags}"
                ),
            ]
        );

        let (pkg_code, pkg_clippy) = run_in_container(&["xtask"], ClippyFailure::None);
        assert_eq!(pkg_code, Some(0));
        assert_eq!(
            pkg_clippy,
            vec![
                "cargo clippy --locked --target x86_64-pc-windows-msvc -p xtask --all-features -- -D warnings".to_owned(),
                format!(
                    "cargo clippy --locked --target x86_64-pc-windows-msvc -p xtask --tests --benches --examples --all-features -- {relaxed_flags}"
                ),
            ]
        );

        let (fail_prod_code, fail_prod_clippy) = run_in_container(&[], ClippyFailure::Prod);
        assert_eq!(
            fail_prod_code,
            Some(101),
            "prod clippy failure must remain non-zero even when test clippy passes"
        );
        assert_eq!(fail_prod_clippy.len(), 2);

        let (fail_test_code, fail_test_clippy) = run_in_container(&[], ClippyFailure::Tests);
        assert_eq!(
            fail_test_code,
            Some(102),
            "test clippy failure must remain non-zero even when prod clippy and nextest pass"
        );
        assert_eq!(fail_test_clippy.len(), 2);
    }

    #[test]
    fn release_just_warm_recipe_splits_prod_and_test_clippy() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask crate sits under repository root");
        let release_just = fs::read_to_string(repo_root.join("ci/just/release.just")).unwrap();
        let warm_lines: Vec<&str> = release_just
            .lines()
            .skip_while(|line| line.trim() != "warm:")
            .skip(1)
            .take_while(|line| line.starts_with(' ') || line.starts_with('\t'))
            .map(str::trim)
            .collect();
        let relaxed_flags = expected_relaxed_clippy_flags();
        let expected_prod = "cargo clippy --workspace --lib --bins --all-features -- -D warnings";
        let expected_tests = format!(
            "cargo clippy --workspace --tests --benches --examples --all-features -- {relaxed_flags}"
        );

        assert!(
            warm_lines.contains(&expected_prod),
            "ci/just/release.just warm recipe must run strict prod clippy: {warm_lines:?}"
        );
        assert!(
            warm_lines.contains(&expected_tests.as_str()),
            "ci/just/release.just warm recipe must run relaxed test clippy: {warm_lines:?}"
        );
        assert!(
            !warm_lines
                .iter()
                .any(|line| line.contains("cargo clippy") && line.contains("--all-targets")),
            "ci/just/release.just warm recipe must not run unsplit --all-targets clippy: {warm_lines:?}"
        );
    }
}
