//! `xtask budgets`: ADR 0061's budget check (TESTING.md, Time budgets) and
//! `T-A0` local gate timing summary (ADR 0135). For the results store
//! (ADR 0064), it reads each job's and suite's last 20 attempts in its own
//! tier, reports both all-attempts and passed-only latency distributions so
//! failed runs are never silently dropped (eliminating survivor bias), and
//! opens or updates one `needs-triage` issue per breached suite or job. With
//! `--timings`, it summarizes structured JSONL telemetry emitted by
//! `ci/merge-pr.sh` across all-attempts and passed-only runs separately. It
//! never fails a run for a breach: breaches and missing budget rows are
//! reported and the exit code stays 0.

#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

mod table;
pub(crate) mod timings;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use jiff::Timestamp;

use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::issues::{Issues, Label};
use crate::results::JobRun;
use crate::{github, output, results};

use table::{Measure, Table};
use timings::Distribution;

#[derive(clap::Args)]
pub(crate) struct Arguments {
    /// A checkout of the results store.
    #[arg(long, required_unless_present = "timings")]
    store: Option<PathBuf>,
    /// Structured JSONL gate timing telemetry emitted by `ci/merge-pr.sh`.
    #[arg(long)]
    timings: Option<PathBuf>,
    /// The repository whose issues the check keeps, and GitHub's API.
    #[command(flatten)]
    github: github::Arguments,
}

/// The runs a budget's median is taken over (ADR 0061).
const RUNS: usize = 20;

/// The file holding the table, from the workspace's folder: TESTING.md's
/// "Suites, commands and time budgets" section.
const TESTING: &str = "docs/testing/suites-commands-and-time-budgets.md";

/// Which of its workflow's jobs a tier holds, by name.
enum Jobs {
    Only(&'static [&'static str]),
    AllBut(&'static [&'static str]),
}

impl Jobs {
    fn holds(&self, name: &str) -> bool {
        match self {
            Self::Only(names) => names.contains(&name),
            Self::AllBut(names) => !names.contains(&name),
        }
    }
}

/// What a suite's whole-run budget measures in one run.
#[derive(Clone, Copy)]
enum Whole {
    /// From the run's first job's start to the end of the job of this name.
    AllGreen(&'static str),
    /// From the first job's start to the last job's end.
    Group,
}

impl Whole {
    fn measure(self) -> Measure {
        match self {
            Self::AllGreen(_) => Measure::AllGreen,
            Self::Group => Measure::Group,
        }
    }
}

/// One suite's runs in its own tier, and the row of the Time budgets table
/// that holds its budgets.
struct Tier {
    suite: &'static str,
    /// The table's "Where".
    place: &'static str,
    workflow: &'static str,
    event: &'static str,
    jobs: Jobs,
    /// Whether jobs on a self-hosted runner stay out of its budgets.
    hosted_only: bool,
    whole: Option<Whole>,
}

const PULL_REQUEST: &str = ".github/workflows/pull-request.yml";
const RELEASE_SUITE: &str = ".github/workflows/release-suite.yml";

/// The Chromium build gate holds pinned tests in no suite (TESTING.md, The
/// three suites), so it has budgets of its own.
const CHROMIUM_BUILD_GATE: &str = "Chromium build gate";

/// The hosted tier's job of the Quick suite itself, one cell of the `quick`
/// matrix; its other cells, lint and the Pre-merge jobs count toward the
/// Pre-merge suite's budgets.
const QUICK: &str = "quick (quick)";

const TIERS: [Tier; 3] = [
    Tier {
        suite: "Quick",
        place: "CI, whole workspace",
        workflow: PULL_REQUEST,
        event: "pull_request",
        jobs: Jobs::Only(&[QUICK]),
        hosted_only: false,
        whole: None,
    },
    Tier {
        suite: "Pre-merge",
        place: "Pull request",
        workflow: PULL_REQUEST,
        event: "pull_request",
        jobs: Jobs::AllBut(&[QUICK, CHROMIUM_BUILD_GATE]),
        hosted_only: false,
        whole: Some(Whole::AllGreen("all green")),
    },
    Tier {
        suite: "Release",
        place: "Merge queue",
        workflow: RELEASE_SUITE,
        event: "workflow_dispatch",
        jobs: Jobs::AllBut(&[]),
        hosted_only: true,
        whole: Some(Whole::Group),
    },
];

/// One measured run of a job or a suite.
struct Duration {
    run: u64,
    attempt: u32,
    started_at: Timestamp,
    seconds: u64,
    /// The runner's labels, so a run on the owner's machine says so.
    runner: String,
    /// `success`, `failure`, `timed_out`, `cancelled`, etc.
    outcome: String,
    succeeded: bool,
}

/// A job or suite, its budget and its last runs, newest first, keeping
/// all-attempts and passed-only series separate so failed runs are never
/// dropped silently.
struct Measured {
    /// What the issue's marker names.
    key: String,
    title: String,
    budget: u64,
    all_attempts: Vec<Duration>,
    passed_only: Vec<Duration>,
}

impl Measured {
    fn distribution(durations: &[Duration]) -> Distribution {
        let samples: Vec<(u64, bool)> = durations
            .iter()
            .map(|run| (run.seconds, run.succeeded))
            .collect();
        Distribution::from_samples(&samples)
    }
}

pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    if let Some(store) = &arguments.store {
        let testing = environment.root.join(TESTING);
        let table = Table::read(
            &std::fs::read_to_string(&testing)
                .with_context(|| format!("reading {}", testing.display()))?,
        );
        let attempts = results::read_all(&environment.path(store))?;
        let api = arguments.github.api(environment.token());
        let mut issues = Issues::new(&api, &arguments.github.repository);
        for tier in &TIERS {
            let runs: Vec<(&results::RunAttempt, &[JobRun])> = attempts
                .iter()
                .filter(|attempt| {
                    attempt.run.workflow == tier.workflow && attempt.run.event == tier.event
                })
                .map(|attempt| (&attempt.run, attempt.jobs.as_slice()))
                .collect();
            for measured in measure(tier, &table, &runs) {
                judge(&measured, &mut issues)?;
            }
        }
        for action in issues.actions() {
            output::line(action);
        }
    }
    if let Some(timings_path) = &arguments.timings {
        let records = timings::read_records_with_archive(&environment.path(timings_path))?;
        let summary = timings::summarize(&records);
        for line in timings::format_summary(&summary, duration) {
            output::line(&line);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Each job's and the suite's last runs in the tier, with their budgets; a
/// missing budget is reported instead.
fn measure(
    tier: &Tier,
    table: &Table,
    runs: &[(&results::RunAttempt, &[JobRun])],
) -> Vec<Measured> {
    let missing = |what: &str| {
        check::note(&[Finding::new(
            "missing-budget",
            format!("{}, {}", tier.suite, tier.place),
            format!("{TESTING}'s Time budgets has {what}"),
        )]);
    };
    let Some(row) = table.row(tier.suite, tier.place) else {
        missing("no row for it");
        return Vec::new();
    };
    let mut measured = Vec::new();
    match row.budget(Measure::Job) {
        Some(budget) => measured.extend(jobs(tier, budget, runs)),
        None => missing("no budget for each job in its row"),
    }
    if let Some(whole) = tier.whole {
        match row.budget(whole.measure()) {
            Some(budget) => measured.extend(whole_runs(tier, whole, budget, runs)),
            None => missing("no budget for the whole suite in its row"),
        }
    }
    measured
}

/// The jobs of a run the tier counts: finished, and hosted when it counts
/// only hosted ones.
fn counted<'a>(tier: &Tier, jobs: &'a [JobRun]) -> impl Iterator<Item = &'a JobRun> {
    let hosted_only = tier.hosted_only;
    jobs.iter()
        .filter(move |job| !(hosted_only && job.self_hosted) && job.started_at.is_some())
}

fn succeeded(job: &JobRun) -> bool {
    job.conclusion.as_deref() == Some("success")
}

/// Any job that actually ran to a terminal conclusion (not skipped or pending).
fn attempted(job: &JobRun) -> bool {
    !matches!(job.conclusion.as_deref(), None | Some("skipped"))
}

fn jobs(tier: &Tier, budget: u64, runs: &[(&results::RunAttempt, &[JobRun])]) -> Vec<Measured> {
    let mut seen = BTreeSet::new();
    let mut all_by_job: BTreeMap<&str, Vec<Duration>> = BTreeMap::new();
    let mut passed_by_job: BTreeMap<&str, Vec<Duration>> = BTreeMap::new();
    for (run, jobs) in runs {
        for job in counted(tier, jobs).filter(|job| tier.jobs.holds(&job.job) && attempted(job)) {
            let Some(started_at) = job.started_at else {
                continue;
            };
            // A re-run attempt carries the jobs it did not run again.
            if !seen.insert((run.run, job.job.as_str(), started_at)) {
                continue;
            }
            let outcome = job
                .conclusion
                .clone()
                .unwrap_or_else(|| "unknown".to_owned());
            let passed = succeeded(job);
            let runner = job.labels.join(", ");
            if passed {
                passed_by_job.entry(&job.job).or_default().push(Duration {
                    run: run.run,
                    attempt: run.attempt,
                    started_at,
                    seconds: job.duration_seconds,
                    runner: runner.clone(),
                    outcome: outcome.clone(),
                    succeeded: true,
                });
            }
            all_by_job.entry(&job.job).or_default().push(Duration {
                run: run.run,
                attempt: run.attempt,
                started_at,
                seconds: job.duration_seconds,
                runner,
                outcome,
                succeeded: passed,
            });
        }
    }
    let workflow = file_name(tier.workflow);
    all_by_job
        .into_iter()
        .map(|(job, all_attempts)| {
            let passed_only = passed_by_job.remove(job).unwrap_or_default();
            Measured {
                key: format!("time-budget job {workflow} {job}"),
                title: format!(
                    "Time budget: `{job}` ({} suite, {}) over {}",
                    tier.suite,
                    tier.place,
                    duration(budget)
                ),
                budget,
                all_attempts: latest(all_attempts),
                passed_only: latest(passed_only),
            }
        })
        .collect()
}

fn whole_runs(
    tier: &Tier,
    whole: Whole,
    budget: u64,
    runs: &[(&results::RunAttempt, &[JobRun])],
) -> Option<Measured> {
    let mut all_attempts = Vec::new();
    let mut passed_only = Vec::new();
    for (run, jobs) in runs.iter().filter(|(run, _)| run.attempt == 1) {
        let all_counted: Vec<&JobRun> = counted(tier, jobs).collect();
        let jobs: Vec<&JobRun> = all_counted
            .iter()
            .copied()
            .filter(|job| attempted(job))
            .collect();
        let Some(first) = jobs.iter().filter_map(|job| job.started_at).min() else {
            continue;
        };
        let passed_end = match whole {
            Whole::AllGreen(name) => jobs
                .iter()
                .find(|job| job.job == name && succeeded(job))
                .and_then(|job| job.completed_at),
            Whole::Group => {
                if !all_counted.is_empty() && all_counted.iter().all(|job| succeeded(job)) {
                    all_counted.iter().filter_map(|job| job.completed_at).max()
                } else {
                    None
                }
            }
        };
        let attempt_end =
            passed_end.or_else(|| jobs.iter().filter_map(|job| job.completed_at).max());
        let Some(end) = attempt_end else {
            continue;
        };
        // Counting such a run as 0 s would pull the median under its
        // budget, so it is left out, and said so.
        let Ok(seconds) = u64::try_from(first.duration_until(end).as_secs()) else {
            check::note(&[Finding::new(
                "negative-span",
                format!("{}, run {}", tier.suite, run.run),
                "its last job ends before its first starts; left out of the median",
            )]);
            continue;
        };
        let mut runners: Vec<String> = jobs.iter().map(|job| job.labels.join(", ")).collect();
        runners.sort();
        runners.dedup();
        let runner = runners.join("; ");
        let succeeded_run = passed_end.is_some();
        let outcome = if succeeded_run {
            "success".to_owned()
        } else {
            jobs.iter()
                .find_map(|job| {
                    let conclusion = job.conclusion.as_deref()?;
                    (conclusion != "success").then(|| conclusion.to_owned())
                })
                .unwrap_or_else(|| "failure".to_owned())
        };
        if succeeded_run {
            passed_only.push(Duration {
                run: run.run,
                attempt: run.attempt,
                started_at: first,
                seconds,
                runner: runner.clone(),
                outcome: outcome.clone(),
                succeeded: true,
            });
        }
        all_attempts.push(Duration {
            run: run.run,
            attempt: run.attempt,
            started_at: first,
            seconds,
            runner,
            outcome,
            succeeded: succeeded_run,
        });
    }
    if all_attempts.is_empty() && passed_only.is_empty() {
        return None;
    }
    let title = match whole {
        Whole::AllGreen(name) => format!(
            "Time budget: the {} suite's \"{name}\" over {}",
            tier.suite,
            duration(budget)
        ),
        Whole::Group => format!(
            "Time budget: a {} suite run ({}) over {} per group",
            tier.suite,
            tier.place,
            duration(budget)
        ),
    };
    Some(Measured {
        key: format!("time-budget suite {}", tier.suite),
        title,
        budget,
        all_attempts: latest(all_attempts),
        passed_only: latest(passed_only),
    })
}

/// The last [`RUNS`] of `durations`, newest first.
fn latest(mut durations: Vec<Duration>) -> Vec<Duration> {
    durations.sort_by_key(|run| std::cmp::Reverse((run.started_at, run.run, run.attempt)));
    durations.truncate(RUNS);
    durations
}

/// Reports `measured` against its budget across both all-attempts and
/// passed-only distributions, and keeps its issue when either median is past
/// the budget.
fn judge(measured: &Measured, issues: &mut Issues<'_>) -> Result<()> {
    let Some(newest) = measured
        .all_attempts
        .first()
        .or_else(|| measured.passed_only.first())
    else {
        return Ok(());
    };
    let all = Measured::distribution(&measured.all_attempts);
    let passed = Measured::distribution(&measured.passed_only);
    let budget = duration(measured.budget);
    let limit = measured.budget.saturating_mul(2);
    let breached = (all.count > 0 && all.twice_p50_seconds > limit)
        || (passed.count > 0 && passed.twice_p50_seconds > limit);

    let summary_line = format!(
        "{}: all-attempts p50 {} (p95 {}) of {} runs ({} failed); passed-only p50 {} (p95 {}) of {} runs, budget {budget}",
        measured.key,
        duration(all.p50_seconds()),
        duration(all.p95_seconds),
        all.count,
        all.failed,
        duration(passed.p50_seconds()),
        duration(passed.p95_seconds),
        passed.count,
    );
    if !breached {
        output::line(&format!("within {summary_line}"));
        return Ok(());
    }
    output::line(&format!("over {summary_line}"));
    let mut body = format!(
        "Budget of {budget} in {TESTING}'s Time budgets was exceeded:\n\
         - **All attempts:** p50 {} (p95 {}) across {} runs ({} failed)\n\
         - **Passed only:** p50 {} (p95 {}) across {} runs\n\n\
         Fix it within two weeks: shard the job, speed up its tests, or move a test to a later \
         suite with the reason in its pull request (ADR 0061).\n\n\
         | Run | Attempt | Outcome | Started | Duration | Runner |\n|---|---|---|---|---|---|\n",
        duration(all.p50_seconds()),
        duration(all.p95_seconds),
        all.count,
        all.failed,
        duration(passed.p50_seconds()),
        duration(passed.p95_seconds),
        passed.count,
    );
    for run in &measured.all_attempts {
        let _ = writeln!(
            body,
            "| {} | {} | {} | {} | {} | {} |",
            run.run,
            run.attempt,
            run.outcome,
            run.started_at,
            duration(run.seconds),
            run.runner
        );
    }
    issues.keep(
        Label::NeedsTriage,
        &measured.key,
        &measured.title,
        &body,
        newest.started_at,
        // A budget belongs to no spec's test: its issue goes to triage.
        || Ok(None),
    )
}

/// `seconds` in hours, minutes and seconds, leaving out the zero ones.
fn duration(seconds: u64) -> String {
    let parts: Vec<String> = [
        (seconds / 3_600, "h"),
        (seconds / 60 % 60, "min"),
        (seconds % 60, "s"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, unit)| format!("{count} {unit}"))
    .collect();
    if parts.is_empty() {
        "0 s".to_owned()
    } else {
        parts.join(" ")
    }
}

fn file_name(workflow: &str) -> &str {
    Path::new(workflow)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(workflow)
}
