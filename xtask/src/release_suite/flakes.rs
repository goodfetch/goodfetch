//! Audited 1x targeted retry helpers and post-cell flake issue recording for
//! the Release suite (ADR 0064):
//! - [`inspect_failures`] validates an attempt-1 JUnit XML report and emits
//!   exact canonical failing test IDs plus runner-native filter arguments only
//!   for `1..=2` isolated failures (failing closed on 0 failures, `> 2`
//!   failures, malformed/truncated XML, synthetic unhandled errors, or
//!   unattributed suite-level failures/errors);
//! - [`merge_retry_junit`] filters attempt 2 strictly to the `1..=2` retried
//!   failing test IDs, verifies attempt 2 passed them with zero failures (while
//!   allowing sibling-project `<skipped/>` entries for multi-project Playwright
//!   specs), and patches only those failing `<testcase>` entries in-place in
//!   attempt 1 while preserving every `<testsuite>` attribute (including
//!   `hostname`) and every other passing or skipped test case intact for
//!   `xtask features audit` and `xtask junit-summary`;
//! - [`record_flakes`] scans downloaded `**/release-flake-audit.{json,tsv}`
//!   audit files after Release cells finish and opens, updates, or reopens one
//!   `flaky-test` issue per `(runner, test_id)` through [`Issues::keep`] and
//!   [`Owners::of_added`] (ADR 0136), skipping cleanly on a missing GitHub
//!   token or HTTP 403.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail, ensure};
use jiff::Timestamp;
use quick_xml::events::{BytesEnd, BytesStart, Event};
use quick_xml::{Reader, Writer, XmlVersion};
use serde::{Deserialize, Serialize};

use crate::github::Api;
use crate::issues::{Issues, Label};
use crate::junit::{self, Ending, TestCase};
use crate::output;
use crate::owners::{Added, Owners};

/// Maximum isolated failing test cases eligible for an ADR 0064 1x targeted
/// retry in a Release cell.
const MAX_ISOLATED_FAILURES: usize = 2;

const AUDIT_JSON_FILE: &str = "release-flake-audit.json";
const AUDIT_TSV_FILE: &str = "release-flake-audit.tsv";
const VITEST_UNHANDLED_CLASSNAME: &str = "vitest unhandled errors";
const VITEST_UNHANDLED_PREFIX: &str = "vitest unhandled errors > ";

/// Test runners eligible for Release suite audited 1x targeted retries.
#[derive(
    clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[value(rename_all = "lowercase")]
pub(crate) enum FlakeRunner {
    Nextest,
    Vitest,
    Playwright,
    Pytest,
}

impl FlakeRunner {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Nextest => "nextest",
            Self::Vitest => "vitest",
            Self::Playwright => "playwright",
            Self::Pytest => "pytest",
        }
    }

    fn parse_name(raw: &str) -> Result<Self> {
        match raw.trim() {
            "nextest" => Ok(Self::Nextest),
            "vitest" => Ok(Self::Vitest),
            "playwright" => Ok(Self::Playwright),
            "pytest" => Ok(Self::Pytest),
            other => bail!(
                "unsupported flake runner `{other}`; expected nextest, vitest, playwright, or pytest"
            ),
        }
    }
}

/// JSON payload emitted by `xtask release-suite inspect-failures`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InspectedFailures {
    pub(crate) runner: FlakeRunner,
    pub(crate) ids: Vec<String>,
    pub(crate) args: Vec<String>,
}

/// One `FAIL -> PASS` retry record written by `ci/release/cell.sh` into
/// `target/junit/release-flake-audit.{json,tsv}`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct FlakeAuditRecord {
    pub(crate) cell: String,
    pub(crate) runner: FlakeRunner,
    pub(crate) test_id: String,
    pub(crate) commit: String,
    #[serde(default)]
    pub(crate) run_url: String,
}

/// CLI entrypoint for `xtask release-suite inspect-failures`.
#[expect(
    clippy::disallowed_methods,
    reason = "xtask is a synchronous CLI binary reading a JUnit XML report"
)]
pub(crate) fn inspect_failures(runner: FlakeRunner, junit_path: &Path) -> Result<ExitCode> {
    let xml = std::fs::read_to_string(junit_path)
        .with_context(|| format!("reading JUnit XML `{}`", junit_path.display()))?;
    let inspected = inspect_failures_xml(runner, &xml)
        .with_context(|| format!("inspecting `{}`", junit_path.display()))?;
    let rendered =
        serde_json::to_string(&inspected).context("serializing inspect-failures output as JSON")?;
    output::line(&rendered);
    Ok(ExitCode::SUCCESS)
}

/// CLI entrypoint for `xtask release-suite merge-retry-junit`.
#[expect(
    clippy::disallowed_methods,
    reason = "xtask is a synchronous CLI binary reading and writing JUnit XML files"
)]
pub(crate) fn merge_retry_junit(
    runner: FlakeRunner,
    attempt1_path: &Path,
    attempt2_path: &Path,
    out_path: &Path,
) -> Result<ExitCode> {
    let attempt1_xml = std::fs::read_to_string(attempt1_path)
        .with_context(|| format!("reading attempt-1 JUnit `{}`", attempt1_path.display()))?;
    let attempt2_xml = std::fs::read_to_string(attempt2_path)
        .with_context(|| format!("reading attempt-2 JUnit `{}`", attempt2_path.display()))?;
    let merged_xml = merge_retry_junit_xml(runner, &attempt1_xml, &attempt2_xml)?;
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating output directory `{}`", parent.display()))?;
    }
    std::fs::write(out_path, merged_xml)
        .with_context(|| format!("writing merged JUnit `{}`", out_path.display()))?;
    Ok(ExitCode::SUCCESS)
}

/// CLI entrypoint for `xtask release-suite record-flakes`.
pub(crate) fn record_flakes(
    root: &Path,
    api: Api<'_>,
    repository: &str,
    audit_dir: &Path,
) -> Result<ExitCode> {
    let records = read_audit_dir(audit_dir)?;
    if records.is_empty() {
        output::line(&format!(
            "release-suite record-flakes: no flake audit entries found in {}",
            audit_dir.display()
        ));
        return Ok(ExitCode::SUCCESS);
    }

    let grouped = group_audit_records(records);
    if api.token.is_none() {
        output::line(&format!(
            "::notice::release-suite record-flakes: no GitHub token available; skipping filing {} flaky-test issue(s)",
            grouped.len()
        ));
        return Ok(ExitCode::SUCCESS);
    }

    let now = now_utc();
    let mut issues = Issues::new(&api, repository);
    let owners = Owners::new(&api, repository);
    for ((runner, test_id), observations) in &grouped {
        let key = format!("{} {test_id}", runner.name());
        let title = format!("Flaky test: {test_id} ({})", runner.name());
        let body = format_flake_issue_body(*runner, test_id, observations);
        let outcome = issues.keep(Label::FlakyTest, &key, &title, &body, now, || {
            source_needle_for_owner(*runner, test_id)
                .map_or(Ok(None), |added| owners.of_added(root, &added))
        });
        if let Err(error) = outcome {
            if is_github_forbidden(&error) {
                output::line(&format!(
                    "::notice::release-suite record-flakes: GitHub returned HTTP 403 while recording flaky-test issues; skipping cleanly ({error:#})"
                ));
                return Ok(ExitCode::SUCCESS);
            }
            return Err(error);
        }
    }
    for action in issues.actions() {
        output::line(action);
    }
    Ok(ExitCode::SUCCESS)
}

/// Validates an attempt-1 JUnit XML report and builds exact runner filter
/// arguments when `1..=2` isolated failures are present.
pub(crate) fn inspect_failures_xml(runner: FlakeRunner, xml: &str) -> Result<InspectedFailures> {
    let cases = junit::test_cases(runner.name(), xml)?;
    ensure!(
        !has_unattributed_suite_failure(xml, &cases)?,
        "JUnit XML contains a suite-level failure or error without <testcase> attribution"
    );

    let failed_cases: Vec<&TestCase> = cases
        .iter()
        .filter(|case| case.ending == Ending::Failed)
        .collect();
    ensure!(
        !failed_cases.is_empty(),
        "JUnit XML reports 0 failed test cases (possible runner crash or non-test failure)"
    );
    ensure!(
        failed_cases.len() <= MAX_ISOLATED_FAILURES,
        "JUnit XML reports {} failed test cases, exceeding the isolated retry cap of {MAX_ISOLATED_FAILURES}",
        failed_cases.len()
    );

    let mut unique_ids = BTreeSet::new();
    for case in &failed_cases {
        if runner == FlakeRunner::Vitest
            && (is_vitest_unhandled_error(&case.classname) || is_vitest_unhandled_error(&case.test))
        {
            bail!(
                "Vitest JUnit reports a synthetic unhandled error (`{}`), which cannot be retried in isolation",
                case.test
            );
        }
        validate_test_id(runner, &case.test)?;
        unique_ids.insert(case.test.clone());
    }

    let ids: Vec<String> = unique_ids.into_iter().collect();
    ensure!(
        !ids.is_empty() && ids.len() <= MAX_ISOLATED_FAILURES,
        "expected 1..={MAX_ISOLATED_FAILURES} unique failing test IDs, found {}",
        ids.len()
    );
    let args = build_runner_filter_args(runner, &ids)?;
    Ok(InspectedFailures { runner, ids, args })
}

struct CapturedSuite {
    attrs: Vec<(String, String)>,
    hostname: Option<String>,
    has_child_suites: bool,
    cases: Vec<CapturedRetryCase>,
}

struct CapturedRetryCase {
    test: String,
    suite: String,
    hostname: Option<String>,
    ending: Ending,
    time_seconds: f64,
    xml_bytes: Vec<u8>,
}

/// Verifies attempt 1 has `1..=2` isolated failures and attempt 2 passed every
/// retried failure with zero failures/errors, filters attempt 2 strictly to
/// the retried failing test IDs (preventing Vitest's non-matching `<skipped/>`
/// siblings or other-shard tests from polluting attempt 1), and patches only
/// those failing `<testcase>` entries in-place in attempt 1 while preserving
/// every `<testsuite>` attribute (including Playwright `hostname`) and every
/// other passing or skipped test case intact.
pub(crate) fn merge_retry_junit_xml(
    runner: FlakeRunner,
    attempt1_xml: &str,
    attempt2_xml: &str,
) -> Result<String> {
    let inspected =
        inspect_failures_xml(runner, attempt1_xml).context("validating attempt-1 JUnit XML")?;
    let attempt1_cases =
        junit::test_cases(runner.name(), attempt1_xml).context("parsing attempt-1 JUnit XML")?;
    let mut attempt1_suites = capture_junit_suites(attempt1_xml, attempt1_cases)
        .context("capturing attempt-1 JUnit suites")?;

    let attempt2_cases =
        junit::test_cases(runner.name(), attempt2_xml).context("parsing attempt-2 JUnit XML")?;
    ensure!(
        !has_unattributed_suite_failure(attempt2_xml, &attempt2_cases)?,
        "attempt-2 JUnit XML contains a suite-level failure or error"
    );
    ensure!(
        !attempt2_cases.is_empty(),
        "attempt-2 JUnit XML contains 0 test cases"
    );
    ensure!(
        attempt2_cases.iter().all(|c| c.ending != Ending::Failed),
        "attempt-2 JUnit XML still contains failing test cases"
    );
    let expected_ids: BTreeSet<&str> = inspected.ids.iter().map(String::as_str).collect();
    let filtered_attempt2: Vec<CapturedRetryCase> =
        capture_junit_suites(attempt2_xml, attempt2_cases)
            .context("capturing attempt-2 JUnit suites")?
            .into_iter()
            .flat_map(|suite| suite.cases)
            .filter(|case| expected_ids.contains(case.test.as_str()))
            .collect();

    validate_filtered_attempt2(runner, &inspected.ids, &filtered_attempt2)?;

    let mut expected_multiset: BTreeMap<(String, Ending), usize> = BTreeMap::new();
    let mut expected_total = 0_usize;
    let mut patched_count = 0_usize;
    for suite in &mut attempt1_suites {
        let suite_hostname = suite.hostname.as_deref();
        for case in &mut suite.cases {
            expected_total += 1;
            if case.ending == Ending::Failed {
                let replacement = find_passing_replacement(
                    runner,
                    &filtered_attempt2,
                    &case.test,
                    &case.suite,
                    suite_hostname,
                )?;
                case.ending = Ending::Passed;
                case.time_seconds = replacement.time_seconds;
                case.xml_bytes.clone_from(&replacement.xml_bytes);
                patched_count += 1;
            }
            *expected_multiset
                .entry((case.test.clone(), case.ending))
                .or_default() += 1;
        }
    }
    ensure!(
        patched_count > 0 && patched_count <= MAX_ISOLATED_FAILURES,
        "expected 1..={MAX_ISOLATED_FAILURES} failing test cases patched in attempt 1, patched {patched_count}"
    );

    let merged_xml = render_patched_junit(&attempt1_suites)?;
    verify_merged_retry_junit(
        runner,
        &merged_xml,
        expected_total,
        &expected_multiset,
        &inspected.ids,
    )?;
    Ok(merged_xml)
}

fn validate_filtered_attempt2(
    runner: FlakeRunner,
    expected_ids: &[String],
    filtered_attempt2: &[CapturedRetryCase],
) -> Result<()> {
    for expected_id in expected_ids {
        let mut matches = filtered_attempt2
            .iter()
            .filter(|c| c.test == *expected_id)
            .peekable();
        ensure!(
            matches.peek().is_some(),
            "retried test `{expected_id}` was missing from attempt-2 JUnit XML"
        );
        let mut saw_pass = false;
        for case in matches {
            ensure!(
                case.ending != Ending::Failed,
                "retried test `{expected_id}` failed in attempt 2"
            );
            if case.ending == Ending::Passed {
                saw_pass = true;
            } else if runner != FlakeRunner::Playwright {
                bail!(
                    "retried test `{expected_id}` did not pass in attempt 2 (ending: {:?})",
                    case.ending
                );
            }
        }
        ensure!(
            saw_pass,
            "retried test `{expected_id}` did not pass in attempt 2 (no passing entry found)"
        );
    }
    Ok(())
}

fn find_passing_replacement<'a>(
    runner: FlakeRunner,
    filtered_attempt2: &'a [CapturedRetryCase],
    test_id: &str,
    suite_name: &str,
    suite_hostname: Option<&str>,
) -> Result<&'a CapturedRetryCase> {
    let passing: Vec<&CapturedRetryCase> = filtered_attempt2
        .iter()
        .filter(|c| c.test == test_id && c.ending == Ending::Passed)
        .collect();
    if runner == FlakeRunner::Playwright
        && let Some(host) = suite_hostname
        && filtered_attempt2
            .iter()
            .any(|c| c.test == test_id && c.hostname.is_some())
    {
        return passing
            .into_iter()
            .find(|c| c.hostname.as_deref() == Some(host))
            .with_context(|| {
                format!(
                    "retried Playwright test `{test_id}` did not pass for project `{host}` in attempt 2"
                )
            });
    }
    passing
        .iter()
        .copied()
        .find(|c| c.suite == suite_name && c.hostname.as_deref() == suite_hostname)
        .or_else(|| passing.iter().copied().find(|c| c.suite == suite_name))
        .or_else(|| passing.first().copied())
        .with_context(|| format!("retried test `{test_id}` did not pass in attempt 2"))
}

struct SuiteCaptureState<I> {
    parsed_iter: I,
    suites: Vec<CapturedSuite>,
    suite_stack: Vec<(usize, usize)>,
    active_case: Option<(CapturedRetryCase, usize)>,
    depth: usize,
}

impl<I: Iterator<Item = TestCase>> SuiteCaptureState<I> {
    fn handle_element(&mut self, element: &BytesStart<'_>, empty: bool) -> Result<()> {
        let ev = || {
            if empty {
                Event::Empty(element.to_owned())
            } else {
                Event::Start(element.to_owned())
            }
        };
        if self.active_case.is_none() && element.local_name().as_ref() == b"testsuite" {
            if let Some(&(parent_idx, _)) = self.suite_stack.last() {
                self.suites[parent_idx].has_child_suites = true;
            }
            let idx = self.suites.len();
            self.suites.push(parse_suite_start(element)?);
            if !empty {
                self.suite_stack.push((idx, self.depth));
            }
        } else if self.active_case.is_none() && element.local_name().as_ref() == b"testcase" {
            let parsed_case = self
                .parsed_iter
                .next()
                .context("JUnit XML <testcase> capture exceeded parsed test count")?;
            let &(suite_idx, _) = self
                .suite_stack
                .last()
                .context("JUnit XML <testcase> appeared outside a <testsuite>")?;
            let mut xml_bytes = Vec::new();
            Writer::new(&mut xml_bytes)
                .write_event(ev())
                .context("writing captured <testcase> element")?;
            let captured = CapturedRetryCase {
                test: parsed_case.test,
                suite: parsed_case.suite,
                hostname: self.suites[suite_idx].hostname.clone(),
                ending: parsed_case.ending,
                time_seconds: parsed_case.duration_seconds,
                xml_bytes,
            };
            if empty {
                self.suites[suite_idx].cases.push(captured);
            } else {
                self.active_case = Some((captured, self.depth));
            }
        } else if let Some((ref mut case, _)) = self.active_case {
            Writer::new(&mut case.xml_bytes)
                .write_event(ev())
                .context("writing captured <testcase> child")?;
        }
        if !empty {
            self.depth += 1;
        }
        Ok(())
    }

    fn handle_end(&mut self, element: &BytesEnd<'_>) -> Result<()> {
        self.depth = self.depth.saturating_sub(1);
        if let Some((ref mut case, start_depth)) = self.active_case {
            Writer::new(&mut case.xml_bytes)
                .write_event(Event::End(element.borrow()))
                .context("writing captured <testcase> end")?;
            if self.depth == start_depth
                && element.local_name().as_ref() == b"testcase"
                && let Some((finished, _)) = self.active_case.take()
            {
                let &(suite_idx, _) = self
                    .suite_stack
                    .last()
                    .context("JUnit XML <testcase> ended outside a <testsuite>")?;
                self.suites[suite_idx].cases.push(finished);
            }
        } else if element.local_name().as_ref() == b"testsuite"
            && self
                .suite_stack
                .last()
                .is_some_and(|&(_, sd)| sd == self.depth)
        {
            self.suite_stack.pop();
        }
        Ok(())
    }
}

fn capture_junit_suites(xml: &str, parsed: Vec<TestCase>) -> Result<Vec<CapturedSuite>> {
    let mut reader = Reader::from_str(xml);
    let mut state = SuiteCaptureState {
        parsed_iter: parsed.into_iter(),
        suites: Vec::new(),
        suite_stack: Vec::new(),
        active_case: None,
        depth: 0,
    };
    loop {
        match reader.read_event().context("parsing JUnit XML")? {
            Event::Eof => break,
            Event::Start(el) => state.handle_element(&el, false)?,
            Event::Empty(el) => state.handle_element(&el, true)?,
            Event::End(el) => state.handle_end(&el)?,
            other => {
                if let Some((ref mut case, _)) = state.active_case {
                    Writer::new(&mut case.xml_bytes)
                        .write_event(other.borrow())
                        .context("writing captured <testcase> content")?;
                }
            }
        }
    }
    ensure!(
        state.active_case.is_none()
            && state.suite_stack.is_empty()
            && state.depth == 0
            && state.parsed_iter.next().is_none(),
        "JUnit XML capture count or closing-tag mismatch"
    );
    Ok(state.suites)
}

fn parse_suite_start(element: &BytesStart<'_>) -> Result<CapturedSuite> {
    let (mut attrs, mut hostname) = (Vec::new(), None);
    for attr in element.attributes() {
        let attr = attr.context("parsing <testsuite> attribute")?;
        let local = attr.key.local_name();
        let key = String::from_utf8(attr.key.as_ref().to_vec())
            .context("decoding <testsuite> attribute name")?;
        let val = attr
            .normalized_value(XmlVersion::Implicit1_0)
            .context("decoding <testsuite> attribute value")?
            .into_owned();
        if local.as_ref() == b"hostname" && !val.trim().is_empty() {
            hostname = Some(val.clone());
        }
        if !matches!(
            local.as_ref(),
            b"tests" | b"failures" | b"errors" | b"skipped" | b"time"
        ) {
            attrs.push((key, val));
        }
    }
    Ok(CapturedSuite {
        attrs,
        hostname,
        has_child_suites: false,
        cases: Vec::new(),
    })
}

fn render_patched_junit(suites: &[CapturedSuite]) -> Result<String> {
    let (mut total_tests, mut total_time, mut suites_xml) = (0_usize, 0.0_f64, Vec::new());
    for suite in suites
        .iter()
        .filter(|s| !(s.has_child_suites && s.cases.is_empty()))
    {
        ensure!(
            suite.cases.iter().all(|c| c.ending != Ending::Failed),
            "merged JUnit XML still contains a failing test case"
        );
        let tests = suite.cases.len();
        let skipped = suite
            .cases
            .iter()
            .filter(|c| c.ending == Ending::Skipped)
            .count();
        let suite_time: f64 = suite.cases.iter().map(|c| c.time_seconds).sum();
        total_tests += tests;
        total_time += suite_time;
        if !suites_xml.is_empty() {
            suites_xml.push(b'\n');
        }
        let (tests_s, skipped_s, time_s) = (
            tests.to_string(),
            skipped.to_string(),
            format!("{suite_time:.3}"),
        );
        let mut start = BytesStart::new("testsuite");
        for (k, v) in &suite.attrs {
            start.push_attribute((k.as_str(), v.as_str()));
        }
        for (k, v) in [
            ("tests", tests_s.as_str()),
            ("failures", "0"),
            ("errors", "0"),
            ("skipped", skipped_s.as_str()),
            ("time", time_s.as_str()),
        ] {
            start.push_attribute((k, v));
        }
        Writer::new(&mut suites_xml).write_event(Event::Start(start))?;
        for case in &suite.cases {
            suites_xml.extend_from_slice(b"\n  ");
            suites_xml.extend_from_slice(&case.xml_bytes);
        }
        suites_xml.push(b'\n');
        Writer::new(&mut suites_xml).write_event(Event::End(BytesEnd::new("testsuite")))?;
    }
    junit::write::wrap_testsuites(total_tests, 0, 0, Some(total_time), &suites_xml)
}

fn verify_merged_retry_junit(
    runner: FlakeRunner,
    merged_xml: &str,
    expected_total: usize,
    expected_multiset: &BTreeMap<(String, Ending), usize>,
    expected_ids: &[String],
) -> Result<()> {
    let totals = junit::suite_failure_error_totals(merged_xml)?;
    ensure!(totals == (0, 0), "merged JUnit still reports {totals:?}");
    let declared = junit::declared_tests(merged_xml)?;
    ensure!(
        declared == Some(expected_total),
        "merged JUnit declared {declared:?} tests, expected {expected_total}"
    );
    let outcomes = junit::test_case_outcomes(runner.name(), merged_xml)?;
    ensure!(
        outcomes.len() == expected_total && outcomes.iter().all(|c| c.ending != Ending::Failed),
        "merged JUnit has unexpected count or failing test case"
    );
    for id in expected_ids {
        ensure!(
            outcomes
                .iter()
                .any(|c| c.test == *id && c.ending == Ending::Passed),
            "merged JUnit XML did not turn `{id}` green"
        );
    }
    let mut actual_multiset: BTreeMap<(String, Ending), usize> = BTreeMap::new();
    for case in &outcomes {
        *actual_multiset
            .entry((case.test.clone(), case.ending))
            .or_default() += 1;
    }
    ensure!(
        actual_multiset == *expected_multiset,
        "merged JUnit XML round-trip mismatch against attempt-1 shard test cases"
    );
    Ok(())
}

fn has_unattributed_suite_failure(xml: &str, cases: &[TestCase]) -> Result<bool> {
    let (declared_failures, declared_errors) = junit::suite_failure_error_totals(xml)?;
    let attributed: usize = cases
        .iter()
        .map(|case| usize::try_from(case.failures).unwrap_or(usize::MAX))
        .fold(0_usize, usize::saturating_add);
    if declared_failures.saturating_add(declared_errors) > attributed {
        return Ok(true);
    }

    let mut reader = Reader::from_str(xml);
    let mut testcase_depth = 0_usize;
    loop {
        match reader.read_event().context("scanning JUnit XML")? {
            Event::Start(element) => match element.local_name().as_ref() {
                b"testcase" => testcase_depth += 1,
                b"failure" | b"error" if testcase_depth == 0 => return Ok(true),
                _ => {}
            },
            Event::Empty(element) => {
                if testcase_depth == 0
                    && matches!(element.local_name().as_ref(), b"failure" | b"error")
                {
                    return Ok(true);
                }
            }
            Event::End(element) if element.local_name().as_ref() == b"testcase" => {
                testcase_depth = testcase_depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(false)
}

fn is_vitest_unhandled_error(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.eq_ignore_ascii_case(VITEST_UNHANDLED_CLASSNAME)
        || trimmed
            .get(..VITEST_UNHANDLED_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(VITEST_UNHANDLED_PREFIX))
}

fn validate_test_id(runner: FlakeRunner, id: &str) -> Result<()> {
    ensure!(
        !id.trim().is_empty() && !id.chars().any(char::is_control),
        "invalid test ID `{id}` for {}",
        runner.name()
    );
    match runner {
        FlakeRunner::Nextest => {
            let (binary, name) = id
                .split_once(' ')
                .with_context(|| format!("nextest test ID `{id}` lacks `<binary> <test>` split"))?;
            ensure!(
                !binary.trim().is_empty() && !name.trim().is_empty(),
                "nextest test ID `{id}` has empty binary or test name"
            );
        }
        FlakeRunner::Pytest => {
            ensure!(
                id.contains("::") && !id.starts_with('-'),
                "pytest test ID `{id}` is not a valid node ID"
            );
        }
        FlakeRunner::Vitest | FlakeRunner::Playwright => {}
    }
    Ok(())
}

fn build_runner_filter_args(runner: FlakeRunner, ids: &[String]) -> Result<Vec<String>> {
    match runner {
        FlakeRunner::Nextest => {
            let mut clauses = Vec::with_capacity(ids.len());
            for id in ids {
                let (binary, name) = id.split_once(' ').context("validated nextest ID")?;
                clauses.push(format!(
                    "(binary_id(={}) & test(={}))",
                    escape_nextest_literal(binary),
                    escape_nextest_literal(name)
                ));
            }
            Ok(vec!["-E".to_owned(), clauses.join(" | ")])
        }
        FlakeRunner::Vitest => {
            let alternatives: Vec<String> = ids.iter().map(|id| escape_js_regex(id)).collect();
            Ok(vec![format!(
                "--testNamePattern=^(?:{})$",
                alternatives.join("|")
            )])
        }
        FlakeRunner::Playwright => {
            let alternatives: Vec<String> = ids
                .iter()
                .map(|id| match id.split_once(" › ") {
                    Some((file, titles)) => {
                        let file_rx = escape_js_regex(file).replace('/', r"[/\\]");
                        let titles_rx = escape_js_regex(&titles.replace(" › ", " "));
                        format!("{file_rx} {titles_rx}")
                    }
                    None => escape_js_regex(id),
                })
                .collect();
            Ok(vec![format!(
                "--grep=(?:^| )(?:{})(?: |$)",
                alternatives.join("|")
            )])
        }
        FlakeRunner::Pytest => Ok(ids.to_vec()),
    }
}

fn escape_nextest_literal(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '(' | ')' | '|' | '&' | '~' | '/' | '=') || ch.is_whitespace() {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn escape_js_regex(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if "\\^$.|?*+()[]{}".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

#[expect(
    clippy::disallowed_methods,
    reason = "xtask is a synchronous CLI binary walking downloaded flake-audit directories"
)]
fn read_audit_dir(audit_dir: &Path) -> Result<Vec<FlakeAuditRecord>> {
    if !audit_dir.exists() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    collect_dirs(audit_dir, &mut dirs)?;
    dirs.sort();

    let mut records = Vec::new();
    for dir in dirs {
        let json_path = dir.join(AUDIT_JSON_FILE);
        let tsv_path = dir.join(AUDIT_TSV_FILE);
        if json_path.is_file() {
            let text = std::fs::read_to_string(&json_path)
                .with_context(|| format!("reading `{}`", json_path.display()))?;
            if !text.trim().is_empty() {
                let parsed: Vec<FlakeAuditRecord> = serde_json::from_str(&text)
                    .with_context(|| format!("parsing `{}`", json_path.display()))?;
                for record in parsed {
                    validate_audit_record(&record)
                        .with_context(|| format!("validating `{}`", json_path.display()))?;
                    records.push(record);
                }
            }
        } else if tsv_path.is_file() {
            let text = std::fs::read_to_string(&tsv_path)
                .with_context(|| format!("reading `{}`", tsv_path.display()))?;
            let parsed = parse_audit_tsv(&text)
                .with_context(|| format!("parsing `{}`", tsv_path.display()))?;
            records.extend(parsed);
        }
    }
    Ok(records)
}

#[expect(
    clippy::disallowed_methods,
    reason = "xtask is a synchronous CLI binary traversing directories"
)]
fn collect_dirs(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    out.push(dir.to_path_buf());
    let mut children = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("listing `{}`", dir.display()))? {
        let entry = entry.with_context(|| format!("reading entry in `{}`", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            children.push(path);
        }
    }
    children.sort();
    for child in children {
        collect_dirs(&child, out)?;
    }
    Ok(())
}

fn parse_audit_tsv(text: &str) -> Result<Vec<FlakeAuditRecord>> {
    let mut records = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if idx == 0
            && cols.len() >= 4
            && cols[0] == "cell"
            && cols[1] == "runner"
            && cols[2] == "test_id"
        {
            continue;
        }
        ensure!(
            cols.len() >= 4,
            "line {} has {} tab-separated columns, expected at least 4",
            idx + 1,
            cols.len()
        );
        let record = FlakeAuditRecord {
            cell: cols[0].trim().to_owned(),
            runner: FlakeRunner::parse_name(cols[1])?,
            test_id: cols[2].trim().to_owned(),
            commit: cols[3].trim().to_owned(),
            run_url: cols
                .get(4)
                .map_or_else(String::new, |u| u.trim().to_owned()),
        };
        validate_audit_record(&record)?;
        records.push(record);
    }
    Ok(records)
}

fn validate_audit_record(record: &FlakeAuditRecord) -> Result<()> {
    ensure!(
        !record.cell.trim().is_empty(),
        "flake audit record has empty cell"
    );
    ensure!(
        !record.test_id.trim().is_empty(),
        "flake audit record has empty test_id"
    );
    ensure!(
        !record.commit.trim().is_empty(),
        "flake audit record has empty commit"
    );
    Ok(())
}

type ObservationSet = BTreeSet<(String, String, String)>;

fn group_audit_records(
    records: Vec<FlakeAuditRecord>,
) -> BTreeMap<(FlakeRunner, String), ObservationSet> {
    let mut grouped: BTreeMap<(FlakeRunner, String), ObservationSet> = BTreeMap::new();
    for record in records {
        grouped
            .entry((record.runner, record.test_id))
            .or_default()
            .insert((record.cell, record.commit, record.run_url));
    }
    grouped
}

fn format_flake_issue_body(
    runner: FlakeRunner,
    test_id: &str,
    observations: &ObservationSet,
) -> String {
    let runner_name = runner.name();
    let mut body = format!(
        "`{test_id}` ({runner_name}) failed on attempt 1 and passed on the audited 1x targeted retry (`FAIL -> PASS`) in the Release suite (ADR 0064).\n\n\
         Quarantine it the same day via `just quarantine-triage {runner_name} {test_id:?} <issue> --write` (TESTING.md, A flaky test found after merge).\n\n\
         | Cell | Commit | Run |\n\
         |---|---|---|\n"
    );
    for (cell, commit, run_url) in observations {
        let run_cell = if run_url.is_empty() {
            "-".to_owned()
        } else {
            run_url.clone()
        };
        let _ = writeln!(body, "| `{cell}` | `{commit}` | {run_cell} |");
    }
    body
}

/// Maps a runner test ID to the source-search needle and pathspec used by
/// [`Owners::of_added`] (ADR 0136).
fn source_needle_for_owner(runner: FlakeRunner, test_id: &str) -> Option<Added> {
    let (needle, glob) = match runner {
        FlakeRunner::Nextest => {
            let tail = test_id.split_once(' ').map_or(test_id, |(_, rest)| rest);
            let mut parts = tail.rsplit("::");
            let leaf = parts.next()?;
            let rstest_case = leaf
                .strip_prefix("case_")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
            let func = if rstest_case { parts.next()? } else { leaf };
            (format!("fn {func}("), ":(glob)**/*.rs")
        }
        FlakeRunner::Pytest => {
            let leaf = test_id.rsplit("::").next()?;
            let func = leaf.split_once('[').map_or(leaf, |(base, _)| base);
            (format!("def {func}("), ":(glob)**/test_*.py")
        }
        FlakeRunner::Vitest => (last_title_segment(test_id).to_owned(), ":(glob)**/*.test.*"),
        FlakeRunner::Playwright => (last_title_segment(test_id).to_owned(), ":(glob)**/*.spec.*"),
    };
    (!needle.is_empty()).then(|| Added {
        text: needle,
        files: Some(glob.to_owned()),
    })
}

fn last_title_segment(test_id: &str) -> &str {
    [" › ", " > "]
        .into_iter()
        .fold(test_id, |acc, sep| acc.rsplit(sep).next().unwrap_or(acc))
}

fn is_github_forbidden(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ureq::Error>(),
            Some(ureq::Error::StatusCode(403))
        )
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "xtask is a synchronous CLI binary stamping GitHub issue reopen checks with current UTC time"
)]
fn now_utc() -> Timestamp {
    Timestamp::now()
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[test]
    fn inspect_failures_extracts_exact_nextest_filter_for_one_or_two_failures() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="4" failures="2" errors="0" time="1.5">
  <testsuite name="goodfetch-engine::it" tests="3" failures="1" time="1.0">
    <testcase classname="goodfetch-engine::it" name="nav::passes" time="0.2"/>
    <testcase classname="goodfetch-engine::it" name="nav::flaky_one" time="0.5">
      <failure message="timeout">timed out</failure>
    </testcase>
    <testcase classname="goodfetch-engine::it" name="nav::skipped" time="0.3"><skipped/></testcase>
  </testsuite>
  <testsuite name="xtask::bin/xtask" tests="1" failures="1" time="0.5">
    <testcase classname="xtask::bin/xtask" name="release_suite::case_1" time="0.5">
      <failure message="boom">err</failure>
    </testcase>
  </testsuite>
</testsuites>"#;

        let inspected = inspect_failures_xml(FlakeRunner::Nextest, xml).unwrap();
        assert_eq!(
            inspected.ids,
            vec![
                "goodfetch-engine::it nav::flaky_one",
                "xtask::bin/xtask release_suite::case_1",
            ]
        );
        assert_eq!(
            inspected.args,
            vec![
                "-E",
                "(binary_id(=goodfetch-engine::it) & test(=nav::flaky_one)) | (binary_id(=xtask::bin\\/xtask) & test(=release_suite::case_1))",
            ]
        );
    }

    #[test]
    fn inspect_failures_formats_vitest_playwright_and_pytest_filters() {
        let vitest_xml = r#"<testsuites tests="2" failures="1">
  <testsuite name="a.test.ts" tests="2" failures="1">
    <testcase classname="a.test.ts" name="suite > ok" time="0.1"/>
    <testcase classname="a.test.ts" name="suite > flaky (case [1]+$)" time="0.2">
      <failure message="fail">boom</failure>
    </testcase>
  </testsuite>
</testsuites>"#;
        let vitest = inspect_failures_xml(FlakeRunner::Vitest, vitest_xml).unwrap();
        assert_eq!(vitest.ids, vec!["suite > flaky (case [1]+$)"]);
        assert_eq!(
            vitest.args,
            vec![r"--testNamePattern=^(?:suite > flaky \(case \[1\]\+\$\))$"]
        );

        let playwright_xml = r#"<testsuites tests="2" failures="1">
  <testsuite name="e2e/home.spec.ts" tests="2" failures="1">
    <testcase classname="e2e/home.spec.ts" name="Home › loads" time="0.1"/>
    <testcase classname="e2e/home.spec.ts" name="Home › clicks (v2)" time="0.2">
      <failure message="fail">boom</failure>
    </testcase>
  </testsuite>
</testsuites>"#;
        let playwright = inspect_failures_xml(FlakeRunner::Playwright, playwright_xml).unwrap();
        assert_eq!(
            playwright.ids,
            vec!["e2e/home.spec.ts › Home › clicks (v2)"]
        );
        assert_eq!(
            playwright.args,
            vec![r"--grep=(?:^| )(?:e2e[/\\]home\.spec\.ts Home clicks \(v2\))(?: |$)"]
        );

        let pytest_xml = r#"<testsuites><testsuite name="pytest" tests="2" failures="1">
  <testcase classname="sdks.python.collie.tests.test_a" name="test_ok" time="0.1"/>
  <testcase classname="sdks.python.collie.tests.test_a.TestNav" name="test_flaky[p1]@grp" time="0.2">
    <failure message="assert">boom</failure>
  </testcase>
</testsuite></testsuites>"#;
        let pytest = inspect_failures_xml(FlakeRunner::Pytest, pytest_xml).unwrap();
        assert_eq!(
            pytest.ids,
            vec!["sdks/python/collie/tests/test_a.py::TestNav::test_flaky[p1]"]
        );
        assert_eq!(
            pytest.args,
            vec!["sdks/python/collie/tests/test_a.py::TestNav::test_flaky[p1]"]
        );
    }

    #[rstest]
    #[case::zero_failures(
        FlakeRunner::Nextest,
        r#"<testsuites tests="1" failures="0"><testsuite name="pkg::it" tests="1" failures="0"><testcase classname="pkg::it" name="ok" time="0.1"/></testsuite></testsuites>"#
    )]
    #[case::three_failures_exceeds_cap(
        FlakeRunner::Nextest,
        r#"<testsuites tests="3" failures="3"><testsuite name="pkg::it" tests="3" failures="3">
          <testcase classname="pkg::it" name="a" time="0.1"><failure>1</failure></testcase>
          <testcase classname="pkg::it" name="b" time="0.1"><failure>2</failure></testcase>
          <testcase classname="pkg::it" name="c" time="0.1"><failure>3</failure></testcase>
        </testsuite></testsuites>"#
    )]
    #[case::truncated_xml(
        FlakeRunner::Nextest,
        r#"<testsuites tests="1" failures="1"><testsuite name="pkg::it"><testcase name="a"><failure>x"#
    )]
    #[case::suite_level_error_without_testcase(
        FlakeRunner::Pytest,
        r#"<testsuites tests="0" failures="0" errors="1"><testsuite name="pytest" tests="0" failures="0" errors="1"/></testsuites>"#
    )]
    #[case::suite_level_extra_error_beside_one_testcase(
        FlakeRunner::Pytest,
        r#"<testsuites tests="1" failures="1" errors="1"><testsuite name="pytest" tests="1" failures="1" errors="1">
          <testcase classname="tests.test_a" name="test_one" time="0.1"><failure>1</failure></testcase>
        </testsuite></testsuites>"#
    )]
    #[case::direct_suite_error_element_without_count(
        FlakeRunner::Pytest,
        r#"<testsuites tests="1" failures="1"><testsuite name="pytest" tests="1" failures="1">
          <error message="collection crash"/>
          <testcase classname="tests.test_a" name="test_one" time="0.1"><failure>1</failure></testcase>
        </testsuite></testsuites>"#
    )]
    #[case::vitest_synthetic_unhandled_error(
        FlakeRunner::Vitest,
        r#"<testsuites tests="1" failures="1"><testsuite name="vitest" tests="1" failures="1">
          <testcase classname="vitest unhandled errors" name="Unhandled Rejection" time="0.1"><failure>boom</failure></testcase>
        </testsuite></testsuites>"#
    )]
    fn inspect_failures_fails_closed_on_ineligible_or_corrupt_junit(
        #[case] runner: FlakeRunner,
        #[case] xml: &str,
    ) {
        assert!(inspect_failures_xml(runner, xml).is_err());
    }

    #[test]
    fn merge_retry_junit_replaces_only_retried_failures_and_preserves_full_shard() {
        let attempt1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="4" failures="1" errors="0" time="1.500">
  <testsuite name="goodfetch-engine::it" tests="2" failures="1" time="0.800">
    <testcase classname="goodfetch-engine::it" name="nav::stable_a" time="0.300">
      <system-out><![CDATA[goodfetch-test-seed=11 & <ok>]]></system-out>
    </testcase>
    <testcase classname="goodfetch-engine::it" name="nav::flaky" time="0.500">
      <failure message="race">lost race</failure>
    </testcase>
  </testsuite>
  <testsuite name="goodfetch-page::it" tests="2" failures="0" time="0.700">
    <testcase classname="goodfetch-page::it" name="dom::stable_b" time="0.400"/>
    <testcase classname="goodfetch-page::it" name="dom::skipped_c" time="0.300"><skipped/></testcase>
  </testsuite>
</testsuites>"#;
        let attempt2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0" errors="0" time="0.250">
  <testsuite name="goodfetch-engine::it" tests="1" failures="0" time="0.250">
    <testcase classname="goodfetch-engine::it" name="nav::flaky" time="0.250"/>
  </testsuite>
</testsuites>"#;

        let merged_xml = merge_retry_junit_xml(FlakeRunner::Nextest, attempt1, attempt2).unwrap();
        let cases = junit::test_cases("nextest", &merged_xml).unwrap();
        assert_eq!(cases.len(), 4);
        assert_eq!(junit::declared_tests(&merged_xml).unwrap(), Some(4));
        assert_eq!(
            junit::suite_failure_error_totals(&merged_xml).unwrap(),
            (0, 0)
        );

        let outcomes: BTreeMap<&str, Ending> =
            cases.iter().map(|c| (c.test.as_str(), c.ending)).collect();
        assert_eq!(
            outcomes,
            BTreeMap::from([
                ("goodfetch-engine::it nav::flaky", Ending::Passed),
                ("goodfetch-engine::it nav::stable_a", Ending::Passed),
                ("goodfetch-page::it dom::skipped_c", Ending::Skipped),
                ("goodfetch-page::it dom::stable_b", Ending::Passed),
            ])
        );
        let stable_a = cases
            .iter()
            .find(|c| c.test == "goodfetch-engine::it nav::stable_a")
            .unwrap();
        assert_eq!(stable_a.stdout, "goodfetch-test-seed=11 & <ok>");
    }

    #[test]
    fn merge_retry_junit_vitest_discards_non_retried_skipped_siblings_and_other_shards() {
        let attempt1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="4" failures="1" errors="0" time="1.000">
  <testsuite name="sdks/typescript/collie/src/a.test.ts" tests="4" failures="1" skipped="1" time="1.000">
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > stable_a" time="0.200"/>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > stable_b" time="0.300"/>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > already_skipped" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > flaky_ts" time="0.500"><failure message="race">boom</failure></testcase>
  </testsuite>
</testsuites>"#;
        // Real `vitest --testNamePattern=...` (unsharded) emits `<skipped/>`
        // for all non-matching tests across every shard in the workspace.
        let attempt2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="7" failures="0" errors="0" time="0.150">
  <testsuite name="sdks/typescript/collie/src/a.test.ts" tests="4" failures="0" skipped="3" time="0.150">
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > stable_a" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > stable_b" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > already_skipped" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > flaky_ts" time="0.150"/>
  </testsuite>
  <testsuite name="sdks/typescript/collie/src/other-shard.test.ts" tests="3" failures="0" skipped="3" time="0.000">
    <testcase classname="sdks/typescript/collie/src/other-shard.test.ts" name="other > shard1_a" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/other-shard.test.ts" name="other > shard3_b" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/other-shard.test.ts" name="other > shard4_c" time="0.000"><skipped/></testcase>
  </testsuite>
</testsuites>"#;

        let merged_xml = merge_retry_junit_xml(FlakeRunner::Vitest, attempt1, attempt2).unwrap();
        let cases = junit::test_cases("vitest", &merged_xml).unwrap();
        assert_eq!(cases.len(), 4, "merged xml:\n{merged_xml}");
        assert_eq!(junit::declared_tests(&merged_xml).unwrap(), Some(4));
        assert_eq!(
            junit::suite_failure_error_totals(&merged_xml).unwrap(),
            (0, 0)
        );
        let outcomes: BTreeMap<&str, Ending> =
            cases.iter().map(|c| (c.test.as_str(), c.ending)).collect();
        assert_eq!(
            outcomes,
            BTreeMap::from([
                ("suite > already_skipped", Ending::Skipped),
                ("suite > flaky_ts", Ending::Passed),
                ("suite > stable_a", Ending::Passed),
                ("suite > stable_b", Ending::Passed),
            ])
        );
        assert!(!merged_xml.contains("other-shard.test.ts"), "{merged_xml}");
        assert!(!merged_xml.contains("shard1_a"), "{merged_xml}");
    }

    #[test]
    fn merge_retry_junit_playwright_multi_project_allows_sibling_skips_and_preserves_hostname() {
        let attempt1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="4" failures="1" errors="0" time="1.500">
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" timestamp="2026-12-26T00:00:00Z" hostname="default" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="a WebKit screenshot under the production CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" timestamp="2026-12-26T00:00:00Z" hostname="firefox" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="a WebKit screenshot under the production CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" timestamp="2026-12-26T00:00:00Z" hostname="webkit" tests="2" failures="1" skipped="0" time="1.500">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="a WebKit screenshot under the production CSP › page own style" time="0.500"/>
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="a WebKit screenshot under the production CSP › inline style" time="1.000"><failure message="race">boom</failure></testcase>
  </testsuite>
</testsuites>"#;
        // Real unsharded multi-project Playwright emits 4 `<skipped/>` sibling
        // projects + 1 `Passed` (`webkit`) for the same `expected_id`.
        let attempt2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="5" failures="0" errors="0" time="0.400">
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="default" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="a WebKit screenshot under the production CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="firefox" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="a WebKit screenshot under the production CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="webkit" tests="1" failures="0" skipped="0" time="0.400">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="a WebKit screenshot under the production CSP › inline style" time="0.400"/>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="translation" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="a WebKit screenshot under the production CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="elsewhere" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="a WebKit screenshot under the production CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
</testsuites>"#;

        let merged_xml =
            merge_retry_junit_xml(FlakeRunner::Playwright, attempt1, attempt2).unwrap();
        let cases = junit::test_cases("playwright", &merged_xml).unwrap();
        assert_eq!(cases.len(), 4, "merged xml:\n{merged_xml}");
        assert_eq!(junit::declared_tests(&merged_xml).unwrap(), Some(4));
        assert_eq!(
            junit::suite_failure_error_totals(&merged_xml).unwrap(),
            (0, 0)
        );
        assert!(merged_xml.contains(r#"hostname="default""#), "{merged_xml}");
        assert!(merged_xml.contains(r#"hostname="firefox""#), "{merged_xml}");
        assert!(merged_xml.contains(r#"hostname="webkit""#), "{merged_xml}");
        assert!(
            !merged_xml.contains(r#"hostname="translation""#),
            "{merged_xml}"
        );
        assert!(
            !merged_xml.contains(r#"hostname="elsewhere""#),
            "{merged_xml}"
        );
        assert!(!merged_xml.contains("<failure"), "{merged_xml}");

        let mut multiset: BTreeMap<(&str, Ending), usize> = BTreeMap::new();
        for case in &cases {
            *multiset
                .entry((case.test.as_str(), case.ending))
                .or_default() += 1;
        }
        assert_eq!(
            multiset,
            BTreeMap::from([
                (
                    (
                        "test-support/typescript/tests/known-issues.spec.ts › a WebKit screenshot under the production CSP › inline style",
                        Ending::Passed,
                    ),
                    1,
                ),
                (
                    (
                        "test-support/typescript/tests/known-issues.spec.ts › a WebKit screenshot under the production CSP › inline style",
                        Ending::Skipped,
                    ),
                    2,
                ),
                (
                    (
                        "test-support/typescript/tests/known-issues.spec.ts › a WebKit screenshot under the production CSP › page own style",
                        Ending::Passed,
                    ),
                    1,
                ),
            ])
        );
    }

    #[rstest]
    #[case::empty_attempt2(
        FlakeRunner::Nextest,
        r#"<testsuites tests="2" failures="1"><testsuite name="pkg::it" tests="2" failures="1"><testcase classname="pkg::it" name="ok" time="0.1"/><testcase classname="pkg::it" name="flaky" time="0.2"><failure>boom</failure></testcase></testsuite></testsuites>"#,
        r#"<testsuites tests="0" failures="0"><testsuite name="pkg::it" tests="0"/></testsuites>"#
    )]
    #[case::wrong_test_only(
        FlakeRunner::Nextest,
        r#"<testsuites tests="2" failures="1"><testsuite name="pkg::it" tests="2" failures="1"><testcase classname="pkg::it" name="ok" time="0.1"/><testcase classname="pkg::it" name="flaky" time="0.2"><failure>boom</failure></testcase></testsuite></testsuites>"#,
        r#"<testsuites tests="1" failures="0"><testsuite name="pkg::it" tests="1"><testcase classname="pkg::it" name="ok" time="0.1"/></testsuite></testsuites>"#
    )]
    #[case::retried_test_skipped(
        FlakeRunner::Nextest,
        r#"<testsuites tests="2" failures="1"><testsuite name="pkg::it" tests="2" failures="1"><testcase classname="pkg::it" name="ok" time="0.1"/><testcase classname="pkg::it" name="flaky" time="0.2"><failure>boom</failure></testcase></testsuite></testsuites>"#,
        r#"<testsuites tests="1" failures="0"><testsuite name="pkg::it" tests="1"><testcase classname="pkg::it" name="flaky" time="0.1"><skipped/></testcase></testsuite></testsuites>"#
    )]
    #[case::retried_test_still_failed(
        FlakeRunner::Nextest,
        r#"<testsuites tests="2" failures="1"><testsuite name="pkg::it" tests="2" failures="1"><testcase classname="pkg::it" name="ok" time="0.1"/><testcase classname="pkg::it" name="flaky" time="0.2"><failure>boom</failure></testcase></testsuite></testsuites>"#,
        r#"<testsuites tests="1" failures="1"><testsuite name="pkg::it" tests="1" failures="1"><testcase classname="pkg::it" name="flaky" time="0.1"><failure>still red</failure></testcase></testsuite></testsuites>"#
    )]
    #[case::playwright_all_projects_skipped(
        FlakeRunner::Playwright,
        r#"<testsuites tests="1" failures="1"><testsuite name="a.spec.ts" hostname="webkit" tests="1" failures="1"><testcase classname="a.spec.ts" name="S › t" time="0.1"><failure>boom</failure></testcase></testsuite></testsuites>"#,
        r#"<testsuites tests="2" failures="0"><testsuite name="a.spec.ts" hostname="default" tests="1" skipped="1"><testcase classname="a.spec.ts" name="S › t" time="0.0"><skipped/></testcase></testsuite><testsuite name="a.spec.ts" hostname="webkit" tests="1" skipped="1"><testcase classname="a.spec.ts" name="S › t" time="0.0"><skipped/></testcase></testsuite></testsuites>"#
    )]
    #[case::playwright_failed_project_skipped_while_other_passed(
        FlakeRunner::Playwright,
        r#"<testsuites tests="1" failures="1"><testsuite name="a.spec.ts" hostname="webkit" tests="1" failures="1"><testcase classname="a.spec.ts" name="S › t" time="0.1"><failure>boom</failure></testcase></testsuite></testsuites>"#,
        r#"<testsuites tests="2" failures="0"><testsuite name="a.spec.ts" hostname="default" tests="1"><testcase classname="a.spec.ts" name="S › t" time="0.1"/></testsuite><testsuite name="a.spec.ts" hostname="webkit" tests="1" skipped="1"><testcase classname="a.spec.ts" name="S › t" time="0.0"><skipped/></testcase></testsuite></testsuites>"#
    )]
    fn merge_retry_junit_fails_closed_when_attempt2_misses_skips_or_fails_retried_test(
        #[case] runner: FlakeRunner,
        #[case] attempt1: &str,
        #[case] attempt2: &str,
    ) {
        assert!(merge_retry_junit_xml(runner, attempt1, attempt2).is_err());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous unit test writes temporary flake-audit fixtures"
    )]
    fn parse_audit_tsv_and_json_deduplication_in_same_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sub_both = dir.path().join("junit-release-dispatch-linux-x64-gnu-1");
        let sub_tsv = dir.path().join("junit-release-dispatch-windows-x64-1");
        std::fs::create_dir_all(&sub_both).unwrap();
        std::fs::create_dir_all(&sub_tsv).unwrap();

        std::fs::write(
            sub_both.join(AUDIT_JSON_FILE),
            r#"[{"cell":"linux-x64-gnu","runner":"nextest","test_id":"pkg::it fl","commit":"aaa","run_url":"https://example.invalid/1"}]"#,
        )
        .unwrap();
        std::fs::write(
            sub_both.join(AUDIT_TSV_FILE),
            "cell\trunner\ttest_id\tcommit\trun_url\nlinux-x64-gnu\tnextest\tpkg::it fl\taaa\thttps://example.invalid/1\n",
        )
        .unwrap();
        std::fs::write(
            sub_tsv.join(AUDIT_TSV_FILE),
            "cell\trunner\ttest_id\tcommit\trun_url\nwindows-x64\tnextest\tpkg::it fl\taaa\thttps://example.invalid/2\n",
        )
        .unwrap();

        let records = read_audit_dir(dir.path()).unwrap();
        assert_eq!(records.len(), 2);
        let grouped = group_audit_records(records);
        assert_eq!(grouped.len(), 1);
        assert_eq!(
            grouped[&(FlakeRunner::Nextest, "pkg::it fl".to_owned())].len(),
            2
        );
    }

    #[test]
    fn is_github_forbidden_detects_wrapped_403_only() {
        let err_403: anyhow::Error = Err::<(), _>(ureq::Error::StatusCode(403))
            .context("writing /repos/o/r/issues")
            .unwrap_err();
        assert!(is_github_forbidden(&err_403));

        let err_500: anyhow::Error = Err::<(), _>(ureq::Error::StatusCode(500))
            .context("writing /repos/o/r/issues")
            .unwrap_err();
        assert!(!is_github_forbidden(&err_500));
    }
}
