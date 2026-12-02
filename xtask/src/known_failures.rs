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
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use jiff::civil::Date;
use serde::Deserialize;

use crate::check::Finding;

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
}
