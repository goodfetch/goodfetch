//! The check of a gate run's verdict once it has ended (ADR 0135): `verify`,
//! which `just merge` runs before it merges a pull request, and
//! `evaluate_ratchet` (`D2`, spec `#4187` / `#4212`), which evaluates `T2` test
//! JUnit outcomes against `ci/known-failures.toml` in no-new-red ratchet mode
//! with an optional `--observe-t2` observation-window ramp.
//!
//! Size: one cohesive concern — post-run gate verdict verification (including
//! signed ancestor provenance for reused/scoped outcomes) and `T2` ratchet
//! evaluation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;

use super::docs_axe::{self, SiteEntry};
use super::plan::{GateRun, Layer, Outcome, Status, short, unit};
use super::runs::{self, Key};
use super::steps::{self, Form, Reach, Step};
use super::{evidence, head_members};
use crate::affected::{Job, WorkspaceMembers};
use crate::environment::Environment;
use crate::known_failures::{self, Entry as KnownFailure, ObservedOutcome, parse_junit_outcomes};
use crate::{git, output};

/// Checks the verdict of the run on `head`, checked out: each required unit of
/// `form` has a signed green result, run on `head`'s own tree or reused from
/// an earlier run whose own signed record holds that green result, on an
/// ancestor with that ancestor's tree (or, for content-keyed `docs-site-axe`
/// outside `T3`, a valid unexpired signed entry in `docs-axe.tsv` on the same
/// host). Prints each such earlier run as an `origin\t<commit>` line, or each
/// problem on stderr and fails.
#[expect(
    clippy::too_many_arguments,
    reason = "verdict::verify checks head, form, host slot, age limit, docs build dir, and observe-t2 allowance"
)]
pub(super) fn verify(
    environment: &Environment,
    records: &Path,
    key: &Key,
    head: &str,
    form: Form,
    now: u64,
    docs_build_dir: &Path,
    host_tag: Option<&str>,
    allow_observe_t2_waived: bool,
) -> Result<ExitCode> {
    let root = environment.root.as_path();
    let head = git::commit(root, head)?;
    let checked_out = git::commit(root, "HEAD")?;
    let mut problems = Vec::new();
    if checked_out != head {
        problems.push(format!(
            "HEAD is {checked_out}: the verdict of {head} is checked in its own checkout"
        ));
    }
    let id = runs::resolve_key(records, &head, host_tag)?;
    let record = match runs::read_keyed(records, &id, key) {
        Ok(record) => Some(record),
        Err(error) => {
            problems.push(format!("{error:#}"));
            None
        }
    };
    let mut origins = BTreeSet::new();
    let mut resume_audit_entries = Vec::new();
    if let Some(record) = record.filter(|_| problems.is_empty()) {
        match super::journal::read_resume_audit(records, key) {
            Ok(entries) => {
                resume_audit_entries = entries
                    .into_iter()
                    .filter(|entry| entry.head == head && entry.host == record.host)
                    .collect();
            }
            Err(error) => {
                problems.push(format!("{error:#}"));
            }
        }
        let members_read = WorkspaceMembers::read(&environment.cargo, root)?;
        let unowned = evidence::unowned_tests(root, &members_read)?;
        let (members, _) = head_members(&members_read, &unowned);
        let tree = git::line(
            root,
            &["rev-parse", "--verify", &format!("{head}^{{tree}}")],
        )?;
        let product_version = crate::product_version::read(root)
            .unwrap_or_else(|_| steps::PRE_RELEASE_ZERO.to_owned());
        let base =
            super::plan_base(root, Layer::Merge, &head).unwrap_or_else(|_| record.base.clone());
        let docs_selected =
            super::change_selects_docs(root, &members_read, &base, &head).unwrap_or(true);
        let mut earlier = Earlier::new(root, records, &record.host, key);
        for step in Step::ALL.into_iter().filter(|step| {
            steps::runs_in_version(*step, form, &product_version)
                && step.covered_by().is_none_or(|covering| {
                    !steps::runs_in_version(covering, form, &product_version)
                })
                && !(matches!(form, Form::Docs | Form::Quick)
                    && matches!(step.reach(), Reach::Job(Job::Docs))
                    && !docs_selected)
        }) {
            verify_step_units(
                &mut problems,
                &mut origins,
                &mut earlier,
                VerdictPaths {
                    root,
                    records,
                    key,
                    docs_build_dir,
                },
                VerdictRun {
                    head: &head,
                    tree: &tree,
                    host: &record.host,
                    form,
                    now,
                    observe_t2: allow_observe_t2_waived,
                },
                RecordScope {
                    units: &record.units,
                    members: &members,
                },
                step,
            );
        }
    }
    if !problems.is_empty() {
        for problem in &problems {
            output::error(&format!("Gate verdict of {head}: {problem}"));
        }
        return Ok(ExitCode::FAILURE);
    }
    for origin in origins {
        output::line(&format!("origin\t{origin}"));
    }
    if let Some(note) = super::journal::format_resume_audit_commit_note(&resume_audit_entries) {
        output::line(&format!("resume-audit\t{note}"));
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Clone, Copy)]
struct VerdictPaths<'a> {
    root: &'a Path,
    records: &'a Path,
    key: &'a Key,
    docs_build_dir: &'a Path,
}

#[derive(Clone, Copy)]
struct VerdictRun<'a> {
    head: &'a str,
    tree: &'a str,
    host: &'a str,
    form: Form,
    now: u64,
    observe_t2: bool,
}

#[derive(Clone, Copy)]
struct RecordScope<'a> {
    units: &'a BTreeMap<String, Outcome>,
    members: &'a BTreeSet<String>,
}

#[derive(Clone, Copy)]
struct UnitIdentity<'a> {
    step: Step,
    name: &'a str,
    label: &'a str,
    checked_key: &'a str,
}

#[derive(Clone, Copy)]
struct CoveredTarget<'a> {
    step: Step,
    covering: Step,
    member: Option<&'a str>,
    label: &'a str,
}

fn verify_step_units(
    problems: &mut Vec<String>,
    origins: &mut BTreeSet<String>,
    earlier: &mut Earlier<'_>,
    paths: VerdictPaths<'_>,
    run: VerdictRun<'_>,
    scope: RecordScope<'_>,
    step: Step,
) {
    let allow_waived = run.observe_t2 && run.form == Form::T2 && step.is_t2_waivable();
    let units: Vec<Option<&str>> = if step.per_member() {
        scope.members.iter().map(String::as_str).map(Some).collect()
    } else {
        vec![None]
    };
    for member in units {
        let label = member.map_or_else(String::new, |member| format!(" for {member}"));
        let name = step.name();
        let key_name = unit(step, member);
        match scope.units.get(&key_name) {
            Some(outcome) if !outcome.status.is_not_run() => {
                let target = UnitIdentity {
                    step,
                    name,
                    label: &label,
                    checked_key: &key_name,
                };
                if step == Step::DocsSiteAxe {
                    check_docs_axe_outcome(problems, origins, earlier, paths, run, target, outcome);
                } else {
                    check_outcome(
                        problems,
                        origins,
                        earlier,
                        run,
                        target,
                        outcome,
                        allow_waived,
                    );
                }
            }
            Some(not_run) => {
                if let Some(covering) = step.covered_by() {
                    verify_covered_unit(
                        problems,
                        origins,
                        earlier,
                        run,
                        scope,
                        CoveredTarget {
                            step,
                            covering,
                            member,
                            label: &label,
                        },
                        Some(short(&not_run.origin)),
                    );
                } else {
                    problems.push(format!(
                        "{name} was not run on {}{label} (only pass is accepted)",
                        short(&not_run.origin)
                    ));
                }
            }
            None => {
                if let Some(covering) = step.covered_by() {
                    verify_covered_unit(
                        problems,
                        origins,
                        earlier,
                        run,
                        scope,
                        CoveredTarget {
                            step,
                            covering,
                            member,
                            label: &label,
                        },
                        None,
                    );
                } else {
                    problems.push(format!("{name} has no result{label}"));
                }
            }
        }
    }
}

/// Verifies a missing unit via `step.covered_by()`, requiring every workspace
/// member to hold a valid green covering unit when a non-per-member step other
/// than `CodegenTests` is covered by a per-member step (e.g. `smoke-journeys`
/// covered by `pre-merge`).
fn verify_covered_unit(
    problems: &mut Vec<String>,
    origins: &mut BTreeSet<String>,
    earlier: &mut Earlier<'_>,
    run: VerdictRun<'_>,
    scope: RecordScope<'_>,
    target: CoveredTarget<'_>,
    self_not_run_origin: Option<&str>,
) {
    let CoveredTarget {
        step,
        covering,
        member,
        label,
    } = target;
    let name = step.name();
    let missing_msg = |suffix: &str| match self_not_run_origin {
        Some(origin) => format!("{name} was not run on {origin}{suffix} (only pass is accepted)"),
        None => format!("{name} has no result{suffix}"),
    };
    if !step.per_member() && covering.per_member() && step != Step::CodegenTests {
        if scope.members.is_empty() {
            problems.push(missing_msg(label));
            return;
        }
        for cov_member in scope.members {
            let cov_key = unit(covering, Some(cov_member));
            let cov_label = format!(" (covered by {} for {cov_member})", covering.name());
            match scope.units.get(&cov_key) {
                None => problems.push(missing_msg(&cov_label)),
                Some(outcome) if outcome.status.is_not_run() => {
                    problems.push(missing_msg(&cov_label));
                }
                Some(outcome) => check_outcome(
                    problems,
                    origins,
                    earlier,
                    run,
                    UnitIdentity {
                        step: covering,
                        name,
                        label: &cov_label,
                        checked_key: &cov_key,
                    },
                    outcome,
                    false,
                ),
            }
        }
        return;
    }
    let covering_member = if covering.per_member() {
        member.or(Some("xtask"))
    } else {
        None
    };
    let cov_key = unit(covering, covering_member);
    match scope.units.get(&cov_key) {
        None => problems.push(missing_msg(label)),
        Some(outcome) if outcome.status.is_not_run() => problems.push(missing_msg(label)),
        Some(outcome) => check_outcome(
            problems,
            origins,
            earlier,
            run,
            UnitIdentity {
                step: covering,
                name,
                label,
                checked_key: &cov_key,
            },
            outcome,
            false,
        ),
    }
}

/// Checks a recorded `docs-site-axe` unit: rejects red outcomes, enforces that
/// `T3` (`Form::All`) never reuses a cached verdict from another commit, and
/// validates content-keyed entries against the HMAC-SHA256 signed
/// `docs-axe.tsv` ledger, host fingerprint, `MAX_AGE`, and built site content
/// key when present.
fn check_docs_axe_outcome(
    problems: &mut Vec<String>,
    origins: &mut BTreeSet<String>,
    earlier: &mut Earlier<'_>,
    paths: VerdictPaths<'_>,
    run: VerdictRun<'_>,
    target: UnitIdentity<'_>,
    outcome: &Outcome,
) {
    let UnitIdentity { name, label, .. } = target;
    let VerdictRun {
        head,
        tree,
        form,
        observe_t2,
        ..
    } = run;
    if !outcome.status.is_pass() {
        if outcome.status.is_not_run() {
            problems.push(format!(
                "{name} was not run on {}{label} (only pass is accepted)",
                short(&outcome.origin)
            ));
            return;
        }
        if form == Form::T2 && observe_t2 && outcome.origin == head {
            if outcome.tree != tree {
                problems.push(format!(
                    "{name}{label} ran on the tree {}, not {head}'s",
                    outcome.tree
                ));
            }
            return;
        }
        if outcome.status == Status::Waived {
            if outcome.origin == head {
                problems.push(format!(
                    "{name} is waived on {}{label} (only pass is accepted)",
                    short(&outcome.origin)
                ));
            } else {
                problems.push(format!(
                    "{name}{label} reuses a waived result from {}; waived results are never reusable",
                    short(&outcome.origin)
                ));
            }
        } else {
            problems.push(format!(
                "{name} is red on {}{label}",
                short(&outcome.origin)
            ));
        }
        return;
    }
    if form == Form::All && outcome.origin != head {
        problems.push(format!(
            "{name}{label} reuses {} in a T3 full gate, which must audit docs accessibility fresh",
            short(&outcome.origin)
        ));
        return;
    }
    if let Some(content_key) = &outcome.content_key {
        check_docs_axe_content_key(problems, origins, paths, run, target, outcome, content_key);
    } else {
        check_outcome(
            problems,
            origins,
            earlier,
            run,
            UnitIdentity {
                step: Step::DocsSiteAxe,
                ..target
            },
            outcome,
            false,
        );
    }
}

fn check_docs_axe_content_key(
    problems: &mut Vec<String>,
    origins: &mut BTreeSet<String>,
    paths: VerdictPaths<'_>,
    run: VerdictRun<'_>,
    target: UnitIdentity<'_>,
    outcome: &Outcome,
    content_key: &str,
) {
    let VerdictPaths {
        root,
        records,
        key,
        docs_build_dir,
    } = paths;
    let VerdictRun {
        head,
        host,
        form,
        now,
        ..
    } = run;
    let UnitIdentity { name, label, .. } = target;
    if !docs_axe::is_valid_content_key(content_key) {
        problems.push(format!(
            "{name}{label} content-keyed verdict rejected: invalid content key {content_key:?}"
        ));
        return;
    }
    if super::plan::past_max_age(now, outcome.at) {
        problems.push(format!(
            "{name}{label} content-keyed verdict from {} is expired (past MAX_AGE)",
            short(&outcome.origin)
        ));
        return;
    }
    if !docs_build_dir.join("sitemap.xml").is_file() {
        let expected = SiteEntry {
            content_key: content_key.to_owned(),
            host: host.to_owned(),
            origin: outcome.origin.clone(),
            tree: outcome.tree.clone(),
            at: outcome.at,
            by: outcome.by,
        };
        if let Err(error) = docs_axe::verify_signed_entry(records, key, &expected, now) {
            problems.push(format!(
                "{name}{label} content-keyed verdict rejected: {error:#}"
            ));
            return;
        }
        if outcome.origin != head {
            origins.insert(outcome.origin.clone());
        }
        return;
    }
    match docs_axe::compute_content_key(root, docs_build_dir) {
        Ok(actual) if actual != content_key => {
            problems.push(format!(
                "{name}{label} content key {content_key} does not match current built docs site {actual}"
            ));
            return;
        }
        Err(error) => {
            problems.push(format!(
                "{name}{label} failed computing built docs site content key: {error:#}"
            ));
            return;
        }
        Ok(_) => {}
    }
    let page_keys = match docs_axe::compute_page_keys(root, docs_build_dir) {
        Ok(keys) => keys,
        Err(error) => {
            problems.push(format!(
                "{name}{label} failed computing per-page accessibility keys: {error:#}"
            ));
            return;
        }
    };
    let require_origin_head = (form == Form::All).then_some(head);
    match docs_axe::verify_full_sitemap_coverage(
        records,
        key,
        &page_keys,
        content_key,
        host,
        now,
        require_origin_head,
    ) {
        Ok(coverage) => {
            for origin in coverage.origins {
                if origin != head {
                    origins.insert(origin);
                }
            }
        }
        Err(error) => {
            problems.push(format!(
                "{name}{label} content-keyed verdict rejected: {error:#}"
            ));
        }
    }
}

/// Checks a single recorded unit outcome against `head`, `tree`, and signed
/// ancestor records (including backing signed ancestor provenance for scoped
/// `cross-compile` and `lint` passes, `SC1`, #4364).
fn check_outcome(
    problems: &mut Vec<String>,
    origins: &mut BTreeSet<String>,
    earlier: &mut Earlier<'_>,
    run: VerdictRun<'_>,
    target: UnitIdentity<'_>,
    outcome: &Outcome,
    allow_waived: bool,
) {
    let VerdictRun {
        head,
        tree,
        form,
        now,
        ..
    } = run;
    let UnitIdentity {
        step,
        name,
        label,
        checked_key,
    } = target;
    match outcome.status {
        Status::Fail => {
            problems.push(format!(
                "{name} is red on {}{label}",
                short(&outcome.origin)
            ));
        }
        Status::NotRun => {
            problems.push(format!(
                "{name} was not run on {}{label} (only pass is accepted)",
                short(&outcome.origin)
            ));
        }
        Status::Waived => {
            if outcome.origin != head {
                problems.push(format!(
                    "{name}{label} reuses a waived result from {}; waived results are never reusable",
                    short(&outcome.origin)
                ));
            } else if !allow_waived {
                problems.push(format!(
                    "{name} is waived on {}{label} (only pass is accepted)",
                    short(&outcome.origin)
                ));
            } else if outcome.tree != tree {
                problems.push(format!(
                    "{name}{label} ran on the tree {}, not {head}'s",
                    outcome.tree
                ));
            }
        }
        Status::Pass => check_pass_outcome(
            problems,
            origins,
            earlier,
            (head, tree, form, now),
            (step, name, label, checked_key),
            outcome,
        ),
    }
}

fn check_pass_outcome(
    problems: &mut Vec<String>,
    origins: &mut BTreeSet<String>,
    earlier: &mut Earlier<'_>,
    (head, tree, form, now): (&str, &str, Form, u64),
    (step, name, label, checked_key): (Step, &str, &str, &str),
    outcome: &Outcome,
) {
    if let Some(ancestor) = &outcome.scoped_from {
        if !matches!(step, Step::CrossCompile | Step::Lint) {
            problems.push(format!(
                "{name}{label} carries scoped ancestor {ancestor} on a step that does not support scoping"
            ));
            return;
        }
        if !matches!(form, Form::Quick | Form::T2) {
            problems.push(format!(
                "{name}{label} carries a scoped pass backed by {}, which is forbidden in form {form:?} (only quick and T2 accept scoped passes)",
                short(ancestor)
            ));
            return;
        }
        if super::plan::past_max_age(now, outcome.at) {
            problems.push(format!(
                "{name}{label} scoped pass backed by {} is expired (older than a day)",
                short(ancestor)
            ));
            return;
        }
    }
    if outcome.origin == head {
        if outcome.tree != tree {
            problems.push(format!(
                "{name}{label} ran on the tree {}, not {head}'s",
                outcome.tree
            ));
            return;
        }
        if let Some(ancestor) = &outcome.scoped_from {
            let mut visited = BTreeSet::new();
            if let Err(why) = earlier.verify_scoped_ancestor(
                head,
                checked_key,
                ancestor,
                now,
                &mut visited,
                origins,
            ) {
                problems.push(format!("{name}{label} scoped against {ancestor}: {why}"));
            }
        }
    } else if super::plan::past_max_age(now, outcome.at) {
        problems.push(format!(
            "{name}{label} reuses a stale result from {} (older than a day)",
            short(&outcome.origin)
        ));
    } else {
        match earlier.holds(head, checked_key, outcome) {
            Ok(()) => {
                origins.insert(outcome.origin.clone());
                if let Some(ancestor) = &outcome.scoped_from {
                    let mut visited = BTreeSet::new();
                    if let Err(why) = earlier.verify_scoped_ancestor(
                        &outcome.origin,
                        checked_key,
                        ancestor,
                        now,
                        &mut visited,
                        origins,
                    ) {
                        problems.push(format!(
                            "{name}{label} reused scoped pass from {} backed by {ancestor}: {why}",
                            short(&outcome.origin)
                        ));
                    }
                }
            }
            Err(why) => problems.push(format!(
                "{name}{label} reuses the run on {}: {why}",
                outcome.origin
            )),
        }
    }
}

/// The earlier runs' records, each read and signature-verified once.
struct Earlier<'a> {
    root: &'a Path,
    records: &'a Path,
    host: &'a str,
    key: &'a Key,
    read: BTreeMap<String, Result<GateRun, String>>,
}

impl<'a> Earlier<'a> {
    const fn new(root: &'a Path, records: &'a Path, host: &'a str, key: &'a Key) -> Self {
        Self {
            root,
            records,
            host,
            key,
            read: BTreeMap::new(),
        }
    }

    /// Whether `outcome`, a result the run on `head` reused for `unit`,
    /// holds: its origin is an ancestor of `head` with the recorded tree,
    /// and the origin's own signed record holds the same green result.
    fn holds(&mut self, head: &str, unit: &str, outcome: &Outcome) -> Result<(), String> {
        let origin = &outcome.origin;
        let ancestor = git::succeeds(
            self.root,
            &[
                "merge-base",
                "--is-ancestor",
                "--end-of-options",
                origin,
                head,
            ],
        )
        .unwrap_or(false);
        if !ancestor {
            return Err(format!("{origin} is not an ancestor of {head}"));
        }
        let tree = git::line(
            self.root,
            &["rev-parse", "--verify", &format!("{origin}^{{tree}}")],
        )
        .map_err(|error| format!("{error:#}"))?;
        if tree != outcome.tree {
            return Err(format!("its tree is {tree}, not {}", outcome.tree));
        }
        let (records, host, key) = (self.records, self.host, self.key);
        let record = self.read.entry(origin.clone()).or_insert_with(|| {
            runs::read_for_host_or_legacy(records, origin, host, key)
                .map_err(|error| format!("{error:#}"))
        });
        let record = record.as_ref().map_err(Clone::clone)?;
        if !record.closed {
            return Err(format!("the record of {} is unclosed", short(origin)));
        }
        if record.units.get(unit) != Some(outcome) {
            return Err(format!(
                "its record does not hold that green result of {unit}"
            ));
        }
        Ok(())
    }

    /// Validates the signed ancestor provenance chain backing a scoped
    /// `cross-compile` or `lint` pass (`SC1`, spec `#4360` / `#4364`):
    /// `ancestor` must be a distinct strict Git ancestor of `child_head` with
    /// an HMAC-signed, closed, unexpired, same-host local record containing a
    /// matching-tree `Status::Pass` for `unit` (recursively verifying any
    /// chained `scoped_from` or carried `origin != ancestor` provenance).
    fn verify_scoped_ancestor(
        &mut self,
        child_head: &str,
        unit: &str,
        ancestor: &str,
        now: u64,
        visited: &mut BTreeSet<String>,
        origins: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        if !super::plan::is_valid_commit_sha(ancestor) {
            return Err(format!("{ancestor:?} is not a valid commit SHA"));
        }
        if ancestor == child_head {
            return Err(format!("{ancestor} cannot back itself"));
        }
        if visited.len() >= 64 || !visited.insert(ancestor.to_owned()) {
            return Err(format!(
                "scoped ancestor chain cycles or exceeds depth limit at {ancestor}"
            ));
        }
        let is_ancestor = git::succeeds(
            self.root,
            &[
                "merge-base",
                "--is-ancestor",
                "--end-of-options",
                ancestor,
                child_head,
            ],
        )
        .unwrap_or(false);
        if !is_ancestor {
            return Err(format!("{ancestor} is not an ancestor of {child_head}"));
        }
        let (records, host, key) = (self.records, self.host, self.key);
        let record_entry = self.read.entry(ancestor.to_owned()).or_insert_with(|| {
            runs::read_for_host_or_legacy(records, ancestor, host, key)
                .map_err(|error| format!("{error:#}"))
        });
        let (record_host, record_closed, hit_outcome) = {
            let record = record_entry.as_ref().map_err(Clone::clone)?;
            (
                record.host.clone(),
                record.closed,
                record.units.get(unit).cloned(),
            )
        };
        if record_host != self.host {
            return Err(format!(
                "the record of {} belongs to another host fingerprint",
                short(ancestor)
            ));
        }
        if !record_closed {
            return Err(format!("the record of {} is unclosed", short(ancestor)));
        }
        let Some(hit) = hit_outcome else {
            return Err(format!(
                "the record of {} has no result for {unit}",
                short(ancestor)
            ));
        };
        if !hit.status.is_pass() {
            return Err(format!(
                "the record of {} recorded {} for {unit} (only pass may back a scoped run)",
                short(ancestor),
                hit.status.as_str()
            ));
        }
        if hit.by == Layer::Hosted {
            return Err(format!(
                "the record of {} carried a hosted {unit} result (only same-host local passes may back a scoped run)",
                short(ancestor)
            ));
        }
        if super::plan::past_max_age(now, hit.at) {
            return Err(format!(
                "the green result of {unit} on {} is older than a day",
                short(ancestor)
            ));
        }
        let hit_tree = git::line(
            self.root,
            &["rev-parse", "--verify", &format!("{}^{{tree}}", hit.origin)],
        )
        .map_err(|error| format!("{error:#}"))?;
        if hit_tree != hit.tree {
            return Err(format!(
                "the tree of {} is {hit_tree}, not {}",
                short(&hit.origin),
                hit.tree
            ));
        }
        origins.insert(ancestor.to_owned());
        if hit.origin != ancestor {
            self.holds(ancestor, unit, &hit)?;
            origins.insert(hit.origin.clone());
        }
        if let Some(prev_ancestor) = &hit.scoped_from {
            self.verify_scoped_ancestor(&hit.origin, unit, prev_ancestor, now, visited, origins)?;
        }
        Ok(())
    }
}

/// Result of judging observed test outcomes against `ci/known-failures.toml`
/// in no-new-red ratchet mode (`D2`, spec `#4187` / `#4212`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RatchetVerdict {
    /// Failures not present in `ci/known-failures.toml`: block the merge
    /// immediately unless `--observe-t2` is active.
    pub(crate) new_failures: Vec<(String, String)>,
    /// Failures accounted for by `ci/known-failures.toml`: non-blocking under
    /// no-new-red mode.
    pub(crate) known_failures_hit: Vec<KnownFailure>,
    /// Entries in `ci/known-failures.toml` that passed in every observed run:
    /// fail closed until removed from `ci/known-failures.toml` (CH-19).
    pub(crate) newly_passing: Vec<KnownFailure>,
}

#[cfg(test)]
impl RatchetVerdict {
    /// Whether this verdict blocks a merge in standard blocking `T2` mode
    /// (`observe_t2 == false`). Unexpected passes of recorded known failures
    /// always block regardless of `observe_t2`.
    pub(crate) fn blocks_merge(&self, observe_t2: bool) -> bool {
        !self.newly_passing.is_empty() || (!observe_t2 && !self.new_failures.is_empty())
    }
}

/// Evaluates `outcomes` against `known` in no-new-red ratchet mode:
/// - failing tests in `known` are recorded in `known_failures_hit` (non-blocking);
/// - failing tests not in `known` are recorded in `new_failures` (blocking);
/// - passing tests in `known` are recorded in `newly_passing` (unexpected-pass failure).
pub(crate) fn evaluate_no_new_red(
    outcomes: &[ObservedOutcome],
    known: &[KnownFailure],
) -> RatchetVerdict {
    let known_map: BTreeMap<(&str, &str), &KnownFailure> = known
        .iter()
        .map(|entry| ((entry.runner.as_str(), entry.id.as_str()), entry))
        .collect();

    // Aggregate per (runner, id): if a test appears both failing and passing
    // across inputs, failing wins so no failure is masked.
    let mut aggregated: BTreeMap<(&str, &str), bool> = BTreeMap::new();
    for outcome in outcomes {
        let key = (outcome.runner.as_str(), outcome.id.as_str());
        aggregated
            .entry(key)
            .and_modify(|passed| *passed = *passed && outcome.passed)
            .or_insert(outcome.passed);
    }

    let mut verdict = RatchetVerdict::default();
    for ((runner, id), passed) in aggregated {
        if passed {
            if let Some(entry) = known_map.get(&(runner, id)) {
                verdict.newly_passing.push((*entry).clone());
            }
        } else if let Some(entry) = known_map.get(&(runner, id)) {
            verdict.known_failures_hit.push((*entry).clone());
        } else {
            verdict
                .new_failures
                .push((runner.to_owned(), id.to_owned()));
        }
    }
    verdict
}

/// Expected test-failure exit code for each JUnit-producing runner (`E5`,
/// #4324). Any other non-zero exit status is a compile error, runner crash,
/// signal kill, or snapshot/tooling rejection and fails closed in strict
/// ratchet mode even when another runner hit a known failure.
pub(crate) fn expected_test_failure_exit_code(runner: &str) -> Option<i32> {
    match runner {
        "nextest" => Some(100),
        "vitest" | "playwright" | "pytest" => Some(1),
        _ => None,
    }
}

/// One runner's execution outcome and JUnit XML files from an immutable
/// evidence manifest (`E1`/`E5`, #4324).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunnerRun {
    pub(crate) runner: String,
    pub(crate) exit_status: i32,
    pub(crate) junit_files: Vec<PathBuf>,
}

/// One unaccounted per-runner exit or crash detected during strict ratchet
/// evaluation (`E5`, #4324).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnaccountedRunnerFailure {
    pub(crate) runner: String,
    pub(crate) exit_status: i32,
    pub(crate) reason: String,
}

/// Evaluates per-runner execution records so every non-zero runner exit must
/// match that runner's own test-failure exit code and be backed by at least
/// one JUnit failure from that exact runner (`E5`, #4324).
pub(crate) fn evaluate_runner_runs(
    runner_runs: &[RunnerRun],
    extra_junit_paths: &[PathBuf],
    known: &[KnownFailure],
) -> Result<(RatchetVerdict, Vec<UnaccountedRunnerFailure>)> {
    let mut all_outcomes = Vec::new();
    let mut unaccounted = Vec::new();
    let mut seen_files = BTreeSet::new();

    for run in runner_runs {
        let mut runner_files = Vec::new();
        for path in &run.junit_files {
            if seen_files.insert(path.clone()) {
                runner_files.push(path.clone());
            }
        }
        let outcomes = parse_junit_outcomes(&runner_files, Some(run.runner.as_str()))?;
        let runner_failures = outcomes.iter().filter(|o| !o.passed).count();
        all_outcomes.extend(outcomes);

        if run.exit_status != 0 {
            match expected_test_failure_exit_code(&run.runner) {
                Some(expected) if run.exit_status == expected => {
                    if runner_failures == 0 {
                        unaccounted.push(UnaccountedRunnerFailure {
                            runner: run.runner.clone(),
                            exit_status: run.exit_status,
                            reason: format!(
                                "runner `{}` exited {} with zero JUnit failures",
                                run.runner, run.exit_status
                            ),
                        });
                    }
                }
                Some(expected) => {
                    unaccounted.push(UnaccountedRunnerFailure {
                        runner: run.runner.clone(),
                        exit_status: run.exit_status,
                        reason: format!(
                            "runner `{}` exited {} (expected test-failure exit {expected}); compile/runner crash fails closed",
                            run.runner, run.exit_status
                        ),
                    });
                }
                None => {
                    unaccounted.push(UnaccountedRunnerFailure {
                        runner: run.runner.clone(),
                        exit_status: run.exit_status,
                        reason: format!(
                            "non-JUnit runner `{}` exited {}",
                            run.runner, run.exit_status
                        ),
                    });
                }
            }
        }
    }

    let extra_xml = super::collect_xml_files(extra_junit_paths)?;
    let remaining_extra: Vec<PathBuf> = extra_xml
        .into_iter()
        .filter(|path| seen_files.insert(path.clone()))
        .collect();
    all_outcomes.extend(parse_junit_outcomes(&remaining_extra, None)?);

    let verdict = evaluate_no_new_red(&all_outcomes, known);
    Ok((verdict, unaccounted))
}

/// Exit code returned by `xtask gate evaluate-ratchet` when `--observe-t2` is
/// active, at least one unlisted JUnit test failed, and zero blocking faults
/// occurred (`E7`, ADR 0135 `P1`/`P2`). Distinct from `0` (`pass`), `1`
/// (`fail`), and `2` (clap argument error).
pub(crate) const RATCHET_WAIVED_EXIT_CODE: u8 = 10;

/// Three-state verdict returned by ratchet evaluation (`E7`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RatchetOutcome {
    /// All executed tests passed or every failure is in `ci/known-failures.toml`,
    /// with zero non-JUnit, crash, policy, or inventory faults.
    Pass,
    /// `--observe-t2` is active, at least one unlisted JUnit test failed, and
    /// zero non-JUnit, crash, policy, or inventory faults occurred.
    Waived,
    /// Blocking fault: any unlisted failure in strict mode, or any crash,
    /// missing JUnit, non-JUnit failure, policy error, or inventory fault even
    /// when `--observe-t2` is active.
    Fail,
}

impl RatchetOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Waived => "waived",
            Self::Fail => "fail",
        }
    }

    pub(crate) fn exit_code(self) -> ExitCode {
        match self {
            Self::Pass => ExitCode::SUCCESS,
            Self::Waived => ExitCode::from(RATCHET_WAIVED_EXIT_CODE),
            Self::Fail => ExitCode::FAILURE,
        }
    }
}

/// Classifies a ratchet evaluation into its three-state outcome (`E7`, CH-19).
/// Unexpected passes of recorded known failures (`newly_passing`) fail closed
/// even under `--observe-t2` so stale entries cannot linger in
/// `ci/known-failures.toml`.
pub(crate) fn classify_ratchet_outcome(
    verdict: &RatchetVerdict,
    observe_t2: bool,
    has_blocking_fault: bool,
) -> RatchetOutcome {
    if has_blocking_fault || !verdict.newly_passing.is_empty() {
        RatchetOutcome::Fail
    } else if verdict.new_failures.is_empty() {
        RatchetOutcome::Pass
    } else if observe_t2 {
        RatchetOutcome::Waived
    } else {
        RatchetOutcome::Fail
    }
}

/// CLI entry point for `xtask gate evaluate-ratchet` (`#4212`, `E5` #4324,
/// `E7` #4306, `E6` #4308): judges per-runner execution records (from immutable
/// evidence manifests) and any explicit JUnit paths against
/// `ci/known-failures.toml`.
pub(super) fn evaluate_ratchet(
    root: &Path,
    runner_runs: &[RunnerRun],
    junit_paths: &[PathBuf],
    observe_t2: bool,
    exit_status: i32,
    non_test_failure: bool,
    inventory_fault: bool,
) -> Result<ExitCode> {
    let known = known_failures::read(root)?;
    let (verdict, runner_unaccounted) = evaluate_runner_runs(runner_runs, junit_paths, &known)?;
    for entry in &verdict.newly_passing {
        output::error(&format!(
            "error[known-failure-unexpected-pass] {} {}: listed in {} ({}) but passed in all observed runs — remove it from the ratchet",
            entry.runner,
            entry.id,
            known_failures::MANIFEST,
            entry.issue
        ));
    }
    for entry in &verdict.known_failures_hit {
        output::line(&format!(
            "note[known-failure] {} {}: accounted for in {} ({}); non-blocking under no-new-red T2 mode",
            entry.runner,
            entry.id,
            known_failures::MANIFEST,
            entry.issue
        ));
    }
    for (runner, id) in &verdict.new_failures {
        if observe_t2 {
            output::line(&format!(
                "note[observe-t2] {runner} {id}: new JUnit failure waived during --observe-t2 ramp (recorded as waived, non-blocking)"
            ));
        } else {
            output::error(&format!(
                "error[new-failure] {runner} {id}: not in {}; blocks T2 merge",
                known_failures::MANIFEST
            ));
        }
    }
    for failure in &runner_unaccounted {
        output::error(&format!(
            "error[unaccounted-runner-failure] {}; blocks T2 merge (never waivable under --observe-t2)",
            failure.reason
        ));
    }
    if inventory_fault {
        output::error(
            "error[inventory-fault] expected-vs-observed test inventory guard failed; blocks T2 merge (never waivable under --observe-t2)",
        );
    }
    let any_runner_nonzero = runner_runs.iter().any(|r| r.exit_status != 0);
    let unaccounted_step_exit = non_test_failure
        || (exit_status != 0
            && if runner_runs.is_empty() {
                verdict.known_failures_hit.is_empty() && verdict.new_failures.is_empty()
            } else {
                !any_runner_nonzero
            });
    if unaccounted_step_exit {
        output::error(&format!(
            "error[unaccounted-failure] step exited {exit_status} with a non-JUnit or crash failure not accounted for in {}; blocks T2 merge (never waivable under --observe-t2)",
            known_failures::MANIFEST
        ));
    }
    let has_blocking_fault =
        inventory_fault || unaccounted_step_exit || !runner_unaccounted.is_empty();
    let outcome = classify_ratchet_outcome(&verdict, observe_t2, has_blocking_fault);
    output::line(&format!("outcome={}", outcome.as_str()));
    Ok(outcome.exit_code())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_known() -> Vec<KnownFailure> {
        known_failures::parse(
            r#"
[[failure]]
runner = "nextest"
id = "goodfetch-engine::it lease::stale_bug"
issue = 4257
recorded_at = "2026-11-30"
reason = "Captured in D9 baseline."

[[failure]]
runner = "vitest"
id = "sdks/typescript/collie/src/client.test.ts > reconnect"
issue = 4258
recorded_at = "2026-11-30"
reason = "Captured in D9 baseline."
"#,
        )
        .unwrap()
    }

    #[test]
    fn known_failure_only_passes_in_no_new_red_mode() {
        let known = sample_known();
        let outcomes = vec![
            ObservedOutcome {
                runner: "nextest".to_owned(),
                id: "goodfetch-engine::it lease::stale_bug".to_owned(),
                passed: false,
            },
            ObservedOutcome {
                runner: "nextest".to_owned(),
                id: "goodfetch-engine::it dns::resolves".to_owned(),
                passed: true,
            },
        ];
        let verdict = evaluate_no_new_red(&outcomes, &known);
        assert_eq!(verdict.new_failures.len(), 0);
        assert_eq!(verdict.known_failures_hit.len(), 1);
        assert_eq!(verdict.newly_passing.len(), 0);
        assert!(!verdict.blocks_merge(false));
    }

    #[test]
    fn unlisted_failure_blocks_immediately_unless_observe_t2() {
        let known = sample_known();
        let outcomes = vec![ObservedOutcome {
            runner: "nextest".to_owned(),
            id: "goodfetch-engine::it lease::brand_new_regression".to_owned(),
            passed: false,
        }];
        let verdict = evaluate_no_new_red(&outcomes, &known);
        assert_eq!(
            verdict.new_failures,
            vec![(
                "nextest".to_owned(),
                "goodfetch-engine::it lease::brand_new_regression".to_owned()
            )]
        );
        assert!(verdict.blocks_merge(false));
        assert!(!verdict.blocks_merge(true));
    }

    #[test]
    fn newly_passing_known_failure_emits_ratchet_cleanup_reminder() {
        let known = sample_known();
        let outcomes = vec![ObservedOutcome {
            runner: "vitest".to_owned(),
            id: "sdks/typescript/collie/src/client.test.ts > reconnect".to_owned(),
            passed: true,
        }];
        let verdict = evaluate_no_new_red(&outcomes, &known);
        assert_eq!(verdict.new_failures.len(), 0);
        assert_eq!(verdict.known_failures_hit.len(), 0);
        assert_eq!(verdict.newly_passing.len(), 1);
        assert_eq!(
            verdict.newly_passing[0].id,
            "sdks/typescript/collie/src/client.test.ts > reconnect"
        );
        assert!(verdict.blocks_merge(false));
        assert!(verdict.blocks_merge(true));
        assert_eq!(
            classify_ratchet_outcome(&verdict, false, false),
            RatchetOutcome::Fail
        );
        assert_eq!(
            classify_ratchet_outcome(&verdict, true, false),
            RatchetOutcome::Fail
        );
    }

    #[test]
    fn evaluate_ratchet_fails_on_unexpected_pass_while_leaving_unobserved_windows_entry_safe() {
        let dir = tempfile::tempdir().unwrap();
        let ci_dir = dir.path().join("ci");
        std::fs::create_dir_all(&ci_dir).unwrap();
        std::fs::write(
            ci_dir.join("known-failures.toml"),
            r##"
[[failure]]
runner = "windows"
id = "goodfetch-filter-broker::it"
issue = "#4263"
recorded_at = "2026-11-30"
reason = "Pre-existing Wine test-listing failure."

[[failure]]
runner = "nextest"
id = "goodfetch-engine::it lease::fixed_now"
issue = "#4258"
recorded_at = "2026-11-30"
reason = "Previously broken."
"##,
        )
        .unwrap();

        // Linux nextest run where #4258 still fails and Windows #4263 is unobserved -> Pass (exit 0).
        let still_failing = dir.path().join("nextest-fail.xml");
        std::fs::write(
            &still_failing,
            r#"<testsuites><testsuite name="goodfetch-engine::it"><testcase name="lease::fixed_now"><failure message="still broken"/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        let pass_on_linux = evaluate_ratchet(
            dir.path(),
            &[RunnerRun {
                runner: "nextest".to_owned(),
                exit_status: 100,
                junit_files: vec![still_failing],
            }],
            &[],
            false,
            100,
            false,
            false,
        )
        .unwrap();
        assert_eq!(pass_on_linux, ExitCode::SUCCESS);

        // Linux nextest run where #4258 now passes -> Fail closed (exit 1) in both strict and observe-t2.
        let unexpected_pass = dir.path().join("nextest-pass.xml");
        std::fs::write(
            &unexpected_pass,
            r#"<testsuites><testsuite name="goodfetch-engine::it"><testcase name="lease::fixed_now"/></testsuite></testsuites>"#,
        )
        .unwrap();
        let fail_strict = evaluate_ratchet(
            dir.path(),
            &[RunnerRun {
                runner: "nextest".to_owned(),
                exit_status: 0,
                junit_files: vec![unexpected_pass.clone()],
            }],
            &[],
            false,
            0,
            false,
            false,
        )
        .unwrap();
        assert_eq!(fail_strict, ExitCode::FAILURE);
        let fail_observe = evaluate_ratchet(
            dir.path(),
            &[RunnerRun {
                runner: "nextest".to_owned(),
                exit_status: 0,
                junit_files: vec![unexpected_pass],
            }],
            &[],
            true,
            0,
            false,
            false,
        )
        .unwrap();
        assert_eq!(fail_observe, ExitCode::FAILURE);

        // Explicit --junit windows-wine.xml reporting #4263 passing -> Fail closed (exit 1).
        let windows_pass = dir.path().join("windows-wine.xml");
        std::fs::write(
            &windows_pass,
            r#"<testsuites><testsuite name="windows"><testcase name="goodfetch-filter-broker::it"/></testsuite></testsuites>"#,
        )
        .unwrap();
        let fail_windows =
            evaluate_ratchet(dir.path(), &[], &[windows_pass], false, 0, false, false).unwrap();
        assert_eq!(fail_windows, ExitCode::FAILURE);
    }

    #[test]
    fn strict_per_runner_accounting_fails_when_second_runner_crashes_beside_known_failure() {
        let dir = tempfile::tempdir().unwrap();
        let nextest_xml = dir.path().join("nextest.xml");
        std::fs::write(
            &nextest_xml,
            r#"<testsuites><testsuite name="goodfetch-engine::it"><testcase name="lease::stale_bug"><failure message="known"/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        let known = sample_known();

        // Runner 1 (nextest) exits 100 with a known failure; runner 2 (pytest)
        // crashes before writing JUnit (exit 1, no JUnit files).
        let runs = vec![
            RunnerRun {
                runner: "nextest".to_owned(),
                exit_status: 100,
                junit_files: vec![nextest_xml.clone()],
            },
            RunnerRun {
                runner: "pytest".to_owned(),
                exit_status: 1,
                junit_files: Vec::new(),
            },
        ];
        let (verdict, unaccounted) = evaluate_runner_runs(&runs, &[], &known).unwrap();
        assert!(!verdict.blocks_merge(false));
        assert_eq!(unaccounted.len(), 1);
        assert_eq!(unaccounted[0].runner, "pytest");
        assert_eq!(unaccounted[0].exit_status, 1);

        // Compile error / non-test-failure exit code (101) fails closed even
        // when nextest's JUnit contains a known failure.
        let crash_runs = vec![RunnerRun {
            runner: "nextest".to_owned(),
            exit_status: 101,
            junit_files: vec![nextest_xml.clone()],
        }];
        let (_, crash_unaccounted) = evaluate_runner_runs(&crash_runs, &[], &known).unwrap();
        assert_eq!(crash_unaccounted.len(), 1);
        assert_eq!(crash_unaccounted[0].exit_status, 101);

        // Non-JUnit runner (insta snapshot/unreferenced rejection) fails closed.
        let insta_runs = vec![
            RunnerRun {
                runner: "nextest".to_owned(),
                exit_status: 100,
                junit_files: vec![nextest_xml.clone()],
            },
            RunnerRun {
                runner: "insta".to_owned(),
                exit_status: 1,
                junit_files: Vec::new(),
            },
        ];
        let (_, insta_unaccounted) = evaluate_runner_runs(&insta_runs, &[], &known).unwrap();
        assert_eq!(insta_unaccounted.len(), 1);
        assert_eq!(insta_unaccounted[0].runner, "insta");

        // Both runners exiting with their own expected test-failure codes and
        // known failures pass.
        let vitest_xml = dir.path().join("vitest.xml");
        std::fs::write(
            &vitest_xml,
            r#"<testsuites><testsuite name="sdks/typescript/collie/src/client.test.ts"><testcase name="sdks/typescript/collie/src/client.test.ts &gt; reconnect"><failure message="known"/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        let passing_runs = vec![
            RunnerRun {
                runner: "nextest".to_owned(),
                exit_status: 100,
                junit_files: vec![nextest_xml],
            },
            RunnerRun {
                runner: "vitest".to_owned(),
                exit_status: 1,
                junit_files: vec![vitest_xml],
            },
        ];
        let (ok_verdict, ok_unaccounted) =
            evaluate_runner_runs(&passing_runs, &[], &known).unwrap();
        assert!(!ok_verdict.blocks_merge(false));
        assert!(ok_unaccounted.is_empty(), "{ok_unaccounted:?}");
    }

    #[test]
    fn ratchet_outcome_distinguishes_pass_waived_and_fail_and_fails_closed_on_faults() {
        let known = sample_known();
        let known_only = evaluate_no_new_red(
            &[ObservedOutcome {
                runner: "nextest".to_owned(),
                id: "goodfetch-engine::it lease::stale_bug".to_owned(),
                passed: false,
            }],
            &known,
        );
        let unlisted = evaluate_no_new_red(
            &[ObservedOutcome {
                runner: "nextest".to_owned(),
                id: "goodfetch-engine::it lease::brand_new".to_owned(),
                passed: false,
            }],
            &known,
        );

        // Known-only or clean -> Pass in both strict and observe-t2.
        assert_eq!(
            classify_ratchet_outcome(&known_only, false, false),
            RatchetOutcome::Pass
        );
        assert_eq!(
            classify_ratchet_outcome(&known_only, true, false),
            RatchetOutcome::Pass
        );
        // Unlisted JUnit failure -> Fail in strict, Waived under observe-t2.
        assert_eq!(
            classify_ratchet_outcome(&unlisted, false, false),
            RatchetOutcome::Fail
        );
        assert_eq!(
            classify_ratchet_outcome(&unlisted, true, false),
            RatchetOutcome::Waived
        );
        // Any blocking fault (crash, missing JUnit, non-JUnit/inventory fault)
        // ALWAYS returns Fail even when --observe-t2 is active.
        assert_eq!(
            classify_ratchet_outcome(&known_only, true, true),
            RatchetOutcome::Fail
        );
        assert_eq!(
            classify_ratchet_outcome(&unlisted, true, true),
            RatchetOutcome::Fail
        );
        assert_eq!(RatchetOutcome::Pass.exit_code(), ExitCode::SUCCESS);
        assert_eq!(
            RatchetOutcome::Waived.exit_code(),
            ExitCode::from(RATCHET_WAIVED_EXIT_CODE)
        );
        assert_eq!(RatchetOutcome::Fail.exit_code(), ExitCode::FAILURE);
    }

    #[test]
    fn evaluate_ratchet_fails_closed_on_inventory_fault_even_with_exit_zero_and_observe_t2() {
        let dir = tempfile::tempdir().unwrap();
        let ci_dir = dir.path().join("ci");
        std::fs::create_dir_all(&ci_dir).unwrap();
        std::fs::write(ci_dir.join("known-failures.toml"), "").unwrap();
        let xml = dir.path().join("nextest.xml");
        std::fs::write(
            &xml,
            r#"<testsuites tests="1"><testsuite name="crate-a::it"><testcase classname="crate-a::it" name="ok"/></testsuite></testsuites>"#,
        )
        .unwrap();
        let runs = vec![RunnerRun {
            runner: "nextest".to_owned(),
            exit_status: 0,
            junit_files: vec![xml],
        }];

        // Strict T2: inventory_fault = true -> Fail (exit 1) even though exit_status == 0 and all observed tests passed.
        let strict = evaluate_ratchet(dir.path(), &runs, &[], false, 0, false, true).unwrap();
        assert_eq!(strict, ExitCode::FAILURE);

        // --observe-t2: inventory_fault = true -> STILL Fail (exit 1), NEVER Waived (exit 10) or Pass (exit 0).
        let observe = evaluate_ratchet(dir.path(), &runs, &[], true, 0, false, true).unwrap();
        assert_eq!(observe, ExitCode::FAILURE);

        // Clean run with inventory_fault = false -> Pass (exit 0).
        let clean = evaluate_ratchet(dir.path(), &runs, &[], false, 0, false, false).unwrap();
        assert_eq!(clean, ExitCode::SUCCESS);
    }
}
