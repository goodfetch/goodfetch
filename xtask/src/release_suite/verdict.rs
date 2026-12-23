//! A commit's Release suite verdict while the repository is private (ADRs
//! 0064 and 0108): it passes when every cell of the private-period matrix is
//! green on it, from one or more dispatches. A cell is green when the
//! latest attempt that ran it passed; a failed test step in any attempt
//! leaves it red for good, since a test is never retried.

use std::collections::BTreeMap;

use anyhow::Result;

use super::cells::Cell;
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
/// owned job succeeded. A skipped/cancelled test, `ASan`, docs-site, perf, or
/// build job never turns a partial run green.
fn run_state(cell: Cell, jobs: &[Job]) -> Option<State> {
    let owned: Vec<&Job> = jobs.iter().filter(|job| cell.owns_job(&job.name)).collect();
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
    let has_primary = latest
        .iter()
        .any(|job| cell.is_primary_test_job(&job.name) && job.ended == Ended::Success);
    Some(if latest.iter().any(|job| job.ended == Ended::Pending) {
        State::Pending
    } else if has_primary && latest.iter().all(|job| job.ended == Ended::Success) {
        State::Green
    } else {
        State::Failed
    })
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
    #[case::cancelled_before_start_perf_shard_of_seven(
        Cell::LinuxX64Gnu,
        vec![
            job("linux-x64-gnu build", 1, Ended::Success),
            job("linux-x64-gnu", 1, Ended::Success),
            job("linux-x64-gnu asan", 1, Ended::Success),
            job("linux-x64-gnu perf 1/7", 1, Ended::Success),
            job("linux-x64-gnu perf 2/7", 1, Ended::Success),
            job("linux-x64-gnu perf 3/7", 1, Ended::Success),
            job("linux-x64-gnu perf 4/7", 1, Ended::NotRun),
            job("linux-x64-gnu perf 5/7", 1, Ended::Success),
            job("linux-x64-gnu perf 6/7", 1, Ended::Success),
            job("linux-x64-gnu perf 7/7", 1, Ended::Success),
        ],
    )]
    fn skipped_or_cancelled_owned_job_never_produces_green(
        #[case] cell: Cell,
        #[case] jobs: Vec<Job>,
    ) {
        assert_eq!(run_state(cell, &jobs), Some(State::Failed));
    }

    #[test]
    fn all_seven_perf_shards_passing_produces_green() {
        let mut jobs = vec![
            job("linux-arm64-gnu build", 1, Ended::Success),
            job("linux-arm64-gnu", 1, Ended::Success),
        ];
        for shard in 1..=7 {
            jobs.push(job(
                &format!("linux-arm64-gnu perf {shard}/7"),
                1,
                Ended::Success,
            ));
        }

        assert_eq!(run_state(Cell::LinuxArm64Gnu, &jobs), Some(State::Green));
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
}
