//! `xtask gate record` (ADR 0135): appends a step's result to the record of
//! the run on the planned head, for the units its plan ran, only on that
//! head with a clean tree. A failed step run per member records each crate
//! its JUnit files show passing in full green and its other members red
//! (`attribution`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use super::attribution::{Evidence, Judged, StressEvidence};
use super::docs_axe::{self, CachePolicy, SiteEntry, SweepRecordInput};
use super::plan::{Layer, Outcome, unit};
use super::runs::{self, Key};
use super::shadow;
use super::steps::{Form, Step};
use super::{Status, plan_list, plan_value};
use crate::affected::{self, WorkspaceMembers};
use crate::environment::Environment;
use crate::{git, output};

/// Arguments for `xtask gate close`: appends the signed run-closed marker to
/// the planned head's gate record once the run concludes cleanly (`R3`, `P19`).
#[derive(clap::Args)]
pub(crate) struct CloseArguments {
    #[arg(long)]
    records: PathBuf,
    /// The host's gate key, which signs the closed marker line; defaults to
    /// the host's key outside every worktree.
    #[arg(long)]
    key: Option<PathBuf>,
    /// The head the plan was made for: HEAD must still be it.
    #[arg(long)]
    head: String,
    /// Explicit 16-char lowercase hex host tag selecting the `(head, host_tag)`
    /// ledger slot instead of relying on `<head>.active` (`E3`).
    #[arg(long)]
    host_tag: Option<String>,
}

/// Appends the HMAC-SHA256-authenticated run-closed marker (`closed\tcomplete`)
/// to the planned head's ledger file after verifying HEAD is clean and the
/// existing ledger lines are validly signed (`R3`, owner decision `P19`).
pub(crate) fn close(arguments: &CloseArguments, environment: &Environment) -> Result<()> {
    let root = environment.root.as_path();
    let records = environment.path(&arguments.records);
    let key = super::resolve_key(environment, arguments.key.as_deref(), true)?;
    let id = runs::resolve_key(&records, &arguments.head, arguments.host_tag.as_deref())?;
    let plan_file = runs::plan_file_for(&records, &id);
    if !plan_file.is_file() {
        bail!("no plan for {}: run is not closed", arguments.head);
    }
    let checked_out = git::commit(root, "HEAD")?;
    let dirty_output = git::line(root, &["status", "--porcelain", "--untracked-files=all"])?;
    if checked_out != arguments.head || !dirty_output.is_empty() {
        std::fs::remove_file(&plan_file)
            .with_context(|| format!("removing {}", plan_file.display()))?;
        bail!(
            "the gate planned {} on a clean tree, but HEAD is {checked_out}{}: the run is not closed",
            arguments.head,
            dirty_worktree_detail(&dirty_output),
        );
    }
    // Fail closed if the record file is missing or any line was tampered with.
    let _existing = runs::read_keyed(&records, &id, &key)?;
    let line = runs::closed_line_keyed(&id, &key);
    output::append(&runs::file_for(&records, &id), &line)
}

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
    /// (`attribution`). Also carries Playwright JUnit XML proving all 32
    /// accessibility shards passed when recording `docs-site-axe`.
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
    /// Whole-site SHA-256 content key for `docs-site-axe` (`N3`, `#4340`).
    #[arg(long)]
    content_key: Option<String>,
    /// Built docs-site output directory when verifying or recording
    /// `docs-site-axe` (defaults to `target/docs-site/build`).
    #[arg(long)]
    docs_build_dir: Option<PathBuf>,
    /// Original commit of a reused content-keyed `docs-site-axe` pass.
    #[arg(long, requires_all = ["content_key", "reused_tree", "reused_at", "reused_by"])]
    reused_origin: Option<String>,
    /// Original commit tree of a reused content-keyed `docs-site-axe` pass.
    #[arg(long, requires = "reused_origin")]
    reused_tree: Option<String>,
    /// Original Unix timestamp of a reused content-keyed `docs-site-axe` pass.
    #[arg(long, requires = "reused_origin")]
    reused_at: Option<u64>,
    /// Original layer of a reused content-keyed `docs-site-axe` pass.
    #[arg(long, value_enum, requires = "reused_origin")]
    reused_by: Option<Layer>,
    /// Whether `--observe-t2` observation mode is active: forbids recording
    /// or reusing content-keyed `docs-site-axe` ledger entries.
    #[arg(long)]
    observe_t2: bool,
    /// Whether waived failure status is active: forbids recording or reusing
    /// content-keyed `docs-site-axe` ledger entries.
    #[arg(long)]
    waived: bool,
    /// Optional JSON array file of targeted `next` sitemap paths audited in an
    /// incremental `N4` accessibility run; when omitted on a fresh run, all 32
    /// shards and every `next` page must be proven in both themes.
    #[arg(long)]
    pages_file: Option<PathBuf>,
    /// Explicit 16-char lowercase hex host tag selecting the `(head, host_tag)`
    /// ledger slot instead of relying on `<head>.active` (`E3`).
    #[arg(long)]
    host_tag: Option<String>,
    /// Unix timestamps of Level 1 reused sub-blocks backing this step (`#4374`):
    /// clamps every passing unit's recorded `at` to `min(reused_at..., now)` so
    /// chained reuse can never outlive 24h `MAX_AGE`.
    #[arg(long = "reused-subblock-at")]
    reused_subblock_at: Vec<u64>,
    /// Per-member Level 1 reused sub-block timestamp (`<member>=<unix_secs>`,
    /// repeatable; `#4374`): clamps that member's recorded passing `at` to
    /// `min(reused_at..., now)`.
    #[arg(long = "member-reused-at", value_parser = parse_member_reused_at)]
    member_reused_at: Vec<(String, u64)>,
}

fn parse_member_reused_at(raw: &str) -> Result<(String, u64)> {
    let Some((member, ts_raw)) = raw.rsplit_once('=') else {
        bail!("invalid --member-reused-at {raw:?}: expected `<member>=<unix_secs>`");
    };
    let member = member.trim();
    anyhow::ensure!(
        !member.is_empty(),
        "invalid --member-reused-at {raw:?}: member name must not be empty"
    );
    let ts: u64 = ts_raw
        .trim()
        .parse()
        .with_context(|| format!("parsing timestamp in --member-reused-at {raw:?}"))?;
    Ok((member.to_owned(), ts))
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
        content_key,
        docs_build_dir,
        reused_origin,
        reused_tree,
        reused_at,
        reused_by,
        observe_t2,
        waived,
        pages_file,
        host_tag,
        reused_subblock_at,
        member_reused_at,
    } = arguments;
    let key = super::resolve_key(environment, key.as_deref(), true)?;
    let Some(step) = Step::from_name(&step) else {
        bail!("no gate step is named {step}");
    };
    let (resolved_junit, has_non_rust_junit_failure, unhalted_non_test_failure) =
        collect_evidence_junit(environment, &junit, &evidence_dirs, step, status, halted)?;
    let resolved_docs_build = docs_build_dir.map_or_else(
        || root.join(docs_axe::DEFAULT_BUILD_DIR),
        |path| environment.path(&path),
    );
    let resolved_pages_file = pages_file.map(|path| environment.path(&path));
    // The step's crates are read only for a result they can change.
    let evidence = build_failure_evidence(
        environment,
        step,
        status,
        &resolved_junit,
        selection,
        red_commands,
        started,
        halted,
        has_non_rust_junit_failure,
    )?;
    let reused = reused_origin.map(|origin| ReusedDocsAxe {
        origin,
        tree: reused_tree.expect("invariant: clap requires --reused-tree with --reused-origin"),
        at: reused_at.expect("invariant: clap requires --reused-at with --reused-origin"),
        by: reused_by.expect("invariant: clap requires --reused-by with --reused-origin"),
    });
    let mut member_reused_map: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for (member, ts) in member_reused_at {
        member_reused_map.entry(member).or_default().push(ts);
    }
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
            docs_axe: DocsAxeEvidence {
                content_key,
                build_dir: resolved_docs_build,
                junit: resolved_junit,
                pages_file: resolved_pages_file,
                reused,
                observe_t2,
                waived,
            },
            reused_subblock_at,
            member_reused_at: member_reused_map,
        },
    )
}

/// Builds per-member failure/waiver attribution evidence when a per-member
/// step did not pass cleanly.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper bundling attribution evidence CLI arguments for record::run"
)]
fn build_failure_evidence(
    environment: &Environment,
    step: Step,
    status: Status,
    resolved_junit: &[PathBuf],
    selection: Option<PathBuf>,
    red_commands: Option<PathBuf>,
    started: Option<u64>,
    halted: bool,
    has_non_rust_junit_failure: bool,
) -> Result<Option<Evidence>> {
    if !matches!(status, Status::Fail | Status::Waived)
        || !step.per_member()
        || (resolved_junit.is_empty() && selection.is_none())
    {
        return Ok(None);
    }
    let root = environment.root.as_path();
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
    Ok(Some(Evidence {
        junit: resolved_junit.to_vec(),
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
    }))
}

/// Metadata for a reused content-keyed `docs-site-axe` pass.
struct ReusedDocsAxe {
    origin: String,
    tree: String,
    at: u64,
    by: Layer,
}

/// Content-keyed recording evidence and guards for `Step::DocsSiteAxe`.
struct DocsAxeEvidence {
    content_key: Option<String>,
    build_dir: PathBuf,
    junit: Vec<PathBuf>,
    pages_file: Option<PathBuf>,
    reused: Option<ReusedDocsAxe>,
    observe_t2: bool,
    waived: bool,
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
                .and_then(|text| crate::junit::test_case_outcomes(runner, &text).ok())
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

/// Resolves one member's recorded status under `Pass`, `Fail`, `Waived`, or
/// `NotRun` per-member attribution (`E7`, `R3`).
fn member_status(member: &str, judged: &Judged, recorded: &Recorded) -> Status {
    match recorded.status {
        Status::Pass => Status::Pass,
        Status::NotRun => Status::NotRun,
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
    /// Content-keyed recording parameters for `Step::DocsSiteAxe`.
    docs_axe: DocsAxeEvidence,
    /// Step-wide Level 1 reused sub-block timestamps for `clamp_reused_at`.
    reused_subblock_at: Vec<u64>,
    /// Per-member Level 1 reused sub-block timestamps for `clamp_reused_at`.
    member_reused_at: BTreeMap<String, Vec<u64>>,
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

fn verify_clean_planned_head(root: &Path, plan_file: &Path, head: &str, step: Step) -> Result<()> {
    let checked_out = git::commit(root, "HEAD")?;
    let dirty_output = git::line(root, &["status", "--porcelain", "--untracked-files=all"])?;
    if checked_out != head || !dirty_output.is_empty() {
        std::fs::remove_file(plan_file)
            .with_context(|| format!("removing {}", plan_file.display()))?;
        bail!(
            "the gate planned {head} on a clean tree, but HEAD is {checked_out}{}: {} is not recorded, and nothing more of this run is",
            dirty_worktree_detail(&dirty_output),
            step.name()
        );
    }
    Ok(())
}

fn read_plan_scope(
    plan: &str,
    plan_file: &Path,
    step: Step,
    action: &str,
    status: Status,
) -> Result<Option<(String, u64)>> {
    if status != Status::Pass || !matches!(step, Step::CrossCompile | Step::Lint) || action != "run"
    {
        return Ok(None);
    }
    let Ok(ancestor) = plan_value(plan, &format!("{}.scope.ancestor", step.name())) else {
        return Ok(None);
    };
    anyhow::ensure!(
        super::plan::is_valid_commit_sha(ancestor),
        "invalid scoped ancestor {ancestor:?} in plan for {}",
        step.name()
    );
    let ancestor_at: u64 = plan_value(plan, &format!("{}.scope.ancestor_at", step.name()))
        .with_context(|| format!("reading {}", plan_file.display()))?
        .parse()
        .with_context(|| format!("parsing {}.scope.ancestor_at", step.name()))?;
    Ok(Some((ancestor.to_owned(), ancestor_at)))
}

#[derive(Clone, Copy)]
struct RunStamp<'a> {
    head: &'a str,
    tree: &'a str,
    now: u64,
    by: Layer,
}

#[derive(Clone, Copy)]
struct ReusedSubblocks<'a> {
    step: &'a [u64],
    by_member: &'a BTreeMap<String, Vec<u64>>,
}

#[derive(Clone, Copy)]
struct HostClock<'a> {
    host: &'a str,
    now: u64,
}

fn build_unit_outcome(
    stamp: RunStamp<'_>,
    earned: &BTreeMap<String, super::plan::EarnedPasses>,
    scoped: Option<&(String, u64)>,
    reused_subblocks: ReusedSubblocks<'_>,
    member: Option<&str>,
    unit_status: Status,
) -> Outcome {
    let RunStamp {
        head,
        tree,
        now,
        by,
    } = stamp;
    // A green result that counted earlier passes is as old as they are.
    let counted = member
        .and_then(|member| earned.get(member))
        .filter(|_| unit_status.is_pass());
    // A scoped pass inherits its backing ancestor's timestamp (clamped to
    // `now`) so chained scoped runs can never launder past `MAX_AGE`.
    let scoped_pass = scoped.filter(|_| member.is_none() && unit_status.is_pass());
    let base_at = if let Some(passes) = counted {
        passes.at
    } else if let Some((_, ancestor_at)) = scoped_pass {
        (*ancestor_at).min(now)
    } else {
        now
    };
    let at = if unit_status.is_pass() {
        let ReusedSubblocks {
            step: step_reused,
            by_member: member_reused,
        } = reused_subblocks;
        let mut reused_ats: Vec<u64> = step_reused.to_vec();
        if let Some(m) = member {
            if let Some(exact) = member_reused.get(m) {
                reused_ats.extend_from_slice(exact);
            }
            let bare = affected::strip_runner_prefix(m);
            if bare != m
                && let Some(stripped) = member_reused.get(bare)
            {
                reused_ats.extend_from_slice(stripped);
            }
        }
        super::subblock_cache::clamp_reused_at(reused_ats, base_at)
    } else {
        base_at
    };
    Outcome {
        status: unit_status,
        origin: head.to_owned(),
        tree: tree.to_owned(),
        at,
        by,
        earned_on: counted.map(|passes| passes.origin.clone()),
        content_key: None,
        scoped_from: scoped_pass.map(|(ancestor, _)| ancestor.clone()),
    }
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
        evidence,
        ..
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
    verify_clean_planned_head(root, &plan_file, head, *step)?;
    let value = |key: &str| {
        plan_value(&plan, key).with_context(|| format!("reading {}", plan_file.display()))
    };
    let action = value(&format!("{}.action", step.name()))?;
    let scoped = read_plan_scope(&plan, &plan_file, *step, action, *status)?;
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
    let stamp = RunStamp {
        head,
        tree: &tree,
        now: *now,
        by: *by,
    };
    let (text, recorded_units) = render_step_records(
        root,
        records,
        key,
        &id,
        stamp,
        recorded,
        &RecordStepContext {
            members: &members,
            judged: &judged,
            earned: &earned,
            scoped: scoped.as_ref(),
        },
    )?;
    output::append(&runs::file_for(records, &id), &text)?;
    if step.counts_passes() {
        let started = evidence.as_ref().and_then(|evidence| evidence.started);
        let kept = runs::add_earned(&earned, judged.clean, head, started.unwrap_or(*now));
        runs::write_earned_for(records, &id, &kept)?;
    }
    shadow::record_step_telemetry_best_effort(records, &id, *now, *step, &recorded_units);
    Ok(())
}

struct RecordStepContext<'a> {
    members: &'a [String],
    judged: &'a Judged,
    earned: &'a BTreeMap<String, super::plan::EarnedPasses>,
    scoped: Option<&'a (String, u64)>,
}

fn render_step_records(
    root: &Path,
    records: &Path,
    key: &Key,
    id: &runs::RecordKey,
    stamp: RunStamp<'_>,
    recorded: &Recorded,
    ctx: &RecordStepContext<'_>,
) -> Result<(String, Vec<(String, Status)>)> {
    let outcome = |member: Option<&str>, unit_status: Status| {
        build_unit_outcome(
            stamp,
            ctx.earned,
            ctx.scoped,
            ReusedSubblocks {
                step: recorded.reused_subblock_at.as_slice(),
                by_member: &recorded.member_reused_at,
            },
            member,
            unit_status,
        )
    };
    let mut recorded_units: Vec<(String, Status)> = Vec::new();
    let text: String = if recorded.step == Step::DocsSiteAxe && recorded.status == Status::Pass {
        recorded_units.push((unit(Step::DocsSiteAxe, None), Status::Pass));
        record_docs_site_axe(root, records, key, id, stamp, &recorded.docs_axe)?
    } else if recorded.step.per_member() {
        ctx.members
            .iter()
            .map(|member| {
                let unit_status = member_status(member, ctx.judged, recorded);
                let unit_name = unit(recorded.step, Some(member));
                recorded_units.push((unit_name.clone(), unit_status));
                runs::line_keyed(
                    id,
                    &unit_name,
                    &outcome(Some(member.as_str()), unit_status),
                    key,
                )
            })
            .collect()
    } else {
        let unit_status = if recorded.status == Status::Waived
            && (recorded.unhalted_non_test_failure || recorded.halted)
        {
            Status::Fail
        } else {
            recorded.status
        };
        let unit_name = unit(recorded.step, None);
        recorded_units.push((unit_name.clone(), unit_status));
        runs::line_keyed(id, &unit_name, &outcome(None, unit_status), key)
    };
    Ok((text, recorded_units))
}

/// Validates fail-closed guards and renders the signed `docs-site-axe` record
/// line: verifies full-sitemap coverage on reuse, records per-page signed
/// entries on incremental sweeps (proving full sitemap coverage afterward),
/// and records both per-page and whole-site signed entries on full 32-shard
/// sweeps (`N3` + `N4`).
fn record_docs_site_axe(
    root: &Path,
    records: &Path,
    key: &Key,
    id: &runs::RecordKey,
    stamp: RunStamp<'_>,
    docs_axe: &DocsAxeEvidence,
) -> Result<String> {
    let RunStamp {
        head,
        tree,
        now,
        by,
    } = stamp;
    let quarantined = docs_axe::has_quarantined_docs_axe(root)?;
    let policy = CachePolicy::from_flags(
        Form::T2,
        by,
        (false, false),
        (docs_axe.observe_t2, docs_axe.waived),
        quarantined,
    );
    policy.check_recordable()?;
    let existing_record = runs::read_keyed(records, id, key)?;
    if let Some(reused) = &docs_axe.reused {
        return record_reused_docs_site_axe(
            root,
            records,
            key,
            id,
            HostClock {
                host: &existing_record.host,
                now,
            },
            docs_axe,
            reused,
        );
    }

    let sweep = docs_axe::record_sweep(&SweepRecordInput {
        root,
        records,
        build_dir: &docs_axe.build_dir,
        key,
        host: &existing_record.host,
        origin: head,
        tree,
        at: now,
        by,
        expected_content_key: docs_axe.content_key.as_deref(),
        pages_file: docs_axe.pages_file.as_deref(),
        junit: &docs_axe.junit,
    })?;

    // Fail closed unless freshly audited pages + unexpired cached entries cover
    // 100% of the built `next` sitemap.
    let coverage = docs_axe::verify_full_sitemap_coverage(
        records,
        key,
        &sweep.page_keys,
        &sweep.content_key,
        &existing_record.host,
        now,
        None,
    )?;
    let effective_at = coverage.oldest_at.min(now);
    if !sweep.full_sweep {
        // Persist a signed whole-site entry with `at = effective_at` so offline
        // `xtask gate verify` (when `sitemap.xml` is absent in a clean worktree)
        // succeeds while preserving the oldest constituent page pass's 24h expiry.
        let entry = SiteEntry {
            content_key: sweep.content_key.clone(),
            host: existing_record.host.clone(),
            origin: head.to_owned(),
            tree: tree.to_owned(),
            at: effective_at,
            by,
        };
        docs_axe::append_site_entry(records, &entry, key)?;
    }
    let fresh_outcome = Outcome {
        status: Status::Pass,
        origin: head.to_owned(),
        tree: tree.to_owned(),
        at: effective_at,
        by,
        earned_on: None,
        content_key: Some(sweep.content_key),
        scoped_from: None,
    };
    Ok(runs::line_keyed(
        id,
        &unit(Step::DocsSiteAxe, None),
        &fresh_outcome,
        key,
    ))
}

fn record_reused_docs_site_axe(
    root: &Path,
    records: &Path,
    key: &Key,
    id: &runs::RecordKey,
    host_clock: HostClock<'_>,
    docs_axe: &DocsAxeEvidence,
    reused: &ReusedDocsAxe,
) -> Result<String> {
    let HostClock { host, now } = host_clock;
    let content_key = docs_axe
        .content_key
        .as_deref()
        .context("--reused-origin requires --content-key")?;
    let recorded_at = if docs_axe.build_dir.join("sitemap.xml").is_file() {
        let actual_key = docs_axe::compute_content_key(root, &docs_axe.build_dir)?;
        anyhow::ensure!(
            actual_key == content_key,
            "reused docs-site-axe content key {content_key} does not match built site {actual_key}"
        );
        let page_keys = docs_axe::compute_page_keys(root, &docs_axe.build_dir)?;
        let coverage = docs_axe::verify_full_sitemap_coverage(
            records,
            key,
            &page_keys,
            content_key,
            host,
            now,
            None,
        )?;
        let effective_at = coverage.oldest_at.min(reused.at);
        // Ensure a signed whole-site entry exists (e.g., after a `pages`-mode
        // zero-miss reuse with no prior `SiteEntry`) so offline `gate verify`
        // succeeds when `sitemap.xml` is absent while preserving expiry.
        let entry = SiteEntry {
            content_key: content_key.to_owned(),
            host: host.to_owned(),
            origin: reused.origin.clone(),
            tree: reused.tree.clone(),
            at: effective_at,
            by: reused.by,
        };
        docs_axe::append_site_entry(records, &entry, key)?;
        effective_at
    } else {
        let expected = SiteEntry {
            content_key: content_key.to_owned(),
            host: host.to_owned(),
            origin: reused.origin.clone(),
            tree: reused.tree.clone(),
            at: reused.at,
            by: reused.by,
        };
        docs_axe::verify_signed_entry(records, key, &expected, now)?;
        reused.at
    };
    let reused_outcome = Outcome {
        status: Status::Pass,
        origin: reused.origin.clone(),
        tree: reused.tree.clone(),
        at: recorded_at,
        by: reused.by,
        earned_on: None,
        content_key: Some(content_key.to_owned()),
        scoped_from: None,
    };
    Ok(runs::line_keyed(
        id,
        &unit(Step::DocsSiteAxe, None),
        &reused_outcome,
        key,
    ))
}
