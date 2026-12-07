//! The test quarantine list (ADR 0064; TESTING.md, A flaky test found after
//! merge): `quarantine.toml` at the root, one `[[test]]` entry per flaky test
//! with its runner, its ID as that runner names it, its open `flaky-test`
//! issue and the day it was quarantined. The check refuses an entry whose
//! issue is not an open `flaky-test` issue, or whose test its runner no
//! longer lists; `exclude` gives each runner the arguments that skip the
//! listed tests, which every suite command appends. `xtask release` refuses
//! while the list holds any entry (ADR 0064), reading it through [`read`].
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::num::NonZeroU64;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use toml::value::Datetime;

use crate::check::Finding;
use crate::environment::Environment;
use crate::github::{self, Api};
use crate::issues::{self, Label as IssueLabel};
use crate::output;
use crate::runners::{self, Runner, TestId, listing};

/// The list's file, at the workspace's root.
pub(crate) const LIST: &str = "quarantine.toml";

/// One quarantined test.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) runner: Runner,
    pub(crate) test: TestId,
    pub(crate) issue: NonZeroU64,
    /// The day it was quarantined.
    pub(crate) date: Datetime,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListFile {
    #[serde(default, rename = "test")]
    tests: Vec<RawEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    runner: Runner,
    id: String,
    issue: NonZeroU64,
    date: Datetime,
}

impl TryFrom<RawEntry> for Entry {
    type Error = anyhow::Error;

    fn try_from(raw: RawEntry) -> Result<Self> {
        let test = TestId::parse(raw.runner, &raw.id)?;
        if raw.date.date.is_none() || raw.date.time.is_some() {
            bail!(
                "test `{}` has a date with a time; give the day only",
                raw.id
            );
        }
        Ok(Self {
            runner: raw.runner,
            test,
            issue: raw.issue,
            date: raw.date,
        })
    }
}

/// The list's entries, in the file's order.
pub(crate) fn read(root: &Path) -> Result<Vec<Entry>> {
    let path = root.join(LIST);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    parse(&text).with_context(|| format!("reading {}", path.display()))
}

/// The entries of a list's text, such as a commit's `quarantine.toml`.
pub(crate) fn parse(text: &str) -> Result<Vec<Entry>> {
    let file: ListFile = toml::from_str(text).context("parsing the quarantine list")?;
    let mut entries = Vec::with_capacity(file.tests.len());
    let mut seen = BTreeSet::new();
    for raw in file.tests {
        let entry = Entry::try_from(raw)?;
        if !seen.insert((entry.runner, entry.test.clone())) {
            bail!(
                "duplicate quarantine entry for runner `{}` and id `{}`",
                entry.runner.name(),
                entry.test
            );
        }
        entries.push(entry);
    }
    Ok(entries)
}

/// Result of comparing `quarantine.toml` at merge base vs head under the
/// monotonic ratchet Floor rule (ADR 0064).
pub(crate) struct RatchetFindings {
    /// Schema, duplicate, or unlinked-issue errors: always fail `floor-guard`
    /// regardless of `Quality-change` trailers.
    pub(crate) invalid: Vec<Finding>,
    /// Added or modified entries: fail `floor-guard` unless accepted by an
    /// explicit `Quality-change: quarantine.toml: <reason>` trailer.
    pub(crate) added: Vec<Finding>,
}

/// Compares `base` and `head` versions of `quarantine.toml` under the
/// monotonic ratchet Floor rule: removals are allowed freely, malformed or
/// unlinked entries fail unconditionally, and additions or edits require a
/// `Quality-change: quarantine.toml: <reason>` trailer.
pub(crate) fn check_diff(base: Option<&str>, head: Option<&str>) -> RatchetFindings {
    let Some(head_text) = head else {
        return RatchetFindings {
            invalid: Vec::new(),
            added: Vec::new(),
        };
    };
    let head_entries = match parse(head_text) {
        Ok(entries) => entries,
        Err(error) => {
            return RatchetFindings {
                invalid: vec![Finding::new(
                    "quarantine-invalid",
                    LIST,
                    format!("{error:#}"),
                )],
                added: Vec::new(),
            };
        }
    };
    let base_map: BTreeMap<(Runner, TestId), Entry> = base
        .and_then(|text| parse(text).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|entry| ((entry.runner, entry.test.clone()), entry))
        .collect();

    let mut added = Vec::new();
    for entry in head_entries {
        let key = (entry.runner, entry.test.clone());
        match base_map.get(&key) {
            Some(previous) if previous == &entry => {}
            Some(_) => added.push(Finding::new(
                "quarantine-entry-modified",
                LIST,
                format!(
                    "modified quarantine entry `{}` ({}); changing an entry requires a `Quality-change: {LIST}: <reason>` trailer",
                    entry.test,
                    entry.runner.name()
                ),
            )),
            None => added.push(Finding::new(
                "quarantine-entry-added",
                LIST,
                format!(
                    "added quarantine entry `{}` ({}); additions require a `Quality-change: {LIST}: <reason>` trailer",
                    entry.test,
                    entry.runner.name()
                ),
            )),
        }
    }
    RatchetFindings {
        invalid: Vec::new(),
        added,
    }
}

/// Where the check reads issues and lists tests.
pub(crate) struct Sources<'a> {
    pub(crate) api: Api<'a>,
    /// The repository whose issues the entries name, as `owner/name`.
    pub(crate) repository: &'a str,
    pub(crate) cargo: &'a OsStr,
    /// The Cargo profile nextest builds the listing with, to share the suite's build.
    pub(crate) cargo_profile: Option<&'a str>,
}

pub(crate) fn check(root: &Path, sources: &Sources<'_>) -> Result<Vec<Finding>> {
    let entries = read(root)?;
    let mut findings = issue_findings(&entries, &sources.api, sources.repository)?;

    let runners: BTreeSet<Runner> = entries.iter().map(|entry| entry.runner).collect();
    for runner in runners {
        let listed = listing::tests(runner, root, sources.cargo, sources.cargo_profile)?;
        for entry in entries.iter().filter(|entry| entry.runner == runner) {
            if !listed.contains(&entry.test) {
                findings.push(Finding::new(
                    "quarantined-test-missing",
                    entry.test.to_string(),
                    format!(
                        "{} lists no such test, quarantined on {}; the change that removed or renamed it takes it off the list",
                        runner.name(),
                        entry.date
                    ),
                ));
            } else if runner == Runner::Nextest {
                let name = entry.test.nextest_name();
                let others = listed
                    .iter()
                    .filter(|other| *other != &entry.test && other.nextest_name().contains(name))
                    .count();
                if others > 0 {
                    findings.push(Finding::new(
                        "quarantine-skips-other-tests",
                        entry.test.to_string(),
                        format!(
                            "nextest's `--skip {name}` matches by substring and would also skip {others} other test(s)"
                        ),
                    ));
                }
            }
        }
    }
    Ok(findings)
}

/// What lint's check reads from GitHub, read now, for `xtask gate plan`
/// before it reuses a green lint on the same tree: `Ok` when each test the
/// list quarantines has its open `flaky-test` issue, or why not. An empty
/// list reads nothing.
pub(crate) fn issues_hold(
    root: &Path,
    github: &github::Arguments,
    token: Option<&str>,
) -> Result<(), String> {
    let entries = read(root).map_err(|error| format!("{error:#}"))?;
    let findings = issue_findings(&entries, &github.api(token), &github.repository)
        .map_err(|error| format!("the quarantined tests' issues cannot be read: {error:#}"))?;
    match findings.first() {
        None => Ok(()),
        Some(finding) => Err(format!("{}: {}", finding.subject, finding.message)),
    }
}

/// The findings on each entry's issue, which must be an open `flaky-test`
/// issue of `repository`.
fn issue_findings(entries: &[Entry], api: &Api<'_>, repository: &str) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for entry in entries {
        let issue = issues::find(api, repository, entry.issue)?;
        let problem = match issue {
            None => Some((
                "quarantine-issue-missing",
                "is no issue of the repository, or the token cannot read it",
            )),
            Some(issue) if !issue.open => Some(("quarantine-issue-closed", "is closed")),
            Some(issue)
                if !issue
                    .labels
                    .iter()
                    .any(|label| label == IssueLabel::FlakyTest.name()) =>
            {
                Some((
                    "quarantine-issue-not-flaky-test",
                    "is not labelled `flaky-test`",
                ))
            }
            Some(_) => None,
        };
        if let Some((kind, why)) = problem {
            findings.push(Finding::new(
                kind,
                entry.test.to_string(),
                format!(
                    "issue #{} {why}; a quarantined test needs its open `flaky-test` issue (ADR 0064)",
                    entry.issue
                ),
            ));
        }
    }
    Ok(findings)
}

/// Each runner's arguments that skip the listed tests, by its name, in the
/// order they go on its command line; none for a runner with no listed test.
/// Every runner has its entry, so a reader never meets a missing one.
pub(crate) fn exclusions(root: &Path) -> Result<BTreeMap<&'static str, Vec<String>>> {
    let entries = read(root)?;
    let tests = |runner: Runner| -> Vec<&TestId> {
        entries
            .iter()
            .filter(|entry| entry.runner == runner)
            .map(|entry| &entry.test)
            .collect()
    };
    let mut arguments: BTreeMap<&'static str, Vec<String>> = Runner::ALL
        .into_iter()
        .map(|runner| (runner.name(), Vec::new()))
        .collect();
    let mut push = |runner: Runner, argument: String| {
        arguments.entry(runner.name()).or_default().push(argument);
    };

    // nextest's filtersets cannot reach it through `cargo insta test`, so its
    // libtest-style `--skip` does, after `--`.
    let nextest = tests(Runner::Nextest);
    if !nextest.is_empty() {
        push(Runner::Nextest, "--".to_owned());
        for test in nextest {
            push(Runner::Nextest, "--skip".to_owned());
            push(Runner::Nextest, test.nextest_name().to_owned());
        }
    }

    // Vitest runs the tests whose full name matches; this matches every name
    // but the listed ones.
    let vitest = tests(Runner::Vitest);
    if !vitest.is_empty() {
        push(
            Runner::Vitest,
            format!(
                "--testNamePattern={}",
                runners::vitest_exclude_pattern(&vitest)
            ),
        );
    }

    let playwright = tests(Runner::Playwright);
    if !playwright.is_empty() {
        push(
            Runner::Playwright,
            format!("--grep-invert={}", runners::playwright_pattern(&playwright)),
        );
    }

    for test in tests(Runner::Pytest) {
        push(Runner::Pytest, format!("--deselect={test}"));
    }
    Ok(arguments)
}

/// `xtask quarantine`'s commands.
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Fails on an entry whose issue is not an open `flaky-test` issue, or
    /// whose test its runner no longer lists.
    Check {
        /// The repository whose issues the entries name, and GitHub's API.
        #[command(flatten)]
        github: github::Arguments,
        /// The Cargo profile nextest builds its listing with.
        #[arg(long)]
        cargo_profile: Option<String>,
    },
    /// Prints, as one JSON object, the arguments that make each runner skip
    /// the listed tests: each runner's name and its arguments in their
    /// order, `{"nextest": ["--", "--skip", "<test>"], "vitest": [], …}`.
    Exclude,
    /// Produces a validated `[[test]]` quarantine entry linked to a
    /// `flaky-test` issue using captured flake evidence (spec #4186, #4204),
    /// optionally appending it directly to `quarantine.toml`.
    Triage {
        /// Runner owning the flaky test (`nextest`, `vitest`, `playwright`, `pytest`).
        #[arg(long, value_enum)]
        runner: Runner,
        /// Test ID as the runner names it.
        #[arg(long)]
        id: String,
        /// Open `flaky-test` GitHub issue number tracking the flake.
        #[arg(long)]
        issue: NonZeroU64,
        /// Quarantine date (`YYYY-MM-DD`); defaults to today (UTC).
        #[arg(long)]
        date: Option<String>,
        /// Optional flake-check pass/fail split and seed evidence to record as a comment.
        #[arg(long)]
        evidence: Option<String>,
        /// Append the validated entry directly to `quarantine.toml`.
        #[arg(long)]
        write: bool,
    },
    /// Prints the stratified quarantine exit requirement (`50x` lightweight or
    /// `20x` heavy inside a `T3` window; ADR 0064 / `#4214`, amended `#4368`) for a test.
    ExitPlan {
        /// Runner owning the test (`nextest`, `vitest`, `playwright`, `pytest`).
        #[arg(long, value_enum)]
        runner: Runner,
        /// Test ID as the runner names it.
        #[arg(long)]
        id: String,
        /// Optional relative source file path for cost-tier classification.
        #[arg(long)]
        file: Option<String>,
        /// Optional declarative test tags (for example Vitest cost tags `hermetic`, `browser`, `container`, `registry`).
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
}

/// Stratified quarantine exit verification tier (ADR 0064, `#4214`, amended
/// 2026-12-02 in `#4368`): lightweight tests require `50` consecutive clean
/// passes; heavy (`browser`/`container`/E2E/slow harness) tests require `20`
/// consecutive clean passes inside a `T3` window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExitTier {
    Lightweight,
    HeavyT3,
}

impl ExitTier {
    /// Required consecutive passing runs to exit `quarantine.toml`.
    pub(crate) const fn runs(self) -> u32 {
        match self {
            Self::Lightweight => 50,
            Self::HeavyT3 => 20,
        }
    }

    /// Gate window in which quarantine exit verification runs.
    pub(crate) const fn window(self) -> &'static str {
        match self {
            Self::Lightweight => "t2",
            Self::HeavyT3 => "t3",
        }
    }

    /// Whether this tier belongs to heavy (`browser`/`container`/E2E) tests.
    pub(crate) const fn is_heavy(self) -> bool {
        matches!(self, Self::HeavyT3)
    }
}

#[cfg(test)]
pub(crate) fn exit_tier(runner: Runner, test: &TestId, test_file: Option<&str>) -> ExitTier {
    exit_tier_with_tags(runner, test, test_file, &[])
}

pub(crate) fn exit_tier_with_tags(
    runner: Runner,
    test: &TestId,
    test_file: Option<&str>,
    tags: &[String],
) -> ExitTier {
    if crate::runners::is_heavy_test_with_tags(runner, test, test_file, tags) {
        ExitTier::HeavyT3
    } else {
        ExitTier::Lightweight
    }
}

pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    match command {
        Command::Check {
            github,
            cargo_profile,
        } => {
            let sources = Sources {
                api: github.api(environment.token()),
                repository: &github.repository,
                cargo: &environment.cargo,
                cargo_profile: cargo_profile.as_deref(),
            };
            Ok(crate::check::report(&check(root, &sources)?))
        }
        Command::Exclude => {
            output::line(
                &serde_json::to_string(&exclusions(root)?)
                    .context("writing the exclusions as JSON")?,
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Triage {
            runner,
            id,
            issue,
            date,
            evidence,
            write,
        } => {
            let rendered =
                render_triage_entry(runner, &id, issue, date.as_deref(), evidence.as_deref())?;
            if write {
                append_triage_entry(root, runner, &id, &rendered)?;
                output::line(&format!(
                    "appended validated quarantine entry for `{id}` ({}, issue #{issue}) to {LIST}",
                    runner.name()
                ));
            } else {
                output::line(rendered.trim_end());
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::ExitPlan {
            runner,
            id,
            file,
            tags,
        } => {
            let test = TestId::parse(runner, &id)?;
            let tier = exit_tier_with_tags(runner, &test, file.as_deref(), &tags);
            output::line(&format!(
                "runner={}\nid={}\nheavy={}\nwindow={}\nrequired_runs={}",
                runner.name(),
                test.as_str(),
                tier.is_heavy(),
                tier.window(),
                tier.runs()
            ));
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Renders and validates a `quarantine.toml` `[[test]]` block linked to a
/// `flaky-test` issue (#4204).
fn render_triage_entry(
    runner: Runner,
    id: &str,
    issue: NonZeroU64,
    date: Option<&str>,
    evidence: Option<&str>,
) -> Result<String> {
    let validated_id = TestId::parse(runner, id)?;
    let day = match date {
        Some(raw) => {
            let parsed: jiff::civil::Date = raw
                .trim()
                .parse()
                .with_context(|| format!("invalid date `{raw}`; expected YYYY-MM-DD"))?;
            parsed.to_string()
        }
        None => jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date()
            .to_string(),
    };
    let escaped_id = serde_json::to_string(validated_id.as_str())?;
    let mut block = String::new();
    if let Some(ev) = evidence
        && !ev.trim().is_empty()
    {
        for line in ev.trim().lines() {
            block.push_str("# Flake evidence: ");
            block.push_str(line.trim());
            block.push('\n');
        }
    }
    let _ = std::fmt::Write::write_fmt(
        &mut block,
        format_args!(
            "[[test]]\nrunner = \"{}\"\nid = {escaped_id}\nissue = {issue}\ndate = {day}\n",
            runner.name()
        ),
    );
    // Prove the emitted block parses cleanly under the canonical quarantine schema.
    parse(&block).context("validating generated quarantine.toml entry")?;
    Ok(block)
}

fn append_triage_entry(root: &Path, runner: Runner, id: &str, block: &str) -> Result<()> {
    let path = root.join(LIST);
    let existing = if path.exists() {
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?
    } else {
        String::new()
    };
    let entries = parse(&existing).with_context(|| format!("parsing {}", path.display()))?;
    if entries
        .iter()
        .any(|entry| entry.runner == runner && entry.test.as_str() == id)
    {
        bail!("{LIST} already holds `{id}` ({})", runner.name());
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    if !updated.is_empty() {
        updated.push('\n');
    }
    updated.push_str(block);
    parse(&updated).context("validating updated quarantine.toml")?;
    std::fs::write(&path, updated).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keeps its original test ID for the deleted-test floor; asserts the
    /// 2026-12-02 ADR 0064 amendment (`50x` lightweight / `20x` heavy, `#4368`).
    #[test]
    fn stratified_quarantine_exit_requires_200_lightweight_and_50_heavy_in_t3_window() {
        let light = TestId::parse(
            Runner::Nextest,
            "goodfetch-engine::it audit_chain::verifies_hashes",
        )
        .unwrap();
        let light_tier = exit_tier(Runner::Nextest, &light, None);
        assert_eq!(light_tier, ExitTier::Lightweight);
        assert_eq!(light_tier.runs(), 50);
        assert_eq!(light_tier.window(), "t2");
        assert!(!light_tier.is_heavy());

        let heavy_browser = TestId::parse(
            Runner::Nextest,
            "goodfetch-collie::it browser_pool::restarts_dead_tab",
        )
        .unwrap();
        let heavy_tier = exit_tier(Runner::Nextest, &heavy_browser, None);
        assert_eq!(heavy_tier, ExitTier::HeavyT3);
        assert_eq!(heavy_tier.runs(), 20);
        assert_eq!(heavy_tier.window(), "t3");
        assert!(heavy_tier.is_heavy());

        let heavy_playwright =
            TestId::parse(Runner::Playwright, "journeys/j003.spec.ts > crawls page").unwrap();
        let pw_tier = exit_tier(Runner::Playwright, &heavy_playwright, None);
        assert_eq!(pw_tier, ExitTier::HeavyT3);
        assert_eq!(pw_tier.runs(), 20);
        assert_eq!(pw_tier.window(), "t3");
        assert!(pw_tier.is_heavy());
    }

    const ONE_ENTRY: &str = r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::one"
issue = 4201
date = 2026-12-01
"#;

    const TWO_ENTRIES: &str = r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::one"
issue = 4201
date = 2026-12-01

[[test]]
runner = "pytest"
id = "tests/test_a.py::test_two"
issue = 4202
date = 2026-12-02
"#;

    const MODIFIED_ENTRY: &str = r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::one"
issue = 4299
date = 2026-12-05
"#;

    #[rstest::rstest]
    #[case::removal(Some(TWO_ENTRIES), Some(ONE_ENTRY), None)]
    #[case::unchanged(Some(ONE_ENTRY), Some(ONE_ENTRY), None)]
    #[case::addition(Some(ONE_ENTRY), Some(TWO_ENTRIES), Some("quarantine-entry-added"))]
    #[case::modification(
        Some(ONE_ENTRY),
        Some(MODIFIED_ENTRY),
        Some("quarantine-entry-modified")
    )]
    fn check_diff_enforces_monotonic_ratchet(
        #[case] base: Option<&str>,
        #[case] head: Option<&str>,
        #[case] expected_kind: Option<&str>,
    ) {
        let result = check_diff(base, head);
        assert!(result.invalid.is_empty());
        match expected_kind {
            None => assert!(result.added.is_empty()),
            Some(kind) => {
                assert_eq!(result.added.len(), 1);
                assert_eq!(result.added[0].kind, kind);
                assert_eq!(result.added[0].subject, LIST);
            }
        }
    }

    #[rstest::rstest]
    #[case::duplicate_entry(
        r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::dup"
issue = 4201
date = 2026-12-01

[[test]]
runner = "nextest"
id = "crate::bin tests::dup"
issue = 4202
date = 2026-12-02
"#
    )]
    #[case::zero_issue(
        r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::bad"
issue = 0
date = 2026-12-01
"#
    )]
    #[case::string_issue(
        r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::bad"
issue = "TBD"
date = 2026-12-01
"#
    )]
    #[case::date_with_time(
        r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::bad"
issue = 4201
date = 2026-12-01T10:00:00Z
"#
    )]
    fn check_diff_rejects_malformed_or_duplicate_entries_as_invalid(#[case] bad: &str) {
        let result = check_diff(Some(""), Some(bad));
        assert!(result.added.is_empty());
        assert_eq!(result.invalid.len(), 1);
        assert_eq!(result.invalid[0].kind, "quarantine-invalid");
        assert_eq!(result.invalid[0].subject, LIST);
    }
}
