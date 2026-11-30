//! Automated `T3` red-run triage (`just t3-triage <runner> <test-id>`;
//! ADR 0064 & ADR 0135, spec `#4188` / `#4217`, `D1`/`D3`).
//!
//! 1. Runs 5 isolated targeted replays of **only** the failing test (reusing
//!    `flake_check::run_once` under locked `retries = 0`).
//! 2. If any replay passes (`flaky`), files or updates a `flaky-test` issue
//!    for same-day `quarantine.toml` entry and skips bisect.
//! 3. If all 5 replays fail deterministically (`0/5` passed), runs
//!    `git bisect --first-parent` between the last green `T3` commit and `HEAD`
//!    in a temporary detached worktree executing **only** that single test
//!    (never the full gate), and emits a structured culprit report naming the
//!    introducing spec PR and mandatory action (priority fix-forward ticket
//!    blocking the next merge in that area, or full PR revert on
//!    compile/safety/durability break).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::environment::Environment;
use crate::flake_check;
use crate::gate::t3;
use crate::git;
use crate::github;
use crate::issues::{Issues, Label};
use crate::junit::{self, Ending};
use crate::output;
use crate::runners::{Runner, TestId};

/// CLI arguments for `xtask t3-triage`.
#[derive(clap::Args)]
pub(crate) struct T3TriageArguments {
    /// Runner owning the failing test (`nextest`, `vitest`, `playwright`, `pytest`).
    #[arg(long, value_enum)]
    runner: Runner,
    /// Failing test ID as its runner names it.
    #[arg(long = "test")]
    test_id: String,
    /// Known-good baseline commit; defaults to `last_green_commit` in `<records>/t3-state.json`.
    #[arg(long)]
    good: Option<String>,
    /// Bad commit to bisect from (defaults to `HEAD`).
    #[arg(long, default_value = "HEAD")]
    bad: String,
    /// Shared gate records directory holding `t3-state.json`.
    #[arg(long)]
    records: Option<PathBuf>,
    /// Number of isolated flake-filter replays before bisecting (default 5).
    #[arg(
        long,
        default_value_t = NonZeroU32::new(flake_check::DEFAULT_REPETITIONS)
            .expect("invariant: DEFAULT_REPETITIONS is 5")
    )]
    count: NonZeroU32,
    /// Optional Cargo profile forwarded to `cargo nextest run`.
    #[arg(long)]
    cargo_profile: Option<String>,
    /// Optional single-test shell command executed via `sh -c` in place of the
    /// default runner command (used by synthetic Git repo tests and custom probes).
    #[arg(long)]
    test_command: Option<String>,
    /// Optional failure severity override (`normal`, `compile`, `safety`, `durability`).
    #[arg(long, value_enum, default_value = "normal")]
    severity: FailureSeverity,
    /// Skip filing or updating a GitHub `flaky-test` issue when flaky.
    #[arg(long)]
    local_only: bool,
    /// Emit machine-readable JSON report instead of plain text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    github: github::Arguments,
}

/// CLI arguments for `xtask triage-from-junit` (wired at the end of a red `T3`).
#[derive(clap::Args)]
pub(crate) struct TriageFromJunitArguments {
    /// JUnit XML file(s) produced by the failed `T3` run.
    #[arg(long = "junit", required = true)]
    junit: Vec<PathBuf>,
    /// Shared gate records directory holding `t3-state.json`.
    #[arg(long)]
    records: Option<PathBuf>,
    /// Maximum number of failing tests to triage automatically (default 5).
    #[arg(long, default_value_t = 5)]
    max_failures: usize,
    /// Skip filing GitHub issues when offline.
    #[arg(long)]
    local_only: bool,
    #[command(flatten)]
    github: github::Arguments,
}

/// Explicit severity classification informing the mandatory red-action policy.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureSeverity {
    Normal,
    Compile,
    Safety,
    Durability,
}

/// Classification produced by `just t3-triage`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TriageOutcome {
    Flaky,
    DeterministicRegression,
    BisectUnavailable,
}

/// Mandatory action for a deterministic `T3` regression (`D1`/`D3`, `#4217`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum MandatoryAction {
    /// Open a priority fix-forward ticket blocking the next merge in that area.
    PriorityFixForward,
    /// Full PR revert on compile, safety, security, or durability break.
    FullRevert,
}

impl MandatoryAction {
    const fn description(self) -> &'static str {
        match self {
            Self::PriorityFixForward => {
                "priority fix-forward ticket blocking the next merge in this area"
            }
            Self::FullRevert => "full PR revert (compile, safety, security, or durability break)",
        }
    }
}

/// Structured culprit or flake report emitted by `just t3-triage`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TriageReport {
    pub(crate) runner: String,
    pub(crate) test_id: String,
    pub(crate) outcome: TriageOutcome,
    pub(crate) count: u32,
    pub(crate) passed: u32,
    pub(crate) failed: u32,
    pub(crate) bisect_skipped: bool,
    pub(crate) flaky_issue_action: Option<String>,
    pub(crate) quarantine_command: Option<String>,
    pub(crate) good_commit: Option<String>,
    pub(crate) bad_commit: Option<String>,
    pub(crate) culprit_commit: Option<String>,
    pub(crate) culprit_subject: Option<String>,
    pub(crate) introducing_pr: Option<u64>,
    pub(crate) mandatory_action: Option<MandatoryAction>,
    pub(crate) bisect_steps: usize,
    pub(crate) note: Option<String>,
}

/// Temporary detached Git worktree used for isolated `git bisect --first-parent`.
struct BisectWorktree<'a> {
    repo_root: &'a Path,
    _tempdir: tempfile::TempDir,
    path: PathBuf,
}

impl<'a> BisectWorktree<'a> {
    fn create(repo_root: &'a Path, bad_commit: &str) -> Result<Self> {
        let tempdir = tempfile::tempdir().context("creating temporary bisect worktree folder")?;
        let path = tempdir.path().join("bisect");
        let output = Command::new("git")
            .current_dir(repo_root)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(&path)
            .arg(bad_commit)
            .output()
            .context("starting `git worktree add` for bisect")?;
        if !output.status.success() {
            bail!(
                "`git worktree add --detach` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(Self {
            repo_root,
            _tempdir: tempdir,
            path,
        })
    }
}

impl Drop for BisectWorktree<'_> {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .current_dir(&self.path)
            .args(["bisect", "reset"])
            .output();
        let _ = Command::new("git")
            .current_dir(self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .output();
    }
}

pub(crate) fn run(arguments: &T3TriageArguments, environment: &Environment) -> Result<ExitCode> {
    let report = triage_one(arguments, environment)?;
    if arguments.json {
        output::line(&serde_json::to_string_pretty(&report)?);
    } else {
        output::line(&render_report(&report));
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn run_from_junit(
    arguments: &TriageFromJunitArguments,
    environment: &Environment,
) -> Result<ExitCode> {
    let mut failures = Vec::new();
    for raw_path in &arguments.junit {
        let path = environment.path(raw_path);
        if !path.is_file() {
            continue;
        }
        let xml = std::fs::read_to_string(&path)
            .with_context(|| format!("reading JUnit `{}`", path.display()))?;
        let runner = infer_runner(&path);
        for case in junit::test_cases(runner.name(), &xml)? {
            if case.ending == Ending::Failed {
                failures.push((runner, case.test));
            }
        }
    }
    failures.truncate(arguments.max_failures);
    if failures.is_empty() {
        output::line("t3-triage: no failing test cases found in provided JUnit file(s)");
        return Ok(ExitCode::SUCCESS);
    }
    for (runner, test_id) in failures {
        let single = T3TriageArguments {
            runner,
            test_id,
            good: None,
            bad: "HEAD".to_owned(),
            records: arguments.records.clone(),
            count: NonZeroU32::new(flake_check::DEFAULT_REPETITIONS)
                .expect("invariant: DEFAULT_REPETITIONS is 5"),
            cargo_profile: None,
            test_command: None,
            severity: FailureSeverity::Normal,
            local_only: arguments.local_only,
            json: false,
            github: github::Arguments {
                repository: arguments.github.repository.clone(),
                api_url: arguments.github.api_url.clone(),
            },
        };
        let report = triage_one(&single, environment)?;
        output::line(&render_report(&report));
    }
    Ok(ExitCode::SUCCESS)
}

fn triage_one(arguments: &T3TriageArguments, environment: &Environment) -> Result<TriageReport> {
    let root = environment.root.as_path();
    let test = TestId::parse(arguments.runner, &arguments.test_id)?;
    let count = arguments.count.get();

    let (passed, failed) = run_flake_filter(arguments, &test, root, environment)?;
    if passed > 0 {
        let quarantine_cmd = format!(
            "just quarantine-triage {} {:?} <flaky-test-issue-number> --evidence \"{passed}/{count} passed, {failed}/{count} failed\" --write",
            arguments.runner.name(),
            test.as_str()
        );
        let flaky_issue_action =
            maybe_file_flaky_issue(arguments, &test, passed, failed, environment)?;
        return Ok(TriageReport {
            runner: arguments.runner.name().to_owned(),
            test_id: test.to_string(),
            outcome: TriageOutcome::Flaky,
            count,
            passed,
            failed,
            bisect_skipped: true,
            flaky_issue_action,
            quarantine_command: Some(quarantine_cmd),
            good_commit: None,
            bad_commit: None,
            culprit_commit: None,
            culprit_subject: None,
            introducing_pr: None,
            mandatory_action: None,
            bisect_steps: 0,
            note: Some("classified as flaky on 5x targeted replay; bisect skipped".to_owned()),
        });
    }

    let bad_commit = git::commit(root, &arguments.bad)?;
    let good_commit = resolve_good_commit(root, arguments, environment)?;
    let Some(good_commit) = good_commit else {
        return Ok(TriageReport {
            runner: arguments.runner.name().to_owned(),
            test_id: test.to_string(),
            outcome: TriageOutcome::BisectUnavailable,
            count,
            passed,
            failed,
            bisect_skipped: true,
            flaky_issue_action: None,
            quarantine_command: None,
            good_commit: None,
            bad_commit: Some(bad_commit),
            culprit_commit: None,
            culprit_subject: None,
            introducing_pr: None,
            mandatory_action: Some(classify_action(arguments.severity, test.as_str(), "")),
            bisect_steps: 0,
            note: Some(
                "no last green T3 commit recorded; pass `--good <commit>` to run `git bisect --first-parent`"
                    .to_owned(),
            ),
        });
    };

    let (culprit_commit, bisect_steps) = bisect_first_parent(
        root,
        &good_commit,
        &bad_commit,
        arguments,
        &test,
        environment,
    )?;
    let subject = git::line(root, &["show", "-s", "--format=%s", &culprit_commit])
        .unwrap_or_else(|_| String::new());
    let body = git::text(root, &["show", "-s", "--format=%B", &culprit_commit])
        .unwrap_or_else(|_| String::new());
    let introducing_pr = extract_pr_number(&subject).or_else(|| extract_pr_number(&body));
    let action = classify_action(arguments.severity, test.as_str(), &subject);

    Ok(TriageReport {
        runner: arguments.runner.name().to_owned(),
        test_id: test.to_string(),
        outcome: TriageOutcome::DeterministicRegression,
        count,
        passed,
        failed,
        bisect_skipped: false,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: Some(good_commit),
        bad_commit: Some(bad_commit),
        culprit_commit: Some(culprit_commit),
        culprit_subject: Some(subject),
        introducing_pr,
        mandatory_action: Some(action),
        bisect_steps,
        note: None,
    })
}

fn run_flake_filter(
    arguments: &T3TriageArguments,
    test: &TestId,
    work_dir: &Path,
    environment: &Environment,
) -> Result<(u32, u32)> {
    let count = arguments.count.get();
    let base_seed = u64::try_from(Timestamp::now().as_millisecond()).unwrap_or(1);
    let mut passed = 0_u32;
    for iteration in 1..=count {
        let order_seed = base_seed.wrapping_add(u64::from(iteration));
        let entropy_seed = base_seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(u64::from(iteration));
        let code = execute_single_test(
            arguments,
            test,
            work_dir,
            environment,
            order_seed,
            entropy_seed,
            iteration,
        )?;
        if code == 0 {
            passed += 1;
        }
    }
    Ok((passed, count.saturating_sub(passed)))
}

fn execute_single_test(
    arguments: &T3TriageArguments,
    test: &TestId,
    work_dir: &Path,
    environment: &Environment,
    order_seed: u64,
    entropy_seed: u64,
    iteration: u32,
) -> Result<i32> {
    if let Some(cmd_text) = &arguments.test_command {
        let status = Command::new("sh")
            .args(["-c", cmd_text])
            .current_dir(work_dir)
            .env("GOODFETCH_ORDER_SEED", order_seed.to_string())
            .env("GOODFETCH_TEST_SEED", entropy_seed.to_string())
            .env("GOODFETCH_FLAKE_CHECK_ITERATION", iteration.to_string())
            .env("GOODFETCH_TRIAGE_RUNNER", arguments.runner.name())
            .env("GOODFETCH_TRIAGE_TEST_ID", test.as_str())
            .status()
            .with_context(|| format!("running custom triage probe `{cmd_text}`"))?;
        return Ok(status.code().unwrap_or(1));
    }
    flake_check::run_once(
        arguments.runner,
        test,
        work_dir,
        &environment.cargo,
        arguments.cargo_profile.as_deref(),
        order_seed,
        entropy_seed,
        iteration,
    )
}

fn maybe_file_flaky_issue(
    arguments: &T3TriageArguments,
    test: &TestId,
    passed: u32,
    failed: u32,
    environment: &Environment,
) -> Result<Option<String>> {
    if arguments.local_only {
        return Ok(None);
    }
    if environment.token().is_none() && arguments.github.api_url == github::API_URL {
        return Ok(None);
    }
    let api = arguments.github.api(environment.token());
    let mut issues = Issues::new(&api, &arguments.github.repository);
    let title = format!(
        "Flaky test: {} ({})",
        test.as_str(),
        arguments.runner.name()
    );
    let key = format!("{} {}", arguments.runner.name(), test.as_str());
    let count = arguments.count.get();
    let body = format!(
        "`{}` ({}) failed in `T3` and flaked on 5x targeted replay ({passed}/{count} passed, {failed}/{count} failed; ADR 0064).\n\n\
         Quarantine it the same day via `just quarantine-triage {} {:?} <issue> --write`.",
        test.as_str(),
        arguments.runner.name(),
        arguments.runner.name(),
        test.as_str(),
    );
    issues.keep(
        Label::FlakyTest,
        &key,
        &title,
        &body,
        Timestamp::now(),
        || Ok(None),
    )?;
    Ok(issues.actions().first().cloned())
}

fn resolve_good_commit(
    root: &Path,
    arguments: &T3TriageArguments,
    environment: &Environment,
) -> Result<Option<String>> {
    if let Some(explicit) = &arguments.good {
        return Ok(Some(git::commit(root, explicit)?));
    }
    let records = if let Some(dir) = &arguments.records {
        environment.path(dir)
    } else {
        let common = git::line(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map_or_else(|_| root.join(".git"), PathBuf::from);
        common.join("goodfetch-gate-runs")
    };
    let state = t3::load_state(&records.join(t3::STATE_FILE_NAME))?;
    match state.last_green_commit {
        Some(commit) => Ok(Some(git::commit(root, &commit)?)),
        None => Ok(None),
    }
}

fn bisect_first_parent(
    repo_root: &Path,
    good_commit: &str,
    bad_commit: &str,
    arguments: &T3TriageArguments,
    test: &TestId,
    environment: &Environment,
) -> Result<(String, usize)> {
    let worktree = BisectWorktree::create(repo_root, bad_commit)?;
    let start = Command::new("git")
        .current_dir(&worktree.path)
        .args(["bisect", "start", "--first-parent", bad_commit, good_commit])
        .output()
        .context("running `git bisect start --first-parent`")?;
    if !start.status.success() {
        bail!(
            "`git bisect start --first-parent` failed: {}",
            String::from_utf8_lossy(&start.stderr).trim()
        );
    }
    let start_out = String::from_utf8_lossy(&start.stdout);
    if let Some(culprit) = parse_first_bad_commit(&start_out) {
        return Ok((culprit, 0));
    }

    let mut steps = 0_usize;
    loop {
        steps += 1;
        let code = execute_single_test(arguments, test, &worktree.path, environment, 1, 1, 1)?;
        let verdict = match code {
            0 => "good",
            125 => "skip",
            _ => "bad",
        };
        let step_out = Command::new("git")
            .current_dir(&worktree.path)
            .args(["bisect", verdict])
            .output()
            .with_context(|| format!("running `git bisect {verdict}`"))?;
        if !step_out.status.success() {
            bail!(
                "`git bisect {verdict}` failed: {}",
                String::from_utf8_lossy(&step_out.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&step_out.stdout);
        if let Some(culprit) = parse_first_bad_commit(&stdout) {
            return Ok((culprit, steps));
        }
        if steps > 64 {
            bail!("git bisect exceeded 64 iterations without converging");
        }
    }
}

fn parse_first_bad_commit(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        line.strip_suffix(" is the first bad commit")
            .map(|sha| sha.trim().to_owned())
            .filter(|sha| sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit()))
    })
}

fn extract_pr_number(text: &str) -> Option<u64> {
    // Matches `(#1234)` in merge commit subjects or `Merge pull request #1234`.
    if let Some(start) = text.rfind("(#") {
        let rest = &text[start + 2..];
        if let Some(end) = rest.find(')')
            && let Ok(num) = rest[..end].parse::<u64>()
        {
            return Some(num);
        }
    }
    if let Some(start) = text.find("Merge pull request #") {
        let rest = &text[start + "Merge pull request #".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(num) = digits.parse::<u64>() {
            return Some(num);
        }
    }
    None
}

fn classify_action(severity: FailureSeverity, test_id: &str, subject: &str) -> MandatoryAction {
    if matches!(
        severity,
        FailureSeverity::Compile | FailureSeverity::Safety | FailureSeverity::Durability
    ) {
        return MandatoryAction::FullRevert;
    }
    let combined = format!("{test_id} {subject}").to_ascii_lowercase();
    for needle in [
        "compile_fail",
        "confinement",
        "egress",
        "security",
        "secret",
        "audit_chain",
        "lazyfs",
        "durability",
        "checkpoint",
        "writer_lock",
        "crash",
    ] {
        if combined.contains(needle) {
            return MandatoryAction::FullRevert;
        }
    }
    MandatoryAction::PriorityFixForward
}

fn infer_runner(path: &Path) -> Runner {
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name.contains("vitest") {
        Runner::Vitest
    } else if name.contains("playwright") {
        Runner::Playwright
    } else if name.contains("pytest") {
        Runner::Pytest
    } else {
        Runner::Nextest
    }
}

fn render_report(report: &TriageReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "T3 triage ({}) {}: {}/{} passed, {}/{} failed [outcome={:?}]",
        report.runner,
        report.test_id,
        report.passed,
        report.count,
        report.failed,
        report.count,
        report.outcome
    );
    if report.bisect_skipped {
        let _ = writeln!(out, "  bisect: skipped");
    }
    if let Some(action) = &report.flaky_issue_action {
        let _ = writeln!(out, "  flaky_issue: {action}");
    }
    if let Some(cmd) = &report.quarantine_command {
        let _ = writeln!(out, "  same_day_quarantine: {cmd}");
    }
    if let Some(culprit) = &report.culprit_commit {
        let _ = writeln!(
            out,
            "  culprit_commit: {culprit} (bisect_steps={})",
            report.bisect_steps
        );
    }
    if let Some(subject) = &report.culprit_subject {
        let _ = writeln!(out, "  culprit_subject: {subject}");
    }
    if let Some(pr) = report.introducing_pr {
        let _ = writeln!(out, "  introducing_pr: #{pr}");
    }
    if let Some(action) = report.mandatory_action {
        let _ = writeln!(out, "  mandatory_action: {}", action.description());
    }
    if let Some(note) = &report.note {
        let _ = writeln!(out, "  note: {note}");
    }
    out.trim_end().to_owned()
}
