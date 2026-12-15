//! The Known-failure ratchet (`ci/known-failures.toml`; ADR 0135; spec #4185,
//! issue 4199): pre-existing failures frozen from an owner-authorized
//! diagnostic baseline, each linked to a tracking issue.
//!
//! - `xtask floor-guard` allows removals freely, rejects malformed or unlinked
//!   entries unconditionally, and refuses any added or modified entry unless an
//!   explicit `Quality-change: ci/known-failures.toml: <reason>` trailer
//!   authorizes the baseline update.
//! - `xtask release check` refuses any release (including `0.1.0`) while any
//!   entry remains in `ci/known-failures.toml`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::Subcommand;
use jiff::Timestamp;
use jiff::civil::Date;
use serde::Deserialize;

use crate::check::{self, Finding};
use crate::junit::{self, Ending};

/// Subcommands under `xtask known-failures`.
#[derive(Subcommand)]
pub(crate) enum Command {
    /// Validates `ci/known-failures.toml` and fails if any recorded known
    /// failure passed in every observed run across the supplied JUnit files.
    Check {
        /// JUnit XML files (or directories of `.xml` files) to inspect for
        /// unexpected passes of recorded known failures.
        #[arg(long = "junit")]
        junit: Vec<PathBuf>,
    },
}

/// One observed test outcome from a runner's JUnit XML report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedOutcome {
    pub(crate) runner: String,
    pub(crate) id: String,
    pub(crate) passed: bool,
}

/// Path of the Known-failure ratchet manifest relative to the workspace root.
pub(crate) const MANIFEST: &str = "ci/known-failures.toml";

/// A validated tracking issue link: either `#<n>` (or integer `n`) or a GitHub
/// issue URL ending in `/issues/<n>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IssueRef(String);

impl std::fmt::Display for IssueRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl IssueRef {
    fn parse(raw: RawIssue) -> Result<Self> {
        match raw {
            RawIssue::Number(n) => Ok(Self(format!("#{n}"))),
            RawIssue::Text(text) => {
                let trimmed = text.trim();
                if let Some(rest) = trimmed.strip_prefix('#') {
                    let parsed: NonZeroU64 = rest.parse().with_context(|| {
                        format!("issue `{trimmed}` must name a positive issue number")
                    })?;
                    return Ok(Self(format!("#{parsed}")));
                }
                if let Some((prefix, tail)) = trimmed.split_once("/issues/")
                    && let Some(repo_slug) = prefix.strip_prefix("https://github.com/")
                    && let Some((owner, repo)) = repo_slug.split_once('/')
                    && !owner.is_empty()
                    && !repo.is_empty()
                    && !repo.contains('/')
                    && !owner.chars().any(char::is_whitespace)
                    && !repo.chars().any(char::is_whitespace)
                {
                    let parsed: NonZeroU64 = tail.parse().with_context(|| {
                        format!("issue URL `{trimmed}` must end with a positive issue number")
                    })?;
                    let _ = parsed;
                    return Ok(Self(trimmed.to_owned()));
                }
                bail!(
                    "issue `{trimmed}` is not a valid tracking issue reference (expected `#<n>`, positive integer, or `https://github.com/<owner>/<repo>/issues/<n>`)"
                );
            }
        }
    }
}

/// Validated timestamp or calendar date when the baseline failure was recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordedAt(String);

impl RecordedAt {
    fn parse(raw: RawRecordedAt) -> Result<Self> {
        match raw {
            RawRecordedAt::Datetime(dt) => {
                if dt.date.is_none() {
                    bail!("`recorded_at` `{dt}` must include a calendar date");
                }
                Ok(Self(dt.to_string()))
            }
            RawRecordedAt::Text(text) => {
                let trimmed = text.trim();
                if trimmed.parse::<Timestamp>().is_ok() || trimmed.parse::<Date>().is_ok() {
                    return Ok(Self(trimmed.to_owned()));
                }
                bail!(
                    "`recorded_at` `{trimmed}` is not a valid ISO-8601 date (`YYYY-MM-DD`) or RFC 3339 timestamp"
                );
            }
        }
    }
}

/// One validated entry of `ci/known-failures.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) runner: String,
    pub(crate) id: String,
    pub(crate) issue: IssueRef,
    pub(crate) recorded_at: RecordedAt,
    pub(crate) reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    #[serde(default, rename = "failure")]
    failures: Vec<RawEntry>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawIssue {
    Number(NonZeroU64),
    Text(String),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawRecordedAt {
    Datetime(toml::value::Datetime),
    Text(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    runner: String,
    id: String,
    issue: RawIssue,
    recorded_at: RawRecordedAt,
    reason: String,
}

impl TryFrom<RawEntry> for Entry {
    type Error = anyhow::Error;

    fn try_from(raw: RawEntry) -> Result<Self> {
        let runner = raw.runner.trim().to_owned();
        if runner.is_empty()
            || !runner
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            bail!(
                "runner `{}` must be a non-empty lowercase ASCII identifier (letters, digits, `-`, `_`)",
                raw.runner
            );
        }
        let id = raw.id.trim().to_owned();
        if id.is_empty() {
            bail!("known failure entry for runner `{runner}` has an empty `id`");
        }
        let issue = IssueRef::parse(raw.issue)
            .with_context(|| format!("known failure `{id}` ({runner}) has invalid `issue`"))?;
        let recorded_at = RecordedAt::parse(raw.recorded_at).with_context(|| {
            format!("known failure `{id}` ({runner}) has invalid `recorded_at`")
        })?;
        let reason = raw.reason.trim().to_owned();
        if reason.is_empty() {
            bail!("known failure `{id}` ({runner}) must include a non-empty `reason`");
        }
        Ok(Self {
            runner,
            id,
            issue,
            recorded_at,
            reason,
        })
    }
}

/// Reads and validates `ci/known-failures.toml` from `root`. A workspace that
/// does not have the file has zero known failures.
pub(crate) fn read(root: &Path) -> Result<Vec<Entry>> {
    let path = root.join(MANIFEST);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    parse(&text).with_context(|| format!("reading {}", path.display()))
}

/// Parses and validates the TOML contents of a `ci/known-failures.toml` file.
pub(crate) fn parse(text: &str) -> Result<Vec<Entry>> {
    let file: ManifestFile = toml::from_str(text).context("parsing known-failures manifest")?;
    let mut entries = Vec::with_capacity(file.failures.len());
    let mut seen = BTreeSet::new();
    for raw in file.failures {
        let entry = Entry::try_from(raw)?;
        if !seen.insert((entry.runner.clone(), entry.id.clone())) {
            bail!(
                "duplicate known-failure entry for runner `{}` and id `{}`",
                entry.runner,
                entry.id
            );
        }
        entries.push(entry);
    }
    Ok(entries)
}

/// Result of comparing `ci/known-failures.toml` at merge base vs head.
pub(crate) struct RatchetFindings {
    /// Schema or validation errors: always fail `floor-guard` regardless of
    /// `Quality-change` trailers.
    pub(crate) invalid: Vec<Finding>,
    /// Added or modified entries: fail `floor-guard` unless accepted by an
    /// explicit `Quality-change: ci/known-failures.toml: <reason>` trailer.
    pub(crate) added: Vec<Finding>,
}

/// Compares `base` and `head` versions of `ci/known-failures.toml` under the
/// monotonic ratchet rule.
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
                    "known-failures-invalid",
                    MANIFEST,
                    format!("{error:#}"),
                )],
                added: Vec::new(),
            };
        }
    };
    let base_map: BTreeMap<(String, String), Entry> = base
        .and_then(|text| parse(text).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|entry| ((entry.runner.clone(), entry.id.clone()), entry))
        .collect();

    let mut added = Vec::new();
    for entry in head_entries {
        let key = (entry.runner.clone(), entry.id.clone());
        match base_map.get(&key) {
            Some(previous) if previous == &entry => {}
            Some(_) => added.push(Finding::new(
                "known-failure-modified",
                MANIFEST,
                format!(
                    "modified known failure `{}` ({}); changing an entry requires a `Quality-change: {MANIFEST}: <reason>` trailer",
                    entry.id, entry.runner
                ),
            )),
            None => added.push(Finding::new(
                "known-failure-added",
                MANIFEST,
                format!(
                    "added known failure `{}` ({}); additions require an owner-authorized `Quality-change: {MANIFEST}: <reason>` trailer",
                    entry.id, entry.runner
                ),
            )),
        }
    }
    RatchetFindings {
        invalid: Vec::new(),
        added,
    }
}

/// Checks observed test outcomes against `ci/known-failures.toml` and returns a
/// `"known-failure-unexpected-pass"` finding for every recorded known failure
/// that passed in all observed runs (at least one pass and zero failures).
/// Unobserved entries, still-failing entries, and mixed pass/fail retry runs
/// are not flagged.
pub(crate) fn check_unexpected_passes(
    known: &[Entry],
    outcomes: &[ObservedOutcome],
) -> Vec<Finding> {
    let mut counts: BTreeMap<(&str, &str), (usize, usize)> = BTreeMap::new();
    for outcome in outcomes {
        let entry = counts
            .entry((outcome.runner.as_str(), outcome.id.as_str()))
            .or_insert((0, 0));
        if outcome.passed {
            entry.0 += 1;
        } else {
            entry.1 += 1;
        }
    }
    let mut findings = Vec::new();
    for entry in known {
        if let Some(&(passed, failed)) = counts.get(&(entry.runner.as_str(), entry.id.as_str()))
            && passed > 0
            && failed == 0
        {
            findings.push(Finding::new(
                "known-failure-unexpected-pass",
                format!("{} {}", entry.runner, entry.id),
                format!(
                    "recorded known failure (tracked by {}) passed in all {passed} observed {}; remove it from {MANIFEST}",
                    entry.issue,
                    if passed == 1 { "run" } else { "runs" },
                ),
            ));
        }
    }
    findings
}

/// Executes `xtask known-failures <subcommand>`.
pub(crate) fn run(command: &Command, root: &Path) -> Result<ExitCode> {
    match command {
        Command::Check { junit } => {
            let known = read(root)?;
            let mut xml_files = Vec::new();
            for path in junit {
                let resolved = if path.is_absolute() {
                    path.clone()
                } else {
                    root.join(path)
                };
                collect_junit_files(&resolved, &mut xml_files)?;
            }
            let outcomes = parse_junit_outcomes(&xml_files, None)?;
            let findings = check_unexpected_passes(&known, &outcomes);
            Ok(check::report(&findings))
        }
    }
}

fn collect_junit_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if path.is_dir() {
        let mut children: Vec<PathBuf> = std::fs::read_dir(path)
            .with_context(|| format!("reading JUnit directory {}", path.display()))?
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("reading JUnit directory {}", path.display()))?
            .into_iter()
            .map(|entry| entry.path())
            .collect();
        children.sort();
        for child in children {
            if child.is_dir() {
                collect_junit_files(&child, out)?;
            } else if child.extension().and_then(|ext| ext.to_str()) == Some("xml") {
                out.push(child);
            }
        }
        return Ok(());
    }
    bail!("JUnit path does not exist: {}", path.display());
}

/// Parses JUnit XML files into [`ObservedOutcome`] records using either an
/// explicit `forced_runner` or [`junit::infer_runner`].
pub(crate) fn parse_junit_outcomes(
    xml_files: &[PathBuf],
    forced_runner: Option<&str>,
) -> Result<Vec<ObservedOutcome>> {
    let mut outcomes = Vec::new();
    for file in xml_files {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("reading JUnit XML {}", file.display()))?;
        let runner = forced_runner.unwrap_or_else(|| junit::infer_runner(file));
        for case in junit::test_case_outcomes(runner, &text)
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
    Ok(outcomes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_manifest_parses_with_zero_entries() {
        let entries = parse("# Empty known-failures ratchet\n").unwrap();
        assert_eq!(entries, []);
    }

    #[test]
    fn valid_entries_accept_hash_int_and_url_issue_refs_and_iso_dates() {
        let toml = r##"
[[failure]]
runner = "nextest"
id = "goodfetch-engine::it dispatch::slow_path"
issue = "#4201"
recorded_at = "2026-11-30T05:00:00Z"
reason = "Pre-existing failure captured in D9 diagnostic baseline."

[[failure]]
runner = "vitest"
id = "sdks/ts/collie/src/client.test.ts::reconnect"
issue = 4202
recorded_at = 2026-11-30
reason = "Tracked for Spec 3 cleanup."

[[failure]]
runner = "pytest"
id = "tests/test_stream.py::test_cancel"
issue = "https://github.com/goodfetch/goodfetch/issues/4203"
recorded_at = "2026-11-30"
reason = "Tracked upstream."
"##;
        let entries = parse(toml).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].issue, IssueRef("#4201".to_owned()));
        assert_eq!(entries[1].issue, IssueRef("#4202".to_owned()));
        assert_eq!(
            entries[2].issue,
            IssueRef("https://github.com/goodfetch/goodfetch/issues/4203".to_owned())
        );
    }

    #[rstest::rstest]
    #[case::unlinked_issue(
        r#"
[[failure]]
runner = "nextest"
id = "crate::test"
issue = "TBD"
recorded_at = "2026-11-30"
reason = "unlinked"
"#
    )]
    #[case::zero_issue_number(
        r##"
[[failure]]
runner = "nextest"
id = "crate::test"
issue = "#0"
recorded_at = "2026-11-30"
reason = "zero"
"##
    )]
    #[case::github_url_missing_owner_and_repo(
        r#"
[[failure]]
runner = "nextest"
id = "crate::test"
issue = "https://github.com/issues/1"
recorded_at = "2026-11-30"
reason = "missing owner and repo"
"#
    )]
    #[case::github_url_missing_repo(
        r#"
[[failure]]
runner = "nextest"
id = "crate::test"
issue = "https://github.com/only-owner/issues/1"
recorded_at = "2026-11-30"
reason = "missing repo"
"#
    )]
    #[case::github_url_extra_path_segment(
        r#"
[[failure]]
runner = "nextest"
id = "crate::test"
issue = "https://github.com/a/b/c/issues/1"
recorded_at = "2026-11-30"
reason = "extra path segment"
"#
    )]
    #[case::empty_reason(
        r##"
[[failure]]
runner = "nextest"
id = "crate::test"
issue = "#4201"
recorded_at = "2026-11-30"
reason = "   "
"##
    )]
    #[case::malformed_date(
        r##"
[[failure]]
runner = "nextest"
id = "crate::test"
issue = "#4201"
recorded_at = "yesterday"
reason = "bad date"
"##
    )]
    #[case::duplicate_runner_and_id(
        r##"
[[failure]]
runner = "nextest"
id = "crate::dup"
issue = "#4201"
recorded_at = "2026-11-30"
reason = "first"

[[failure]]
runner = "nextest"
id = "crate::dup"
issue = "#4202"
recorded_at = "2026-11-30"
reason = "second"
"##
    )]
    fn rejects_malformed_unlinked_or_duplicate_entries(#[case] bad: &str) {
        assert!(parse(bad).is_err(), "expected error for:\n{bad}");
    }

    #[test]
    fn ratchet_allows_removals_and_flags_additions() {
        let two = r##"
[[failure]]
runner = "nextest"
id = "a::one"
issue = "#4201"
recorded_at = "2026-11-30"
reason = "baseline"

[[failure]]
runner = "nextest"
id = "b::two"
issue = "#4202"
recorded_at = "2026-11-30"
reason = "baseline"
"##;
        let one = r##"
[[failure]]
runner = "nextest"
id = "a::one"
issue = "#4201"
recorded_at = "2026-11-30"
reason = "baseline"
"##;
        let removal = check_diff(Some(two), Some(one));
        assert!(removal.invalid.is_empty());
        assert!(removal.added.is_empty());

        let addition = check_diff(Some(one), Some(two));
        assert!(addition.invalid.is_empty());
        assert_eq!(addition.added.len(), 1);
        assert_eq!(addition.added[0].kind, "known-failure-added");
        assert_eq!(addition.added[0].subject, MANIFEST);
    }

    #[test]
    fn unexpected_pass_fails_while_still_failing_mixed_and_unobserved_pass() {
        let manifest = r##"
[[failure]]
runner = "nextest"
id = "goodfetch-engine::it lease::fixed_bug"
issue = "#4201"
recorded_at = "2026-11-30"
reason = "Previously broken."

[[failure]]
runner = "nextest"
id = "goodfetch-engine::it lease::still_broken"
issue = "#4202"
recorded_at = "2026-11-30"
reason = "Still broken."

[[failure]]
runner = "nextest"
id = "goodfetch-engine::it lease::flaky_retry"
issue = "#4203"
recorded_at = "2026-11-30"
reason = "Intermittent failure."

[[failure]]
runner = "vitest"
id = "sdks/ts/collie/src/client.test.ts > not_run_here"
issue = "#4204"
recorded_at = "2026-11-30"
reason = "Other runner."
"##;
        let known = parse(manifest).unwrap();
        let outcomes = vec![
            ObservedOutcome {
                runner: "nextest".to_owned(),
                id: "goodfetch-engine::it lease::fixed_bug".to_owned(),
                passed: true,
            },
            ObservedOutcome {
                runner: "nextest".to_owned(),
                id: "goodfetch-engine::it lease::fixed_bug".to_owned(),
                passed: true,
            },
            ObservedOutcome {
                runner: "nextest".to_owned(),
                id: "goodfetch-engine::it lease::still_broken".to_owned(),
                passed: false,
            },
            ObservedOutcome {
                runner: "nextest".to_owned(),
                id: "goodfetch-engine::it lease::flaky_retry".to_owned(),
                passed: false,
            },
            ObservedOutcome {
                runner: "nextest".to_owned(),
                id: "goodfetch-engine::it lease::flaky_retry".to_owned(),
                passed: true,
            },
        ];

        let findings = check_unexpected_passes(&known, &outcomes);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "known-failure-unexpected-pass");
        assert_eq!(
            findings[0].subject,
            "nextest goodfetch-engine::it lease::fixed_bug"
        );
    }

    #[test]
    fn check_command_reads_junit_and_flags_unexpected_pass() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ci")).unwrap();
        std::fs::write(
            dir.path().join(MANIFEST),
            r##"
[[failure]]
runner = "nextest"
id = "goodfetch-engine::it lease::fixed_bug"
issue = "#4201"
recorded_at = "2026-11-30"
reason = "Previously broken."
"##,
        )
        .unwrap();

        let failing_xml = dir.path().join("nextest-fail.xml");
        std::fs::write(
            &failing_xml,
            r#"<testsuites><testsuite name="goodfetch-engine::it"><testcase name="lease::fixed_bug"><failure message="still broken"/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        let ok = run(
            &Command::Check {
                junit: vec![failing_xml.clone()],
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(ok, ExitCode::SUCCESS);

        let passing_xml = dir.path().join("nextest-pass.xml");
        std::fs::write(
            &passing_xml,
            r#"<testsuites><testsuite name="goodfetch-engine::it"><testcase name="lease::fixed_bug"/></testsuite></testsuites>"#,
        )
        .unwrap();
        let unexpected = run(
            &Command::Check {
                junit: vec![passing_xml.clone()],
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(unexpected, ExitCode::from(1));

        // Mixed pass + fail across files -> still failing / flaky, does not fail check.
        let mixed = run(
            &Command::Check {
                junit: vec![failing_xml, passing_xml],
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(mixed, ExitCode::SUCCESS);
    }

    #[test]
    fn check_command_recognizes_windows_runner_while_linux_nextest_leaves_wine_entry_safe() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ci")).unwrap();
        std::fs::write(
            dir.path().join(MANIFEST),
            r##"
[[failure]]
runner = "windows"
id = "goodfetch-filter-broker::it"
issue = "#4263"
recorded_at = "2026-11-30"
reason = "Pre-existing Wine test-listing failure."
"##,
        )
        .unwrap();

        // Linux nextest XML passing does not trip the Windows Wine entry.
        let linux_xml = dir.path().join("nextest.xml");
        std::fs::write(
            &linux_xml,
            r#"<testsuites><testsuite name="goodfetch-filter-broker::it"><testcase name="smoke"/></testsuite></testsuites>"#,
        )
        .unwrap();
        let linux_ok = run(
            &Command::Check {
                junit: vec![linux_xml],
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(linux_ok, ExitCode::SUCCESS);

        // Windows JUnit XML reporting #4263 passing DOES fail closed.
        let windows_xml = dir.path().join("windows-wine.xml");
        std::fs::write(
            &windows_xml,
            r#"<testsuites><testsuite name="windows"><testcase name="goodfetch-filter-broker::it"/></testsuite></testsuites>"#,
        )
        .unwrap();
        let windows_unexpected = run(
            &Command::Check {
                junit: vec![windows_xml],
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(windows_unexpected, ExitCode::from(1));
    }
}
