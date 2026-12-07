//! The scan of the results store after each ingest (ADR 0064; TESTING.md,
//! After merge and Live checks): a test that passed and failed on the same
//! tree hash and configuration (OS, architecture, runtime), in any tiers or
//! attempts, is flaky and gets one `flaky-test` issue, reopened when it
//! recurs after the issue closed; a Live check (the `live` tier) whose last
//! result failed, or whose last three were inconclusive, opens or updates
//! its one `live-check` issue. A new issue goes to the spec whose ticket
//! added the test or declared the Live check (ADR 0136), or to triage when
//! none is found.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result};

use crate::check::Finding;
use crate::github::Api;
use crate::issues::{Issues, Label};
use crate::live_checks::{LIVE_CHECKS, LiveChecks};
use crate::output;
use crate::owners::{Added, Owners};
use crate::results::{self, Outcome, TestRun};

/// The tier Live checks report under (ADR 0064).
const LIVE_TIER: &str = "live";

/// Inconclusive results in a row that open a Live check's issue (ADR 0064).
const INCONCLUSIVE_IN_A_ROW: usize = 3;

/// A test, as its runner names it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct TestKey {
    runner: String,
    test: String,
}

/// The inputs a flaky test's results share: the tree and the configuration.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Inputs {
    tree: String,
    os: String,
    arch: String,
    runtime: Option<String>,
}

/// One flaky `(test_id, tree_hash, config)` pair detected in the local JUnit
/// store (both passed and failed on identical inputs; ADR 0064 / `#4214`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlakyCandidate {
    pub(crate) runner: String,
    pub(crate) test_id: String,
    pub(crate) tree_hash: String,
    pub(crate) config: String,
    pub(crate) passes: usize,
    pub(crate) failures: usize,
}

/// Summary produced by `xtask results scan` over the local JUnit history store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalScanReport {
    pub(crate) total_runs: usize,
    pub(crate) unique_tests: usize,
    pub(crate) flaky: Vec<FlakyCandidate>,
}

impl LocalScanReport {
    /// Renders a local Markdown health summary and exact same-day quarantine
    /// report for `quarantine.toml`.
    pub(crate) fn render_markdown_summary(&self) -> String {
        let mut out = format!(
            "# T3 Test Health & Flake Scan Summary\n\n\
             - **Total ingested test runs:** {}\n\
             - **Unique tests observed:** {}\n\
             - **Flaky `(test_id, tree_hash, config)` pairs detected:** {}\n\n",
            self.total_runs,
            self.unique_tests,
            self.flaky.len()
        );
        if self.flaky.is_empty() {
            out.push_str(
                "No flaky tests detected across identical `(test_id, tree_hash, config)` groups.\n",
            );
            return out;
        }
        out.push_str(
            "## Quarantine Report (same-day `quarantine.toml` action)\n\n\
             | Runner | Test ID | Tree Hash | Config | Passes | Failures |\n\
             |---|---|---|---|---|---|\n",
        );
        for item in &self.flaky {
            let _ = writeln!(
                out,
                "| `{}` | `{}` | `{}` | `{}` | {} | {} |",
                item.runner, item.test_id, item.tree_hash, item.config, item.passes, item.failures
            );
        }
        out.push_str("\n### Same-day quarantine commands\n\n```bash\n");
        let unique_commands: BTreeSet<(&str, &str)> = self
            .flaky
            .iter()
            .map(|item| (item.runner.as_str(), item.test_id.as_str()))
            .collect();
        for (runner, test_id) in unique_commands {
            let _ = writeln!(
                out,
                "just quarantine-triage {runner} {test_id:?} <flaky-issue-number> --write",
            );
        }
        out.push_str("```\n");
        out
    }
}

fn build_local_report(test_runs: &[&TestRun]) -> LocalScanReport {
    let unique_tests = test_runs
        .iter()
        .map(|run| (&run.runner, &run.test))
        .collect::<BTreeSet<_>>()
        .len();
    let mut flaky = Vec::new();
    for (test, groups) in flaky_tests(test_runs) {
        for (inputs, runs) in groups {
            let passes = runs
                .iter()
                .filter(|run| run.outcome == Outcome::Passed)
                .count();
            let failures = runs
                .iter()
                .filter(|run| run.outcome == Outcome::Failed)
                .count();
            let config = match inputs.runtime.as_deref() {
                Some(runtime) => format!("{}/{}/{}", inputs.os, inputs.arch, runtime),
                None => format!("{}/{}", inputs.os, inputs.arch),
            };
            flaky.push(FlakyCandidate {
                runner: test.runner.clone(),
                test_id: test.test.clone(),
                tree_hash: inputs.tree,
                config,
                passes,
                failures,
            });
        }
    }
    LocalScanReport {
        total_runs: test_runs.len(),
        unique_tests,
        flaky,
    }
}

fn write_summary(summary_path: &Path, report: &LocalScanReport) -> Result<()> {
    if let Some(parent) = summary_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating summary directory `{}`", parent.display()))?;
    }
    std::fs::write(summary_path, report.render_markdown_summary())
        .with_context(|| format!("writing health summary `{}`", summary_path.display()))
}

/// Which months of the results store [`scan`] / [`scan_local`] read (`#4474` N-03).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ScanWindow {
    /// Current UTC month and the immediately preceding month (default bounded scan).
    MonthAndPrevious(jiff::civil::Date),
    /// Full history across every month in the results store (`--all`).
    All,
}

impl ScanWindow {
    /// Default bounded window: today's UTC month and the preceding month.
    pub(crate) fn current_two_months() -> Self {
        let today = jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date();
        Self::MonthAndPrevious(today)
    }
}

/// Scans the local JUnit results store without contacting GitHub, returning
/// every `(test_id, tree_hash, config)` pair showing both pass and fail and
/// optionally writing the Markdown health and quarantine summary.
pub(crate) fn scan_local(
    store: &Path,
    summary_path: Option<&Path>,
    window: ScanWindow,
) -> Result<LocalScanReport> {
    let attempts = match window {
        ScanWindow::MonthAndPrevious(today) => results::read_month_and_previous(store, today)?,
        ScanWindow::All => results::read_all(store)?,
    };
    let test_runs: Vec<&TestRun> = attempts
        .iter()
        .flat_map(|attempt| &attempt.test_runs)
        .collect();
    let report = build_local_report(&test_runs);
    if let Some(path) = summary_path {
        write_summary(path, &report)?;
    }
    Ok(report)
}

/// Scans the store at `store` and opens, updates or reopens the issues
/// through `api` in `repository`. Fails on a Live check that
/// `ci/live-checks.toml` does not declare, after keeping its issue.
pub(crate) fn scan(
    root: &Path,
    store: &Path,
    api: &Api<'_>,
    repository: &str,
    summary_path: Option<&Path>,
    window: ScanWindow,
) -> Result<Vec<Finding>> {
    let live_checks = LiveChecks::read(root)?;
    let mut findings = Vec::new();
    let attempts = match window {
        ScanWindow::MonthAndPrevious(today) => results::read_month_and_previous(store, today)?,
        ScanWindow::All => results::read_all(store)?,
    };
    let test_runs: Vec<&TestRun> = attempts
        .iter()
        .flat_map(|attempt| &attempt.test_runs)
        .collect();
    if let Some(path) = summary_path {
        let report = build_local_report(&test_runs);
        write_summary(path, &report)?;
    }
    let mut issues = Issues::new(api, repository);
    let owners = Owners::new(api, repository);
    for (test, groups) in flaky_tests(&test_runs) {
        let latest = groups
            .values()
            .flatten()
            .map(|test_run| test_run.started_at)
            .max();
        let Some(latest) = latest else { continue };
        let title = format!("Flaky test: {} ({})", test.test, test.runner);
        let key = format!("{} {}", test.runner, test.test);
        let body = flaky_test_body(&test, &groups);
        issues.keep(Label::FlakyTest, &key, &title, &body, latest, || {
            added_test(&test).map_or(Ok(None), |added| owners.of_added(root, &added))
        })?;
    }
    for (check, last) in failing_live_checks(&test_runs) {
        let area = if let Some(area) = live_checks.area(&check) {
            format!("area {area}")
        } else {
            findings.push(Finding::new(
                "undeclared-live-check",
                check.as_str(),
                format!("declare the Live check and its owning area in {LIVE_CHECKS}"),
            ));
            "area undeclared".to_owned()
        };
        let title = format!("Live check: {check} ({area})");
        let body = live_check_body(&check, &area, &last);
        let latest = last.iter().map(|test_run| test_run.started_at).max();
        let Some(latest) = latest else { continue };
        issues.keep(Label::LiveCheck, &check, &title, &body, latest, || {
            let added = Added {
                text: format!("\"{check}\""),
                files: Some(LIVE_CHECKS.to_owned()),
            };
            owners.of_added(root, &added)
        })?;
    }
    for action in issues.actions() {
        output::line(action);
    }
    Ok(findings)
}

/// The text that first wrote `test` in the source: a nextest test's function
/// (an rstest case's leaf is its case, under its function), a pytest test's
/// function without its parameters, a Vitest or Playwright test's own title,
/// the last of its titles, searched in the runner's test files, so an
/// earlier mention elsewhere does not count. None for another runner.
fn added_test(test: &TestKey) -> Option<Added> {
    added_test_for(&test.runner, &test.test)
}

/// The text that first wrote `test` for `runner` in the source, used for
/// ADR 0136 spec/milestone ownership resolution (`scan`, `bisect`).
pub(crate) fn added_test_for(runner: &str, test: &str) -> Option<Added> {
    let (written, files) = match runner {
        "nextest" => {
            let path = test.split_once(' ').map_or(test, |(_, path)| path);
            let mut segments = path.rsplit("::");
            let leaf = segments.next()?;
            let is_case = leaf
                .strip_prefix("case_")
                .is_some_and(|rest| rest.starts_with(|first: char| first.is_ascii_digit()));
            let function = if is_case { segments.next()? } else { leaf };
            (format!("fn {function}("), ":(glob)**/*.rs")
        }
        "pytest" => {
            let leaf = test.rsplit("::").next()?;
            let function = leaf.split_once('[').map_or(leaf, |(function, _)| function);
            (format!("def {function}("), ":(glob)**/test_*.py")
        }
        "vitest" => (own_title(test).to_owned(), ":(glob)**/*.test.*"),
        "playwright" => (own_title(test).to_owned(), ":(glob)**/*.spec.*"),
        _ => return None,
    };
    (!written.is_empty()).then(|| Added {
        text: written,
        files: Some(files.to_owned()),
    })
}

/// A Vitest or Playwright test's own title: the last of its titles.
fn own_title(test: &str) -> &str {
    [" › ", " > "].iter().fold(test, |title, separator| {
        title.rsplit(separator).next().unwrap_or(title)
    })
}

/// Each flaky test, with the results of each of its inputs that both passed
/// and failed.
fn flaky_tests<'a>(
    test_runs: &[&'a TestRun],
) -> BTreeMap<TestKey, BTreeMap<Inputs, Vec<&'a TestRun>>> {
    let mut by_test: BTreeMap<TestKey, BTreeMap<Inputs, Vec<&TestRun>>> = BTreeMap::new();
    for test_run in test_runs {
        if test_run.tier == LIVE_TIER {
            continue;
        }
        let test = TestKey {
            runner: test_run.runner.clone(),
            test: test_run.test.clone(),
        };
        let inputs = Inputs {
            tree: test_run.tree.clone(),
            os: test_run.os.clone(),
            arch: test_run.arch.clone(),
            runtime: test_run.runtime.clone(),
        };
        by_test
            .entry(test)
            .or_default()
            .entry(inputs)
            .or_default()
            .push(test_run);
    }
    by_test
        .into_iter()
        .filter_map(|(test, groups)| {
            let flaky: BTreeMap<_, _> = groups
                .into_iter()
                .filter(|(_, runs)| {
                    let has = |outcome| runs.iter().any(|run| run.outcome == outcome);
                    has(Outcome::Passed) && has(Outcome::Failed)
                })
                .collect();
            (!flaky.is_empty()).then_some((test, flaky))
        })
        .collect()
}

/// Each Live check whose last result failed or whose last three were
/// inconclusive, with its last results, oldest first.
fn failing_live_checks<'a>(test_runs: &[&'a TestRun]) -> BTreeMap<String, Vec<&'a TestRun>> {
    let mut by_check: BTreeMap<String, Vec<&TestRun>> = BTreeMap::new();
    for test_run in test_runs.iter().filter(|run| run.tier == LIVE_TIER) {
        by_check
            .entry(test_run.test.clone())
            .or_default()
            .push(test_run);
    }
    by_check
        .into_iter()
        .filter_map(|(check, mut results)| {
            results.sort_by_key(|run| (run.started_at, run.run, run.attempt));
            let last = results.last()?;
            let tail = &results[results.len().saturating_sub(INCONCLUSIVE_IN_A_ROW)..];
            let inconclusive = tail.len() == INCONCLUSIVE_IN_A_ROW
                && tail.iter().all(|run| run.outcome == Outcome::Inconclusive);
            (last.outcome == Outcome::Failed || inconclusive).then(|| (check, tail.to_vec()))
        })
        .collect()
}

fn flaky_test_body(test: &TestKey, groups: &BTreeMap<Inputs, Vec<&TestRun>>) -> String {
    let mut body = format!(
        "`{}` ({}) passed and failed with the same inputs: the same tree hash and configuration (ADR 0064).\n\n\
         Quarantine it the same day: add it to `quarantine.toml` with this issue (TESTING.md, A flaky test found after merge).\n\n\
         | Tree | OS | Architecture | Runtime | Run | Attempt | Tier | Job | Outcome | Runs | Order seed | `Entropy` seed | Commit |\n\
         |---|---|---|---|---|---|---|---|---|---|---|---|---|\n",
        test.test, test.runner
    );
    for (inputs, test_runs) in groups {
        let mut rows: BTreeMap<_, usize> = BTreeMap::new();
        for run in test_runs {
            let row = (
                run.started_at,
                run.run,
                run.attempt,
                run.tier.as_str(),
                run.job.as_str(),
                run.outcome.name(),
                run.order_seed.as_deref().unwrap_or("-"),
                run.entropy_seed.as_deref().unwrap_or("-"),
                run.commit.as_str(),
            );
            *rows.entry(row).or_default() += 1;
        }
        for ((_, run, attempt, tier, job, outcome, order, entropy, commit), count) in rows {
            let _ = writeln!(
                body,
                "| `{}` | {} | {} | {} | {run} | {attempt} | {tier} | {job} | {outcome} | {count} | {order} | {entropy} | `{commit}` |",
                inputs.tree,
                inputs.os,
                inputs.arch,
                inputs.runtime.as_deref().unwrap_or("-"),
            );
        }
    }
    body
}

fn live_check_body(check: &str, area: &str, last: &[&TestRun]) -> String {
    let mut body = format!(
        "The Live check `{check}`, owned by {area} (ADR 0037), failed, or was inconclusive {INCONCLUSIVE_IN_A_ROW} times in a row (ADR 0064).\n\n\
         State its cause in a comment starting `Cause:` within two business days, or `xtask release check` holds the next minor's promotion. This issue closes once the cause is fixed in Goodfetch, \
         or attributed to an external party with a linked upstream report.\n\n\
         | Started | Run | Attempt | Job | Outcome | Commit |\n|---|---|---|---|---|---|\n"
    );
    for run in last {
        let _ = writeln!(
            body,
            "| {} | {} | {} | {} | {} | `{}` |",
            run.started_at,
            run.run,
            run.attempt,
            run.job,
            run.outcome.name(),
            run.commit
        );
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::{LocalGateStatus, LocalIngest, ingest_local};

    #[expect(
        clippy::too_many_arguments,
        reason = "test fixture helper forwards distinct local-ingest fields"
    )]
    fn ingest_fixture(
        root: &Path,
        store: &Path,
        filename: &str,
        xml: &str,
        status: LocalGateStatus,
        commit: &str,
        tree: &str,
        order_seed: &str,
    ) {
        let path = root.join(filename);
        std::fs::write(&path, xml).unwrap();
        ingest_local(&LocalIngest {
            root,
            store: store.to_path_buf(),
            form: "t3".to_owned(),
            suite: Some("t3".to_owned()),
            tier: "t3".to_owned(),
            status,
            commit: Some(commit.to_owned()),
            tree: Some(tree.to_owned()),
            branch: Some("main".to_owned()),
            order_seed: Some(order_seed.to_owned()),
            entropy_seed: None,
            junit_paths: vec![path],
        })
        .unwrap();
    }

    #[test]
    fn local_scan_flags_pass_and_fail_on_identical_test_tree_and_config_and_renders_quarantine_report()
     {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("results-store");
        let commit_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let tree_a = "1111111111111111111111111111111111111111";

        ingest_fixture(
            dir.path(),
            &store,
            "pass.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="3" failures="0">
  <testsuite name="goodfetch-engine::it" tests="3" failures="0">
    <testcase classname="goodfetch-engine::it" name="flaky::races_sometimes" time="0.1"/>
    <testcase classname="goodfetch-engine::it" name="stable::always_green" time="0.1"/>
    <testcase classname="goodfetch-engine::it" name="regression::breaks_on_new_tree" time="0.1"/>
  </testsuite>
</testsuites>"#,
            LocalGateStatus::Pass,
            commit_a,
            tree_a,
            "42",
        );

        ingest_fixture(
            dir.path(),
            &store,
            "fail.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="1">
  <testsuite name="goodfetch-engine::it" tests="2" failures="1">
    <testcase classname="goodfetch-engine::it" name="flaky::races_sometimes" time="0.2">
      <failure message="timed out">race lost</failure>
    </testcase>
    <testcase classname="goodfetch-engine::it" name="stable::always_green" time="0.1"/>
  </testsuite>
</testsuites>"#,
            LocalGateStatus::Fail,
            commit_a,
            tree_a,
            "99",
        );

        ingest_fixture(
            dir.path(),
            &store,
            "other-tree.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="1">
  <testsuite name="goodfetch-engine::it" tests="1" failures="1">
    <testcase classname="goodfetch-engine::it" name="regression::breaks_on_new_tree" time="0.2">
      <failure message="assertion failed">broken in tree B</failure>
    </testcase>
  </testsuite>
</testsuites>"#,
            LocalGateStatus::Fail,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "2222222222222222222222222222222222222222",
            "42",
        );

        let summary_path = dir.path().join("t3-health-summary.md");
        let report = scan_local(
            &store,
            Some(&summary_path),
            ScanWindow::current_two_months(),
        )
        .unwrap();

        assert_eq!(report.flaky.len(), 1, "expected exactly 1 flaky candidate");
        let candidate = &report.flaky[0];
        assert_eq!(candidate.runner, "nextest");
        assert_eq!(
            candidate.test_id,
            "goodfetch-engine::it flaky::races_sometimes"
        );
        assert_eq!(candidate.tree_hash, tree_a);
        assert_eq!(candidate.passes, 1);
        assert_eq!(candidate.failures, 1);

        let summary = std::fs::read_to_string(&summary_path).unwrap();
        assert!(summary.contains("goodfetch-engine::it flaky::races_sometimes"));
        assert!(summary.contains(tree_a));
        assert!(summary.contains("quarantine.toml"));
        assert!(summary.contains("just quarantine-triage"));
        assert!(!summary.contains("regression::breaks_on_new_tree"));
        assert!(!summary.contains("stable::always_green"));
    }

    #[test]
    fn local_scan_groups_nextest_stress_iterations_into_canonical_flaky_pair() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("results-store");
        let commit_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let tree_a = "1111111111111111111111111111111111111111";

        ingest_fixture(
            dir.path(),
            &store,
            "nextest-stress.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="1">
  <testsuite name="goodfetch-engine::it@stress-0" tests="1" failures="0">
    <testcase classname="goodfetch-engine::it" name="flaky::races_sometimes" time="0.1"/>
  </testsuite>
  <testsuite name="goodfetch-engine::it@stress-1" tests="1" failures="1">
    <testcase classname="goodfetch-engine::it" name="flaky::races_sometimes" time="0.2">
      <failure message="timed out">race lost</failure>
    </testcase>
  </testsuite>
</testsuites>"#,
            LocalGateStatus::Fail,
            commit_a,
            tree_a,
            "42",
        );

        let report = scan_local(&store, None, ScanWindow::current_two_months()).unwrap();
        assert_eq!(
            report.flaky.len(),
            1,
            "expected @stress-0 pass + @stress-1 fail to produce 1 flaky pair"
        );
        let candidate = &report.flaky[0];
        assert_eq!(candidate.runner, "nextest");
        assert_eq!(
            candidate.test_id,
            "goodfetch-engine::it flaky::races_sometimes"
        );
        assert_eq!(candidate.passes, 1);
        assert_eq!(candidate.failures, 1);
    }

    fn find_archives(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                find_archives(&path, out);
            } else if path.to_string_lossy().ends_with(".tar.gz") {
                out.push(path);
            }
        }
    }

    /// N-03: bounded `MonthAndPrevious` window skips archives older than two
    /// months while `ScanWindow::All` (`--all`) includes them.
    #[test]
    fn scan_window_bounds_to_two_months_unless_all_requested() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("results-store");
        let commit_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let tree_a = "1111111111111111111111111111111111111111";

        ingest_fixture(
            dir.path(),
            &store,
            "recent.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0">
  <testsuite name="goodfetch-engine::it" tests="1" failures="0">
    <testcase classname="goodfetch-engine::it" name="recent::ok" time="0.1"/>
  </testsuite>
</testsuites>"#,
            LocalGateStatus::Pass,
            commit_a,
            tree_a,
            "42",
        );

        // Move the ingested archive into an older month folder (2024/01) so
        // only ScanWindow::All reads it when scanning as of 2026-12-05.
        let runs_dir = store.join("runs");
        let mut archives = Vec::new();
        find_archives(&runs_dir, &mut archives);
        assert_eq!(archives.len(), 1);
        let old_dir = runs_dir.join("2024").join("01");
        std::fs::create_dir_all(&old_dir).unwrap();
        let archive_name = archives[0].file_name().unwrap().to_owned();
        std::fs::rename(&archives[0], old_dir.join(archive_name)).unwrap();

        let bounded = scan_local(
            &store,
            None,
            ScanWindow::MonthAndPrevious(jiff::civil::date(2026, 12, 5)),
        )
        .unwrap();
        assert_eq!(
            bounded.total_runs, 0,
            "bounded scan must skip archives outside current and previous month"
        );

        let full = scan_local(&store, None, ScanWindow::All).unwrap();
        assert_eq!(
            full.total_runs, 1,
            "--all scan must include historical archives from older months"
        );
    }

    #[test]
    fn render_markdown_summary_keeps_all_evidence_rows_and_deduplicates_quarantine_commands() {
        let report = LocalScanReport {
            total_runs: 10,
            unique_tests: 2,
            flaky: vec![
                FlakyCandidate {
                    runner: "vitest".to_owned(),
                    test_id: "frontier > addSeeds".to_owned(),
                    tree_hash: "3333333333333333333333333333333333333333".to_owned(),
                    config: "linux/x64/node-24".to_owned(),
                    passes: 2,
                    failures: 1,
                },
                FlakyCandidate {
                    runner: "nextest".to_owned(),
                    test_id: "goodfetch-engine::it flaky::race".to_owned(),
                    tree_hash: "1111111111111111111111111111111111111111".to_owned(),
                    config: "linux/x64".to_owned(),
                    passes: 1,
                    failures: 1,
                },
                FlakyCandidate {
                    runner: "vitest".to_owned(),
                    test_id: "frontier > addSeeds".to_owned(),
                    tree_hash: "2222222222222222222222222222222222222222".to_owned(),
                    config: "linux/x64/node-24".to_owned(),
                    passes: 3,
                    failures: 1,
                },
                FlakyCandidate {
                    runner: "vitest".to_owned(),
                    test_id: "frontier > addSeeds".to_owned(),
                    tree_hash: "1111111111111111111111111111111111111111".to_owned(),
                    config: "macos/arm64/node-24".to_owned(),
                    passes: 1,
                    failures: 2,
                },
            ],
        };

        let summary = report.render_markdown_summary();
        let (table_part, commands_part) = summary
            .split_once("### Same-day quarantine commands")
            .expect("summary must include quarantine commands section");

        // All 4 evidence rows remain visible in the Markdown table.
        assert_eq!(
            table_part.matches("frontier > addSeeds").count(),
            3,
            "all 3 recurring evidence rows must stay in the table:\n{table_part}"
        );
        assert_eq!(
            table_part
                .matches("goodfetch-engine::it flaky::race")
                .count(),
            1
        );

        // Commands block deduplicates by (runner, test_id) in deterministic sorted order.
        let command_lines: Vec<&str> = commands_part
            .lines()
            .filter(|line| line.starts_with("just quarantine-triage "))
            .collect();
        assert_eq!(
            command_lines,
            vec![
                "just quarantine-triage nextest \"goodfetch-engine::it flaky::race\" <flaky-issue-number> --write",
                "just quarantine-triage vitest \"frontier > addSeeds\" <flaky-issue-number> --write",
            ],
            "expected deduplicated, sorted quarantine commands:\n{commands_part}"
        );
    }
}
