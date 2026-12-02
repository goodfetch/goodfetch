//! The check of a gate run's verdict once it has ended (ADR 0135): `verify`,
//! which `just merge` runs before it merges a pull request, and
//! `evaluate_ratchet` (`D2`, spec `#4187` / `#4212`), which evaluates `T2` test
//! JUnit outcomes against `ci/known-failures.toml` in no-new-red ratchet mode
//! with an optional `--observe-t2` observation-window ramp.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};

use super::docs_axe::{self, SiteEntry};
use super::plan::{GateRun, Layer, Outcome, short, unit};
use super::runs::{self, Key};
use super::steps::{self, Form, Reach, Step};
use super::{evidence, head_members};
use crate::affected::{Job, WorkspaceMembers};
use crate::environment::Environment;
use crate::junit::{self, Ending};
use crate::known_failures::{self, Entry as KnownFailure};
use crate::{git, output};

/// Checks the verdict of the run on `head`, checked out: each required unit of
/// `form` has a signed green result, run on `head`'s own tree or reused from
/// an earlier run whose own signed record holds that green result, on an
/// ancestor with that ancestor's tree (or, for content-keyed `docs-site-axe`
/// outside `T3`, a valid unexpired signed entry in `docs-axe.tsv` on the same
/// host). Prints each such earlier run as an `origin\t<commit>` line, or each
/// problem on stderr and fails.
pub(super) fn verify(
    environment: &Environment,
    records: &Path,
    key: &Key,
    head: &str,
    form: Form,
    now: u64,
    (docs_build_dir, observe_t2): (&Path, bool),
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
    let record = match runs::read(records, &head, key) {
        Ok(record) => Some(record),
        Err(error) => {
            problems.push(format!("{error:#}"));
            None
        }
    };
    let mut origins = BTreeSet::new();
    if let Some(record) = record.filter(|_| problems.is_empty()) {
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
        let mut earlier = Earlier::new(root, records, key);
        for step in Step::ALL.into_iter().filter(|step| {
            steps::runs_in_version(*step, form, &product_version)
                && step.covered_by().is_none_or(|covering| {
                    !steps::runs_in_version(covering, form, &product_version)
                })
                && !(matches!(form, Form::Docs | Form::Quick)
                    && matches!(step.reach(), Reach::Job(Job::Docs))
                    && !docs_selected)
        }) {
            let units: Vec<Option<&str>> = if step.per_member() {
                members.iter().map(String::as_str).map(Some).collect()
            } else {
                vec![None]
            };
            for member in units {
                let label = member.map_or_else(String::new, |member| format!(" for {member}"));
                let name = step.name();
                let key_name = unit(step, member);
                if let Some(outcome) = record.units.get(&key_name) {
                    if step == Step::DocsSiteAxe {
                        check_docs_axe_outcome(
                            &mut problems,
                            &mut origins,
                            &mut earlier,
                            (root, records, key, docs_build_dir),
                            (&head, &tree, &record.host, form, now, observe_t2),
                            (name, &label, &key_name),
                            outcome,
                        );
                    } else {
                        check_outcome(
                            &mut problems,
                            &mut origins,
                            &mut earlier,
                            (&head, &tree),
                            (name, &label, &key_name),
                            outcome,
                        );
                    }
                } else if let Some(covering) = step.covered_by() {
                    verify_covered_unit(
                        &mut problems,
                        &mut origins,
                        &mut earlier,
                        (&head, &tree),
                        (&record.units, &members),
                        (step, covering, member, &label),
                    );
                } else {
                    problems.push(format!("{name} has no result{label}"));
                }
            }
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
    Ok(ExitCode::SUCCESS)
}

/// Verifies a missing unit via `step.covered_by()`, requiring every workspace
/// member to hold a valid green covering unit when a non-per-member step other
/// than `CodegenTests` is covered by a per-member step (e.g. `smoke-journeys`
/// covered by `pre-merge`).
fn verify_covered_unit(
    problems: &mut Vec<String>,
    origins: &mut BTreeSet<String>,
    earlier: &mut Earlier<'_>,
    (head, tree): (&str, &str),
    (units, members): (&BTreeMap<String, Outcome>, &BTreeSet<String>),
    (step, covering, member, label): (Step, Step, Option<&str>, &str),
) {
    let name = step.name();
    if !step.per_member() && covering.per_member() && step != Step::CodegenTests {
        if members.is_empty() {
            problems.push(format!("{name} has no result{label}"));
            return;
        }
        for cov_member in members {
            let cov_key = unit(covering, Some(cov_member));
            let cov_label = format!(" (covered by {} for {cov_member})", covering.name());
            match units.get(&cov_key) {
                None => problems.push(format!("{name} has no result{cov_label}")),
                Some(outcome) => check_outcome(
                    problems,
                    origins,
                    earlier,
                    (head, tree),
                    (name, &cov_label, &cov_key),
                    outcome,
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
    match units.get(&cov_key) {
        None => problems.push(format!("{name} has no result{label}")),
        Some(outcome) => check_outcome(
            problems,
            origins,
            earlier,
            (head, tree),
            (name, label, &cov_key),
            outcome,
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
    (root, records, key, docs_build_dir): (&Path, &Path, &Key, &Path),
    (head, tree, host, form, now, observe_t2): (&str, &str, &str, Form, u64, bool),
    (name, label, checked_key): (&str, &str, &str),
    outcome: &Outcome,
) {
    if !outcome.green {
        if form == Form::T2 && observe_t2 {
            return;
        }
        problems.push(format!(
            "{name} is red on {}{label}",
            short(&outcome.origin)
        ));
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
        check_docs_axe_content_key(
            problems,
            origins,
            (root, records, key, docs_build_dir),
            (head, host, form, now),
            (name, label),
            outcome,
            content_key,
        );
    } else {
        check_outcome(
            problems,
            origins,
            earlier,
            (head, tree),
            (name, label, checked_key),
            outcome,
        );
    }
}

fn check_docs_axe_content_key(
    problems: &mut Vec<String>,
    origins: &mut BTreeSet<String>,
    (root, records, key, docs_build_dir): (&Path, &Path, &Key, &Path),
    (head, host, form, now): (&str, &str, Form, u64),
    (name, label): (&str, &str),
    outcome: &Outcome,
    content_key: &str,
) {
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
/// ancestor records.
fn check_outcome(
    problems: &mut Vec<String>,
    origins: &mut BTreeSet<String>,
    earlier: &mut Earlier<'_>,
    (head, tree): (&str, &str),
    (name, label, checked_key): (&str, &str, &str),
    outcome: &Outcome,
) {
    if !outcome.green {
        problems.push(format!(
            "{name} is red on {}{label}",
            short(&outcome.origin)
        ));
    } else if outcome.origin == head {
        if outcome.tree != tree {
            problems.push(format!(
                "{name}{label} ran on the tree {}, not {head}'s",
                outcome.tree
            ));
        }
    } else {
        match earlier.holds(head, checked_key, outcome) {
            Ok(()) => {
                origins.insert(outcome.origin.clone());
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
    key: &'a Key,
    read: BTreeMap<String, Result<GateRun, String>>,
}

impl<'a> Earlier<'a> {
    const fn new(root: &'a Path, records: &'a Path, key: &'a Key) -> Self {
        Self {
            root,
            records,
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
        let (records, key) = (self.records, self.key);
        let record = self.read.entry(origin.clone()).or_insert_with(|| {
            runs::read(records, origin, key).map_err(|error| format!("{error:#}"))
        });
        let record = record.as_ref().map_err(Clone::clone)?;
        if record.units.get(unit) != Some(outcome) {
            return Err(format!(
                "its record does not hold that green result of {unit}"
            ));
        }
        Ok(())
    }
}

/// One observed test outcome from a runner's JUnit XML report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedOutcome {
    pub(crate) runner: String,
    pub(crate) id: String,
    pub(crate) passed: bool,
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
    /// Entries in `ci/known-failures.toml` that now passed: emit a reminder to
    /// remove them from the ratchet.
    pub(crate) newly_passing: Vec<KnownFailure>,
}

impl RatchetVerdict {
    /// Whether this verdict blocks a merge in standard blocking `T2` mode
    /// (`observe_t2 == false`).
    pub(crate) fn blocks_merge(&self, observe_t2: bool) -> bool {
        !observe_t2 && !self.new_failures.is_empty()
    }
}

/// Evaluates `outcomes` against `known` in no-new-red ratchet mode:
/// - failing tests in `known` are recorded in `known_failures_hit` (non-blocking);
/// - failing tests not in `known` are recorded in `new_failures` (blocking);
/// - passing tests in `known` are recorded in `newly_passing` (ratchet-cleanup reminder).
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

/// CLI entry point for `xtask gate evaluate-ratchet` (`#4212`): reads JUnit
/// XML files (or directories of `.xml` files), judges them against
/// `ci/known-failures.toml`, emits ratchet cleanup reminders and known-failure
/// notes, and exits 0 when no new failures occur (or when `--observe-t2` is set).
///
/// Fails closed when `exit_status != 0` and no JUnit test failure accounts for
/// the non-zero exit (for example, a build error or runner crash before JUnit
/// was written), unless `--observe-t2` is active.
pub(super) fn evaluate_ratchet(
    root: &Path,
    junit_paths: &[PathBuf],
    observe_t2: bool,
    exit_status: i32,
    non_test_failure: bool,
) -> Result<ExitCode> {
    let known = known_failures::read(root)?;
    let xml_files = super::collect_xml_files(junit_paths)?;
    let mut outcomes = Vec::new();
    for file in &xml_files {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("reading JUnit XML {}", file.display()))?;
        let runner = junit::infer_runner(file);
        for case in junit::test_cases(runner, &text)
            .with_context(|| format!("parsing JUnit XML {}", file.display()))?
        {
            match case.ending {
                Ending::Passed => outcomes.push(ObservedOutcome {
                    runner: runner.to_owned(),
                    id: case.test,
                    passed: true,
                }),
                Ending::Failed => outcomes.push(ObservedOutcome {
                    runner: runner.to_owned(),
                    id: case.test,
                    passed: false,
                }),
                Ending::Skipped => {}
            }
        }
    }
    let verdict = evaluate_no_new_red(&outcomes, &known);
    for entry in &verdict.newly_passing {
        output::line(&format!(
            "note[ratchet-cleanup] {} {}: listed in {} ({}) but now passes — remove it from the ratchet",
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
                "note[observe-t2] {runner} {id}: new failure observed during --observe-t2 ramp (non-blocking)"
            ));
        } else {
            output::error(&format!(
                "error[new-failure] {runner} {id}: not in {}; blocks T2 merge",
                known_failures::MANIFEST
            ));
        }
    }
    let unaccounted_exit = non_test_failure
        || (exit_status != 0
            && verdict.known_failures_hit.is_empty()
            && verdict.new_failures.is_empty());
    if unaccounted_exit {
        if observe_t2 {
            output::line(&format!(
                "note[observe-t2] step exited {exit_status} with unaccounted non-JUnit failure; non-blocking during --observe-t2 ramp"
            ));
        } else {
            output::error(&format!(
                "error[unaccounted-failure] step exited {exit_status} with a non-JUnit or crash failure not accounted for in {}; blocks T2 merge",
                known_failures::MANIFEST
            ));
        }
    }
    if verdict.blocks_merge(observe_t2) || (unaccounted_exit && !observe_t2) {
        Ok(ExitCode::from(1))
    } else {
        Ok(ExitCode::SUCCESS)
    }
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
        assert!(!verdict.blocks_merge(false));
    }
}
