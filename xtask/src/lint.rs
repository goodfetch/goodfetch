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

pub(crate) use table::{CheckSpec, CheckTarget, Profile, ResourceClass, TokenScope};

/// Arguments for `xtask lint`.
#[derive(clap::Args)]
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
    let checks = table::checks_for_profile(arguments.profile, cargo_profile);

    if arguments.list || environment.steps_list {
        for check in &checks {
            output::line(&check.list_line());
        }
        return Ok(ExitCode::SUCCESS);
    }

    let label = arguments.profile.label().to_owned();
    let (steps_dir, outer_run) = resolve_steps_dir(
        &environment.root,
        arguments
            .steps_dir
            .as_deref()
            .or(environment.steps_dir.as_deref()),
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

fn resolve_steps_dir(root: &Path, explicit: Option<&Path>, label: &str) -> Result<(PathBuf, bool)> {
    if let Some(dir) = explicit {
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
    let io_lock = Mutex::new(());

    std::thread::scope(|scope| {
        loop {
            let tick = {
                let mut state = shared
                    .lock()
                    .expect("invariant: scheduler mutex is not poisoned");
                advance_scheduler(checks, &name_to_index, &mut state, config.max_workers)
            };

            for (idx, status, elapsed_secs) in tick.finished {
                record_completion(&checks[idx], &status, elapsed_secs, config, &io_lock)?;
            }
            for (idx, dep) in tick.skipped {
                record_skip(&checks[idx], &dep, config, &io_lock)?;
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
                    let status = execute_check(check, config, token_for_check);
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
    io_lock: &Mutex<()>,
) -> Result<()> {
    let _guard = io_lock.lock().expect("invariant: io mutex is not poisoned");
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

fn record_skip(
    check: &CheckSpec,
    dep: &str,
    config: &RunnerConfig,
    io_lock: &Mutex<()>,
) -> Result<()> {
    let _guard = io_lock.lock().expect("invariant: io mutex is not poisoned");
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
        for exclusive in [
            "clippy",
            "clippy-excluded",
            "xtask-compat",
            "xtask-docs-samples",
            "competitors-install",
        ] {
            let entry = all
                .iter()
                .find(|c| c.name == exclusive)
                .unwrap_or_else(|| panic!("missing check {exclusive}"));
            assert_eq!(entry.resource_class, ResourceClass::ExclusiveTarget);
        }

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
    fn worker_width_caps_concurrent_read_only_checks() {
        let dir = tempfile::tempdir().unwrap();
        let active_dir = dir.path().join("active");
        let peak_file = dir.path().join("peak.txt");
        fs::create_dir_all(&active_dir).unwrap();

        // Each check atomically creates a marker file, records the count of
        // active markers, sleeps briefly, and removes its marker.
        let make_cmd = |idx: usize| {
            format!(
                "marker='{}/m{idx}'; touch \"$marker\"; \
                 count=$(ls -1 '{}' | wc -l | tr -d ' '); \
                 echo \"$count\" >> '{}'; \
                 sleep 0.15; \
                 rm -f \"$marker\"",
                active_dir.display(),
                active_dir.display(),
                peak_file.display()
            )
        };

        let checks: Vec<CheckSpec> = (0..6)
            .map(|idx| {
                shell_check(
                    &format!("ro-{idx}"),
                    &[],
                    ResourceClass::ReadOnly,
                    TokenScope::Scrubbed,
                    &make_cmd(idx),
                )
            })
            .collect();

        let config = test_config(dir.path(), 2);
        let summary = run_table(&checks, &config).unwrap();
        assert!(summary.is_green(), "{summary:?}");
        assert_eq!(summary.passed, 6);

        let samples: Vec<usize> = fs::read_to_string(&peak_file)
            .unwrap()
            .lines()
            .map(|line| line.trim().parse::<usize>().unwrap())
            .collect();
        let peak = samples.into_iter().max().unwrap_or(0);
        assert!(
            peak <= 2,
            "worker width 2 exceeded: observed peak concurrency {peak}"
        );
    }

    #[test]
    fn exclusive_target_checks_never_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let lock_marker = dir.path().join("exclusive.active");

        let make_cmd = |idx: usize| {
            format!(
                "if ! (set -o noclobber; echo {idx} > '{}') 2>/dev/null; then \
                   echo 'OVERLAP DETECTED' >&2; exit 9; \
                 fi; \
                 sleep 0.1; \
                 rm -f '{}'",
                lock_marker.display(),
                lock_marker.display()
            )
        };

        let checks = vec![
            shell_check(
                "ex-1",
                &[],
                ResourceClass::ExclusiveTarget,
                TokenScope::Scrubbed,
                &make_cmd(1),
            ),
            shell_check(
                "ex-2",
                &[],
                ResourceClass::ExclusiveTarget,
                TokenScope::Scrubbed,
                &make_cmd(2),
            ),
            shell_check(
                "ex-3",
                &[],
                ResourceClass::ExclusiveTarget,
                TokenScope::Scrubbed,
                &make_cmd(3),
            ),
            shell_check(
                "ro-parallel",
                &[],
                ResourceClass::ReadOnly,
                TokenScope::Scrubbed,
                "true",
            ),
        ];

        let config = test_config(dir.path(), 4);
        let summary = run_table(&checks, &config).unwrap();
        assert!(
            summary.is_green(),
            "exclusive checks overlapped: {summary:?}"
        );
        assert_eq!(summary.passed, 4);
    }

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
}
