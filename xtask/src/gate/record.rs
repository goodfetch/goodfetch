//! `xtask gate record` (ADR 0135): appends a step's result to the record of
//! the run on the planned head, for the units its plan ran, only on that
//! head with a clean tree. A failed step run per member records each crate
//! its JUnit files show passing in full green and its other members red
//! (`attribution`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use super::attribution::{Evidence, Judged, StressEvidence};
use super::docs_axe::{self, CachePolicy, PageEntry, SiteEntry};
use super::plan::{Layer, Outcome, unit};
use super::runs::{self, Key};
use super::steps::{Form, Step};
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
    /// (`attribution`). Also carries Playwright JUnit XML proving all 32
    /// accessibility shards passed when recording `docs-site-axe`.
    #[arg(long)]
    junit: Vec<PathBuf>,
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
    } = arguments;
    let key = super::resolve_key(environment, key.as_deref(), true)?;
    let Some(step) = Step::from_name(&step) else {
        bail!("no gate step is named {step}");
    };
    let resolved_junit: Vec<PathBuf> = junit.iter().map(|path| environment.path(path)).collect();
    let resolved_docs_build = docs_build_dir.map_or_else(
        || root.join(docs_axe::DEFAULT_BUILD_DIR),
        |path| environment.path(&path),
    );
    let resolved_pages_file = pages_file.map(|path| environment.path(&path));
    // The step's crates are read only for a result they can change.
    let evidence = if status == Status::Fail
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
            junit: resolved_junit.clone(),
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
        })
    } else {
        None
    };
    let reused = reused_origin.map(|origin| ReusedDocsAxe {
        origin,
        tree: reused_tree.expect("invariant: clap requires --reused-tree with --reused-origin"),
        at: reused_at.expect("invariant: clap requires --reused-at with --reused-origin"),
        by: reused_by.expect("invariant: clap requires --reused-by with --reused-origin"),
    });
    record_run(
        root,
        &environment.path(&records),
        &key,
        &Recorded {
            head,
            by,
            now,
            step,
            status,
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
        },
    )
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

/// A step's result, for the head its plan was made for.
struct Recorded {
    head: String,
    by: Layer,
    now: u64,
    step: Step,
    status: Status,
    /// What a failed step run per member's crates are judged by.
    evidence: Option<Evidence>,
    /// Content-keyed recording parameters for `Step::DocsSiteAxe`.
    docs_axe: DocsAxeEvidence,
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

/// Appends a step's result to the record of the run on the planned head,
/// for the units its plan ran. HEAD must still be that head and the tree
/// clean, else the result holds for another tree: the plan is dropped, so
/// nothing more is recorded, and the step fails.
fn record_run(root: &Path, records: &Path, key: &Key, recorded: &Recorded) -> Result<()> {
    let Recorded {
        head,
        by,
        now,
        step,
        status,
        evidence,
        docs_axe,
    } = recorded;
    let plan_file = runs::plan_file(records, head);
    let Ok(plan) = std::fs::read_to_string(&plan_file) else {
        output::error(&format!(
            "Gate: no plan for {head}, so {} is not recorded",
            step.name()
        ));
        return Ok(());
    };
    let checked_out = git::commit(root, "HEAD")?;
    let dirty = !git::line(root, &["status", "--porcelain"])?.is_empty();
    if &checked_out != head || dirty {
        return fail_mismatched_head(&plan_file, head, &checked_out, dirty, *step);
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
        Some(evidence) if *status == Status::Fail => evidence.judge(*step, &members),
        _ => Judged::default(),
    };
    let earned = if step.counts_passes() {
        let kept = plan_list(value(&format!("{}.earned", step.name()))?);
        runs::earned_the_plan_kept(records, head, &kept)
            .with_context(|| format!("{} is not recorded", step.name()))?
    } else {
        BTreeMap::new()
    };
    let tree = git::line(root, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    let outcome = |member: Option<&str>, green: bool| {
        // A green result that counted earlier passes is as old as they are.
        let counted = member
            .and_then(|member| earned.get(member))
            .filter(|_| green);
        Outcome {
            green,
            origin: head.clone(),
            tree: tree.clone(),
            at: counted.map_or(*now, |passes| passes.at),
            by: *by,
            earned_on: counted.map(|passes| passes.origin.clone()),
            content_key: None,
        }
    };
    let text: String = if *step == Step::DocsSiteAxe
        && *status == Status::Pass
        && (docs_axe.reused.is_some()
            || docs_axe.content_key.is_some()
            || !docs_axe.junit.is_empty())
    {
        record_docs_site_axe(root, records, key, (head, &tree, *now, *by), docs_axe)?
    } else if step.per_member() {
        members
            .iter()
            .map(|member| {
                let green = *status == Status::Pass || judged.passed.contains(member);
                runs::line(
                    head,
                    &unit(*step, Some(member)),
                    &outcome(Some(member.as_str()), green),
                    key,
                )
            })
            .collect()
    } else {
        runs::line(
            head,
            &unit(*step, None),
            &outcome(None, *status == Status::Pass),
            key,
        )
    };
    output::append(&runs::file(records, head), &text)?;
    if step.counts_passes() {
        let started = evidence.as_ref().and_then(|evidence| evidence.started);
        let kept = runs::add_earned(&earned, judged.clean, head, started.unwrap_or(*now));
        runs::write_earned(records, head, &kept)?;
    }
    Ok(())
}

fn fail_mismatched_head(
    plan_file: &Path,
    head: &str,
    checked_out: &str,
    dirty: bool,
    step: Step,
) -> Result<()> {
    std::fs::remove_file(plan_file).with_context(|| format!("removing {}", plan_file.display()))?;
    bail!(
        "the gate planned {head} on a clean tree, but HEAD is {checked_out}{}: {} is not recorded, and nothing more of this run is",
        if dirty {
            " with uncommitted changes"
        } else {
            ""
        },
        step.name()
    )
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
    (head, tree, now, by): (&str, &str, u64, Layer),
    docs_axe: &DocsAxeEvidence,
) -> Result<String> {
    let quarantined = docs_axe::has_quarantined_docs_axe(root)?;
    let policy = CachePolicy::from_flags(
        Form::T2,
        by,
        (false, false),
        (docs_axe.observe_t2, docs_axe.waived),
        quarantined,
    );
    policy.check_recordable()?;
    let existing_record = runs::read(records, head, key)?;
    if let Some(reused) = &docs_axe.reused {
        return record_reused_docs_site_axe(
            root,
            records,
            key,
            (head, &existing_record.host, now),
            docs_axe,
            reused,
        );
    }

    let computed = docs_axe::compute_content_key(root, &docs_axe.build_dir)?;
    if let Some(given) = &docs_axe.content_key {
        anyhow::ensure!(
            given == &computed,
            "given docs-site-axe content key {given} does not match computed key {computed}"
        );
    }
    let page_keys = docs_axe::compute_page_keys(root, &docs_axe.build_dir)?;
    let (target_ids, full_sweep) = if let Some(pages_file) = &docs_axe.pages_file {
        let ids = docs_axe::read_pages_file(pages_file)?;
        for id in &ids {
            anyhow::ensure!(
                page_keys.contains_key(id),
                "targeted docs-site axe page {id} is not present in built `next` sitemap"
            );
        }
        let is_full = ids.len() == page_keys.len();
        (ids, is_full)
    } else {
        (page_keys.keys().cloned().collect::<BTreeSet<_>>(), true)
    };
    docs_axe::verify_junit_pages(&docs_axe.junit, &target_ids, full_sweep)?;

    let page_entries: Vec<PageEntry> = target_ids
        .iter()
        .map(|page_id| PageEntry {
            page_id: page_id.clone(),
            audit_key: page_keys[page_id].audit_key.clone(),
            host: existing_record.host.clone(),
            origin: head.to_owned(),
            tree: tree.to_owned(),
            at: now,
            by,
        })
        .collect();
    docs_axe::append_page_entries(records, &page_entries, key)?;
    if full_sweep {
        let entry = SiteEntry {
            content_key: computed.clone(),
            host: existing_record.host.clone(),
            origin: head.to_owned(),
            tree: tree.to_owned(),
            at: now,
            by,
        };
        docs_axe::append_site_entry(records, &entry, key)?;
    }

    // Fail closed unless freshly audited pages + unexpired cached entries cover
    // 100% of the built `next` sitemap.
    let coverage = docs_axe::verify_full_sitemap_coverage(
        records,
        key,
        &page_keys,
        &computed,
        &existing_record.host,
        now,
        None,
    )?;
    let fresh_outcome = Outcome {
        green: true,
        origin: head.to_owned(),
        tree: tree.to_owned(),
        at: coverage.oldest_at.min(now),
        by,
        earned_on: None,
        content_key: Some(computed),
    };
    Ok(runs::line(
        head,
        &unit(Step::DocsSiteAxe, None),
        &fresh_outcome,
        key,
    ))
}

fn record_reused_docs_site_axe(
    root: &Path,
    records: &Path,
    key: &Key,
    (head, host, now): (&str, &str, u64),
    docs_axe: &DocsAxeEvidence,
    reused: &ReusedDocsAxe,
) -> Result<String> {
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
        coverage.oldest_at.min(reused.at)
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
        green: true,
        origin: reused.origin.clone(),
        tree: reused.tree.clone(),
        at: recorded_at,
        by: reused.by,
        earned_on: None,
        content_key: Some(content_key.to_owned()),
    };
    Ok(runs::line(
        head,
        &unit(Step::DocsSiteAxe, None),
        &reused_outcome,
        key,
    ))
}
