//! `xtask gate record` (ADR 0135): appends a step's result to the record of
//! the run on the planned head, for the units its plan ran, only on that
//! head with a clean tree. A failed step run per member records each crate
//! its JUnit files show passing in full green and its other members red
//! (`attribution`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use super::attribution::{Evidence, Judged, StressEvidence};
use super::plan::{Layer, Outcome, unit};
use super::runs::{self, Key};
use super::steps::Step;
use super::{Status, plan_list, plan_value};
use crate::affected::{self, WorkspaceMembers};
use crate::environment::Environment;
use crate::{git, output};

#[derive(clap::Args)]
pub(crate) struct Arguments {
    #[arg(long)]
    records: PathBuf,
    /// The host's gate key, which signs every record line; defaults to the
    /// host's key outside every worktree.
    #[arg(long)]
    key: Option<PathBuf>,
    /// The head the plan was made for: HEAD must still be it.
    #[arg(long)]
    head: String,
    /// The layer that ran the step, which its result names.
    #[arg(long, value_enum)]
    by: Layer,
    /// Now, in seconds since the Unix epoch.
    #[arg(long)]
    now: u64,
    /// The step, by its name in the plan.
    #[arg(long)]
    step: String,
    #[arg(long, value_enum)]
    status: Status,
    /// A failed step run per member's nextest JUnit file, or a folder
    /// of its `nextest*.xml` files, repeatable: each crate that passed
    /// in full by them records green, its other members red
    /// (`attribution`). Without it every member of a failed step is red.
    #[arg(long)]
    junit: Vec<PathBuf>,
    /// Immutable per-invocation evidence directories containing `manifest.json` (`E1`).
    #[arg(long = "evidence-dir")]
    evidence_dirs: Vec<PathBuf>,
    /// The stress run's selection, its `<count>\t<runner>\t<test ID>`
    /// lines: a crate passed in full when each of its selected nextest
    /// tests passed its count of times in the `--junit` files.
    #[arg(long, requires_all = ["red_commands", "started"])]
    selection: Option<PathBuf>,
    /// The stress run's `<runner>\t<status>` lines, one a command that
    /// went red; with `--selection`. A red run the `--junit` files do not
    /// account for leaves no earned passes.
    #[arg(long, requires = "selection")]
    red_commands: Option<PathBuf>,
    /// When the stress run began, in seconds since the Unix epoch; with
    /// `--selection`. The passes it gives age from here, which is no later
    /// than the first of them.
    #[arg(long, requires = "selection")]
    started: Option<u64>,
    /// The step was halted early by the `t2-integration` circuit breaker
    /// (#4202): only crates that actually appeared passing in `--junit` are
    /// recorded green; unrun crates remain red.
    #[arg(long)]
    halted: bool,
    /// Explicit 16-char lowercase hex host tag selecting the `(head, host_tag)`
    /// ledger slot instead of relying on `<head>.active` (`E3`).
    #[arg(long)]
    host_tag: Option<String>,
}

pub(crate) fn run(arguments: Arguments, environment: &Environment) -> Result<()> {
    let root = environment.root.as_path();
    let Arguments {
        records,
        key,
        head,
        by,
        now,
        step,
        status,
        junit,
        evidence_dirs,
        selection,
        red_commands,
        started,
        halted,
        host_tag,
    } = arguments;
    let key = super::resolve_key(environment, key.as_deref(), true)?;
    let Some(step) = Step::from_name(&step) else {
        bail!("no gate step is named {step}");
    };
    let (resolved_junit, has_non_rust_junit_failure, unhalted_non_test_failure) =
        collect_evidence_junit(environment, &junit, &evidence_dirs, step, status, halted)?;
    // The step's crates are read only for a result they can change.
    let evidence = if matches!(status, Status::Fail | Status::Waived)
        && step.per_member()
        && (!resolved_junit.is_empty() || selection.is_some())
    {
        let members = WorkspaceMembers::read(&environment.cargo, root)?;
        let crates = members
            .all()
            .filter(|(_, kind)| *kind == affected::Kind::Crate)
            .map(|(name, _)| name)
            .collect();
        // The Pre-merge suite judges unreferenced insta snapshots,
        // which cargo-insta does only once every test passed.
        let unjudged = if step == Step::PreMerge {
            snapshot_holders(root, &members)?
        } else {
            BTreeSet::new()
        };
        Some(Evidence {
            junit: resolved_junit,
            stress: selection
                .zip(red_commands)
                .map(|(selection, red_commands)| StressEvidence {
                    selection: environment.path(&selection),
                    red_commands: environment.path(&red_commands),
                }),
            started,
            crates,
            unjudged,
            halted,
            allow_empty_nextest_failures: status == Status::Waived && has_non_rust_junit_failure,
        })
    } else {
        None
    };
    record_run(
        root,
        &environment.path(&records),
        &key,
        &Recorded {
            head,
            host_tag,
            by,
            now,
            step,
            status,
            halted,
            unhalted_non_test_failure,
            evidence,
        },
    )
}

/// Resolves nextest JUnit inputs and detects non-Rust JUnit failures or
/// unhalted non-test failures from `--junit` and `--evidence-dir` arguments.
fn collect_evidence_junit(
    environment: &Environment,
    junit: &[PathBuf],
    evidence_dirs: &[PathBuf],
    step: Step,
    status: Status,
    halted: bool,
) -> Result<(Vec<PathBuf>, bool, bool)> {
    let mut resolved_junit: Vec<PathBuf> =
        junit.iter().map(|path| environment.path(path)).collect();
    let mut non_rust_junit: Vec<(String, PathBuf)> = Vec::new();
    let mut unhalted_non_test_failure = false;
    for dir in evidence_dirs {
        let resolved_dir = environment.path(dir);
        let manifest = crate::junit::manifest::read_manifest(&resolved_dir)?;
        if !manifest.non_test_failures.is_empty() {
            if halted {
                continue;
            }
            unhalted_non_test_failure = true;
            continue;
        }
        resolved_junit.extend(crate::junit::manifest::resolved_nextest_junit_paths(
            &resolved_dir,
            &manifest,
        )?);
        for runner in &manifest.runners {
            if runner.runner != "nextest" {
                for rel in &runner.junit_paths {
                    non_rust_junit.push((runner.runner.clone(), resolved_dir.join(rel)));
                }
            }
        }
    }
    if unhalted_non_test_failure {
        resolved_junit.clear();
        non_rust_junit.clear();
    }
    resolved_junit.sort();
    resolved_junit.dedup();
    let has_non_rust_junit_failure = status == Status::Waived
        && step.per_member()
        && non_rust_junit.iter().any(|(runner, path)| {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|text| crate::junit::test_cases(runner, &text).ok())
                .is_some_and(|cases| {
                    cases
                        .iter()
                        .any(|case| case.ending == crate::junit::Ending::Failed)
                })
        });
    Ok((
        resolved_junit,
        has_non_rust_junit_failure,
        unhalted_non_test_failure,
    ))
}

/// Resolves one member's recorded status under `Pass`, `Fail`, or `Waived`
/// per-member attribution (`E7`).
fn member_status(member: &str, judged: &Judged, recorded: &Recorded) -> Status {
    match recorded.status {
        Status::Pass => Status::Pass,
        Status::Fail => {
            if judged.passed.contains(member) {
                Status::Pass
            } else {
                Status::Fail
            }
        }
        Status::Waived => {
            if recorded.unhalted_non_test_failure {
                Status::Fail
            } else if let Some(ev) = &recorded.evidence {
                if !judged.accounted {
                    Status::Fail
                } else if ev.crates.contains(member) {
                    if judged.passed.contains(member) {
                        Status::Pass
                    } else if judged.failed.contains(member) {
                        Status::Waived
                    } else {
                        Status::Fail
                    }
                } else if recorded.halted {
                    Status::Fail
                } else {
                    Status::Waived
                }
            } else if recorded.halted {
                Status::Fail
            } else {
                Status::Waived
            }
        }
    }
}

/// A step's result, for the head its plan was made for.
struct Recorded {
    head: String,
    host_tag: Option<String>,
    by: Layer,
    now: u64,
    step: Step,
    status: Status,
    halted: bool,
    unhalted_non_test_failure: bool,
    /// What a failed or waived step run per member's crates are judged by.
    evidence: Option<Evidence>,
}

/// The crates whose folders hold a committed insta snapshot (`.snap`).
fn snapshot_holders(root: &Path, members: &WorkspaceMembers) -> Result<BTreeSet<String>> {
    let crates: BTreeSet<String> = members
        .all()
        .filter(|(_, kind)| *kind == affected::Kind::Crate)
        .map(|(name, _)| name)
        .collect();
    Ok(git::line(root, &["ls-files", "--", "*.snap"])?
        .lines()
        .filter_map(|path| members.owner(path))
        .filter(|owner| crates.contains(owner))
        .collect())
}

fn dirty_worktree_detail(porcelain: &str) -> String {
    if porcelain.is_empty() {
        return String::new();
    }
    let paths = porcelain
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    format!(" with uncommitted changes ({paths})")
}

/// Appends a step's result to the record of the run on the planned head,
/// for the units its plan ran. HEAD must still be that head and the tree
/// clean, else the result holds for another tree: the plan is dropped, so
/// nothing more is recorded, and the step fails.
fn record_run(root: &Path, records: &Path, key: &Key, recorded: &Recorded) -> Result<()> {
    let Recorded {
        head,
        host_tag,
        by,
        now,
        step,
        status,
        halted,
        unhalted_non_test_failure,
        evidence,
    } = recorded;
    let id = runs::resolve_key(records, head, host_tag.as_deref())?;
    let plan_file = runs::plan_file_for(records, &id);
    let Ok(plan) = std::fs::read_to_string(&plan_file) else {
        output::error(&format!(
            "Gate: no plan for {head}, so {} is not recorded",
            step.name()
        ));
        return Ok(());
    };
    let checked_out = git::commit(root, "HEAD")?;
    let dirty_output = git::line(root, &["status", "--porcelain", "--untracked-files=all"])?;
    if &checked_out != head || !dirty_output.is_empty() {
        std::fs::remove_file(&plan_file)
            .with_context(|| format!("removing {}", plan_file.display()))?;
        bail!(
            "the gate planned {head} on a clean tree, but HEAD is {checked_out}{}: {} is not recorded, and nothing more of this run is",
            dirty_worktree_detail(&dirty_output),
            step.name()
        );
    }
    let value = |key: &str| {
        plan_value(&plan, key).with_context(|| format!("reading {}", plan_file.display()))
    };
    let action = value(&format!("{}.action", step.name()))?;
    let members = if step.per_member() {
        match action {
            "run" => plan_list(value("members")?),
            "part" => plan_list(value(&format!("{}.members", step.name()))?),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let judged = match evidence {
        Some(evidence) if matches!(*status, Status::Fail | Status::Waived) => {
            evidence.judge(*step, &members)
        }
        _ => Judged::default(),
    };
    let earned = if step.counts_passes() {
        let kept = plan_list(value(&format!("{}.earned", step.name()))?);
        runs::earned_the_plan_kept_for(records, &id, &kept)
            .with_context(|| format!("{} is not recorded", step.name()))?
    } else {
        BTreeMap::new()
    };
    let tree = git::line(root, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    let outcome = |member: Option<&str>, unit_status: Status| {
        // A green result that counted earlier passes is as old as they are.
        let counted = member
            .and_then(|member| earned.get(member))
            .filter(|_| unit_status.is_pass());
        Outcome {
            status: unit_status,
            origin: head.clone(),
            tree: tree.clone(),
            at: counted.map_or(*now, |passes| passes.at),
            by: *by,
            earned_on: counted.map(|passes| passes.origin.clone()),
        }
    };
    let text: String = if step.per_member() {
        members
            .iter()
            .map(|member| {
                let unit_status = member_status(member, &judged, recorded);
                runs::line_keyed(
                    &id,
                    &unit(*step, Some(member)),
                    &outcome(Some(member.as_str()), unit_status),
                    key,
                )
            })
            .collect()
    } else {
        let unit_status = if *status == Status::Waived && (*unhalted_non_test_failure || *halted) {
            Status::Fail
        } else {
            *status
        };
        runs::line_keyed(&id, &unit(*step, None), &outcome(None, unit_status), key)
    };
    output::append(&runs::file_for(records, &id), &text)?;
    if step.counts_passes() {
        let started = evidence.as_ref().and_then(|evidence| evidence.started);
        let kept = runs::add_earned(&earned, judged.clean, head, started.unwrap_or(*now));
        runs::write_earned_for(records, &id, &kept)?;
    }
    Ok(())
}
