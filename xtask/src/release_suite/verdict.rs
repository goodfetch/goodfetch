//! A commit's Release suite verdict while the repository is private (ADRs
//! 0064 and 0108): it passes when every cell of the private-period matrix is
//! green on it, from one or more dispatches. A cell is green when the
//! latest attempt that ran it passed; a failed test step in any attempt
//! leaves it red for good, since a test is never retried.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use super::cells::{Cell, PrimaryTestJob};
use super::history::{Ended, History, Job};
use crate::check::Finding;

/// Where one cell stands on the commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Green,
    Red,
    /// Failed with no failed test step: held back, timed out in the queue
    /// or broken before its tests, so it may run again.
    Failed,
    Pending,
    NotRun,
}

/// Evaluates `cell` against a single run's jobs, returning `None` when none of
/// the cell's jobs ran in that dispatch (e.g. a partial dispatch for other
/// cells where every job owned by `cell` was skipped).
///
/// Once any job owned by `cell` ran in the dispatch, every owned job's latest
/// attempt is kept — including `Ended::NotRun` jobs — and the cell is
/// [`State::Green`] only if its primary test job ran and succeeded AND every
/// owned job succeeded. A skipped/cancelled test, `ASan`, docs-site, python,
/// rss, features-audit, or build job never turns a partial run green. Counted
/// `perf` jobs moved to `.github/workflows/release-perf.yml` (ADRs 0071 and
/// 0108) and are decoupled from the Release suite verdict.
fn run_state(cell: Cell, jobs: &[Job]) -> Option<State> {
    let owned: Vec<&Job> = jobs
        .iter()
        .filter(|job| cell.owns_job(&job.name) && !cell.is_perf_job(&job.name))
        .collect();
    if owned.iter().any(|job| job.failed_test_step) {
        return Some(State::Red);
    }
    if !owned.iter().any(|job| job.ended != Ended::NotRun) {
        return None;
    }
    let mut latest_attempt: BTreeMap<&str, (bool, u32)> = BTreeMap::new();
    for job in &owned {
        let ran = job.ended != Ended::NotRun;
        latest_attempt
            .entry(job.name.as_str())
            .and_modify(|current| {
                let candidate = (ran, job.attempt);
                if candidate > *current {
                    *current = candidate;
                }
            })
            .or_insert((ran, job.attempt));
    }
    let latest: Vec<&Job> = owned
        .iter()
        .copied()
        .filter(|job| {
            let ran = job.ended != Ended::NotRun;
            (ran, job.attempt) == latest_attempt[job.name.as_str()]
        })
        .collect();
    let primary_complete = primary_coverage_complete(cell, &latest);
    Some(if latest.iter().any(|job| job.ended == Ended::Pending) {
        State::Pending
    } else if primary_complete && latest.iter().all(|job| job.ended == Ended::Success) {
        State::Green
    } else {
        State::Failed
    })
}

/// Checks that the cell's primary test coverage is complete and green:
/// - When any `<cell> shard ...` job is present, every shard name must parse to
///   a valid `1 <= index <= total` with a single consistent `total >= 1`,
///   every shard `1..=total` must be present and `Ended::Success`, AND the
///   cell's required split jobs (`<cell> features-audit`, `<cell> rss`, and
///   every `<cell> python <line>` expected from `ci/runtimes.toml`) must be
///   present and `Ended::Success`. Missing, skipped, failed, inconsistent, or
///   malformed shards or split jobs fail closed.
/// - Otherwise (unsharded historical dispatch), the unsharded `<cell>` job must
///   be present and `Ended::Success`.
fn primary_coverage_complete(cell: Cell, latest: &[&Job]) -> bool {
    let mut unsharded_success = false;
    let mut shard_total: Option<u32> = None;
    let mut succeeded_shards = BTreeSet::new();
    let mut saw_shard = false;

    for job in latest {
        let Some(kind) = cell.primary_test_job(&job.name) else {
            continue;
        };
        match kind {
            PrimaryTestJob::Unsharded => {
                if job.ended == Ended::Success {
                    unsharded_success = true;
                }
            }
            PrimaryTestJob::InvalidShard => return false,
            PrimaryTestJob::Shard { index, total } => {
                saw_shard = true;
                match shard_total {
                    None => shard_total = Some(total),
                    Some(existing) if existing != total => return false,
                    Some(_) => {}
                }
                if job.ended == Ended::Success {
                    succeeded_shards.insert(index);
                } else {
                    return false;
                }
            }
        }
    }

    if saw_shard {
        shard_total.is_some_and(|total| (1..=total).all(|index| succeeded_shards.contains(&index)))
            && split_jobs_complete(cell, latest)
    } else {
        unsharded_success
    }
}

/// Checks that every required split job of a sharded cell (`<cell> features-audit`,
/// `<cell> rss`, and every expected `<cell> python <line>`) is present in
/// `latest` with `Ended::Success`.
fn split_jobs_complete(cell: Cell, latest: &[&Job]) -> bool {
    let succeeded: BTreeSet<&str> = latest
        .iter()
        .filter(|job| job.ended == Ended::Success)
        .map(|job| job.name.as_str())
        .collect();
    let cell_key = cell.key();
    if !succeeded.contains(format!("{cell_key} features-audit").as_str())
        || !succeeded.contains(format!("{cell_key} rss").as_str())
    {
        return false;
    }
    cell.python_lines()
        .iter()
        .all(|line| succeeded.contains(format!("{cell_key} python {line}").as_str()))
}

pub(crate) fn verdict(history: &mut History<'_>, commit: &str) -> Result<Vec<Finding>> {
    let runs = history.runs(Some(&format!("head_sha={commit}")))?;
    let mut findings = Vec::new();
    for cell in Cell::ALL {
        let mut state = State::NotRun;
        let mut decided = false;
        // Runs are listed newest first: the first run that ran the cell
        // holds its latest attempt.
        for run in &runs {
            let jobs = history.jobs(run.id)?;
            match run_state(cell, jobs) {
                Some(State::Red) => {
                    state = State::Red;
                    break;
                }
                Some(other) if !decided => {
                    state = other;
                    decided = true;
                }
                Some(_) | None => {}
            }
        }
        let (kind, message) = match state {
            State::Green => continue,
            State::Red => (
                "cell-red",
                "a test step failed in one of its attempts, so the commit is red (ADR 0064)",
            ),
            State::Failed => (
                "cell-failed",
                "its latest attempt failed with no failed test step; dispatch the cell again",
            ),
            State::Pending => ("cell-pending", "it is queued or running"),
            State::NotRun => (
                "cell-not-run",
                "no dispatch ran it on this commit; dispatch it with `just release-ci`",
            ),
        };
        findings.push(Finding::new(kind, cell.key(), message));
    }
    Ok(findings)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn job(name: &str, attempt: u32, ended: Ended) -> Job {
        Job {
            name: name.to_owned(),
            runner: None,
            attempt,
            minutes: matches!(ended, Ended::Success | Ended::Failure).then_some(10),
            ended,
            failed_test_step: false,
        }
    }

    #[test]
    fn unselected_cell_with_only_not_run_jobs_is_ignored_in_that_dispatch() {
        let jobs = vec![
            job("linux-x64-gnu build", 1, Ended::NotRun),
            job("linux-x64-gnu", 1, Ended::NotRun),
            job("linux-x64-gnu asan", 1, Ended::NotRun),
            job("windows-x64", 1, Ended::Success),
        ];

        assert_eq!(run_state(Cell::LinuxX64Gnu, &jobs), None);
    }

    #[rstest]
    #[case::skipped_primary_and_asan_after_green_build(
        Cell::LinuxX64Gnu,
        vec![
            job("linux-x64-gnu build", 1, Ended::Success),
            job("linux-x64-gnu", 1, Ended::NotRun),
            job("linux-x64-gnu asan", 1, Ended::NotRun),
            job("linux-x64-gnu docs-site 1/8", 1, Ended::Success),
        ],
    )]
    #[case::missing_primary_when_sibling_build_failed_matrix(
        Cell::LinuxX64Musl,
        vec![
            job("linux-x64-musl build", 1, Ended::Success),
            job("linux-x64", 1, Ended::NotRun),
        ],
    )]
    #[case::skipped_asan_job_with_green_primary(
        Cell::LinuxX64Gnu,
        vec![
            job("linux-x64-gnu build", 1, Ended::Success),
            job("linux-x64-gnu", 1, Ended::Success),
            job("linux-x64-gnu asan", 1, Ended::NotRun),
            job("linux-x64-gnu docs-site 1/8", 1, Ended::Success),
        ],
    )]
    #[case::cancelled_before_start_docs_site_shard(
        Cell::LinuxX64Gnu,
        vec![
            job("linux-x64-gnu build", 1, Ended::Success),
            job("linux-x64-gnu", 1, Ended::Success),
            job("linux-x64-gnu asan", 1, Ended::Success),
            job("linux-x64-gnu docs-site 1/8", 1, Ended::Success),
            job("linux-x64-gnu docs-site 2/8", 1, Ended::NotRun),
        ],
    )]
    fn skipped_or_cancelled_owned_job_never_produces_green(
        #[case] cell: Cell,
        #[case] jobs: Vec<Job>,
    ) {
        assert_eq!(run_state(cell, &jobs), Some(State::Failed));
    }

    #[test]
    fn perf_jobs_are_decoupled_from_release_suite_verdict() {
        let mut failed_perf = job("linux-x64-gnu perf 4/7", 1, Ended::Failure);
        failed_perf.failed_test_step = true;
        let jobs = vec![
            job("linux-x64-gnu build tests", 1, Ended::Success),
            job("linux-x64-gnu build bins", 1, Ended::Success),
            job("linux-x64-gnu", 1, Ended::Success),
            job("linux-x64-gnu asan", 1, Ended::Success),
            job("linux-x64-gnu perf 1/7", 1, Ended::NotRun),
            failed_perf,
        ];

        assert_eq!(run_state(Cell::LinuxX64Gnu, &jobs), Some(State::Green));
    }

    #[test]
    fn pending_downstream_job_after_green_build_stays_pending() {
        let jobs = vec![
            job("linux-x64-gnu build", 1, Ended::Success),
            job("linux-x64-gnu", 1, Ended::Pending),
            job("linux-x64-gnu asan", 1, Ended::Pending),
        ];

        assert_eq!(run_state(Cell::LinuxX64Gnu, &jobs), Some(State::Pending));
    }

    #[test]
    fn partial_rerun_succeeds_only_when_every_owned_job_latest_attempt_succeeded() {
        let recovered = vec![
            job("linux-x64-gnu build", 1, Ended::Success),
            job("linux-x64-gnu", 1, Ended::Failure),
            job("linux-x64-gnu asan", 1, Ended::Success),
            job("linux-x64-gnu build", 2, Ended::NotRun),
            job("linux-x64-gnu asan", 2, Ended::NotRun),
            job("linux-x64-gnu", 2, Ended::Success),
        ];
        let still_missing_asan = vec![
            job("linux-x64-gnu build", 1, Ended::Failure),
            job("linux-x64-gnu", 1, Ended::NotRun),
            job("linux-x64-gnu asan", 1, Ended::NotRun),
            job("linux-x64-gnu build", 2, Ended::Success),
            job("linux-x64-gnu", 2, Ended::Success),
        ];

        assert_eq!(run_state(Cell::LinuxX64Gnu, &recovered), Some(State::Green));
        assert_eq!(
            run_state(Cell::LinuxX64Gnu, &still_missing_asan),
            Some(State::Failed)
        );
    }

    #[test]
    fn sharded_cell_is_green_only_when_every_shard_and_split_job_succeeded() {
        let complete = vec![
            job("linux-x64-gnu build tests", 1, Ended::Success),
            job("linux-x64-gnu build bins", 1, Ended::Success),
            job("linux-x64-gnu shard 1/4", 1, Ended::Success),
            job("linux-x64-gnu shard 2/4", 1, Ended::Success),
            job("linux-x64-gnu shard 3/4", 1, Ended::Success),
            job("linux-x64-gnu shard 4/4", 1, Ended::Success),
            job("linux-x64-gnu features-audit", 1, Ended::Success),
            job("linux-x64-gnu python 3.11", 1, Ended::Success),
            job("linux-x64-gnu python 3.12", 1, Ended::Success),
            job("linux-x64-gnu python 3.13", 1, Ended::Success),
            job("linux-x64-gnu python 3.14", 1, Ended::Success),
            job("linux-x64-gnu python 3.14t", 1, Ended::Success),
            job("linux-x64-gnu rss", 1, Ended::Success),
        ];

        assert_eq!(run_state(Cell::LinuxX64Gnu, &complete), Some(State::Green));
    }

    #[rstest]
    #[case::missing_shard_4_of_4(vec![
        job("linux-x64-gnu build tests", 1, Ended::Success),
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
        job("linux-x64-gnu shard 2/4", 1, Ended::Success),
        job("linux-x64-gnu shard 3/4", 1, Ended::Success),
        job("linux-x64-gnu features-audit", 1, Ended::Success),
    ])]
    #[case::skipped_shard_2_of_4(vec![
        job("linux-x64-gnu build tests", 1, Ended::Success),
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
        job("linux-x64-gnu shard 2/4", 1, Ended::NotRun),
        job("linux-x64-gnu shard 3/4", 1, Ended::Success),
        job("linux-x64-gnu shard 4/4", 1, Ended::Success),
    ])]
    #[case::failed_shard_without_failed_test_step(vec![
        job("linux-x64-gnu build tests", 1, Ended::Success),
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
        job("linux-x64-gnu shard 2/4", 1, Ended::Success),
        job("linux-x64-gnu shard 3/4", 1, Ended::Failure),
        job("linux-x64-gnu shard 4/4", 1, Ended::Success),
    ])]
    #[case::inconsistent_shard_totals(vec![
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
        job("linux-x64-gnu shard 2/2", 1, Ended::Success),
    ])]
    #[case::malformed_shard_spec(vec![
        job("linux-x64-gnu shard 0/4", 1, Ended::Success),
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
    ])]
    #[case::skipped_features_audit_or_python_or_rss(vec![
        job("linux-x64-gnu build tests", 1, Ended::Success),
        job("linux-x64-gnu build bins", 1, Ended::Success),
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
        job("linux-x64-gnu shard 2/4", 1, Ended::Success),
        job("linux-x64-gnu shard 3/4", 1, Ended::Success),
        job("linux-x64-gnu shard 4/4", 1, Ended::Success),
        job("linux-x64-gnu features-audit", 1, Ended::NotRun),
        job("linux-x64-gnu python 3.11", 1, Ended::Success),
        job("linux-x64-gnu python 3.12", 1, Ended::Success),
        job("linux-x64-gnu python 3.13", 1, Ended::Success),
        job("linux-x64-gnu python 3.14", 1, Ended::Success),
        job("linux-x64-gnu python 3.14t", 1, Ended::Success),
        job("linux-x64-gnu rss", 1, Ended::Success),
    ])]
    #[case::missing_features_audit(vec![
        job("linux-x64-gnu build tests", 1, Ended::Success),
        job("linux-x64-gnu build bins", 1, Ended::Success),
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
        job("linux-x64-gnu shard 2/4", 1, Ended::Success),
        job("linux-x64-gnu shard 3/4", 1, Ended::Success),
        job("linux-x64-gnu shard 4/4", 1, Ended::Success),
        job("linux-x64-gnu python 3.11", 1, Ended::Success),
        job("linux-x64-gnu python 3.12", 1, Ended::Success),
        job("linux-x64-gnu python 3.13", 1, Ended::Success),
        job("linux-x64-gnu python 3.14", 1, Ended::Success),
        job("linux-x64-gnu python 3.14t", 1, Ended::Success),
        job("linux-x64-gnu rss", 1, Ended::Success),
    ])]
    #[case::missing_rss(vec![
        job("linux-x64-gnu build tests", 1, Ended::Success),
        job("linux-x64-gnu build bins", 1, Ended::Success),
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
        job("linux-x64-gnu shard 2/4", 1, Ended::Success),
        job("linux-x64-gnu shard 3/4", 1, Ended::Success),
        job("linux-x64-gnu shard 4/4", 1, Ended::Success),
        job("linux-x64-gnu features-audit", 1, Ended::Success),
        job("linux-x64-gnu python 3.11", 1, Ended::Success),
        job("linux-x64-gnu python 3.12", 1, Ended::Success),
        job("linux-x64-gnu python 3.13", 1, Ended::Success),
        job("linux-x64-gnu python 3.14", 1, Ended::Success),
        job("linux-x64-gnu python 3.14t", 1, Ended::Success),
    ])]
    #[case::missing_python_line(vec![
        job("linux-x64-gnu build tests", 1, Ended::Success),
        job("linux-x64-gnu build bins", 1, Ended::Success),
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
        job("linux-x64-gnu shard 2/4", 1, Ended::Success),
        job("linux-x64-gnu shard 3/4", 1, Ended::Success),
        job("linux-x64-gnu shard 4/4", 1, Ended::Success),
        job("linux-x64-gnu features-audit", 1, Ended::Success),
        job("linux-x64-gnu python 3.11", 1, Ended::Success),
        job("linux-x64-gnu python 3.12", 1, Ended::Success),
        job("linux-x64-gnu python 3.14", 1, Ended::Success),
        job("linux-x64-gnu python 3.14t", 1, Ended::Success),
        job("linux-x64-gnu rss", 1, Ended::Success),
    ])]
    #[case::skipped_unexpanded_python_job_id(vec![
        job("linux-x64-gnu build tests", 1, Ended::Success),
        job("linux-x64-gnu build bins", 1, Ended::Success),
        job("linux-x64-gnu shard 1/4", 1, Ended::Success),
        job("linux-x64-gnu shard 2/4", 1, Ended::Success),
        job("linux-x64-gnu shard 3/4", 1, Ended::Success),
        job("linux-x64-gnu shard 4/4", 1, Ended::Success),
        job("linux-x64-gnu features-audit", 1, Ended::Success),
        job("linux-x64-gnu-python", 1, Ended::NotRun),
        job("linux-x64-gnu rss", 1, Ended::Success),
    ])]
    fn sharded_cell_fails_closed_when_any_shard_or_split_job_is_missing_skipped_or_failed(
        #[case] jobs: Vec<Job>,
    ) {
        assert_eq!(run_state(Cell::LinuxX64Gnu, &jobs), Some(State::Failed));
    }

    #[test]
    fn sharded_cell_turns_red_when_any_shard_has_a_failed_test_step() {
        let mut failed_shard = job("linux-x64-gnu shard 3/4", 1, Ended::Failure);
        failed_shard.failed_test_step = true;
        let jobs = vec![
            job("linux-x64-gnu shard 1/4", 1, Ended::Success),
            job("linux-x64-gnu shard 2/4", 1, Ended::Success),
            failed_shard,
            job("linux-x64-gnu shard 4/4", 1, Ended::Success),
        ];

        assert_eq!(run_state(Cell::LinuxX64Gnu, &jobs), Some(State::Red));
    }
}
